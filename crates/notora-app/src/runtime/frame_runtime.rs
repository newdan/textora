use std::borrow::Cow;
use std::collections::HashSet;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use appkit_core::file_safety::DiskRevision;
use appkit_shell::editor_runtime::{
    EditorFrame, EditorRuntime, EditorSurfacePaint, EmptyFrameTarget, RenderError, RenderResources,
    SurfaceFrameOptions, SurfaceFrameSubmission, WindowCornerClip,
};
use appkit_shell::source_spacing;
use appkit_shell::window_input::ImeCursorAreaCache;
use notora_core::DocumentIdentity;
use notora_core::scan::NOTE_STATION_RESOURCES_DIRECTORY;
use ui::Widget;
use ui::search_bar::{SearchBarEvent, SearchBarSnapshot, SearchBarWidget};

use crate::NotoraState;
use crate::autosave::AutoSaveState;
use crate::editor_pane::EditorPaneMode;
use crate::render::{EditorPaneState, NotoraRenderCache, NotoraRenderModel, NotoraShell};
use crate::settings::ProductSettings;
use crate::settings_overlay::{CurrentSyncNote, NotoraSettingsPersistenceView};
use crate::shell::layout::ShellLayout;

use super::document_runtime::DocumentRuntime;

const STARTUP_TRACE_ENVIRONMENT_VARIABLE: &str = "NOTORA_TRACE_STARTUP";
const SAVE_STATUS_SAVED: &str = "已保存";
const SAVE_STATUS_UNSAVED: &str = "未保存";
const SAVE_STATUS_PENDING: &str = "待保存";
const SAVE_STATUS_SAVING: &str = "保存中";
const SAVE_STATUS_FAILED: &str = "保存失败";

fn view_image_directory(
    workspace_root: &Path,
    identity: DocumentIdentity,
    document_path: Option<&Path>,
) -> Option<Cow<'static, Path>> {
    match identity {
        DocumentIdentity::Note(_) => {
            Some(Cow::Borrowed(Path::new(NOTE_STATION_RESOURCES_DIRECTORY)))
        }
        DocumentIdentity::ExternalFile(_) => {
            crate::note_station::image_resource_directory(workspace_root, document_path?)
                .map(Cow::Owned)
        }
    }
}

fn refresh_source_spacing_state(editor: &mut EditorRuntime) {
    let Some(tab_id) = editor.active_tab_id() else {
        return;
    };
    let Some(mut tab) = editor.tab_session_mut(tab_id) else {
        return;
    };
    if tab.handles_own_rendering() {
        return;
    }
    source_spacing::refresh(&mut tab, Some(ui::plugin::PLUGIN_MARKDOWN_EDITOR), |document| {
        textora_markdown::typography::source_spacing_protected_ranges(&document.full_text())
    });
}

#[derive(Debug)]
pub(super) struct StartupTrace {
    pub(super) started_at: Instant,
    reported_milestones: HashSet<StartupMilestone>,
    restored_document_expected: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum StartupMilestone {
    FirstFrameVisible,
    SessionRestoreStarted,
    WorkspaceSessionReady,
    SessionRestoreFinished,
    RestoredDocumentRendered,
}

pub(super) enum FontSystemPreparation {
    Deferred,
    InProgress(thread::JoinHandle<shaping::FontSystem>),
}

impl StartupTrace {
    pub(super) fn from_environment() -> Option<Self> {
        std::env::var_os(STARTUP_TRACE_ENVIRONMENT_VARIABLE).is_some().then(Self::started_now)
    }

    pub(super) fn started_now() -> Self {
        Self {
            started_at: Instant::now(),
            reported_milestones: HashSet::new(),
            restored_document_expected: false,
        }
    }

    pub(super) fn record_stage(&self, label: &str, stage_started_at: Instant) {
        eprintln!(
            "[startup] {label} stage={:.2}ms total={:.2}ms",
            stage_started_at.elapsed().as_secs_f64() * 1_000.0,
            self.started_at.elapsed().as_secs_f64() * 1_000.0,
        );
    }

    pub(super) fn take_first_frame_elapsed(&mut self) -> Option<Duration> {
        self.take_milestone_elapsed(StartupMilestone::FirstFrameVisible)
    }

    pub(super) fn take_milestone_elapsed(
        &mut self,
        milestone: StartupMilestone,
    ) -> Option<Duration> {
        self.reported_milestones.insert(milestone).then(|| self.started_at.elapsed())
    }
}

#[derive(Default, PartialEq, Eq)]
enum DocumentSearchComposition {
    #[default]
    Idle,
    Active,
    Cancelled,
}

/// shell、主题、字体准备与 GPU frame 提交的唯一所有者。
pub(super) struct FrameRuntime {
    pub(super) document_search_bar: SearchBarWidget,
    ime_cursor_area: ImeCursorAreaCache,
    ime_allowed: Option<bool>,
    document_search_rect: ui::Rect,
    document_search_tab: Option<appkit_core::tab_set::types::TabId>,
    document_search_composition: DocumentSearchComposition,
    window_frame: ui::window_frame::WindowFrameWidget,
    render_model_cache: NotoraRenderCache,
    #[cfg(not(test))]
    shell: NotoraShell,
    #[cfg(test)]
    pub(super) shell: NotoraShell,
    #[cfg(not(test))]
    settings: ui::Settings,
    #[cfg(test)]
    pub(super) settings: ui::Settings,
    #[cfg(not(test))]
    theme: ui::Theme,
    #[cfg(test)]
    pub(super) theme: ui::Theme,
    #[cfg(not(test))]
    startup_trace: Option<StartupTrace>,
    #[cfg(test)]
    pub(super) startup_trace: Option<StartupTrace>,
    #[cfg(not(test))]
    font_system_preparation: FontSystemPreparation,
    #[cfg(test)]
    pub(super) font_system_preparation: FontSystemPreparation,
}

pub(super) struct FrameInput<'a> {
    pub(super) state: &'a NotoraState,
    pub(super) product_settings: &'a ProductSettings,
    pub(super) persistence_view: NotoraSettingsPersistenceView,
    pub(super) sync_view: crate::note_station::SyncView,
    pub(super) layout: ShellLayout,
    pub(super) window_width_px: f32,
    pub(super) window_height_px: f32,
    pub(super) editor_is_active: bool,
    pub(super) measure_input: bool,
}

#[derive(Default)]
struct FrameCpuTrace {
    started_at: Option<Instant>,
    stages: Vec<(&'static str, Duration)>,
}

impl FrameCpuTrace {
    fn new(measure_input: bool) -> Self {
        Self { started_at: measure_input.then(Instant::now), ..Self::default() }
    }

    fn mark(&mut self, stage: &'static str) {
        if let Some(started_at) = self.started_at {
            let now = Instant::now();
            self.stages.push((stage, now - started_at));
            self.started_at = Some(now);
        }
    }

    fn report(self, submission: &SurfaceFrameSubmission) {
        use std::fmt::Write;

        if self.stages.is_empty() {
            return;
        }
        let present_wall_us = SystemTime::now()
            .checked_sub(submission.present_returned_at.elapsed())
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |elapsed| elapsed.as_micros());
        let mut line = format!("[notora:frame-cpu] present_wall_us={present_wall_us}");
        for (stage, elapsed) in self.stages {
            let _ = write!(line, " {stage}_us={}", elapsed.as_micros());
        }
        eprintln!("{line}");
    }
}

impl FrameRuntime {
    pub(super) fn new(
        settings: ui::Settings,
        theme: ui::Theme,
        startup_trace: Option<StartupTrace>,
    ) -> Self {
        Self {
            document_search_bar: SearchBarWidget::find_only(),
            ime_cursor_area: ImeCursorAreaCache::default(),
            ime_allowed: None,
            document_search_rect: ui::Rect::ZERO,
            document_search_tab: None,
            document_search_composition: DocumentSearchComposition::Idle,
            window_frame: ui::window_frame::WindowFrameWidget::default(),
            render_model_cache: NotoraRenderCache::default(),
            shell: NotoraShell::new(),
            settings,
            theme,
            startup_trace,
            font_system_preparation: FontSystemPreparation::Deferred,
        }
    }

    pub(super) fn record_startup_stage(&self, label: &str, started_at: Instant) {
        if let Some(trace) = &self.startup_trace {
            trace.record_stage(label, started_at);
        }
    }

    pub(super) fn record_application_constructed(&self) {
        if let Some(trace) = &self.startup_trace {
            trace.record_stage("application_constructed", trace.started_at);
        }
    }

    pub(super) fn focused_text_input_ime_allowed(&self) -> bool {
        if self.document_search_bar.input_has_focus() {
            return self.document_search_bar.ime_allowed();
        }
        self.shell.focused_text_input_ime_allowed()
    }

    pub(super) fn synchronize_focus(&mut self, target: crate::FocusTarget, now: Instant) {
        self.shell.synchronize_focus(target, now);
    }

    pub(super) fn advance_text_cursor_blink(&mut self, now: Instant) -> bool {
        let search_changed = self.document_search_bar.advance_cursor_blink(now);
        self.shell.advance_text_cursor_blink(now) || search_changed
    }

    pub(super) fn next_text_cursor_blink_at(&self) -> Option<Instant> {
        [self.shell.next_text_cursor_blink_at(), self.document_search_bar.next_cursor_blink_at()]
            .into_iter()
            .flatten()
            .min()
    }

    pub(super) fn synchronize_document_search(
        &mut self,
        tab: Option<appkit_core::tab_set::types::TabId>,
        input: SearchBarSnapshot,
        focused: bool,
        rect: ui::Rect,
        dpi: f32,
    ) {
        let binding_changed = self.document_search_tab != tab;
        if binding_changed || !focused {
            self.cancel_document_search_composition();
        }
        if binding_changed {
            self.document_search_bar = SearchBarWidget::find_only();
            self.document_search_tab = tab;
        }
        self.document_search_bar.set_input_with_focus(input, focused);
        if !binding_changed && self.document_search_rect == rect {
            return;
        }
        self.document_search_rect = rect;
        let mut measure = ui::NoopMeasure;
        let mut context =
            ui::LayoutCtx { ui_measure: None, measure: &mut measure, theme: &self.theme, dpi };
        self.document_search_bar.set_rect(rect, &mut context);
    }

    fn cancel_document_search_composition(&mut self) {
        if self.document_search_composition == DocumentSearchComposition::Active {
            self.document_search_composition = DocumentSearchComposition::Cancelled;
        }
    }

    pub(super) fn consumes_cancelled_search_ime(&mut self, event: &ui::Event) -> bool {
        match event {
            ui::Event::ImeCommit(_) => {
                std::mem::take(&mut self.document_search_composition)
                    == DocumentSearchComposition::Cancelled
            }
            ui::Event::ImePreedit { text, .. } if !text.is_empty() => {
                self.document_search_composition = DocumentSearchComposition::Idle;
                false
            }
            ui::Event::ImePreedit { .. } => {
                // 平台可在提交之前先清空预编辑，空预编辑不结束旧合成的归属。
                self.document_search_composition == DocumentSearchComposition::Cancelled
            }
            ui::Event::ImeDisable => {
                self.cancel_document_search_composition();
                false
            }
            _ => false,
        }
    }

    pub(super) fn route_document_search_event(
        &mut self,
        event: &ui::Event,
        dpi: f32,
    ) -> SearchBarEvent {
        let mut clipboard = appkit_shell::SystemClipboard;
        let mut context = ui::EventCtx::with_clipboard(&self.theme, dpi, &mut clipboard);
        let routed = self.document_search_bar.route_event(event, &mut context);
        if routed.consumed
            && matches!(event, ui::Event::ImePreedit { text, .. } if !text.is_empty())
        {
            self.document_search_composition = DocumentSearchComposition::Active;
        }
        routed
    }

    pub(super) fn editor_popup_is_open(&self) -> bool {
        self.shell.editor_popup_is_open()
    }

    pub(super) fn theme(&self) -> &ui::Theme {
        &self.theme
    }

    pub(super) fn focus_note_station_settings(&mut self) {
        self.shell.focus_note_station_settings();
    }

    pub(super) fn settings(&self) -> &ui::Settings {
        &self.settings
    }

    pub(super) fn apply_product_settings(&mut self, product_settings: &ProductSettings) {
        product_settings.apply_to_ui(&mut self.settings);
    }

    pub(super) fn route_product_event(
        &mut self,
        event: &ui::Event,
        focus_target: crate::FocusTarget,
        overlay: crate::OverlayState,
        dpi: f32,
    ) -> crate::render::NotoraEventRoute {
        self.shell.route_event_with_overlay(event, focus_target, overlay, &self.theme, dpi)
    }

    pub(super) fn route_window_frame_event(
        &mut self,
        event: &ui::Event,
    ) -> ui::window_frame::WindowFrameEvent {
        self.window_frame.on_event(event)
    }

    pub(super) fn navigation_toggle_available(&self, overlay: crate::OverlayState) -> bool {
        self.shell.navigation_toggle_available(overlay)
    }

    pub(super) fn editor_title_text(&self) -> &str {
        self.shell.editor_title_text()
    }

    pub(super) fn start_font_system_preparation(&mut self, config_directory: &Path) {
        if matches!(self.font_system_preparation, FontSystemPreparation::InProgress(_)) {
            return;
        }
        let cache_path = config_directory.join("font-cache.bin");
        match thread::Builder::new()
            .name("notora-font-system-preparation".to_owned())
            .spawn(move || shaping::font_cache::new_font_system_with_cache(&cache_path))
        {
            Ok(worker) => {
                self.font_system_preparation = FontSystemPreparation::InProgress(worker);
            }
            Err(error) => {
                eprintln!(
                    "notora font preparation worker unavailable; falling back to synchronous initialization: {error}"
                );
            }
        }
    }

    pub(super) fn take_prepared_font_system(
        &mut self,
        config_directory: &Path,
    ) -> shaping::FontSystem {
        let preparation =
            std::mem::replace(&mut self.font_system_preparation, FontSystemPreparation::Deferred);
        if let FontSystemPreparation::InProgress(worker) = preparation
            && let Ok(font_system) = worker.join()
        {
            return font_system;
        }
        shaping::font_cache::new_font_system_with_cache(&config_directory.join("font-cache.bin"))
    }

    pub(super) fn record_first_frame_visible(&mut self) {
        let Some(trace) = self.startup_trace.as_mut() else {
            return;
        };
        let Some(elapsed) = trace.take_first_frame_elapsed() else {
            return;
        };
        eprintln!("[startup] first_frame_visible total={:.2}ms", elapsed.as_secs_f64() * 1_000.0,);
    }

    pub(super) fn record_session_restore_started(&mut self) {
        self.record_startup_milestone(StartupMilestone::SessionRestoreStarted);
    }

    pub(super) fn record_workspace_session_ready(&mut self, stage_started_at: Instant) {
        self.record_startup_stage_milestone(
            StartupMilestone::WorkspaceSessionReady,
            stage_started_at,
        );
    }

    pub(super) fn record_session_restore_finished(&mut self, stage_started_at: Instant) {
        self.record_startup_stage_milestone(
            StartupMilestone::SessionRestoreFinished,
            stage_started_at,
        );
    }

    pub(super) fn expect_restored_document_frame(&mut self, expected: bool) {
        if let Some(trace) = self.startup_trace.as_mut() {
            trace.restored_document_expected = expected;
        }
    }

    pub(super) fn record_restored_document_rendered(&mut self) {
        let Some(trace) = self.startup_trace.as_mut() else {
            return;
        };
        if !trace.restored_document_expected {
            return;
        }
        let Some(elapsed) =
            trace.take_milestone_elapsed(StartupMilestone::RestoredDocumentRendered)
        else {
            return;
        };
        eprintln!(
            "[startup] restored_document_rendered total={:.2}ms",
            elapsed.as_secs_f64() * 1_000.0,
        );
    }

    fn record_startup_milestone(&mut self, milestone: StartupMilestone) {
        let Some(trace) = self.startup_trace.as_mut() else {
            return;
        };
        let Some(elapsed) = trace.take_milestone_elapsed(milestone) else {
            return;
        };
        eprintln!(
            "[startup] {} total={:.2}ms",
            startup_milestone_label(milestone),
            elapsed.as_secs_f64() * 1_000.0,
        );
    }

    fn record_startup_stage_milestone(
        &mut self,
        milestone: StartupMilestone,
        stage_started_at: Instant,
    ) {
        let Some(trace) = self.startup_trace.as_mut() else {
            return;
        };
        let Some(elapsed) = trace.take_milestone_elapsed(milestone) else {
            return;
        };
        eprintln!(
            "[startup] {} stage={:.2}ms total={:.2}ms",
            startup_milestone_label(milestone),
            stage_started_at.elapsed().as_secs_f64() * 1_000.0,
            elapsed.as_secs_f64() * 1_000.0,
        );
    }

    pub(super) fn rebuild_theme(&mut self, mode: ui::ThemeMode, appearance: winit::window::Theme) {
        self.theme = ui::Theme::resolve_builtin(mode, appearance);
    }

    pub(super) fn render_frame(
        &mut self,
        document_runtime: &mut DocumentRuntime,
        mut input: FrameInput<'_>,
    ) -> Result<(EditorSurfacePaint, Option<SurfaceFrameSubmission>), RenderError> {
        let mut trace = FrameCpuTrace::new(input.measure_input);
        let mut model = NotoraRenderModel::with_cache(
            input.state,
            input.product_settings,
            &mut self.render_model_cache,
        );
        model.settings_overlay.persistence = std::mem::take(&mut input.persistence_view);
        model.settings_overlay.sync = std::mem::take(&mut input.sync_view);
        model.editor_pane = if model.encrypted_note_unlock.is_some() {
            EditorPaneState::EncryptedUnlock
        } else if input.editor_is_active {
            EditorPaneState::Active
        } else {
            EditorPaneState::Empty
        };
        if input.editor_is_active
            && let Some(tab_id) = document_runtime.editor().active_tab_id()
        {
            Self::update_editor_render_model(document_runtime, &mut model, tab_id, input.layout);
        } else {
            model.editor_chrome = crate::editor_pane::EditorPaneInput::default();
        }
        trace.mark("product_model");
        refresh_source_spacing_state(document_runtime.editor_mut());
        trace.mark("source_spacing");
        let root = input.state.workspace_root_path.as_deref();
        let image_directory = (|| {
            let tab_id = document_runtime.editor().active_tab_id()?;
            let tab = document_runtime.editor().tab_session(tab_id)?;
            view_image_directory(
                root?,
                document_runtime.identity_for(tab_id)?,
                tab.document().file_path.as_deref(),
            )
        })();
        let editor = document_runtime.editor_mut();
        if input.editor_is_active {
            editor.set_active_view_image_resources(
                root.filter(|_| image_directory.is_some()),
                image_directory
                    .as_deref()
                    .unwrap_or_else(|| Path::new(NOTE_STATION_RESOURCES_DIRECTORY)),
            );
        }
        let rendered_frame = editor.with_render_resources(|editor, resources| {
            self.render_editor_frame(editor, resources, input, &model, &mut trace)
        })?;
        if let Some(submission) = &rendered_frame.1 {
            trace.report(submission);
        }
        if rendered_frame.1.is_some() || editor.window().is_none() {
            editor.mark_frame_presented();
        }
        Ok(rendered_frame)
    }

    fn render_editor_frame(
        &mut self,
        editor: &mut EditorRuntime,
        resources: &mut RenderResources,
        input: FrameInput<'_>,
        model: &NotoraRenderModel,
        trace: &mut FrameCpuTrace,
    ) -> Result<(EditorSurfacePaint, Option<SurfaceFrameSubmission>), RenderError> {
        let mut frame = editor.begin_frame()?;
        if let Some(text) = resources.text.as_mut() {
            text.begin_frame();
        }
        let frame_state = super::window_runtime::frame_state(editor.window());
        self.paint_frame_underlay(&mut frame, &input, frame_state);
        let editor_body_rect =
            crate::render::editor_inspector_rects(input.layout, model.inspector_panel.is_some()).0;
        trace.mark("frame_underlay");
        let editor_surface = if input.editor_is_active {
            editor.paint_active_editor(&mut frame, resources, editor_body_rect)?
        } else {
            EditorSurfacePaint::Empty
        };
        trace.mark("editor_paint");
        let editor_scrollbars_input = (input.editor_is_active
            && input.state.layout.overlay == crate::OverlayState::None)
            .then(|| editor.active_editor_scrollbars_input())
            .flatten();
        frame.with_layout_context(|context| {
            self.shell.set_canvas_scrollbars_input(
                editor_scrollbars_input,
                editor_body_rect,
                context,
            );
        });
        let search_bar = (input.state.layout.overlay == crate::OverlayState::None)
            .then_some(&self.document_search_bar);
        self.shell.render_with_document_search(&mut frame, input.layout, model, search_bar)?;
        self.shell.synchronize_focus(input.state.layout.focus_target, Instant::now());
        frame.with_paint_context(|context| self.window_frame.paint_border(context));
        trace.mark("chrome_paint");
        let mut vertices = Vec::new();
        frame.drain_into(
            ui::Screen::new(input.window_width_px, input.window_height_px),
            resources,
            &mut vertices,
        );
        trace.mark("vertices");
        let window_corner_radius = (frame_state == ui::window_frame::WindowFrameState::Restored)
            .then_some(ui::rounded_surface_frame::SHELL_CORNER_RADIUS_LOGICAL * input.layout.dpi);
        let submission = match resources.submit_surface_frame_with_timing(
            &vertices,
            SurfaceFrameOptions {
                background: self.theme.application_theme().editor_surface,
                empty_frame_target: EmptyFrameTarget::Surface,
                window_corner_clip: WindowCornerClip::Synchronize(window_corner_radius),
            },
            input.measure_input,
        ) {
            Ok(submission) => submission,
            Err(error) => {
                eprintln!("[window] 无法同步合成窗口圆角：{error}");
                None
            }
        };
        Ok((editor_surface, submission))
    }

    fn paint_frame_underlay(
        &mut self,
        frame: &mut EditorFrame,
        input: &FrameInput<'_>,
        state: ui::window_frame::WindowFrameState,
    ) {
        frame.with_layout_context(|context| {
            self.document_search_bar.set_rect(self.document_search_rect, context);
        });
        self.window_frame.set_input(
            ui::window_frame::WindowFrameInput {
                title: super::PRODUCT_WINDOW_TITLE.to_owned(),
                state,
                navigation_toggle: if self.navigation_toggle_available(input.state.layout.overlay) {
                    ui::window_frame::WindowFrameNavigationToggle::Enabled
                } else {
                    ui::window_frame::WindowFrameNavigationToggle::Disabled
                },
            },
            ui::Rect::new(0.0, 0.0, input.window_width_px, input.window_height_px),
            input.layout.dpi,
        );
        frame.with_underlay_paint_context(|context| self.window_frame.paint_title(context));
    }

    pub(super) fn update_focused_ime_cursor_area(
        &mut self,
        document_runtime: &DocumentRuntime,
        state: &NotoraState,
    ) {
        let Some(window) = document_runtime.editor().window() else {
            return;
        };
        self.set_ime_allowed(window, self.focused_text_input_ime_allowed());
        let ime_rect = self
            .document_search_bar
            .ime_cursor_rect()
            .or_else(|| self.shell.focused_text_input_ime_cursor_rect())
            .or_else(|| {
                (state.layout.focus_target == crate::FocusTarget::Editor)
                    .then(|| document_runtime.editor().active_editor_ime_cursor_rect())?
            });
        let Some(ime_rect) = ime_rect else {
            self.ime_cursor_area.invalidate();
            return;
        };
        if let Some((position, size)) = self.ime_cursor_area.update(
            ime_rect.x,
            ime_rect.bottom(),
            ime_rect.w.max(2.0),
            ime_rect.h,
        ) {
            window.set_ime_cursor_area(position, size);
        }
    }

    pub(super) fn invalidate_ime_cursor_area(&mut self) {
        self.ime_cursor_area.invalidate();
    }

    pub(super) fn set_ime_allowed(&mut self, window: &winit::window::Window, allowed: bool) {
        if self.ime_allowed != Some(allowed) {
            self.ime_allowed = Some(allowed);
            self.invalidate_ime_cursor_area();
            window.set_ime_allowed(allowed);
        }
    }

    pub(super) fn editor_save_status(
        state: Option<AutoSaveState>,
        dirty: bool,
        failure_message: Option<&str>,
    ) -> String {
        match state {
            Some(AutoSaveState::Saving { .. }) => SAVE_STATUS_SAVING.to_owned(),
            Some(AutoSaveState::Failed { .. }) => failure_message
                .map(|message| format!("{SAVE_STATUS_FAILED}：{message}"))
                .unwrap_or_else(|| SAVE_STATUS_FAILED.to_owned()),
            Some(AutoSaveState::Scheduled { .. }) => SAVE_STATUS_PENDING.to_owned(),
            Some(AutoSaveState::Idle) | None if dirty => SAVE_STATUS_UNSAVED.to_owned(),
            Some(AutoSaveState::Idle) | None => SAVE_STATUS_SAVED.to_owned(),
        }
    }

    fn update_editor_render_model(
        document_runtime: &DocumentRuntime,
        model: &mut NotoraRenderModel,
        tab_id: appkit_core::tab_set::types::TabId,
        layout: ShellLayout,
    ) {
        let Some(summary) = document_runtime.editor().document_summary(tab_id) else {
            model.editor_chrome = crate::editor_pane::EditorPaneInput::default();
            return;
        };
        model.editor_chrome.header.save_status_text = Self::editor_save_status(
            document_runtime.autosave_state(tab_id),
            summary.dirty,
            document_runtime.save_failure_message(tab_id),
        );
        model.editor_chrome.header.compact =
            editor_header_is_compact(layout, model.editor_chrome.mode.shows_property_row());
        model.settings_overlay.current_sync_note = current_sync_note(
            model,
            document_runtime.identity_for(tab_id),
            summary.disk_revision.as_ref(),
        );
        if model.editor_pane == EditorPaneState::Active {
            model.inspector_panel = document_runtime.editor().active_inspector_panel();
        }
        if let Some(plugin_name) =
            document_runtime.editor().tab_session(tab_id).map(|tab| tab.plugin_name())
        {
            model.editor_chrome.toolbar = crate::render::editor_toolbar_input_for_plugin(
                model.editor_chrome.mode,
                plugin_name,
                document_runtime.editor().active_inspector_available(),
            );
            if document_runtime.editor().toggle_target().is_some() {
                let showing_source = document_runtime.editor().active_is_toggled(plugin_name);
                crate::render::add_source_toggle_command(
                    &mut model.editor_chrome.toolbar,
                    showing_source,
                );
            }
            if model.editor_chrome.header.compact && model.editor_chrome.header.delete_visible {
                crate::render::add_compact_editor_toolbar_commands(
                    &mut model.editor_chrome.toolbar,
                );
            }
            if plugin_name != ui::plugin::PLUGIN_MINDMAP {
                crate::render::add_document_search_command(&mut model.editor_chrome.toolbar);
            }
            if model.settings_overlay.current_sync_note.is_some() {
                crate::render::add_sync_details_command(&mut model.editor_chrome.toolbar);
            }
        }
    }
}

fn current_sync_note(
    model: &NotoraRenderModel,
    identity: Option<DocumentIdentity>,
    disk_revision: Option<&DiskRevision>,
) -> Option<CurrentSyncNote> {
    let identity = identity?;
    let DocumentIdentity::Note(note_id) = identity else { return None };
    let sync = &model.settings_overlay.sync;
    if model.editor_pane != EditorPaneState::Active
        || model.editor_chrome.mode != EditorPaneMode::WorkspaceNote
        || model.selected_card != Some(identity)
        || !sync.workspace_open
    {
        return None;
    }
    let Some(baseline) = sync.baselines.iter().find(|base| base.note_id == note_id) else {
        if !sync.detached_attachments.contains_key(&note_id)
            && sync.first_queued_write(note_id).is_none()
        {
            return None;
        }
        return Some(CurrentSyncNote { note_id, saved_locally_modified: false });
    };
    let saved_body_changed = disk_revision.is_some_and(|revision| {
        revision.content_hash.to_hex().as_str() != baseline.expected_local_markdown()
    });
    let saved_title_changed = model
        .cards
        .iter()
        .find(|card| card.identity == identity)
        .is_some_and(|card| card.title != baseline.expected_local_title());
    Some(CurrentSyncNote {
        note_id,
        saved_locally_modified: saved_body_changed || saved_title_changed,
    })
}

fn startup_milestone_label(milestone: StartupMilestone) -> &'static str {
    match milestone {
        StartupMilestone::FirstFrameVisible => "first_frame_visible",
        StartupMilestone::SessionRestoreStarted => "session_restore_started",
        StartupMilestone::WorkspaceSessionReady => "workspace_session_ready",
        StartupMilestone::SessionRestoreFinished => "session_restore_finished",
        StartupMilestone::RestoredDocumentRendered => "restored_document_rendered",
    }
}

fn editor_header_is_compact(layout: ShellLayout, property_row_visible: bool) -> bool {
    crate::editor_pane::compact_editor_header(
        layout.editor_header_rect,
        layout.dpi,
        property_row_visible,
    )
}

#[cfg(test)]
mod chrome_tests {
    use super::*;

    #[test]
    fn editor_sync_details_follow_the_bound_note_and_its_saved_bytes() {
        use crate::note_station::{OutboxView, QueuedNote, QueuedNoteState};
        use notora_core::NoteId;
        use notora_sync::engine::Baseline;
        use ui::editor_toolbar::EditorToolbarAction;

        let directory = tempfile::tempdir().expect("创建临时目录");
        let path = directory.path().join("周会.md");
        std::fs::write(&path, "原始正文").expect("落盘原始正文");
        let revision = appkit_core::file_safety::capture_revision(&path).expect("读原始文件修订");
        let baseline_digest = revision.content_hash.to_hex().to_string();
        let mut app = super::super::tests::app();
        let (identity, tab_id) = super::super::tests::install_registered_note(
            &mut app,
            path.to_str().expect("临时笔记路径是 UTF-8"),
            "原始正文",
        );
        let DocumentIdentity::Note(note_id) = identity else { panic!("夹具为工作区笔记") };
        {
            let mut tab =
                app.document_runtime.editor_mut().tab_session_mut(tab_id).expect("笔记已打开");
            tab.document_mut().disk_revision = Some(revision);
            tab.document_mut().insert_at_cursor("未保存补充".as_bytes());
        }
        let mut snapshot = crate::note_station::SyncView {
            workspace_open: true,
            baselines: std::sync::Arc::new(vec![Baseline {
                object_id: "weekly-minutes".into(),
                notebook_id: "meeting-notes".into(),
                version: "revision-3".into(),
                note_id,
                relative_path: "周会.md".into(),
                title: "周会".into(),
                html: baseline_digest.clone(),
                markdown: "a".repeat(64),
                local_markdown: Some(baseline_digest.clone()),
                local_title: None,
                metadata: baseline_digest.clone(),
                projection: baseline_digest,
                converter_version: 1,
                format_limitations: 0,
                resources: Vec::new(),
                local_attachment_aliases: Vec::new(),
            }]),
            ..Default::default()
        };
        let project = |app: &crate::NotoraApp, snapshot: &crate::note_station::SyncView| {
            let mut model = NotoraRenderModel::from_state(app.state());
            model.editor_pane = EditorPaneState::Active;
            model.settings_overlay.sync = snapshot.clone();
            FrameRuntime::update_editor_render_model(
                &app.document_runtime,
                &mut model,
                tab_id,
                app.shell_layout(),
            );
            model
        };
        let model = project(&app, &snapshot);
        let selection = model.settings_overlay.current_sync_note.expect("已绑定笔记有同步详情");
        assert_eq!(selection.note_id, note_id);
        assert!(!selection.saved_locally_modified, "未保存的编辑不会标记为已保存变更");
        assert_eq!(model.editor_chrome.header.save_status_text, SAVE_STATUS_UNSAVED);
        let command = model
            .editor_chrome
            .toolbar
            .groups
            .iter()
            .flat_map(|group| &group.commands)
            .find(|command| command.label == "同步详情")
            .expect("工具栏提供同步详情");
        let mut shell = NotoraShell::new();
        shell.update_model(&model);
        let action = shell
            .translate_widget_action(&ui::WidgetAction::EditorToolbar(
                EditorToolbarAction::CommandInvoked(command.command_key.clone()),
            ))
            .expect("同步详情工具栏入口可打开同步设置");
        assert_eq!(
            action,
            crate::action::NotoraAction::NoteStation(crate::note_station::SyncAction::OpenCenter)
        );
        app.dispatch_action(action);
        assert_eq!(app.state().layout.overlay, crate::OverlayState::Settings);

        std::fs::write(&path, "新保存的正文").expect("保存新正文");
        let updated = appkit_core::file_safety::capture_revision(&path).expect("读新文件修订");
        app.document_runtime
            .editor_mut()
            .tab_session_mut(tab_id)
            .expect("笔记仍在打开")
            .document_mut()
            .disk_revision = Some(updated);
        assert!(
            project(&app, &snapshot)
                .settings_overlay
                .current_sync_note
                .expect("同步详情仍存在")
                .saved_locally_modified
        );

        snapshot.baselines = std::sync::Arc::default();
        let unrelated = project(&app, &snapshot);
        assert!(unrelated.settings_overlay.current_sync_note.is_none());
        assert!(
            !unrelated
                .editor_chrome
                .toolbar
                .groups
                .iter()
                .flat_map(|group| &group.commands)
                .any(|command| command.label == "同步详情")
        );
        std::sync::Arc::make_mut(&mut snapshot.detached_attachments).insert(
            note_id,
            notora_sync::engine::DetachedNoteAttachments {
                title: "周会".into(),
                resources: vec![notora_sync::engine::Resource {
                    name: "原件.png".into(),
                    relative_path: "Note Station 资源/原件.png".into(),
                    digest: "a".repeat(64),
                    size: 42,
                }],
            },
        );
        assert_eq!(
            project(&app, &snapshot)
                .settings_overlay
                .current_sync_note
                .map(|selection| selection.note_id),
            Some(note_id)
        );
        snapshot.detached_attachments = std::sync::Arc::default();

        let queued = |note_id| QueuedNote {
            operation_id: uuid::Uuid::new_v4(),
            note_id,
            notebook_id: "meeting-notes".into(),
            move_origin_notebook_id: None,
            title: "周会".into(),
            state: QueuedNoteState::UnverifiedCreate,
        };
        snapshot.outbox = OutboxView::Ready(std::sync::Arc::new(vec![queued(NoteId::generate())]));
        assert!(project(&app, &snapshot).settings_overlay.current_sync_note.is_none());
        snapshot.outbox = OutboxView::Ready(std::sync::Arc::new(vec![queued(note_id)]));
        let pending = project(&app, &snapshot);
        assert_eq!(
            pending.settings_overlay.current_sync_note.map(|selection| selection.note_id),
            Some(note_id)
        );
        assert!(
            pending
                .editor_chrome
                .toolbar
                .groups
                .iter()
                .flat_map(|group| &group.commands)
                .any(|command| command.label == "同步详情")
        );
    }

    #[test]
    fn only_conflict_mirrors_get_an_image_scope_for_external_documents() {
        let directory = tempfile::tempdir().expect("临时工作区可用");
        let root = directory.path();
        let relative = Path::new(NOTE_STATION_RESOURCES_DIRECTORY)
            .join("同步冲突")
            .join(uuid::Uuid::new_v4().to_string())
            .join("a".repeat(64))
            .join("快照-AbC123xyZ890")
            .join("本地");
        let document = root.join(&relative).join("会议/本地.md");
        std::fs::create_dir_all(document.parent().expect("镜像有父目录")).expect("创建镜像目录");
        std::fs::write(&document, "镜像正文").expect("创建镜像笔记");
        let external = DocumentIdentity::ExternalFile(notora_core::ExternalFileId::generate());
        assert_eq!(
            view_image_directory(root, external, Some(&document)).as_deref(),
            Some(relative.as_path())
        );
        assert!(
            view_image_directory(root, external, Some(&root.join("普通外部文档.md"))).is_none()
        );
    }

    #[test]
    fn invalid_editor_rect_preserves_frame_resources_for_retry() {
        const CACHED_DOCUMENT_OFFSET: usize = 42;

        let mut app = super::super::tests::app();
        super::super::tests::install_registered_note(&mut app, "/frame-retry.md", "# Retry");
        app.document_runtime.editor_mut().with_render_resources(|_, resources| {
            resources.frame_cache.first_line.doc_offset = CACHED_DOCUMENT_OFFSET;
        });
        let valid_layout = app.shell_layout();
        let mut invalid_layout = valid_layout;
        invalid_layout.editor_body_rect.w = f32::NAN;
        let frame_input = |layout| FrameInput {
            state: app.action_runtime.state(),
            product_settings: app.persistence_runtime.product_settings(),
            persistence_view: app.persistence_runtime.persistence_view(),
            sync_view: crate::note_station::SyncView::default(),
            layout,
            window_width_px: 1200.0,
            window_height_px: 800.0,
            editor_is_active: true,
            measure_input: false,
        };

        assert!(matches!(
            app.frame_runtime.render_frame(&mut app.document_runtime, frame_input(invalid_layout)),
            Err(RenderError::InvalidEditorRect)
        ));
        assert!(!app.document_runtime.editor().first_frame_presented());
        let preserved_offset = app
            .document_runtime
            .editor_mut()
            .with_render_resources(|_, resources| resources.frame_cache.first_line.doc_offset);
        assert_eq!(preserved_offset, CACHED_DOCUMENT_OFFSET);

        app.frame_runtime
            .render_frame(&mut app.document_runtime, frame_input(valid_layout))
            .expect("a valid frame should render after an invalid editor rect");
        assert!(app.document_runtime.editor().first_frame_presented());
    }

    #[test]
    fn wide_editor_does_not_duplicate_header_delete_in_toolbar() {
        let layout = ShellLayout {
            dpi: 1.0,
            editor_header_rect: ui::Rect::new(560.0, 0.0, 640.0, 84.0),
            ..ShellLayout::default()
        };
        assert!(!editor_header_is_compact(layout, true));
        let narrow =
            ShellLayout { editor_header_rect: ui::Rect::new(560.0, 0.0, 300.0, 84.0), ..layout };
        assert!(editor_header_is_compact(narrow, true));
    }
}

#[cfg(test)]
mod spacing_tests {
    #[test]
    fn untitled_markdown_keeps_code_protection_in_source_mode() {
        let mut app = super::super::tests::app();
        let editor = app.document_runtime.editor_mut();
        let (mut prepared, _) = crate::editor_adapter::prepare_untitled_document(
            editor,
            notora_core::DocumentKind::Markdown,
        )
        .expect("untitled Markdown should prepare");
        let source = "正文,继续 `代码,中文`";
        prepared.document.tb.write_raw(source.as_bytes());
        prepared.document.line_index =
            appkit_core::line_index::LineIndex::rebuild_from(&prepared.document.tb);
        prepared.document.mark_content_changed();
        editor.install_prepared_tab(
            prepared,
            None,
            appkit_shell::editor_runtime::OpenDisposition::Persistent,
        );
        let tab_id = editor.active_tab_id().expect("untitled tab should be active");
        editor
            .tab_session_mut(tab_id)
            .expect("untitled tab should exist")
            .replace_plugin(Box::new(appkit_shell::editor_plugin::EditorPlugin::new()));
        super::refresh_source_spacing_state(editor);
        let tab = editor.tab_session(tab_id).expect("source tab should exist");
        assert!(tab.document().file_path.is_none());
        assert_eq!(tab.document().full_text(), source);
        let source_spacing = tab.source_spacing();
        let code_start = source.find('`').expect("fixture has inline code");
        assert!(source_spacing.is_markdown);
        assert!(
            source_spacing
                .protected_ranges
                .iter()
                .any(|range| { range.start <= code_start && range.end >= source.len() })
        );
        assert!(!source_spacing.protected_ranges.iter().any(|range| range.contains(&0)));
    }
}
