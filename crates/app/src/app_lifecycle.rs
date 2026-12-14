use crate::App;
/// Application state and winit event handling.
use crate::app_event::AppEvent;

use crate::app::compute_cursor_phase;

use appkit_core::document::DocumentModel;
use appkit_shell::ProductHost;
use appkit_shell::accessibility_adapter::{
    PlatformAccessibilityEvent, PlatformAccessibilityWindowEvent,
};
use appkit_shell::editor_runtime::PreeditUpdate;
use appkit_shell::editor_runtime::input_latency::InputEventKind;
use appkit_shell::frame_pacer::{FrameRequest, WindowFramePacer};
use appkit_shell::window_input::scroll_delta_pixels;
use appkit_shell::{DesktopAppDelegate, DesktopFrames};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use winit::event::{ElementState, Ime, KeyEvent, MouseScrollDelta, WindowEvent};
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::{Key, ModifiersState, NamedKey};

use crate::actions::AppAction;
use crate::input_mapper::key_to_app_command;
use crate::native_menu::{MenuAction, NativeMenu};
use crate::textora_product::ProductEventSender;
use appkit_core::file_history::compute_workspace_root;
use ui::core::overlay::OverlayAction;
use ui::core::widget::{KeyCode, Modifiers, WidgetAction};

const FALLBACK_LOCAL_DEVICE_SHORT_ID: &str = "local";

fn report_lifecycle_error(message: std::fmt::Arguments<'_>) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr().lock(), "{message}");
}

/// Returns true if the key combo should bypass search bar forwarding
/// and go through the normal key_to_app_command → handle_command pipeline.
fn is_search_bar_whitelist(
    logical_key: &winit::keyboard::Key,
    sup: bool,
    shift: bool,
    alt: bool,
) -> bool {
    if !sup {
        return false; // Only Cmd-key combos are whitelisted
    }
    match logical_key {
        Key::Character(c) => match c.as_str() {
            "f" | "F" if !shift && !alt => true, // Cmd+F
            "f" | "F" if shift && !alt => true,  // Cmd+Shift+F
            "s" | "S" if !shift && !alt => true, // Cmd+S
            "s" | "S" if shift && !alt => true,  // Cmd+Shift+S
            "w" | "W" if !shift && !alt => true, // Cmd+W
            "z" | "Z" if !shift && !alt => true, // Cmd+Z
            "z" | "Z" if shift && !alt => true,  // Cmd+Shift+Z
            "[" if !shift && !alt => true,       // Cmd+[
            "]" if !shift && !alt => true,       // Cmd+]
            "[" if shift && !alt => true,        // Cmd+Shift+[
            "]" if shift && !alt => true,        // Cmd+Shift+]
            _ => false,
        },
        Key::Named(NamedKey::ArrowLeft) if sup && alt && !shift => true, // Cmd+Alt+Left
        Key::Named(NamedKey::ArrowRight) if sup && alt && !shift => true, // Cmd+Alt+Right
        _ => false,
    }
}

fn load_recent_file_paths(
    file_history: &appkit_core::file_history::FileHistory,
    workspace_root: Option<&Path>,
) -> Vec<PathBuf> {
    let entries = match workspace_root {
        Some(root) => file_history.get_by_workspace(root, appkit_core::file_history::MENU_LIMIT),
        None => file_history.get_valid_entries(appkit_core::file_history::MENU_LIMIT),
    };
    entries.into_iter().map(|entry| entry.file_path.clone()).collect()
}

fn spawn_recent_file_loader(
    product_event_sender: ProductEventSender,
    file_history: appkit_core::file_history::FileHistory,
    workspace_root: Option<PathBuf>,
) {
    std::thread::spawn(move || {
        let recent_paths = load_recent_file_paths(&file_history, workspace_root.as_deref());
        let _ = product_event_sender.send_recent_files_loaded(recent_paths);
    });
}

fn canvas_pinch_action(delta: f64, mouse_position: (f64, f64)) -> Option<AppAction> {
    if delta.is_nan() {
        return None;
    }

    Some(AppAction::CanvasPinch {
        delta,
        screen_anchor: ui::canvas::CanvasPoint::new(
            mouse_position.0 as f32,
            mouse_position.1 as f32,
        ),
    })
}

enum ModalInputRoute {
    Dispatch(AppAction),
    Redraw,
}

enum FocusedWidgetInputRoute {
    Dispatch(AppAction),
    Redraw,
    Consumed,
}

fn modal_widget_action(action: &WidgetAction) -> Option<AppAction> {
    match action {
        WidgetAction::Settings(settings_action) => {
            Some(AppAction::Settings(settings_action.clone()))
        }
        WidgetAction::Overlay(OverlayAction::DismissRequested) => Some(AppAction::DismissOverlay),
        WidgetAction::TablePicker(table_action) => {
            Some(AppAction::TablePicker(table_action.clone()))
        }
        _ => None,
    }
}

fn modal_input_route(action: &WidgetAction) -> ModalInputRoute {
    match modal_widget_action(action) {
        Some(app_action) => ModalInputRoute::Dispatch(app_action),
        None => ModalInputRoute::Redraw,
    }
}

fn route_modal_keyboard_input(
    ui_shell: &mut crate::ui_shell::UiShell,
    key_code: Option<KeyCode>,
    modifiers: Modifiers,
    theme: &ui::Theme,
    dpi: f32,
) -> Option<ModalInputRoute> {
    if !ui_shell.active_overlay_is_modal() {
        return None;
    }

    let Some(key_code) = key_code else {
        return Some(ModalInputRoute::Redraw);
    };

    ui_shell.forward_key(key_code, modifiers, theme, dpi).map(|action| modal_input_route(&action))
}

fn route_inspector_panel_keyboard_input(
    ui_shell: &mut crate::ui_shell::UiShell,
    key_code: Option<KeyCode>,
    modifiers: Modifiers,
    theme: &ui::Theme,
    dpi: f32,
) -> Option<FocusedWidgetInputRoute> {
    if ui_shell.keyboard_focus()
        != crate::ui_shell::KeyboardFocusTarget::Widget(ui::core::widget::ids::INSPECTOR_PANEL)
    {
        return None;
    }

    let action =
        key_code.and_then(|key_code| ui_shell.forward_key(key_code, modifiers, theme, dpi));
    Some(match action {
        Some(WidgetAction::InspectorPanel(action)) => ui_shell
            .stamp_inspector_panel_action(action)
            .map(|stamped| FocusedWidgetInputRoute::Dispatch(AppAction::InspectorPanel(stamped)))
            .unwrap_or(FocusedWidgetInputRoute::Consumed),
        Some(WidgetAction::Consumed) => FocusedWidgetInputRoute::Redraw,
        Some(_) => FocusedWidgetInputRoute::Redraw,
        None => FocusedWidgetInputRoute::Consumed,
    })
}

fn inspector_panel_should_receive_keyboard(
    ui_shell: &crate::ui_shell::UiShell,
    logical_key: &Key,
    sup: bool,
    shift: bool,
    alt: bool,
    ctrl: bool,
) -> bool {
    if ui_shell.keyboard_focus()
        != crate::ui_shell::KeyboardFocusTarget::Widget(ui::core::widget::ids::INSPECTOR_PANEL)
    {
        return false;
    }

    // The global Cmd+Shift+P shortcut is handled explicitly by events::route_keyboard.
    if sup && shift && matches!(logical_key.to_text(), Some("p" | "P")) {
        return false;
    }

    // Plain keys and Shift-only navigation belong to the panel. For modifier
    // combinations, let any command understood by the normal editor pipeline
    // through; only unbound shortcuts remain consumed by the panel.
    if !(sup || ctrl || alt) {
        return true;
    }

    let mut modifiers = ModifiersState::empty();
    modifiers.set(ModifiersState::SUPER, sup);
    modifiers.set(ModifiersState::SHIFT, shift);
    modifiers.set(ModifiersState::ALT, alt);
    modifiers.set(ModifiersState::CONTROL, ctrl);
    key_to_app_command(logical_key, modifiers).is_none()
}

fn inspector_panel_consumes_ime(
    ui_shell: &crate::ui_shell::UiShell,
    event: &ui::core::Event,
) -> bool {
    ui_shell.keyboard_focus()
        == crate::ui_shell::KeyboardFocusTarget::Widget(ui::core::widget::ids::INSPECTOR_PANEL)
        && matches!(event, ui::core::Event::ImePreedit { .. } | ui::core::Event::ImeCommit(_))
}

fn route_modal_ime_input(
    ui_shell: &mut crate::ui_shell::UiShell,
    event: ui::core::Event,
    theme: &ui::Theme,
    dpi: f32,
) -> Option<ModalInputRoute> {
    if !ui_shell.active_overlay_is_modal() {
        return None;
    }

    ui_shell.forward_ime(event, theme, dpi).map(|action| modal_input_route(&action))
}

fn modal_wheel_event(
    delta: &winit::event::MouseScrollDelta,
    mouse_position: (f64, f64),
    line_height: f32,
) -> ui::core::Event {
    let (dx, dy) = scroll_delta_pixels(delta, line_height);
    ui::core::Event::Wheel { dx, dy, px: mouse_position.0 as f32, py: mouse_position.1 as f32 }
}

fn route_modal_wheel_input(
    ui_shell: &mut crate::ui_shell::UiShell,
    event: ui::core::Event,
    theme: &ui::Theme,
    dpi: f32,
) -> Option<ModalInputRoute> {
    if !ui_shell.active_overlay_is_modal() {
        return None;
    }

    let mut ctx = ui::core::widget::EventCtx::new(theme, dpi);
    ui_shell.dispatch(&event, &mut ctx).map(|action| modal_input_route(&action))
}

fn route_modal_wheel_delta(
    ui_shell: &mut crate::ui_shell::UiShell,
    delta: &winit::event::MouseScrollDelta,
    mouse_position: (f64, f64),
    line_height: f32,
    theme: &ui::Theme,
    dpi: f32,
) -> Option<ModalInputRoute> {
    route_modal_wheel_input(
        ui_shell,
        modal_wheel_event(delta, mouse_position, line_height),
        theme,
        dpi,
    )
}

impl App {
    fn route_focused_key(
        &mut self,
        key: &Key,
        code: Option<KeyCode>,
        modifiers: Modifiers,
    ) -> Option<FocusedWidgetInputRoute> {
        let dpi = self.editor_runtime.scale_factor() as f32;
        if inspector_panel_should_receive_keyboard(
            &self.ui_shell,
            key,
            modifiers.cmd,
            modifiers.shift,
            modifiers.alt,
            modifiers.ctrl,
        ) {
            return route_inspector_panel_keyboard_input(
                &mut self.ui_shell,
                code,
                modifiers,
                self.editor_runtime.theme(),
                dpi,
            );
        }
        if !self.ui_shell.search_bar_has_keyboard_focus()
            || is_search_bar_whitelist(key, modifiers.cmd, modifiers.shift, modifiers.alt)
        {
            return None;
        }
        let action = code.and_then(|code| {
            self.ui_shell.forward_key(code, modifiers, self.editor_runtime.theme(), dpi)
        });
        Some(match action {
            Some(WidgetAction::SearchBar(action)) => {
                FocusedWidgetInputRoute::Dispatch(AppAction::SearchBarAction(action))
            }
            Some(_) => FocusedWidgetInputRoute::Redraw,
            None => FocusedWidgetInputRoute::Consumed,
        })
    }

    fn open_external_content_tab(
        &mut self,
        path: &Path,
        content: &str,
    ) -> crate::app_effect::AppEffect {
        let effect = if let Some(tab_id) = self.editor_tab_id_for_path(path) {
            self.activate_editor_tab(tab_id)
        } else {
            let dimensions = self.viewport_dimensions(self.screen_height());
            let crate::workspace_tab_factory::ProductPreparedTab { prepared, suggested_file_name } =
                self.prepare_external_editor_content(path, content, dimensions);
            self.install_editor_tab(
                prepared,
                suggested_file_name,
                appkit_shell::editor_runtime::OpenDisposition::Persistent,
            )
        };
        self.apply_editor_tab_outcome(effect)
    }

    /// Centralized handler for system scale-factor changes.
    /// Updates display metrics, invalidates caches, and re-derives
    /// the display map for the active document.
    pub(crate) fn handle_scale_factor_changed(&mut self, scale_factor: f64) {
        self.update_scale_factor(scale_factor);
        let tab_ids = self.editor_tab_ids_in_order();
        for tab_id in &tab_ids {
            if let Some(mut tab) = self.tab_session_mut(*tab_id) {
                tab.invalidate_render_cache_all();
            }
        }
        if let Some(mut tab) = self.active_tab_session_mut() {
            tab.clear_advance_cache();
        }
        self.editor_runtime.clear_frame_cluster_pool();
        if let Some(active_index) = self.active_editor_index() {
            self.init_display_map(active_index);
        }
        self.invalidate_reshape();
        self.platform.schedule_redraw();
    }

    fn handle_dropped_file(&mut self, path: &std::path::Path) {
        match self.open_file(path) {
            Ok(effect) => self.apply_effect(effect),
            Err(error) => {
                report_lifecycle_error(format_args!("Error opening dropped file: {error}"))
            }
        }
    }

    fn handle_open_file_requests(&mut self, paths: Vec<PathBuf>) {
        for path in paths {
            match self.open_file(&path) {
                Ok(effect) => self.apply_effect(effect),
                Err(error) => report_lifecycle_error(format_args!(
                    "[macos] could not open {}: {error}",
                    path.display()
                )),
            }
        }
    }

    fn handle_user_event(&mut self, event: AppEvent) -> bool {
        match event {
            AppEvent::StartBackgroundServices => {
                self.start_background_services();
                false
            }
            AppEvent::ReshapeResultsReady => {
                self.platform.schedule_redraw();
                false
            }
            AppEvent::ProductWake => {
                let effect = ProductHost::drain_product_events(&mut self.product);
                self.apply_effect(effect);
                let open_document_paths = self.product.drain_open_documents();
                self.handle_open_file_requests(open_document_paths);
                false
            }
            AppEvent::FileSafetyResultsReady => {
                self.drain_file_safety_results();
                let monitor_reported_change =
                    self.workspace_services.monitor().is_some_and(|monitor| {
                        let mut reported = false;
                        while let Some(event) = monitor.try_recv() {
                            use crate::library_file_monitor::MonitorEvent;
                            match event {
                                MonitorEvent::PathsChanged(paths) => reported |= !paths.is_empty(),
                                MonitorEvent::RootsUpdated => reported = true,
                                MonitorEvent::Failed(error) => {
                                    report_lifecycle_error(format_args!("[file-monitor] {error}"));
                                    reported = true;
                                }
                            }
                        }
                        reported
                    });
                if monitor_reported_change {
                    self.editor_runtime.request_file_safety_check_now(Instant::now());
                }
                self.platform.schedule_redraw();
                false
            }
            AppEvent::SaveResultsReady => self.drain_save_results(),
            AppEvent::Accessibility(_) | AppEvent::DisplayTick => false,
        }
    }

    fn publish_accessibility_tree(&mut self) {
        let tree = self.ui_shell.accessibility_tree(self.product.edition().name());
        if tree.validate().is_err() {
            return;
        }
        let Some(adapter) = self.platform.accessibility_mut() else { return };
        adapter.update(&tree);
    }

    fn handle_accessibility_event(
        &mut self,
        event: &PlatformAccessibilityEvent,
        event_loop: &ActiveEventLoop,
    ) {
        let Some(window) = self.editor_runtime.window() else { return };
        if window.id() != event.window_id {
            return;
        }

        match &event.window_event {
            PlatformAccessibilityWindowEvent::InitialTreeRequested => {
                self.publish_accessibility_tree();
            }
            PlatformAccessibilityWindowEvent::ActionRequested(platform_request) => {
                let shared_request = self
                    .platform
                    .accessibility()
                    .and_then(|adapter| adapter.translate_action(platform_request));
                let Some(shared_request) = shared_request else { return };
                let Some(widget_action) =
                    self.ui_shell.dispatch_accessibility_action(&shared_request)
                else {
                    return;
                };

                let mut actions = Vec::new();
                crate::events::translate_widget_action(&widget_action, self, &mut actions);
                #[cfg(feature = "sync")]
                if let Some(sync_action) = self.take_pending_sync_settings_action() {
                    actions.push(AppAction::Sync(sync_action));
                }
                for action in actions {
                    self.dispatch(action, event_loop);
                }
                self.platform.schedule_redraw();
            }
            PlatformAccessibilityWindowEvent::AccessibilityDeactivated => {}
        }
    }

    pub(crate) fn close_window(&mut self, event_loop: &ActiveEventLoop) {
        let dirty = self.active_tab_session().is_some_and(|tab| tab.document().dirty);
        let file_backed =
            self.active_tab_session().is_some_and(|tab| tab.document().file_path.is_some());
        if dirty && file_backed {
            let Some(tab_id) = self.active_tab_id() else {
                self.quit_app(event_loop);
                return;
            };
            self.workspace_services.set_quit_after_save(true);
            if let Err(error) = self.submit_editor_save(tab_id, None) {
                self.workspace_services.set_quit_after_save(false);
                report_lifecycle_error(format_args!("auto-save on close failed: {error}"));
                self.quit_app(event_loop);
            }
            return;
        }
        self.quit_app(event_loop);
    }

    /// Actual resumed logic, wrapped in catch_unwind by the trait method.
    fn do_resumed(&mut self, event_loop: &ActiveEventLoop) {
        let resumed_started_at = Instant::now();
        if self.editor_runtime.window().is_none() {
            self.platform.log_startup_point("resumed_enter", format_args!(""));
            if let Err(_e) = self.init_window(event_loop) {
                event_loop.exit();
                return;
            }
            if let Some(window) = self.editor_runtime.window() {
                self.platform.frame_pacer =
                    WindowFramePacer::for_window(window, self.platform.event_loop_proxy().cloned());
            }
        }
        // Build native menu bar after window creation (NSApp is ready)
        if self.native_menu().is_none() {
            let menu_started_at = Instant::now();
            let summaries = self.editor_runtime.document_summaries();
            let paths: Vec<&std::path::Path> =
                summaries.iter().filter_map(|summary| summary.path.as_deref()).collect();
            let workspace_root = compute_workspace_root(&paths);
            self.set_native_menu(NativeMenu::build_loading(self.product.edition()));
            self.platform.log_startup_stage(
                "native_menu",
                menu_started_at.elapsed(),
                format_args!(""),
            );
            spawn_recent_file_loader(
                self.product.event_sender(),
                self.workspace_services.history().clone(),
                workspace_root,
            );
            self.platform.log_startup_stage(
                "do_resumed_done",
                resumed_started_at.elapsed(),
                format_args!(""),
            );
        }
    }

    fn log_input(
        &mut self,
        entered_at: Option<Instant>,
        changed_input: Option<(appkit_core::tab_set::types::TabId, InputEventKind)>,
    ) {
        if let (Some(log), Some(entered_at), Some((tab, kind))) =
            (self.platform.input_latency(), entered_at, changed_input)
        {
            log.record(tab, kind, entered_at, Instant::now());
        }
    }

    fn handle_ime_preedit(
        &mut self,
        text: String,
        cursor: Option<(usize, usize)>,
    ) -> Option<(appkit_core::tab_set::types::TabId, InputEventKind)> {
        let dpi = self.editor_runtime.scale_factor() as f32;
        let event = ui::core::Event::ImePreedit { text: text.clone(), cursor };
        let widget_has_focus = if self.ui_shell.active_overlay_is_modal() {
            self.ui_shell.forward_ime(event, self.editor_runtime.theme(), dpi);
            true
        } else {
            inspector_panel_consumes_ime(&self.ui_shell, &event)
                || self.ui_shell.forward_ime(event, self.editor_runtime.theme(), dpi).is_some()
        };
        if widget_has_focus {
            self.editor_runtime.update_preedit(self.editor_input_context(), String::new(), None);
            self.platform.schedule_redraw();
            return None;
        }
        let status = self.editor_runtime.update_preedit_with_status(
            self.editor_input_context(),
            text,
            cursor,
        );
        if status != PreeditUpdate::Changed {
            return None;
        }
        self.platform.schedule_redraw();
        self.active_tab_id().map(|tab| (tab, InputEventKind::ImePreedit))
    }

    fn finish_presented_frame(
        &mut self,
        redraw_started_at: Option<Instant>,
        is_first_frame: bool,
        submission: Option<appkit_shell::editor_runtime::SurfaceFrameSubmission>,
    ) {
        let first_frame_presented = is_first_frame && submission.is_some();
        let has_input_sample = self.platform.has_pending_input_sample();
        let accessibility_started_at =
            (first_frame_presented || has_input_sample).then(Instant::now);
        self.publish_accessibility_tree();
        let accessibility =
            accessibility_started_at.map_or(Duration::ZERO, |start| start.elapsed());
        if first_frame_presented {
            self.platform.log_startup_stage(
                "first_frame_a11y_publish",
                accessibility,
                format_args!(""),
            );
        }
        let ime_started_at = has_input_sample.then(Instant::now);
        if submission.is_some() {
            if let Some(visible) = self.editor_cursor_visibility() {
                self.platform.record_presented_cursor_visibility(visible);
            }
            self.update_ime_cursor_area();
        }
        if let (Some(started_at), Some(log)) = (redraw_started_at, self.platform.input_latency()) {
            let finished_at = Instant::now();
            let ime_position = ime_started_at.map_or(Duration::ZERO, |start| finished_at - start);
            log.finish_redraw(started_at, submission, accessibility, ime_position, finished_at);
        }
    }

    fn editor_cursor_visibility(&self) -> Option<bool> {
        if !self.editor_runtime.window_focused()
            || self.ui_shell.active_overlay_is_modal()
            || self.ui_shell.search_bar_has_keyboard_focus()
            || !self.active_needs_cursor_blink_wakeup()
        {
            return None;
        }
        self.active_tab_session().map(|tab| compute_cursor_phase(tab.cursor_blink_instant()).0)
    }

    fn editor_revision_for_input(&self) -> Option<(appkit_core::tab_set::types::TabId, u32)> {
        if !self.editor_runtime.keyboard_input_allowed(self.editor_input_context()) {
            return None;
        }
        Some((self.active_tab_id()?, self.active_tab_session()?.document().generation()))
    }

    fn changed_input(
        &self,
        before: Option<(appkit_core::tab_set::types::TabId, u32)>,
        kind: InputEventKind,
    ) -> Option<(appkit_core::tab_set::types::TabId, InputEventKind)> {
        let (tab, generation) = before?;
        let (current_tab, current_generation) = self.editor_revision_for_input()?;
        (current_tab == tab && current_generation != generation).then_some((tab, kind))
    }

    pub(crate) fn handle_window_occluded(&mut self, occluded: bool) {
        if !self.editor_runtime.first_frame_presented() {
            self.platform.log_startup_point(
                "pre_first_frame_occluded",
                format_args!(" occluded={occluded} state={:?}", self.platform.redraw_state()),
            );
        }
        self.platform
            .handle_occlusion_changed(occluded, !self.editor_runtime.first_frame_presented());
    }

    fn handle_window_focus_changed(&mut self, focused: bool) -> crate::app_effect::AppEffect {
        if focused {
            self.editor_runtime.set_window_focus(true);
            return crate::app_effect::AppEffect::REDRAW;
        }

        let effect = crate::events::handle_interaction_cancel(self);
        // 失焦时冻结光标闪烁，保持可见状态
        if let Some(mut tab) = self.active_tab_session_mut() {
            tab.cursor_render_state_mut().cursor_blink_instant = std::time::Instant::now();
        }
        effect
    }

    fn submit_file_safety_checks(&mut self) {
        let now = Instant::now();
        if !self.editor_runtime.file_safety_should_check(now) {
            return;
        }
        self.editor_runtime.schedule_file_safety_check(now);
        let local_device_short_id = self.local_device_short_id();
        let _ = self.editor_runtime.submit_file_safety_checks(&local_device_short_id);
    }

    fn local_device_short_id(&self) -> String {
        #[cfg(feature = "sync")]
        if let Some(controller) = self.sync_controller()
            && let crate::sync_controller::SyncConnectionState::Connected { instance } =
                &controller.snapshot().connection
        {
            return instance.device_id.as_str().chars().take(6).collect();
        }
        FALLBACK_LOCAL_DEVICE_SHORT_ID.to_owned()
    }

    fn drain_file_safety_results(&mut self) {
        for observation in self.editor_runtime.drain_file_safety_observations() {
            self.apply_file_safety_outcome(
                observation.tab_id,
                observation.path,
                observation.dirty,
                observation.content_revision,
                observation.outcome,
            );
        }
    }

    fn drain_save_results(&mut self) -> bool {
        let mut should_quit = false;
        for completion in self.editor_runtime.drain_save_completions() {
            let outcome = self.editor_runtime.apply_save_completion(completion);
            let completed_tab = outcome.notifications.iter().find_map(|notification| {
                if let appkit_shell::editor_runtime::EditorNotification::SaveCompleted {
                    tab_id,
                    ..
                } = notification
                {
                    Some(*tab_id)
                } else {
                    None
                }
            });
            let failed_tab = outcome.notifications.iter().find_map(|notification| {
                if let appkit_shell::editor_runtime::EditorNotification::SaveFailed {
                    tab_id, ..
                } = notification
                {
                    Some(*tab_id)
                } else {
                    None
                }
            });
            for notification in &outcome.notifications {
                match notification {
                    appkit_shell::editor_runtime::EditorNotification::DirtyChanged {
                        tab_id,
                        dirty,
                    } if self.active_tab_id() == Some(*tab_id) => {
                        self.update_document_edited(*dirty);
                    }
                    appkit_shell::editor_runtime::EditorNotification::PathChanged {
                        tab_id,
                        ..
                    } => {
                        self.clear_editor_suggested_file_name(*tab_id);
                        self.refresh_file_monitor_roots();
                    }
                    appkit_shell::editor_runtime::EditorNotification::SaveFailed {
                        message,
                        ..
                    } => report_lifecycle_error(format_args!("save error: {message}")),
                    _ => {}
                }
            }
            let mut effect = outcome.shell_effect;
            if let Some(tab_id) = failed_tab {
                self.workspace_services.take_pending_tab_close(tab_id);
                self.workspace_services.set_quit_after_save(false);
            }
            if let Some(tab_id) = completed_tab
                && self.workspace_services.take_pending_tab_close(tab_id)
                && self
                    .editor_runtime
                    .document_summary(tab_id)
                    .is_some_and(|summary| !summary.dirty)
                && let Some(index) = self.editor_tab_index(tab_id)
            {
                self.record_entry_to_history(index);
                let outcome = self
                    .editor_runtime
                    .confirm_close(tab_id, appkit_shell::editor_runtime::CloseConfirmation::Saved);
                effect = effect.merge(self.apply_editor_tab_outcome(outcome));
                self.save_history();
                self.rebuild_native_menu();
            }
            if self.workspace_services.quit_after_save()
                && completed_tab.is_some_and(|tab_id| self.active_tab_id() == Some(tab_id))
                && self.active_tab_session().is_none_or(|tab| !tab.document().dirty)
            {
                self.workspace_services.set_quit_after_save(false);
                should_quit = true;
            }
            self.apply_effect(effect);
        }
        should_quit
    }

    fn apply_file_safety_outcome(
        &mut self,
        tab_id: appkit_core::tab_set::types::TabId,
        path: std::path::PathBuf,
        expected_dirty: bool,
        expected_content_revision: u64,
        outcome: Result<
            appkit_core::file_safety::FileSafetyOutcome,
            appkit_core::file_safety::FileSafetyError,
        >,
    ) {
        let Some(tab) = self.tab_session(tab_id) else {
            self.editor_runtime.forget_file_safety_tab(tab_id);
            return;
        };
        let is_current = tab.document().dirty == expected_dirty
            && tab.document().file_path.as_ref() == Some(&path)
            && tab.document().content_revision() == expected_content_revision;
        if !is_current {
            if let Ok(appkit_core::file_safety::FileSafetyOutcome::Conflict { conflict, .. }) =
                outcome
            {
                self.workspace_services.record_file_safety_notice(
                    appkit_core::file_safety::FileSafetyNotice::ConflictCopyCreated {
                        original: path.clone(),
                        conflict,
                    },
                );
            }
            self.editor_runtime.forget_file_safety_tab(tab_id);
            self.editor_runtime.request_file_safety_check_now(Instant::now());
            return;
        }
        match outcome {
            Ok(appkit_core::file_safety::FileSafetyOutcome::Unchanged) => {}
            Ok(appkit_core::file_safety::FileSafetyOutcome::Reload { content, .. }) => {
                if !expected_dirty && tab.document().full_text() == content {
                    return;
                }
                let cursor_offset = tab.document().cursor_offset().to_usize();
                let selection_anchor = tab.document().cursor().selection_anchor;
                let mut document = DocumentModel::from_external_content(&path, &content);
                let buffer_length = document.buffer_len();
                document.set_cursor_offset_synced(cursor_offset.min(buffer_length));
                document.cursor_mut().selection_anchor =
                    selection_anchor.map(|offset| offset.min(buffer_length));
                self.replace_editor_document(tab_id, document);
                if self.active_tab_id() == Some(tab_id)
                    && let Some(active_index) = self.active_editor_index()
                {
                    self.init_display_map(active_index);
                }
                self.refresh_file_monitor_roots();
                self.workspace_services.record_file_safety_notice(
                    appkit_core::file_safety::FileSafetyNotice::CleanDocumentReloaded { path },
                );
            }
            Ok(appkit_core::file_safety::FileSafetyOutcome::Conflict {
                conflict,
                conflict_revision,
                content,
                ..
            }) => {
                self.update_editor_document_path(tab_id, conflict.clone(), Some(conflict_revision));
                self.editor_runtime.forget_file_safety_tab(tab_id);
                self.workspace_services.record_file_safety_notice(
                    appkit_core::file_safety::FileSafetyNotice::ConflictCopyCreated {
                        original: path.clone(),
                        conflict,
                    },
                );
                if self.active_tab_id() == Some(tab_id) {
                    let _ = self.open_external_content_tab(&path, &content);
                }
            }
            Ok(appkit_core::file_safety::FileSafetyOutcome::Renamed { new_path, revision }) => {
                self.update_editor_document_path(tab_id, new_path.clone(), Some(revision));
                self.editor_runtime.forget_file_safety_tab(tab_id);
                self.refresh_file_monitor_roots();
            }
            Ok(appkit_core::file_safety::FileSafetyOutcome::AmbiguousRename { original }) => {
                self.editor_runtime.forget_file_safety_tab(tab_id);
                self.detach_deleted_editor_document(tab_id, &original);
                self.refresh_file_monitor_roots();
                self.workspace_services.record_file_safety_notice(
                    appkit_core::file_safety::FileSafetyNotice::AmbiguousRename { original },
                );
            }
            Ok(appkit_core::file_safety::FileSafetyOutcome::Deleted) => {
                self.editor_runtime.forget_file_safety_tab(tab_id);
                self.detach_deleted_editor_document(tab_id, &path);
                self.refresh_file_monitor_roots();
                self.workspace_services.record_file_safety_notice(
                    appkit_core::file_safety::FileSafetyNotice::DocumentDetachedAfterDeletion {
                        original: path,
                    },
                );
            }
            Err(error) => {
                if expected_dirty {
                    self.workspace_services.record_file_safety_notice(
                        appkit_core::file_safety::FileSafetyNotice::ConflictCopyFailed {
                            original: path,
                            message: error.to_string(),
                        },
                    );
                }
            }
        }
    }
}

impl DesktopFrames for App {
    fn frame_allowed(&self) -> bool {
        self.editor_runtime.window().is_some() && !self.platform.redraw_is_occluded()
    }
    fn pacer(&mut self) -> &mut WindowFramePacer {
        &mut self.platform.frame_pacer
    }
    fn animation_active(&self) -> bool {
        self.has_active_animation()
    }
    fn begin_frame(&mut self) -> bool {
        self.platform.begin_present()
    }
    fn draw_frame(&mut self) -> bool {
        let redraw_started_at = self.platform.input_latency_enabled().then(Instant::now);
        let is_first_frame = !self.editor_runtime.first_frame_presented();
        if is_first_frame {
            self.platform.log_startup_point("redraw_enter", format_args!(""));
        }
        let active_tab = self.active_tab_id();
        if let Some(log) = self.platform.input_latency() {
            log.retain_tab(active_tab);
        }
        let resize_started_at = Instant::now();
        self.flush_pending_resize();
        if is_first_frame {
            self.platform.log_startup_stage(
                "redraw_flush_resize",
                resize_started_at.elapsed(),
                format_args!(""),
            );
        }
        let sidebar_mode =
            matches!(self.editor_runtime.settings().view_mode, ui::view_mode::ViewMode::Sidebar);
        self.ui_shell.advance_sidebar_animation(Instant::now(), sidebar_mode);
        let submission = self.render();
        let submitted = submission.is_some();
        self.finish_presented_frame(redraw_started_at, is_first_frame, submission);

        submitted
    }
    fn finish_frame(&mut self) {
        self.platform.finish_present();
    }
    fn redraw_pending(&self) -> bool {
        self.platform.redraw_pending() || self.editor_runtime.has_redraw_request()
    }
}

impl DesktopAppDelegate for App {
    type InputFrameState = (u64, bool);

    const CATCH_WINDOW_CALLBACK_PANICS: bool = true;

    fn on_resume(&mut self, event_loop: &ActiveEventLoop) {
        self.do_resumed(event_loop);
    }

    fn on_user_event(&mut self, event_loop: &ActiveEventLoop, event: AppEvent) {
        match event {
            AppEvent::Accessibility(event) => {
                self.handle_accessibility_event(&event, event_loop);
            }
            event => {
                if self.handle_user_event(event) {
                    self.quit_app(event_loop);
                }
            }
        }
    }

    fn on_suspend(&mut self) {
        #[cfg(target_os = "macos")]
        self.platform.set_latency_critical(false);
    }

    fn editor(&mut self) -> &mut appkit_shell::editor_runtime::EditorRuntime {
        &mut self.editor_runtime
    }
    fn input_started_at(&self) -> Option<Instant> {
        self.platform.input_latency_enabled().then(Instant::now)
    }
    fn cancel_preedit_measurement(&mut self) {
        if let Some(log) = self.platform.input_latency() {
            log.cancel_pending_preedit();
        }
    }
    fn observe_window_event(&mut self, event: &WindowEvent) {
        if let Some(adapter) = self.platform.accessibility_mut()
            && let Some(window) = self.editor_runtime.window()
        {
            adapter.process_window_event(window, event);
        }
    }
    fn close_requested(&mut self, el: &ActiveEventLoop) {
        self.close_window(el);
    }
    fn focus_changed(&mut self, focused: bool) {
        self.platform.ime_cursor_area.invalidate();
        #[cfg(target_os = "macos")]
        self.platform.set_latency_critical(focused);
        if !self.editor_runtime.first_frame_presented() {
            self.platform
                .log_startup_point("pre_first_frame_focused", format_args!(" focused={focused}"));
        }
        let effect = self.handle_window_focus_changed(focused);
        self.apply_effect(effect);
    }
    fn occluded(&mut self, occluded: bool) {
        self.handle_window_occluded(occluded);
    }
    fn system_theme_changed(&mut self, system_theme: winit::window::Theme) {
        let mode = self.editor_runtime.settings().theme_mode;
        if mode == ui::settings::ThemeMode::System {
            self.rebuild_theme_state(system_theme);
            self.platform.schedule_redraw();
        }
    }
    fn resized(&mut self, physical_size: winit::dpi::PhysicalSize<u32>) {
        let before_first_frame = !self.editor_runtime.first_frame_presented();
        let resize_started_at = Instant::now();
        let outcome = self.editor_runtime.request_resize(physical_size.width, physical_size.height);
        let (applied, width_changed) = match outcome {
            appkit_shell::editor_runtime::ResizeOutcome::Applied {
                width_changed, height, ..
            } => {
                self.apply_resize_layout(height, width_changed);
                (true, width_changed)
            }
            appkit_shell::editor_runtime::ResizeOutcome::Deferred => {
                self.platform.schedule_redraw();
                (false, false)
            }
            _ => (false, false),
        };
        self.sync_window_chrome();
        if before_first_frame {
            self.platform.log_startup_stage(
                "pre_first_frame_resized",
                resize_started_at.elapsed(),
                format_args!(
                    " size={}x{} applied={applied} width_changed={width_changed}",
                    physical_size.width, physical_size.height
                ),
            );
        }
    }
    fn scale_changed(&mut self, scale_factor: f64) {
        let before_first_frame = !self.editor_runtime.first_frame_presented();
        let scale_started_at = Instant::now();
        self.platform.ime_cursor_area.invalidate();
        self.handle_scale_factor_changed(scale_factor);
        if before_first_frame {
            self.platform.log_startup_stage(
                "pre_first_frame_scale_changed",
                scale_started_at.elapsed(),
                format_args!(" scale_factor={scale_factor}"),
            );
        }
    }
    fn dropped_file(&mut self, path: PathBuf) {
        self.handle_dropped_file(&path);
    }
    fn ime(&mut self, event_loop: &ActiveEventLoop, event: Ime, entered_at: Option<Instant>) {
        match event {
            Ime::Preedit(text, cursor) => {
                let changed = self.handle_ime_preedit(text, cursor);
                self.log_input(entered_at, changed);
            }
            Ime::Enabled => {
                let dpi = self.editor_runtime.scale_factor() as f32;
                self.ui_shell.forward_ime(
                    ui::core::Event::ImeEnable,
                    self.editor_runtime.theme(),
                    dpi,
                );
            }
            Ime::Disabled => {
                self.platform.ime_cursor_area.invalidate();
                let dpi = self.editor_runtime.scale_factor() as f32;
                let action = self.ui_shell.forward_ime(
                    ui::core::Event::ImeDisable,
                    self.editor_runtime.theme(),
                    dpi,
                );
                if action.is_none() {
                    let _ = self.editor_runtime.update_preedit(
                        self.editor_input_context(),
                        String::new(),
                        None,
                    );
                }
                self.platform.schedule_redraw();
            }

            Ime::Commit(text) => {
                let dpi = self.editor_runtime.scale_factor() as f32;
                if self.ui_shell.active_overlay_is_modal() {
                    if let Some(route) = route_modal_ime_input(
                        &mut self.ui_shell,
                        ui::core::Event::ImeCommit(text),
                        self.editor_runtime.theme(),
                        dpi,
                    ) {
                        match route {
                            ModalInputRoute::Dispatch(action) => self.dispatch(action, event_loop),
                            ModalInputRoute::Redraw => self.platform.schedule_redraw(),
                        }
                    }
                } else {
                    let panel_event = ui::core::Event::ImeCommit(text.clone());
                    if inspector_panel_consumes_ime(&self.ui_shell, &panel_event) {
                        self.platform.schedule_redraw();
                        return;
                    }
                    let action =
                        self.ui_shell.forward_ime(panel_event, self.editor_runtime.theme(), dpi);
                    if let Some(action) = action {
                        if let WidgetAction::SearchBar(ref search_action) = action {
                            let effect = self.dispatch_search_action(search_action.clone());
                            self.apply_effect(effect);
                        } else {
                            self.platform.schedule_redraw();
                        }
                    } else {
                        let before = entered_at.and_then(|_| self.editor_revision_for_input());
                        let effect = self.dispatch_ime_commit(text);
                        self.apply_effect(effect);
                        self.log_input(
                            entered_at,
                            self.changed_input(before, InputEventKind::ImeCommit),
                        );
                    }
                }
            }
        }
    }
    fn key_pressed(
        &mut self,
        event_loop: &ActiveEventLoop,
        event: KeyEvent,
        key_code: Option<KeyCode>,
        modifiers: Modifiers,
        entered_at: Option<Instant>,
    ) {
        if self.ui_shell.active_overlay_is_modal() {
            let dpi = self.editor_runtime.scale_factor() as f32;
            let Some(route) = route_modal_keyboard_input(
                &mut self.ui_shell,
                key_code,
                modifiers,
                self.editor_runtime.theme(),
                dpi,
            ) else {
                return;
            };
            match route {
                ModalInputRoute::Dispatch(action) => self.dispatch(action, event_loop),
                ModalInputRoute::Redraw => self.platform.schedule_redraw(),
            }
            return;
        }

        if let Some(route) = self.route_focused_key(&event.logical_key, key_code, modifiers) {
            match route {
                FocusedWidgetInputRoute::Dispatch(action) => self.dispatch(action, event_loop),
                FocusedWidgetInputRoute::Redraw => self.platform.schedule_redraw(),
                FocusedWidgetInputRoute::Consumed => {}
            }
            return;
        }
        let before = entered_at.and_then(|_| self.editor_revision_for_input());
        if let Some(action) =
            crate::events::route_keyboard(self, &event.logical_key, event.physical_key, key_code)
        {
            self.dispatch(action, event_loop);
        }
        self.log_input(entered_at, self.changed_input(before, InputEventKind::Key));
    }
    fn pointer_position_px(&self) -> (f32, f32) {
        let (x, y) = self.platform.mouse().pos;
        (x as f32, y as f32)
    }
    fn pointer(&mut self, event_loop: &ActiveEventLoop, event: ui::Event) {
        use crate::events::{
            handle_cursor_moved, handle_mouse_input_left, handle_mouse_input_right,
            handle_pointer_leave,
        };
        use ui::Event::{MouseDown, MouseMove, MouseUp, PointerLeave};
        let actions = match event {
            PointerLeave => handle_pointer_leave(self),
            MouseMove { px, py } => handle_cursor_moved(self, px, py),
            MouseDown { px, py, button } | MouseUp { px, py, button } => {
                let state = if matches!(event, MouseDown { .. }) {
                    ElementState::Pressed
                } else {
                    ElementState::Released
                };
                match button {
                    ui::MouseButton::Left => handle_mouse_input_left(self, state, px, py),
                    ui::MouseButton::Right => handle_mouse_input_right(self, state, px, py),
                    _ => return,
                }
            }
            _ => return,
        };
        for action in actions {
            self.dispatch(action, event_loop);
        }
    }
    fn wheel(&mut self, event_loop: &ActiveEventLoop, delta: MouseScrollDelta) {
        if self.ui_shell.active_overlay_is_modal() {
            let line_height = self.ui_metrics().line_height;
            if let Some(route) = route_modal_wheel_delta(
                &mut self.ui_shell,
                &delta,
                self.platform.mouse().pos,
                line_height,
                self.editor_runtime.theme(),
                self.editor_runtime.scale_factor() as f32,
            ) {
                match route {
                    ModalInputRoute::Dispatch(action) => self.dispatch(action, event_loop),
                    ModalInputRoute::Redraw => self.platform.schedule_redraw(),
                }
                return;
            }
        }
        let actions = crate::events::handle_scroll(self, delta);
        for action in actions {
            self.dispatch(action, event_loop);
        }
    }
    fn pinch(&mut self, event_loop: &ActiveEventLoop, delta: f64) {
        if let Some(action) = canvas_pinch_action(delta, self.platform.mouse().pos) {
            self.dispatch(action, event_loop);
        }
    }

    fn pointer_is_captured(&self) -> bool {
        self.editor_runtime.pointer_capture() != appkit_shell::editor_runtime::MouseCapture::None
            || self.ui_shell.scrollbar_is_dragging()
    }

    fn input_frame_state(&self) -> Self::InputFrameState {
        (self.platform.redraw_revision(), self.editor_runtime.has_redraw_request())
    }

    fn input_needs_frame(
        &mut self,
        (redraw_revision, had_runtime_redraw): Self::InputFrameState,
    ) -> bool {
        self.platform.redraw_revision() != redraw_revision
            || (!had_runtime_redraw && self.editor_runtime.has_redraw_request())
    }

    fn drain_menu(&mut self, event_loop: &ActiveEventLoop) -> bool {
        // Collect first to avoid borrow conflict with dispatch
        let actions: Vec<MenuAction> = if let Some(native_menu) = self.native_menu() {
            std::iter::from_fn(|| native_menu.poll_action()).collect()
        } else {
            Vec::new()
        };
        for action in actions {
            if action == MenuAction::Quit {
                self.quit_app(event_loop);
                return false;
            }
            self.dispatch_menu_action(action, event_loop);
        }

        true
    }
    fn prepare_wait(&mut self) -> Option<FrameRequest> {
        if self.editor_runtime.window().is_none() {
            return None;
        }
        self.submit_file_safety_checks();
        if let Some(visible) = self.editor_cursor_visibility() {
            self.platform.update_cursor_visibility(visible);
        }

        if self.advance_settings_overlay_cursor_blink(Instant::now()) {
            self.platform.schedule_redraw();
        }

        if self.editor_runtime.window_focused()
            && !self.ui_shell.active_overlay_is_modal()
            && self.ui_shell.advance_search_cursor_blink(Instant::now())
        {
            self.platform.schedule_redraw();
        }

        self.pending_frame()
    }
    fn next_wake(&self) -> Option<Instant> {
        self.compute_next_wake_time()
    }
}

#[cfg(test)]
fn lifecycle_production_source() -> &'static str {
    include_str!("app_lifecycle.rs")
        .split_once("\n#[cfg(test)]\nmod ")
        .expect("生命周期模块应包含独立的测试模块")
        .0
}

#[cfg(test)]
mod file_safety_race_tests {
    use crate::app_test_session::AppTestSession;
    use crate::document_fixture::DocumentFixture;
    use crate::plugins::editor::EditorPlugin;
    use appkit_core::file_safety::{FileSafetyOutcome, capture_revision};

    use std::fs;
    use std::time::Instant;

    #[test]
    fn deleting_an_inactive_file_preserves_its_draft_without_changing_focus() {
        let home = tempfile::tempdir().expect("创建隔离工作区");
        let path = home.path().join("notes.md");
        fs::write(&path, "original").expect("创建将被删除的文件");
        let mut app = crate::App::new_with_test_home(home.path());
        let _ = app.open_file(&path).expect("加载文件");
        let id = app.active_tab_id().expect("打开的文件处于活动状态");
        let revision = {
            let mut tab = app.tab_session_mut(id).expect("打开的文档存在");
            let document = tab.document_mut();
            document.set_selection(None, 0);
            document.insert_at_cursor(b"local ");
            document.content_revision()
        };
        let _ = app.new_untitled_doc();
        let active = app.active_tab_id().expect("新标签已激活");
        assert_ne!(active, id);
        fs::remove_file(&path).expect("模拟外部删除");

        app.apply_file_safety_outcome(
            id,
            path.clone(),
            true,
            revision,
            Ok(FileSafetyOutcome::Deleted),
        );

        assert_eq!(app.active_tab_id(), Some(active));
        assert_eq!(app.editor_tab_id_for_path(&path), None);
        let tab = app.tab_session(id).expect("原标签成为可恢复的草稿");
        let document = tab.document();
        assert_eq!(document.full_text(), "local original");
        assert!(document.dirty);
        assert!(document.file_path.is_none() && document.disk_revision.is_none());
        assert!(document.dirty_snapshot_id.is_some());
        assert_eq!(app.editor_save_context(id).expect("可另存草稿").title, "恢复：notes.md");
        assert!(matches!(app.workspace_services.file_safety_notices(),
            [appkit_core::file_safety::FileSafetyNotice::DocumentDetachedAfterDeletion { original }] if original == &path));
    }

    fn submit_close_snapshot(
        app: &mut crate::App,
        prepared: appkit_shell::editor_runtime::PreparedDocumentSave,
    ) -> std::sync::mpsc::Receiver<appkit_shell::ShellEvent> {
        let id = prepared.tab_id;
        // 无窗口测试通过通道接收工作线程发出的唤醒，仍由产品事件入口处理完成结果。
        let (sender, receiver) = std::sync::mpsc::channel();
        app.editor_runtime
            .submit_save(prepared, move || {
                sender
                    .send(appkit_shell::ShellEvent::SaveResultsReady)
                    .expect("等待保存的接收端仍在");
            })
            .expect("后台保存任务应入队");
        app.workspace_services.await_tab_close_after_save(id);
        receiver
    }

    #[test]
    fn save_completion_closes_only_the_unchanged_draft_and_is_consumed_once() {
        for edit_after_snapshot in [false, true] {
            let home = tempfile::tempdir().expect("创建保存测试目录");
            let path = home.path().join("save.txt");
            fs::write(&path, "original").expect("创建待保存文件");
            let mut app = crate::App::new_with_test_home(home.path());
            let _ = app.open_file(&path).expect("打开待保存文件");
            let id = app.active_tab_id().expect("打开的标签已激活");
            app.tab_session_mut(id)
                .expect("访问文档")
                .document_mut()
                .replace_range(0.."original".len(), "saved");
            let prepared = app.editor_runtime.prepare_save(id).expect("准备待关闭文档的保存快照");
            let expected_contents = prepared.serialized_contents.clone();
            let receiver = submit_close_snapshot(&mut app, prepared);
            if edit_after_snapshot {
                app.tab_session_mut(id)
                    .expect("等待保存时标签仍打开")
                    .document_mut()
                    .replace_range(0.."saved".len(), "new edits");
            }
            let event = receiver
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("保存工作线程唤醒应用");
            assert_eq!(fs::read(&path).expect("读取落盘快照"), expected_contents);
            assert!(app.tab_session(id).expect("处理结果前不能关闭").document().dirty);
            assert!(!app.handle_user_event(event));
            assert!(!app.workspace_services.has_pending_tab_closes());
            if edit_after_snapshot {
                let tab = app.tab_session(id).expect("不能关闭有新编辑的文档");
                assert_eq!(tab.document().full_text(), "new edits");
                assert!(tab.document().dirty);
            } else {
                assert!(app.tab_session(id).is_none());
                assert!(app.tab_runtime(id).is_none());
                assert!(app.product.native_menu().is_some(), "关闭后重建最近文件菜单");
            }
            app.platform.clear_redraw();
            assert!(!app.handle_user_event(appkit_shell::ShellEvent::SaveResultsReady));
            assert!(!app.platform.redraw_pending());
        }
    }

    #[test]
    fn save_conflict_cancels_pending_close_and_quit_without_losing_either_version() {
        let home = tempfile::tempdir().expect("创建隔离工作区");
        let path = home.path().join("conflict.txt");
        fs::write(&path, "base").expect("建立保存基线");
        let mut app = crate::App::new_with_test_home(home.path());
        let _ = app.open_file(&path).expect("打开文件");
        let id = app.active_tab_id().expect("活动文档存在");
        app.tab_session_mut(id)
            .expect("取得当前文档")
            .document_mut()
            .replace_range(0.."base".len(), "local");
        let prepared = app.editor_runtime.prepare_save(id).expect("按原磁盘版本准备快照");
        fs::write(&path, "external").expect("模拟外部程序写入");
        app.workspace_services.set_quit_after_save(true);
        let receiver = submit_close_snapshot(&mut app, prepared);
        let event =
            receiver.recv_timeout(std::time::Duration::from_secs(5)).expect("保存失败也应唤醒应用");

        assert!(!app.handle_user_event(event));
        assert!(!app.workspace_services.has_pending_tab_closes());
        assert!(!app.workspace_services.quit_after_save());
        let tab = app.tab_session(id).expect("冲突不能关闭标签");
        assert!(tab.document().dirty);
        assert_eq!(tab.document().full_text(), "local");
        assert_eq!(fs::read_to_string(&path).expect("读取外部版本"), "external");
    }

    #[test]
    fn clean_external_reload_preserves_tab_state_and_updates_disk_revision() {
        let directory = tempfile::tempdir().expect("reload fixture directory");
        let path = directory.path().join("notes.md");
        fs::write(&path, "old\nlonger line\nlast").expect("write reload baseline");
        let mut document =
            DocumentFixture::from_file(&path, 10, 100.0).expect("load reload fixture");
        let old_revision = document.disk_revision.clone();
        let content_revision = document.content_revision();
        document.set_cursor_offset_synced(2);
        document.cursor_mut().selection_anchor = Some(document.buffer_len());
        let mut app = AppTestSession::headless();
        let tab_id = app.push_entry_for_test(document, Box::new(EditorPlugin::new()));
        let _ = app.new_untitled_doc();
        let scroll_anchor = ui::viewport::ScrollAnchor::new(1, 3.0);
        app.tab_session_mut(tab_id)
            .expect("reload fixture tab")
            .set_scroll_anchor_state(scroll_anchor);

        let content = "now\nnew";
        fs::write(&path, content).expect("write the external revision");
        let revision = capture_revision(&path).expect("capture the external revision");
        app.apply_file_safety_outcome(
            tab_id,
            path.clone(),
            false,
            content_revision,
            Ok(FileSafetyOutcome::Reload {
                content: content.to_owned(),
                revision: revision.clone(),
            }),
        );

        let tab = app.tab_session(tab_id).expect("reload must keep the same tab");
        assert_eq!(tab.document().full_text(), content);
        assert_eq!(tab.document().cursor_offset().to_usize(), 2);
        assert_eq!(tab.document().cursor().selection_anchor, Some(content.len()));
        assert_eq!(tab.scroll_anchor_doc_line(), scroll_anchor.doc_line);
        assert_eq!(tab.scroll_anchor_pixel_offset(), scroll_anchor.pixel_offset);
        assert_eq!(tab.document().file_path.as_deref(), Some(path.as_path()));
        assert_eq!(tab.document().disk_revision.as_ref(), Some(&revision));
        assert_ne!(tab.document().disk_revision, old_revision);
        assert!(!tab.document().dirty);
        assert!(app.workspace_services.file_safety_notices().iter().any(|notice| matches!(
            notice,
            appkit_core::file_safety::FileSafetyNotice::CleanDocumentReloaded { path: reloaded } if reloaded == &path
        )));
    }

    #[test]
    fn stale_external_reload_is_discarded_and_rescheduled() {
        let directory = tempfile::tempdir().expect("temporary directory should exist");
        let path = directory.path().join("notes.md");
        fs::write(&path, "remote").expect("file should be written");
        let revision = capture_revision(&path).expect("revision should capture");

        let mut document = DocumentFixture::new(vec!["local edit".to_owned()], 10, 10.0);
        document.file_path = Some(path.clone());
        document.dirty = true;
        document.mark_content_changed();
        let mut app = AppTestSession::headless();
        app.push_entry_for_test(document, Box::new(EditorPlugin::new()));
        let tab_id = app.active_tab_id().expect("race fixture should have an active tab");

        app.apply_file_safety_outcome(
            tab_id,
            path.clone(),
            false,
            0,
            Ok(FileSafetyOutcome::Reload { content: "remote".to_owned(), revision }),
        );

        let entry = app.active_tab_session().expect("active entry should remain");
        assert_eq!(entry.document().full_text(), "local edit");
        assert_eq!(entry.document().file_path, Some(path.clone()));
        assert!(entry.document().dirty);
        assert!(app.editor_runtime.file_safety_should_check(Instant::now()));
    }

    #[test]
    fn stale_conflict_copy_is_not_rebound_to_the_tab() {
        let directory = tempfile::tempdir().expect("temporary directory should exist");
        let path = directory.path().join("notes.md");
        let conflict = directory.path().join("notes.textora-conflict.md");
        fs::write(&path, "remote").expect("file should be written");
        fs::write(&conflict, "stale local snapshot").expect("conflict snapshot should exist");
        let revision = capture_revision(&path).expect("revision should capture");

        let mut document = DocumentFixture::new(vec!["latest local edit".to_owned()], 10, 10.0);
        document.file_path = Some(path.clone());
        document.dirty = true;
        document.mark_content_changed();
        let mut app = AppTestSession::headless();
        app.push_entry_for_test(document, Box::new(EditorPlugin::new()));
        let tab_id = app.active_tab_id().expect("race fixture should have an active tab");

        app.apply_file_safety_outcome(
            tab_id,
            path.clone(),
            true,
            0,
            Ok(FileSafetyOutcome::Conflict {
                conflict: conflict.clone(),
                conflict_revision: capture_revision(&conflict)
                    .expect("conflict revision should capture"),
                content: "remote".to_owned(),
                revision,
            }),
        );

        let entry = app.active_tab_session().expect("active entry should remain");
        assert_eq!(entry.document().file_path, Some(path.clone()));
        assert_eq!(entry.document().full_text(), "latest local edit");
        assert!(app.workspace_services.file_safety_notices().iter().any(|notice| {
            matches!(
                notice,
                appkit_core::file_safety::FileSafetyNotice::ConflictCopyCreated {
                    original,
                    conflict: notice_conflict,
                } if original == &path && notice_conflict == &conflict
            )
        }));
    }

    #[test]
    fn external_content_tab_is_product_prepared_and_returns_activation_effects() {
        let path = std::path::PathBuf::from("/virtual/shared.md");
        let mut app = AppTestSession::headless();
        let _ = app.new_untitled_doc();

        let effect = app.open_external_content_tab(&path, "# Shared");
        let active = app.active_tab_session().expect("external content should become active");

        assert!(effect.reshape);
        assert!(effect.redraw);
        assert!(effect.update_title);
        assert!(effect.persist_workspace);
        assert_eq!(active.document().file_path.as_ref(), Some(&path));
        assert_eq!(active.document().full_text(), "# Shared");
        assert_eq!(active.plugin_name(), crate::app_test_session::EXPECTED_MARKDOWN_PLUGIN);
        assert_eq!(
            app.editor_tab_ids_in_order().into_iter().collect::<std::collections::HashSet<_>>(),
            app.editor_runtime_tab_ids()
        );

        let external_tab_id = app.active_tab_id().expect("external content should have a tab ID");
        let _ = app.new_untitled_doc();
        let len_before_reopen = app.editor_tab_count();

        let reopen_effect = app.open_external_content_tab(&path, "# Replacement");
        let reopened =
            app.active_tab_session().expect("existing external content should reactivate");

        assert!(reopen_effect.reshape);
        assert!(reopen_effect.redraw);
        assert!(reopen_effect.update_title);
        assert!(reopen_effect.persist_workspace);
        assert_eq!(app.editor_tab_count(), len_before_reopen);
        assert_eq!(app.active_tab_id(), Some(external_tab_id));
        assert_eq!(reopened.document().full_text(), "# Shared");
        assert_eq!(
            app.editor_tab_ids_in_order().into_iter().collect::<std::collections::HashSet<_>>(),
            app.editor_runtime_tab_ids()
        );
    }

    #[test]
    fn conflict_copy_can_be_edited_and_saved_without_overwriting_external_changes() {
        let directory = tempfile::tempdir().expect("conflict save fixture directory");
        let path = directory.path().join("notes.md");
        fs::write(&path, "baseline").expect("write conflict baseline");
        let mut monitor = appkit_core::file_safety::FileSafetyMonitor::new();
        monitor.track(&path).expect("track conflict baseline");
        let mut document =
            DocumentFixture::from_file(&path, 10, 10.0).expect("load conflict fixture");
        document.insert_at_cursor(b"local ");
        let content_revision = document.content_revision();
        let local = document.full_text();
        let mut app = AppTestSession::headless();
        let tab_id = app.push_entry_for_test(document, Box::new(EditorPlugin::new()));
        fs::write(&path, "remote").expect("write actual external change");
        let outcome =
            monitor.observe(&path, true, &local, "test").expect("detect external conflict");
        app.apply_file_safety_outcome(tab_id, path.clone(), true, content_revision, Ok(outcome));
        let conflict_path = app
            .tab_session(tab_id)
            .expect("conflict tab")
            .document()
            .file_path
            .clone()
            .expect("conflict path");
        assert_ne!(conflict_path, path);
        app.tab_session_mut(tab_id)
            .expect("conflict tab")
            .document_mut()
            .insert_at_cursor(b"later ");
        let prepared = app.editor_runtime.prepare_save(tab_id).expect("prepare conflict copy save");
        let completion = appkit_shell::editor_runtime::execute_prepared_save(prepared);
        assert!(
            completion.result.is_ok(),
            "the conflict copy needs its own disk baseline: {:?}",
            completion.result
        );
        let _ = app.editor_runtime.apply_save_completion(completion);
        assert_eq!(fs::read_to_string(&path).expect("original external file"), "remote");
        assert!(fs::read_to_string(&conflict_path).expect("saved conflict file").contains("later"));
        let prepared =
            app.editor_runtime.prepare_save(tab_id).expect("prepare second conflict save");
        fs::write(&conflict_path, "second remote").expect("externally change the conflict copy");
        let completion = appkit_shell::editor_runtime::execute_prepared_save(prepared);
        assert!(matches!(
            completion.result,
            Err(appkit_core::document::DocumentSaveError::ConcurrentModification)
        ));
        assert_eq!(
            fs::read_to_string(conflict_path).expect("changed conflict file"),
            "second remote"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_test_session::AppTestSession;
    use appkit_shell::window_input::winit_key_to_keycode;

    #[test]
    fn empty_ime_preedit_defers_to_commit() {
        use super::{FrameRequest, Ime, WindowEvent};
        use appkit_shell::frame_pacer::FramePacer;
        use appkit_shell::frame_pacer::input_frame_request;

        let mut pacer = FramePacer::default();
        let empty = WindowEvent::Ime(Ime::Preedit(String::new(), None));
        let commit = WindowEvent::Ime(Ime::Commit("你".into()));
        let request =
            input_frame_request(&empty, false).expect("empty preedit can clear the caret");
        assert!(!pacer.request(request));
        let request = input_frame_request(&commit, false).expect("commit should change the frame");
        assert!(pacer.request(request));
        assert!(!pacer.tick(false));

        let preedit = WindowEvent::Ime(Ime::Preedit("ni".into(), Some((2, 2))));
        assert!(input_frame_request(&preedit, false) == Some(FrameRequest::Immediate));
        assert!(input_frame_request(&WindowEvent::Ime(Ime::Enabled), false).is_none());
    }

    #[test]
    fn user_event_routes_background_service_startup() {
        let production_source = lifecycle_production_source();
        assert!(production_source.contains("AppEvent::StartBackgroundServices => {"));
        assert!(production_source.contains("self.start_background_services();"));
    }

    #[test]
    fn platform_accessibility_wraps_native_input_and_publishes_after_render() {
        let production_source = lifecycle_production_source();
        let shell = include_str!("../../appkit-shell/src/desktop_app.rs");
        let (_, route) = shell.split_once("fn route(").expect("shared event dispatcher");
        let (before_dispatch, _) =
            route.split_once("match event {").expect("native event dispatch");
        assert!(before_dispatch.contains("delegate.observe_window_event(&event);"));
        let method = |name| {
            production_source
                .split_once(name)
                .expect("lifecycle callback")
                .1
                .split("\n    }")
                .next()
                .expect("callback body")
        };
        assert!(method("fn observe_window_event(").contains("adapter.process_window_event("));
        let draw = method("fn draw_frame(");
        let (_, after_render) = draw.split_once("self.render();").expect("render frame");
        assert!(after_render.contains("self.finish_presented_frame("));
        assert!(
            method("fn finish_presented_frame(").contains("self.publish_accessibility_tree();")
        );
    }

    #[test]
    #[cfg(feature = "sync")]
    fn product_wake_requests_redraw_once_per_queued_sync_completion() {
        let mut app = AppTestSession::headless();
        app.platform.clear_redraw();
        app.product
            .event_sender()
            .send_sync_results_ready()
            .expect("product inbox should accept sync completion");

        app.handle_user_event(AppEvent::ProductWake);

        assert!(app.platform.redraw_pending());

        app.platform.clear_redraw();
        app.handle_user_event(AppEvent::ProductWake);

        assert!(!app.platform.redraw_pending());
    }
    use crate::actions::AppAction;
    use crate::dispatch::canvas_drag_test_support::{
        app_with_canvas_drag_tabs, cancel_request_count, document_texts, start_canvas_drag,
    };
    use appkit_core::file_history::{FileHistory, FileHistoryEntry};
    use std::any::Any;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use ui::core::geom::Rect;
    use ui::core::widget::{Event, EventCtx, LayoutCtx, PaintCtx, Widget};
    use winit::keyboard::{Key, NamedKey};

    struct ModalInputWidget;

    impl Widget for ModalInputWidget {
        fn set_rect(&mut self, _rect: Rect, _ctx: &mut LayoutCtx) {}

        fn paint(&self, _ctx: &mut PaintCtx) {}

        fn hit(&self, _px: f32, _py: f32) -> bool {
            false
        }

        fn on_event(&mut self, event: &Event, _ctx: &mut EventCtx) -> Option<WidgetAction> {
            match event {
                Event::KeyDown(KeyCode::Char('k'), _) => Some(WidgetAction::Settings(
                    ui::settings_view::SettingsViewAction::SetFontFamily("keyboard".into()),
                )),
                Event::ImeCommit(_) => Some(WidgetAction::Settings(
                    ui::settings_view::SettingsViewAction::SetFontFamily("ime".into()),
                )),
                _ => None,
            }
        }

        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }
    }

    struct WheelProbeWidget {
        rect: Rect,
        events: Rc<RefCell<Vec<Event>>>,
    }

    impl Widget for WheelProbeWidget {
        fn set_rect(&mut self, rect: Rect, _ctx: &mut LayoutCtx) {
            self.rect = rect;
        }

        fn paint(&self, _ctx: &mut PaintCtx) {}

        fn hit(&self, px: f32, py: f32) -> bool {
            self.rect.contains(px, py)
        }

        fn on_event(&mut self, event: &Event, _ctx: &mut EventCtx) -> Option<WidgetAction> {
            self.events.borrow_mut().push(event.clone());
            matches!(event, Event::Wheel { .. }).then_some(WidgetAction::Consumed)
        }

        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }
    }

    struct ImeAllocationWidget {
        observed_allocation: Rc<Cell<Option<usize>>>,
    }

    impl Widget for ImeAllocationWidget {
        fn set_rect(&mut self, _rect: Rect, _ctx: &mut LayoutCtx) {}

        fn paint(&self, _ctx: &mut PaintCtx) {}

        fn hit(&self, _px: f32, _py: f32) -> bool {
            false
        }

        fn on_event(&mut self, event: &Event, _ctx: &mut EventCtx) -> Option<WidgetAction> {
            if let Event::ImeCommit(text) = event {
                self.observed_allocation.set(Some(text.as_ptr() as usize));
                return Some(WidgetAction::Consumed);
            }
            None
        }

        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }
    }

    fn shell_with_modal_input_widget() -> crate::ui_shell::UiShell {
        let mut shell = crate::ui_shell::UiShell::new();
        shell.push_overlay_with_policy(
            Box::new(ui::modal_frame::ModalFrame::new("Settings", Box::new(ModalInputWidget))),
            ui::OverlayLayout::Fixed(Rect::new(0.0, 0.0, 400.0, 300.0)),
            ui::OverlayInputPolicy::Modal,
            ui::DismissPolicy::EscapeOrExplicit,
        );
        shell
    }

    fn shell_with_wheel_probe(events: Rc<RefCell<Vec<Event>>>) -> crate::ui_shell::UiShell {
        let mut shell = crate::ui_shell::UiShell::new();
        shell.push_overlay_with_policy(
            Box::new(ui::modal_frame::ModalFrame::new(
                "Settings",
                Box::new(WheelProbeWidget { rect: Rect::ZERO, events }),
            )),
            ui::OverlayLayout::Fixed(Rect::new(0.0, 0.0, 400.0, 300.0)),
            ui::OverlayInputPolicy::Modal,
            ui::DismissPolicy::EscapeOrExplicit,
        );
        shell
    }

    fn layout_modal_overlay(shell: &mut crate::ui_shell::UiShell, theme: &ui::Theme) {
        let mut measure = ui::core::measure::NoopMeasure;
        let mut ctx = LayoutCtx { ui_measure: None, measure: &mut measure, theme, dpi: 1.0 };
        let frame = shell
            .active_overlay_widget_mut::<ui::modal_frame::ModalFrame>()
            .expect("test shell should contain a modal frame");
        frame.set_rect(Rect::new(0.0, 0.0, 400.0, 300.0), &mut ctx);
    }

    #[test]
    fn modal_ime_route_reuses_the_original_text_allocation() {
        let theme = ui::theme::test_theme();
        let observed_allocation = Rc::new(Cell::new(None));
        let mut shell = crate::ui_shell::UiShell::new();
        shell.push_overlay_with_policy(
            Box::new(ui::modal_frame::ModalFrame::new(
                "Settings",
                Box::new(ImeAllocationWidget {
                    observed_allocation: Rc::clone(&observed_allocation),
                }),
            )),
            ui::OverlayLayout::Fixed(Rect::new(0.0, 0.0, 400.0, 300.0)),
            ui::OverlayInputPolicy::Modal,
            ui::DismissPolicy::EscapeOrExplicit,
        );
        let text = "modal-sensitive-ime-route".to_owned();
        let original_allocation = text.as_ptr() as usize;

        let route = route_modal_ime_input(&mut shell, Event::ImeCommit(text), &theme, 1.0);

        assert!(matches!(route, Some(ModalInputRoute::Redraw)));
        assert_eq!(observed_allocation.get(), Some(original_allocation));
    }

    #[test]
    fn active_modal_routes_keyboard_ime_and_dismiss_to_application_actions() {
        let theme = ui::theme::test_theme();
        let mut shell = shell_with_modal_input_widget();

        let keyboard_route = route_modal_keyboard_input(
            &mut shell,
            Some(KeyCode::Char('k')),
            Modifiers::NONE,
            &theme,
            1.0,
        )
        .expect("active modal keyboard input must be routed");
        assert!(matches!(
            keyboard_route,
            ModalInputRoute::Dispatch(AppAction::Settings(
                ui::settings_view::SettingsViewAction::SetFontFamily(font_family),
            )) if font_family == "keyboard"
        ));

        let ime_route =
            route_modal_ime_input(&mut shell, Event::ImeCommit("拼音".into()), &theme, 1.0)
                .expect("active modal IME input must be routed");
        assert!(matches!(
            ime_route,
            ModalInputRoute::Dispatch(AppAction::Settings(
                ui::settings_view::SettingsViewAction::SetFontFamily(font_family),
            )) if font_family == "ime"
        ));

        let dismiss_route = route_modal_keyboard_input(
            &mut shell,
            Some(KeyCode::Escape),
            Modifiers::NONE,
            &theme,
            1.0,
        )
        .expect("active modal escape input must be routed");
        assert!(matches!(dismiss_route, ModalInputRoute::Dispatch(AppAction::DismissOverlay)));
    }

    #[test]
    fn active_modal_routes_native_wheel_to_modal_overlay() {
        let theme = ui::theme::test_theme();
        let events = Rc::new(RefCell::new(Vec::new()));
        let mut shell = shell_with_wheel_probe(Rc::clone(&events));
        layout_modal_overlay(&mut shell, &theme);
        let content_rect = shell
            .active_overlay_widget_ref::<ui::modal_frame::ModalFrame>()
            .expect("test shell should contain a modal frame")
            .content_rect();

        let route = route_modal_wheel_delta(
            &mut shell,
            &winit::event::MouseScrollDelta::LineDelta(1.0, -2.0),
            (200.0, 160.0),
            20.0,
            &theme,
            1.0,
        );

        assert!(matches!(route, Some(ModalInputRoute::Redraw)));
        assert_eq!(
            events.borrow().as_slice(),
            [Event::Wheel {
                dx: 60.0,
                dy: -120.0,
                px: 200.0 - content_rect.x,
                py: 160.0 - content_rect.y,
            }]
        );

        let route = route_modal_wheel_delta(
            &mut shell,
            &winit::event::MouseScrollDelta::PixelDelta(winit::dpi::PhysicalPosition::new(
                4.0, -8.0,
            )),
            (200.0, 160.0),
            20.0,
            &theme,
            1.0,
        );
        assert!(matches!(route, Some(ModalInputRoute::Redraw)));
        assert_eq!(
            events.borrow()[1],
            Event::Wheel {
                dx: 4.0,
                dy: -8.0,
                px: 200.0 - content_rect.x,
                py: 160.0 - content_rect.y,
            }
        );
    }

    #[test]
    fn no_modal_does_not_claim_wheel_input() {
        let theme = ui::theme::test_theme();
        let mut shell = crate::ui_shell::UiShell::new();

        assert!(
            route_modal_wheel_delta(
                &mut shell,
                &winit::event::MouseScrollDelta::LineDelta(0.0, -1.0),
                (100.0, 100.0),
                20.0,
                &theme,
                1.0,
            )
            .is_none()
        );
    }

    #[test]
    fn modal_wheel_event_converts_native_delta_to_ui_pixels() {
        let line_event = modal_wheel_event(
            &winit::event::MouseScrollDelta::LineDelta(1.0, -2.0),
            (120.0, 80.0),
            20.0,
        );
        assert_eq!(line_event, Event::Wheel { dx: 60.0, dy: -120.0, px: 120.0, py: 80.0 },);

        let pixel_event = modal_wheel_event(
            &winit::event::MouseScrollDelta::PixelDelta(winit::dpi::PhysicalPosition::new(
                4.0, -8.0,
            )),
            (120.0, 80.0),
            20.0,
        );
        assert_eq!(pixel_event, Event::Wheel { dx: 4.0, dy: -8.0, px: 120.0, py: 80.0 },);
    }

    #[test]
    fn active_modal_consumes_unconvertible_keyboard_input() {
        let theme = ui::theme::test_theme();
        let mut shell = shell_with_modal_input_widget();

        let route = route_modal_keyboard_input(&mut shell, None, Modifiers::NONE, &theme, 1.0)
            .expect("active modal must consume every keyboard input");

        assert!(matches!(route, ModalInputRoute::Redraw));
    }

    #[test]
    fn no_modal_does_not_claim_unconvertible_keyboard_input() {
        let theme = ui::theme::test_theme();
        let mut shell = crate::ui_shell::UiShell::new();

        assert!(
            route_modal_keyboard_input(&mut shell, None, Modifiers::NONE, &theme, 1.0).is_none()
        );
    }

    #[cfg(feature = "markdown")]
    fn shell_with_inspector_panel_focus() -> crate::ui_shell::UiShell {
        let theme = ui::theme::test_theme();
        let mut measure = ui::core::NoopMeasure;
        let mut app = AppTestSession::headless();
        app.ui_shell.mark_layout_initialized_for_test();
        app.ui_shell.set_inspector_panel(Some(crate::ui_shell::mounted_inspector_for_test()), 1.0);
        let inputs = app.build_shell_inputs();
        app.ui_shell.update_frame(
            ui::core::Screen::new(1_200.0, 800.0),
            &theme,
            &mut measure,
            &inputs,
        );
        app.ui_shell.focus_widget(ui::core::widget::ids::INSPECTOR_PANEL);
        app.ui_shell
    }

    #[cfg(feature = "markdown")]
    #[test]
    fn inspector_panel_keyboard_route_dispatches_panel_actions_before_editor() {
        let theme = ui::theme::test_theme();
        let mut shell = shell_with_inspector_panel_focus();

        use ui::inspector_panel::{InspectorItemTarget, InspectorPanelIntent, ItemId};

        let panel = crate::ui_shell::mounted_inspector_for_test();
        let target = InspectorItemTarget {
            group_id: panel.descriptor.presets.id.clone(),
            item_id: ItemId("dawn".into()),
        };
        for (key, intent) in [
            (KeyCode::Right, InspectorPanelIntent::FocusItem(target.clone())),
            (KeyCode::Enter, InspectorPanelIntent::SelectItem(target)),
            (KeyCode::Escape, InspectorPanelIntent::Close),
        ] {
            let action = ui::inspector_panel::InspectorPanelAction {
                panel_id: panel.descriptor.id.clone(),
                intent,
            };
            let expected = shell.stamp_inspector_panel_action(action).expect("layout is mounted");
            let route = route_inspector_panel_keyboard_input(
                &mut shell,
                Some(key),
                Modifiers::NONE,
                &theme,
                1.0,
            );
            assert!(matches!(
                route,
                Some(FocusedWidgetInputRoute::Dispatch(AppAction::InspectorPanel(actual)))
                    if actual == expected
            ));
        }
    }

    #[cfg(feature = "markdown")]
    #[test]
    fn inspector_panel_keyboard_route_consumes_unhandled_keys_but_not_editor_focus() {
        let theme = ui::theme::test_theme();
        let mut shell = shell_with_inspector_panel_focus();

        assert!(matches!(
            route_inspector_panel_keyboard_input(
                &mut shell,
                Some(KeyCode::Char('x')),
                Modifiers::NONE,
                &theme,
                1.0,
            ),
            Some(FocusedWidgetInputRoute::Consumed)
        ));

        shell.focus_editor();
        assert!(
            route_inspector_panel_keyboard_input(
                &mut shell,
                Some(KeyCode::Enter),
                Modifiers::NONE,
                &theme,
                1.0,
            )
            .is_none()
        );
    }

    #[cfg(feature = "markdown")]
    #[test]
    fn inspector_panel_keyboard_route_bypasses_global_shortcuts() {
        let mut shell = shell_with_inspector_panel_focus();

        assert!(inspector_panel_should_receive_keyboard(
            &shell,
            &Key::Character("x".into()),
            false,
            false,
            false,
            false,
        ));
        for logical_key in [
            Key::Character("s".into()),
            Key::Character("w".into()),
            Key::Character("t".into()),
            Key::Character("o".into()),
            Key::Character("1".into()),
            Key::Character("b".into()),
        ] {
            assert!(!inspector_panel_should_receive_keyboard(
                &shell,
                &logical_key,
                true,
                false,
                false,
                false,
            ));
        }
        assert!(!inspector_panel_should_receive_keyboard(
            &shell,
            &Key::Character("p".into()),
            true,
            true,
            false,
            false,
        ));
        assert!(inspector_panel_should_receive_keyboard(
            &shell,
            &Key::Character("q".into()),
            true,
            false,
            false,
            false,
        ));
        assert!(!inspector_panel_should_receive_keyboard(
            &shell,
            &Key::Named(NamedKey::ArrowLeft),
            false,
            false,
            true,
            false,
        ));
        assert!(!inspector_panel_should_receive_keyboard(
            &shell,
            &Key::Character("z".into()),
            false,
            false,
            false,
            true,
        ));

        shell.focus_editor();
        assert!(!inspector_panel_should_receive_keyboard(
            &shell,
            &Key::Character("x".into()),
            false,
            false,
            false,
            false,
        ));
    }

    #[cfg(feature = "markdown")]
    #[test]
    fn inspector_panel_keyboard_route_bypasses_uppercase_pin_shortcut() {
        let shell = shell_with_inspector_panel_focus();

        assert!(!inspector_panel_should_receive_keyboard(
            &shell,
            &Key::Character("P".into()),
            true,
            true,
            false,
            false,
        ));
    }

    #[cfg(feature = "markdown")]
    #[test]
    fn inspector_panel_ime_route_consumes_preedit_and_commit_only() {
        let mut shell = shell_with_inspector_panel_focus();
        let preedit = Event::ImePreedit { text: "拼".into(), cursor: Some((0, 3)) };
        let commit = Event::ImeCommit("拼".into());

        assert!(inspector_panel_consumes_ime(&shell, &preedit));
        assert!(inspector_panel_consumes_ime(&shell, &commit));
        assert!(!inspector_panel_consumes_ime(&shell, &Event::ImeEnable));
        assert!(!inspector_panel_consumes_ime(&shell, &Event::ImeDisable));

        shell.focus_editor();
        assert!(!inspector_panel_consumes_ime(&shell, &preedit));
        assert!(!inspector_panel_consumes_ime(&shell, &commit));
    }

    #[test]
    fn settings_overlay_text_box_receives_clicks_and_typed_input_end_to_end() {
        use ui::core::Screen;
        use ui::core::paint::DrawCmd;
        use winit::event::ElementState;

        let theme = ui::theme::test_theme();
        let mut app = AppTestSession::headless();
        let _ = app.open_settings_overlay();

        let mut measure = ui::core::measure::NoopMeasure;
        let inputs = app.build_shell_inputs();
        app.ui_shell.mark_layout_initialized_for_test();
        app.ui_shell.update_frame(Screen::new(1200.0, 800.0), &theme, &mut measure, &inputs);

        let mut shaper = shaping::Shaper::new().expect("test shaper should initialize");
        let draw = app.ui_shell.paint_chrome(&theme, 1.0, Some(&mut shaper));
        let (category_x, category_y) = draw
            .cmds
            .iter()
            .find_map(|command| match command {
                DrawCmd::TextLayout { layout, x, y_baseline, .. } if layout.text == "编辑器" => {
                    Some((*x, *y_baseline))
                }
                _ => None,
            })
            .expect("settings overlay should expose the editor category");
        for state in [ElementState::Pressed, ElementState::Released] {
            let _ = crate::events::handle_mouse_input_left(&mut app, state, category_x, category_y);
        }
        app.ui_shell.update_frame(Screen::new(1200.0, 800.0), &theme, &mut measure, &inputs);
        let draw = app.ui_shell.paint_chrome(&theme, 1.0, Some(&mut shaper));
        let text_index = draw
            .cmds
            .iter()
            .rposition(|command| {
                matches!(command, DrawCmd::TextLayout { layout, .. } if layout.text == "15")
            })
            .expect("settings overlay should paint the font size text box");
        let text_box_rect = draw.cmds[..text_index]
            .iter()
            .rev()
            .find_map(|command| match command {
                DrawCmd::FillRect { rect, radius, .. }
                    if *radius == theme.control_metrics().corner_radius_logical =>
                {
                    Some(*rect)
                }
                _ => None,
            })
            .expect("expected text box background before its text");
        let click_x = text_box_rect.x + text_box_rect.w * 0.5;
        let click_y = text_box_rect.y + text_box_rect.h * 0.5;

        let press_actions = crate::events::handle_mouse_input_left(
            &mut app,
            ElementState::Pressed,
            click_x,
            click_y,
        );
        let release_actions = crate::events::handle_mouse_input_left(
            &mut app,
            ElementState::Released,
            click_x,
            click_y,
        );
        assert!(press_actions.is_empty(), "点击输入框不应产生应用级动作");
        assert!(release_actions.is_empty(), "松开输入框不应产生应用级动作");

        let select_all_route = route_modal_keyboard_input(
            &mut app.ui_shell,
            Some(KeyCode::Char('a')),
            Modifiers { cmd: true, ..Modifiers::NONE },
            &theme,
            1.0,
        );
        assert!(matches!(select_all_route, Some(ModalInputRoute::Redraw)));

        let typed_route = route_modal_keyboard_input(
            &mut app.ui_shell,
            Some(KeyCode::Char('9')),
            Modifiers::NONE,
            &theme,
            1.0,
        );
        assert!(
            matches!(typed_route, Some(ModalInputRoute::Redraw)),
            "聚焦后输入字符应被输入框消费并重绘",
        );

        let commit_route = route_modal_keyboard_input(
            &mut app.ui_shell,
            Some(KeyCode::Enter),
            Modifiers::NONE,
            &theme,
            1.0,
        );
        assert!(
            matches!(
                commit_route,
                Some(ModalInputRoute::Dispatch(AppAction::Settings(
                    ui::settings_view::SettingsViewAction::SetFontSize(size),
                ))) if size == 9.0
            ),
            "回车应提交输入框中的新字号",
        );
    }

    #[test]
    fn modal_settings_action_is_dispatched_instead_of_only_redrawing() {
        let action = WidgetAction::Settings(ui::settings_view::SettingsViewAction::SetFontFamily(
            "Menlo".into(),
        ));

        assert!(matches!(
            modal_widget_action(&action),
            Some(AppAction::Settings(
                ui::settings_view::SettingsViewAction::SetFontFamily(font_family),
            )) if font_family == "Menlo"
        ));
    }

    #[test]
    fn modal_dismiss_action_is_dispatched_instead_of_only_redrawing() {
        let action = WidgetAction::Overlay(ui::core::overlay::OverlayAction::DismissRequested);

        assert!(matches!(modal_widget_action(&action), Some(AppAction::DismissOverlay)));
    }

    #[test]
    fn table_picker_modal_action_keeps_its_typed_size() {
        let action = WidgetAction::TablePicker(ui::table_picker::TablePickerAction::Confirmed(
            ui::table_picker::TableSize { columns: 4, rows: 8 },
        ));

        assert!(matches!(
            modal_widget_action(&action),
            Some(AppAction::TablePicker(ui::table_picker::TablePickerAction::Confirmed(size)))
                if size == (ui::table_picker::TableSize { columns: 4, rows: 8 })
        ));
    }

    macro_rules! key_mappings {
        ($($name:ident: $($key:expr, $text:expr => $expected:expr);+ ,)*) => {$(
            #[test]
            fn $name() {
                $(assert_eq!(winit_key_to_keycode(&$key, $text), $expected);)+
            }
        )*};
    }

    use Key::Named;
    use NamedKey as Native;

    key_mappings! {
        keycode_char_from_text: Key::Character("a".into()), Some("a") => Some(KeyCode::Char('a')),
        keycode_char_shift_handled_by_text: Key::Character("1".into()), Some("!") => Some(KeyCode::Char('!')),
        keycode_non_english_layout: Key::Character("8".into()), Some("(") => Some(KeyCode::Char('(')),
        keycode_named_tab_prefers_semantic_key_over_event_text: Named(Native::Tab), Some("\t") => Some(KeyCode::Tab),
        keycode_named_escape: Named(Native::Escape), None => Some(KeyCode::Escape),
        keycode_named_enter: Named(Native::Enter), None => Some(KeyCode::Enter),
        keycode_named_backspace: Named(Native::Backspace), None => Some(KeyCode::Backspace),
        keycode_named_delete: Named(Native::Delete), None => Some(KeyCode::Delete),
        keycode_named_arrows:
            Named(Native::ArrowUp), None => Some(KeyCode::Up);
            Named(Native::ArrowDown), None => Some(KeyCode::Down);
            Named(Native::ArrowLeft), None => Some(KeyCode::Left);
            Named(Native::ArrowRight), None => Some(KeyCode::Right),
        keycode_named_home_end:
            Named(Native::Home), None => Some(KeyCode::Home);
            Named(Native::End), None => Some(KeyCode::End),
        keycode_named_page_up_down:
            Named(Native::PageUp), None => Some(KeyCode::PageUp);
            Named(Native::PageDown), None => Some(KeyCode::PageDown),
        keycode_unknown_named_returns_none: Named(Native::F1), None => None,
        keycode_empty_text_falls_through_to_named: Named(Native::F3), None => None,
        keycode_text_takes_priority_over_named: Named(Native::Enter), Some("x") => Some(KeyCode::Char('x')),
        keycode_cmd_char_falls_back_to_logical_character_when_text_is_control:
            Key::Character("a".into()), Some("\x01") => Some(KeyCode::Char('a')),
        keycode_cmd_char_falls_back_to_logical_character_when_text_is_none:
            Key::Character("c".into()), None => Some(KeyCode::Char('c')),
    }

    #[test]
    fn recent_file_loader_filters_missing_paths() {
        let directory = tempfile::tempdir().expect("temporary directory should be created");
        let workspace = directory.path().join("workspace");
        std::fs::create_dir(&workspace).expect("workspace directory should be created");
        let existing_path = workspace.join("existing.md");
        std::fs::write(&existing_path, "# existing\n")
            .expect("existing recent file should be written");
        let missing_path = workspace.join("missing.md");
        let mut history = FileHistory::default();
        history.record(FileHistoryEntry {
            file_path: existing_path.clone(),
            workspace_root: Some(workspace.clone()),
            last_closed_at: 2_000,
            last_cursor_line: 0,
            last_cursor_col: 0,
            scroll_anchor_line: 0,
            scroll_anchor_offset: 0.0,
        });
        history.record(FileHistoryEntry {
            file_path: missing_path,
            workspace_root: Some(workspace.clone()),
            last_closed_at: 1_000,
            last_cursor_line: 0,
            last_cursor_col: 0,
            scroll_anchor_line: 0,
            scroll_anchor_offset: 0.0,
        });

        let recent_paths = load_recent_file_paths(&history, Some(&workspace));

        assert_eq!(recent_paths, vec![existing_path]);
    }

    #[test]
    fn recent_file_loader_queues_paths_in_the_product_inbox() {
        use std::time::Duration;

        use appkit_shell::ProductHost;

        let directory = tempfile::tempdir().expect("temporary directory should be created");
        let workspace = directory.path().join("workspace");
        std::fs::create_dir(&workspace).expect("workspace directory should be created");
        let existing_path = workspace.join("existing.md");
        std::fs::write(&existing_path, "# existing\n")
            .expect("existing recent file should be written");
        let mut history = FileHistory::default();
        history.record(FileHistoryEntry {
            file_path: existing_path,
            workspace_root: Some(workspace.clone()),
            last_closed_at: 2_000,
            last_cursor_line: 0,
            last_cursor_col: 0,
            scroll_anchor_line: 0,
            scroll_anchor_offset: 0.0,
        });
        let mut product = crate::textora_product::TextoraProduct::new();
        spawn_recent_file_loader(product.event_sender(), history, Some(workspace));
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while product.native_menu().is_none() && std::time::Instant::now() < deadline {
            let _ = ProductHost::drain_product_events(&mut product);
            std::thread::yield_now();
        }
        assert!(product.native_menu().is_some(), "recent file loader should reach product inbox");
    }

    macro_rules! search_shortcuts {
        ($($name:ident: [$($key:literal),+]  , $shift:literal;)*) => {$(
            #[test]
            fn $name() {
                for key in [$($key),+] {
                    let shift = $shift;
                    assert!(is_search_bar_whitelist(&Key::Character(key.into()), true, shift, false));
                }
            }
        )*};
    }

    search_shortcuts! {
        whitelist_cmd_f: ["f"], false;
        whitelist_cmd_shift_f: ["f"], true;
        whitelist_cmd_s: ["s"], false;
        whitelist_cmd_shift_s: ["s"], true;
        whitelist_cmd_w: ["w"], false;
        whitelist_cmd_z: ["z"], false;
        whitelist_cmd_shift_z: ["z"], true;
        whitelist_cmd_bracket: ["[", "]"], false;
        whitelist_cmd_shift_bracket: ["[", "]"], true;
    }

    #[test]
    fn whitelist_uppercase_logical_keys_preserves_shortcut_routing() {
        for (character, shift) in [
            ("F", false),
            ("F", true),
            ("S", false),
            ("S", true),
            ("W", false),
            ("Z", false),
            ("Z", true),
        ] {
            let key = Key::Character(character.into());
            assert!(is_search_bar_whitelist(&key, true, shift, false), "{key:?}");
            assert!(!is_search_bar_whitelist(&key, false, shift, false), "{key:?}");
            assert!(!is_search_bar_whitelist(&key, true, shift, true), "{key:?}");
        }
    }

    #[test]
    fn whitelist_cmd_alt_arrows() {
        assert!(is_search_bar_whitelist(&Key::Named(NamedKey::ArrowLeft), true, false, true));
        assert!(is_search_bar_whitelist(&Key::Named(NamedKey::ArrowRight), true, false, true));
    }

    #[test]
    fn whitelist_no_super_returns_false() {
        assert!(!is_search_bar_whitelist(&Key::Character("f".into()), false, false, false));
        assert!(!is_search_bar_whitelist(&Key::Character("f".into()), false, true, false));
    }

    #[test]
    fn whitelist_unknown_char_not_whitelisted() {
        assert!(!is_search_bar_whitelist(&Key::Character("g".into()), true, false, false));
    }

    #[test]
    fn whitelist_arrow_without_alt_not_whitelisted() {
        assert!(!is_search_bar_whitelist(&Key::Named(NamedKey::ArrowLeft), true, false, false));
    }

    #[test]
    fn whitelist_cmd_shift_arrow_not_whitelisted() {
        // Cmd+Shift+Alt+Left is not whitelisted (whitelist requires !shift for arrows)
        assert!(!is_search_bar_whitelist(&Key::Named(NamedKey::ArrowLeft), true, true, true));
    }

    #[test]
    fn scale_factor_round_trip_preserves_logical_persistence_value() {
        let mut app = AppTestSession::headless();
        let logical = app.persisted_font_size();

        app.handle_scale_factor_changed(2.0);
        assert_eq!(app.persisted_font_size(), logical);
        app.handle_scale_factor_changed(1.0);
        assert_eq!(app.persisted_font_size(), logical);
    }

    #[test]
    fn search_focus_does_not_whitelist_cmd_a_c_x_v() {
        assert!(!is_search_bar_whitelist(&Key::Character("a".into()), true, false, false));
        assert!(!is_search_bar_whitelist(&Key::Character("c".into()), true, false, false));
        assert!(!is_search_bar_whitelist(&Key::Character("x".into()), true, false, false));
        assert!(!is_search_bar_whitelist(&Key::Character("v".into()), true, false, false));
    }

    #[test]
    fn focused_search_handles_text_backspace_and_enter_without_editing_the_document() {
        let mut app = AppTestSession::with_plugin(
            AppTestSession::document(vec!["原文".into()]),
            crate::plugins::editor::EditorPlugin::new(),
        );
        app.active_tab_session_mut().expect("正文").search_state_mut().panel_visible = true;
        app.ui_shell.set_search_input(ui::search_bar::SearchBarSnapshot {
            visible: true,
            ..Default::default()
        });
        let inputs = app.build_shell_inputs();
        app.ui_shell.update_frame(
            ui::core::Screen::new(800.0, 600.0),
            app.editor_runtime.theme(),
            &mut ui::core::measure::NoopMeasure,
            &inputs,
        );
        app.ui_shell.focus_widget(ui::core::widget::ids::SEARCH_BAR);
        for (key, expected) in [
            (Key::Character("x".into()), "x"),
            (Key::Named(NamedKey::Enter), "x"),
            (Key::Named(NamedKey::Backspace), ""),
        ] {
            let code = winit_key_to_keycode(&key, key.to_text());
            let Some(FocusedWidgetInputRoute::Dispatch(action)) =
                app.route_focused_key(&key, code, Modifiers::NONE)
            else {
                panic!("搜索框应接收 {key:?}")
            };
            let _ = app.reduce_action(action, None);
            let tab = app.active_tab_session().expect("正文");
            assert_eq!(tab.search_state().query, expected);
            assert!(tab.search_state().panel_visible);
            assert_eq!(tab.document().full_text(), "原文");
        }
    }

    #[test]
    fn search_focus_routes_delete_to_widget() {
        let mut app = AppTestSession::headless();
        app.ui_shell.focus_widget(ui::core::widget::ids::SEARCH_BAR);

        // This is a unit test that verifies `is_search_bar_whitelist` for Delete returns false
        assert!(!is_search_bar_whitelist(&Key::Named(NamedKey::Delete), false, false, false));
    }

    #[test]
    fn shell_product_wake_opens_files_once_using_the_edition_routes() {
        use ui::plugin::{PLUGIN_EDITOR, PLUGIN_MINDMAP};
        for edition in [crate::Edition::Standard, crate::Edition::Lite] {
            let home = tempfile::tempdir().expect("创建独立配置目录");
            let path = home.path().join("map.mmap.md");
            std::fs::write(&path, "# Root").expect("写入思维导图");
            let mut app = crate::App::new_for_edition_with_test_home(home.path(), edition);
            app.open_document_sender().send(vec![path.clone()]).expect("发送系统打开事件");
            assert!(app.editor_is_empty());
            assert!(!app.handle_user_event(appkit_shell::ShellEvent::ProductWake));
            let id = app.active_tab_id().expect("共享事件应打开文件");
            let expected = if cfg!(feature = "markdown") && edition == crate::Edition::Standard {
                PLUGIN_MINDMAP
            } else {
                PLUGIN_EDITOR
            };
            assert_eq!(app.active_plugin_name(), Some(expected));
            assert_eq!(app.editor_tab_id_for_path(&path), Some(id));
            assert_eq!(app.tab_session(id).expect("文件已加载").document().full_text(), "# Root");
            app.platform.clear_redraw();
            assert!(!app.handle_user_event(appkit_shell::ShellEvent::ProductWake));
            assert_eq!(app.editor_tab_ids_in_order(), [id]);
            assert!(!app.platform.redraw_pending());
        }
    }

    #[test]
    fn dropped_file_applies_open_effect_immediately() {
        let directory = tempfile::tempdir().expect("temporary directory should be created");
        let path = directory.path().join("dropped.md");
        std::fs::write(&path, "# dropped file\n")
            .expect("temporary markdown file should be written");
        let mut app = AppTestSession::headless();
        let generation_before = app.editor_runtime.reshape_generation();
        app.platform.clear_redraw();

        app.handle_dropped_file(&path);

        assert_eq!(app.editor_runtime.reshape_generation(), generation_before + 1);
        assert!(app.platform.redraw_pending());
    }

    #[test]
    fn macos_open_file_requests_continue_after_an_invalid_path() {
        let directory = tempfile::tempdir().expect("temporary directory should be created");
        let valid_path = directory.path().join("valid.md");
        std::fs::write(&valid_path, "# valid\n")
            .expect("temporary markdown file should be written");
        let mut app = AppTestSession::headless();

        app.open_document_sender()
            .send(vec![directory.path().join("missing.md"), valid_path.clone()])
            .expect("app owns the product open-document receiver");
        app.handle_user_event(AppEvent::ProductWake);

        assert_eq!(app.editor_tab_count(), 1);
        assert_eq!(
            app.active_tab_session().and_then(|session| session.document().file_path.as_deref()),
            Some(valid_path.as_path())
        );
    }

    #[test]
    fn window_focus_loss_cancels_started_canvas_drag_once() {
        let (mut app, state) = app_with_canvas_drag_tabs();
        start_canvas_drag(&mut app);

        let effect = app.handle_window_focus_changed(false);

        assert!(!app.editor_runtime.window_focused());
        assert!(effect.redraw);
        assert_eq!(cancel_request_count(&state.borrow()), 1);
        assert_eq!(document_texts(&app), ["abc", "def"]);

        let _ = app.handle_window_focus_changed(false);

        assert_eq!(cancel_request_count(&state.borrow()), 1);
    }

    #[test]
    fn window_focus_loss_clears_text_selection_capture_preedit_and_mouse_state() {
        let mut app = AppTestSession::headless();
        let context = app.editor_input_context();
        assert!(app.editor_runtime.begin_text_selection(context));
        assert!(app.editor_runtime.update_preedit(context, "未完成".to_owned(), Some((0, 6)),));
        app.platform.mouse_mut().last_hover_redraw_pos = Some((10.0, 20.0));
        app.platform.mouse_mut().last_hover_tab = Some(0);

        let effect = app.handle_window_focus_changed(false);

        assert!(effect.redraw);
        assert!(!app.editor_runtime.window_focused());
        assert_eq!(
            app.editor_runtime.pointer_capture(),
            appkit_shell::editor_runtime::MouseCapture::None
        );
        assert_eq!(app.editor_runtime.preedit(), (String::new(), None));
        assert_eq!(app.platform.mouse().last_hover_redraw_pos, None);
        assert_eq!(app.platform.mouse().last_hover_tab, None);

        let _ = app.handle_window_focus_changed(false);
        assert_eq!(
            app.editor_runtime.pointer_capture(),
            appkit_shell::editor_runtime::MouseCapture::None
        );
        assert_eq!(app.editor_runtime.preedit(), (String::new(), None));
    }

    #[test]
    fn canvas_pinch_action_uses_mouse_position_and_ignores_nan() {
        let action = canvas_pinch_action(0.25, (320.0, 240.0));
        assert!(matches!(
            action,
            Some(AppAction::CanvasPinch { delta, screen_anchor })
                if delta == 0.25 && screen_anchor == ui::canvas::CanvasPoint::new(320.0, 240.0)
        ));
        assert!(canvas_pinch_action(f64::NAN, (320.0, 240.0)).is_none());
    }

    #[test]
    fn window_unoccluded_schedules_redraw_for_deferred_or_pending_first_frame() {
        let mut app = AppTestSession::headless();
        app.platform.clear_redraw();
        app.platform.defer_redraw_until_unoccluded();
        assert!(!app.platform.redraw_pending());

        app.handle_window_occluded(false);
        assert!(app.platform.redraw_pending());

        app.platform.clear_redraw();
        assert!(!app.platform.redraw_pending());
        app.handle_window_occluded(false);
        assert!(app.platform.redraw_pending());
    }

    #[test]
    fn sync_followup_redraw_to_pacer_requeues_pending_redraw_without_dropping_tick() {
        use appkit_shell::DesktopFrames;
        let mut app = AppTestSession::headless();
        app.platform.clear_redraw();
        let start = Instant::now();
        assert!(app.platform.frame_pacer.request(super::FrameRequest::Immediate, start));

        // No pending redraw -> next tick is quiet and does not render.
        app.sync_followup_redraw_to_pacer(start);
        assert!(
            !app.platform
                .frame_pacer
                .take_tick(start + std::time::Duration::from_millis(20), false)
        );

        // Simulate Timeout / atlas recovery scheduling a redraw during present.
        assert!(
            app.platform.frame_pacer.request(
                super::FrameRequest::Immediate,
                start + std::time::Duration::from_millis(25)
            )
        );
        app.platform.schedule_redraw();
        app.sync_followup_redraw_to_pacer(start + std::time::Duration::from_millis(25));
        assert!(
            app.platform.frame_pacer.take_tick(start + std::time::Duration::from_millis(45), false)
        );
    }
}
