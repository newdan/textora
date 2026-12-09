use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::Instant;

use crate::frame_pacer::WindowFramePacer;
use crate::{
    ShellEvent,
    editor_runtime::EditorRuntime,
    window_input::{ui_modifiers, winit_key_to_keycode},
};
use winit::application::ApplicationHandler;
use winit::event::{ElementState, Ime, KeyEvent, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow};
use winit::window::WindowId;

use crate::frame_pacer::{FrameRequest, input_frame_request};

pub enum WindowChrome {
    NativeRounded,
    Composited,
}

impl WindowChrome {
    pub fn attributes(
        self,
        title: &str,
        #[cfg(target_os = "windows")] artwork_ico: &[u8],
    ) -> winit::window::WindowAttributes {
        let attributes = winit::window::WindowAttributes::default()
            .with_title(title)
            .with_decorations(!cfg!(target_os = "windows"));
        #[cfg(target_os = "macos")]
        let attributes = crate::macos::with_full_size_content_view(attributes);
        #[cfg(target_os = "windows")]
        let attributes = {
            use winit::platform::windows::{CornerPreference, WindowAttributesExtWindows};
            use winit::window::Icon;
            const WINDOW_ICON_SIZE: u32 = 32;
            const TASKBAR_ICON_SIZE: u32 = 256;

            use image::imageops::FilterType;

            let artwork = image::load_from_memory_with_format(artwork_ico, image::ImageFormat::Ico)
                .expect("the embedded Windows app icon must be a valid ICO image");
            let icon_at_size = |size| {
                let pixels = artwork.resize_exact(size, size, FilterType::Lanczos3).into_rgba8();
                Icon::from_rgba(pixels.into_raw(), size, size)
                    .expect("the decoded Windows app icon must have valid RGBA dimensions")
            };

            let attributes = attributes
                .with_window_icon(Some(icon_at_size(WINDOW_ICON_SIZE)))
                .with_taskbar_icon(Some(icon_at_size(TASKBAR_ICON_SIZE)));
            match self {
                // DWM needs the shadow's non-client border for native rounding.
                Self::NativeRounded => attributes
                    .with_undecorated_shadow(true)
                    .with_corner_preference(CornerPreference::Round),
                // DirectComposition applies its own floating-point corner clip.
                Self::Composited => attributes
                    .with_no_redirection_bitmap(true)
                    .with_undecorated_shadow(false)
                    .with_corner_preference(CornerPreference::DoNotRound),
            }
        };
        attributes
    }
}

/// One frame transaction for both immediate input and display-clock ticks.
pub trait DesktopFrames {
    fn pacer(&mut self) -> &mut WindowFramePacer;
    fn frame_allowed(&self) -> bool;
    fn animation_active(&self) -> bool {
        false
    }
    fn begin_frame(&mut self) -> bool;
    fn draw_frame(&mut self) -> bool;
    fn finish_frame(&mut self);
    fn after_present(&mut self) {}
    fn redraw_pending(&self) -> bool;

    fn pending_frame(&self) -> Option<FrameRequest> {
        if self.animation_active() {
            Some(FrameRequest::Continuous)
        } else {
            self.redraw_pending().then_some(FrameRequest::Deferred)
        }
    }

    fn sync_followup_redraw_to_pacer(&mut self, now: Instant) {
        if let Some(request) = self.pending_frame() {
            self.pacer().request(request, now);
        }
    }

    fn request_frame(&mut self, request: FrameRequest) {
        if self.frame_allowed() && self.pacer().request(request, Instant::now()) {
            self.present_frame();
        }
    }

    fn display_tick(&mut self) {
        let animated = self.animation_active();
        if self.frame_allowed() && self.pacer().take_tick(Instant::now(), animated) {
            self.present_frame();
        }
    }

    fn present_frame(&mut self) {
        if !self.begin_frame() {
            return;
        }
        let submitted = self.draw_frame();
        self.finish_frame();
        if self.frame_allowed() {
            self.sync_followup_redraw_to_pacer(Instant::now());
        }
        if submitted {
            self.after_present();
        }
    }
}

/// Product hooks run after native event filtering and key translation.
pub trait DesktopAppDelegate: DesktopFrames {
    type InputFrameState;
    const CATCH_WINDOW_CALLBACK_PANICS: bool = false;
    fn editor(&mut self) -> &mut EditorRuntime;
    fn on_resume(&mut self, event_loop: &ActiveEventLoop);
    fn on_suspend(&mut self) {}
    fn on_user_event(&mut self, event_loop: &ActiveEventLoop, event: ShellEvent);
    fn observe_window_event(&mut self, _event: &WindowEvent) {}
    fn drain_menu(&mut self, _event_loop: &ActiveEventLoop) -> bool {
        true
    }
    fn prepare_wait(&mut self) -> Option<FrameRequest>;
    fn next_wake(&self) -> Option<Instant>;
    fn pointer_is_captured(&self) -> bool;
    fn input_frame_state(&self) -> Self::InputFrameState;
    fn input_needs_frame(&mut self, before: Self::InputFrameState) -> bool;
    fn input_started_at(&self) -> Option<Instant>;
    fn cancel_preedit_measurement(&mut self);
    fn close_requested(&mut self, el: &ActiveEventLoop);
    fn resized(&mut self, size: winit::dpi::PhysicalSize<u32>);
    fn scale_changed(&mut self, scale: f64);
    fn focus_changed(&mut self, focused: bool);
    fn occluded(&mut self, occluded: bool);
    fn system_theme_changed(&mut self, theme: winit::window::Theme);
    fn dropped_file(&mut self, path: std::path::PathBuf);
    fn ime(&mut self, el: &ActiveEventLoop, event: Ime, started: Option<Instant>);
    fn key_pressed(
        &mut self,
        el: &ActiveEventLoop,
        event: KeyEvent,
        code: Option<ui::KeyCode>,
        modifiers: ui::Modifiers,
        started: Option<Instant>,
    );
    fn pointer_position_px(&self) -> (f32, f32);
    fn pointer(&mut self, el: &ActiveEventLoop, event: ui::Event);
    fn wheel(&mut self, el: &ActiveEventLoop, delta: MouseScrollDelta);
    fn pinch(&mut self, el: &ActiveEventLoop, delta: f64);
}

fn pointer_button(
    button: MouseButton,
    state: ElementState,
    (px, py): (f32, f32),
) -> Option<ui::Event> {
    let button = match button {
        MouseButton::Left => ui::MouseButton::Left,
        MouseButton::Right => ui::MouseButton::Right,
        MouseButton::Middle => ui::MouseButton::Middle,
        _ => return None,
    };
    Some(match state {
        ElementState::Pressed => ui::Event::MouseDown { px, py, button },
        ElementState::Released => ui::Event::MouseUp { px, py, button },
    })
}

pub struct DesktopAppShell<D> {
    delegate: D,
}

impl<D: DesktopAppDelegate> DesktopAppShell<D> {
    pub fn new(delegate: D) -> Self {
        Self { delegate }
    }

    fn window_callback(&mut self, event_loop: &ActiveEventLoop, callback: impl FnOnce(&mut D)) {
        if !D::CATCH_WINDOW_CALLBACK_PANICS {
            callback(&mut self.delegate);
            return;
        }
        // A guarded callback cannot unwind through winit's native window delegate.
        if catch_unwind(AssertUnwindSafe(|| callback(&mut self.delegate))).is_err() {
            event_loop.exit();
        }
    }

    fn route(delegate: &mut D, el: &ActiveEventLoop, event: WindowEvent) {
        let started = delegate.input_started_at();
        if matches!(&event, WindowEvent::Focused(false) | WindowEvent::Ime(Ime::Disabled)) {
            delegate.cancel_preedit_measurement();
        }
        delegate.observe_window_event(&event);
        if !delegate.drain_menu(el) {
            return;
        }
        match event {
            WindowEvent::CloseRequested => delegate.close_requested(el),
            WindowEvent::Resized(size) => delegate.resized(size),
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                delegate.scale_changed(scale_factor)
            }
            WindowEvent::Focused(value) => delegate.focus_changed(value),
            WindowEvent::Occluded(value) => delegate.occluded(value),
            WindowEvent::ThemeChanged(theme) => delegate.system_theme_changed(theme),
            WindowEvent::DroppedFile(path) => delegate.dropped_file(path),
            WindowEvent::ModifiersChanged(modifiers) => {
                delegate.editor().set_input_modifiers(modifiers.state())
            }
            WindowEvent::Ime(ime) => delegate.ime(el, ime, started),
            WindowEvent::KeyboardInput { event, .. } if event.state.is_pressed() => {
                let code = winit_key_to_keycode(&event.logical_key, event.text.as_deref());
                let modifiers = ui_modifiers(delegate.editor().input_modifiers());
                delegate.key_pressed(el, event, code, modifiers, started);
            }
            WindowEvent::CursorMoved { position, .. } => delegate
                .pointer(el, ui::Event::MouseMove { px: position.x as f32, py: position.y as f32 }),
            WindowEvent::CursorLeft { .. } => delegate.pointer(el, ui::Event::PointerLeave),
            WindowEvent::MouseInput { state, button, .. } => {
                if let Some(event) = pointer_button(button, state, delegate.pointer_position_px()) {
                    delegate.pointer(el, event);
                }
            }
            WindowEvent::MouseWheel { delta, .. } => delegate.wheel(el, delta),
            WindowEvent::PinchGesture { delta, .. } => delegate.pinch(el, delta),
            WindowEvent::RedrawRequested => delegate.request_frame(FrameRequest::Immediate),
            _ => {}
        }
    }
}

impl<D: DesktopAppDelegate> ApplicationHandler<ShellEvent> for DesktopAppShell<D> {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        self.window_callback(event_loop, |delegate| delegate.on_resume(event_loop));
    }

    fn suspended(&mut self, _event_loop: &ActiveEventLoop) {
        self.delegate.pacer().stop();
        self.delegate.on_suspend();
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: ShellEvent) {
        match event {
            ShellEvent::DisplayTick => self.delegate.display_tick(),
            event => self.delegate.on_user_event(event_loop, event),
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        self.window_callback(event_loop, |delegate| {
            let request = input_frame_request(&event, delegate.pointer_is_captured());
            let before = delegate.input_frame_state();
            Self::route(delegate, event_loop, event);
            if let Some(request) = request
                && delegate.input_needs_frame(before)
            {
                delegate.request_frame(request);
            }
        });
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let host = &mut self.delegate;
        if !host.drain_menu(event_loop) {
            return;
        }
        if let Some(request) = host.prepare_wait() {
            host.request_frame(request);
        }
        host.display_tick();
        let wake = host.next_wake().into_iter().chain(host.pacer().deadline()).min();
        event_loop.set_control_flow(wake.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Probe {
        pacer: WindowFramePacer,
        blocked: bool,
        skip_submission: bool,
        stages: Vec<&'static str>,
    }

    impl DesktopFrames for Probe {
        fn pacer(&mut self) -> &mut WindowFramePacer {
            &mut self.pacer
        }
        fn frame_allowed(&self) -> bool {
            !self.blocked
        }
        fn begin_frame(&mut self) -> bool {
            self.pacer.begin_present(self.blocked)
        }
        fn draw_frame(&mut self) -> bool {
            self.stages.push("render");
            assert!(!self.pacer.begin_present(false));
            !self.skip_submission
        }
        fn finish_frame(&mut self) {
            self.pacer.finish_present();
        }
        fn redraw_pending(&self) -> bool {
            false
        }
        fn after_present(&mut self) {
            assert!(self.pacer.begin_present(false));
            self.pacer.finish_present();
            self.stages.push("after");
        }
    }

    #[test]
    fn frame_requests_respect_occlusion_and_complete_before_followup() {
        let mut host = Probe { blocked: true, ..Probe::default() };
        host.request_frame(FrameRequest::Immediate);
        assert!(host.stages.is_empty());
        host.blocked = false;
        host.request_frame(FrameRequest::Immediate);
        assert_eq!(host.stages, ["render", "after"]);
    }
    #[test]
    fn skipped_submission_releases_pacer_without_running_presentation_hooks() {
        let mut host = Probe { skip_submission: true, ..Probe::default() };
        host.request_frame(FrameRequest::Immediate);
        assert_eq!(host.stages, ["render"]);
        assert!(host.pacer.begin_present(false));
    }
}
