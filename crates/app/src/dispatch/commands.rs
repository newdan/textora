use crate::app::App;
use crate::app_effect::AppEffect;
use crate::dispatch::chrome::SettingsDispatchAction;
use crate::workspace_tab_factory::{ProductPreparedTab, UNTITLED_TEXT_FILE_NAME};
use appkit_shell::canvas_viewport::CanvasViewportAction;
use appkit_shell::editor_runtime::OpenDisposition;
use winit::event_loop::ActiveEventLoop;

const DEFAULT_LOGICAL_FONT_SIZE: f32 = 15.0;
const TABLE_PICKER_PREFERRED_WIDTH_LOGICAL: f32 = 300.0;
const TABLE_PICKER_PREFERRED_HEIGHT_LOGICAL: f32 = 270.0;
const TABLE_PICKER_MIN_MARGIN_LOGICAL: f32 = 16.0;
const TABLE_PICKER_MAX_WIDTH_RATIO: f32 = 0.92;
const TABLE_PICKER_MAX_HEIGHT_RATIO: f32 = 0.90;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct RecentFileViewState {
    cursor_line: usize,
    cursor_column: usize,
    scroll_anchor_line: usize,
    scroll_anchor_offset: f32,
}

impl RecentFileViewState {
    fn from_history_entry(entry: Option<&appkit_core::file_history::FileHistoryEntry>) -> Self {
        let Some(entry) = entry else {
            return Self::default();
        };
        Self {
            cursor_line: entry.last_cursor_line,
            cursor_column: entry.last_cursor_col,
            scroll_anchor_line: entry.scroll_anchor_line,
            scroll_anchor_offset: entry.scroll_anchor_offset,
        }
    }
}

fn save_dialog_default_name(title: Option<String>) -> String {
    title.unwrap_or_else(|| UNTITLED_TEXT_FILE_NAME.to_owned())
}

impl App {
    fn reset_canvas_view_or_font_size(&mut self) -> AppEffect {
        let active_plugin_is_canvas = self.active_is_canvas();
        if active_plugin_is_canvas {
            return self.apply_canvas_viewport_action(CanvasViewportAction::ResetView);
        }

        self.apply_zoom(DEFAULT_LOGICAL_FONT_SIZE)
    }

    fn open_recent_file_path(&mut self, path: &std::path::Path) -> Result<AppEffect, String> {
        let view_state = RecentFileViewState::from_history_entry(
            self.workspace_services.history().entries.iter().find(|entry| entry.file_path == path),
        );
        let workspace_effect = if let Some(tab_id) = self.editor_tab_id_for_path(path) {
            self.activate_editor_tab(tab_id)
        } else {
            let viewport = self.viewport_dimensions(self.screen_height());
            let ProductPreparedTab { prepared, suggested_file_name } =
                self.prepare_editor_file(path, viewport)?;
            self.install_editor_tab(prepared, suggested_file_name, OpenDisposition::Persistent)
        };
        let app_effect = self.apply_editor_tab_outcome(workspace_effect);

        if let Some(mut tab) = self.active_tab_session_mut() {
            let document = tab.document_mut();
            let target_line = view_state.cursor_line.min(document.line_count().saturating_sub(1));
            if let Some(line_offset) = document.line_byte_offset(target_line) {
                let column_offset = document
                    .document_line_bytes(target_line)
                    .map(|line_bytes| {
                        let line = String::from_utf8_lossy(&line_bytes);
                        let target_column = view_state.cursor_column.min(line.chars().count());
                        line.char_indices()
                            .nth(target_column)
                            .map(|(byte_offset, _)| byte_offset)
                            .unwrap_or(line_bytes.len())
                    })
                    .unwrap_or(0);
                document.cursor_move_to_offset(line_offset + column_offset);
            }
            tab.set_scroll_anchor(view_state.scroll_anchor_line, view_state.scroll_anchor_offset);
        }

        Ok(app_effect)
    }

    /// Save the active tab. If `force_dialog` is true, always show the SaveAs
    /// dialog. Otherwise try a direct save first, falling back to the dialog
    /// when the file has no path (untitled).
    pub(crate) fn save_active_entry(&mut self, force_dialog: bool) -> AppEffect {
        let mut effect = AppEffect::NONE;
        if !force_dialog {
            let Some(tab_id) = self.active_tab_id() else {
                return effect;
            };
            match self.submit_editor_save(tab_id, None) {
                Ok(()) => {
                    return effect.merge(AppEffect::UPDATE_TITLE).merge(AppEffect::REDRAW);
                }
                Err(appkit_shell::editor_runtime::SavePrepareError::Untitled { .. }) => {}
                Err(error) => {
                    eprintln!("save error: {error}");
                    return effect.merge(AppEffect::REDRAW);
                }
            }
        }

        // SaveAs dialog
        let default_name = save_dialog_default_name(self.active_editor_title());

        let mut dialog = rfd::FileDialog::new().set_file_name(&default_name);
        if let Some(w) = self.editor_runtime.window() {
            dialog = dialog.set_parent(w);
        }

        if let Some(path) = dialog.save_file() {
            let Some(tab_id) = self.active_tab_id() else {
                return effect.merge(AppEffect::REDRAW);
            };
            if let Err(error) = self.submit_editor_save(tab_id, Some(&path)) {
                eprintln!("另存失败: {error}");
            }
            effect = effect.merge(AppEffect::UPDATE_TITLE);
        }
        effect.merge(AppEffect::REDRAW)
    }

    pub(crate) fn dispatch_app_command(
        &mut self,
        command: crate::menu_handler::AppCommand,
        event_loop: &ActiveEventLoop,
    ) -> AppEffect {
        let mut effect = AppEffect::NONE;
        match command {
            crate::menu_handler::AppCommand::Noop => {}
            crate::menu_handler::AppCommand::Quit => self.quit_app(event_loop),
            crate::menu_handler::AppCommand::NewEmptyTab => {
                effect = effect.merge(self.new_untitled_doc());
            }
            crate::menu_handler::AppCommand::OpenFileDialog => {
                effect = effect.merge(self.open_file_dialog())
            }
            crate::menu_handler::AppCommand::SaveActiveTab => {
                effect = effect.merge(self.save_active_entry(false));
            }
            crate::menu_handler::AppCommand::SaveActiveTabAs => {
                effect = effect.merge(self.save_active_entry(true));
            }
            crate::menu_handler::AppCommand::CloseTab(_) => {
                if let Some(id) = self.active_tab_id() {
                    effect = effect.merge(self.try_close_entry_with_prompt(id));
                }
            }
            crate::menu_handler::AppCommand::CloseOthers(idx) => {
                if let Some(id) = self.editor_tab_id_at(idx) {
                    effect = effect.merge(self.try_close_multiple_with_prompt(
                        ui::popup_menu::ContextMenuAction::CloseOthers,
                        id,
                    ));
                }
            }
            crate::menu_handler::AppCommand::CloseRight(idx) => {
                if let Some(id) = self.editor_tab_id_at(idx) {
                    effect = effect.merge(self.try_close_multiple_with_prompt(
                        ui::popup_menu::ContextMenuAction::CloseRight,
                        id,
                    ));
                }
            }
            crate::menu_handler::AppCommand::CloseAll => {
                if let Some(id) = self.active_tab_id() {
                    effect = effect.merge(self.try_close_multiple_with_prompt(
                        ui::popup_menu::ContextMenuAction::CloseAll,
                        id,
                    ));
                }
            }
            crate::menu_handler::AppCommand::TogglePin => {
                let ws_effect = self.toggle_active_editor_pin();
                effect = effect.merge(self.handle_nav_effect(ws_effect));
            }
            crate::menu_handler::AppCommand::ToggleFind => {
                if let Some(mut tab) = self.active_tab_session_mut() {
                    if tab.search_state().panel_visible {
                        self.ui_shell.focus_widget(ui::core::widget::ids::SEARCH_BAR);
                    } else {
                        tab.search_state_mut().panel_visible = true;
                        self.ui_shell.focus_widget(ui::core::widget::ids::SEARCH_BAR);
                    }
                    effect = effect.merge(AppEffect::REDRAW);
                }
            }
            crate::menu_handler::AppCommand::EditorShortcut(shortcut) => {
                effect = effect.merge(self.dispatch_editor_shortcut(shortcut, event_loop));
            }
            crate::menu_handler::AppCommand::Edit(cmd) => {
                effect = effect
                    .merge(self.dispatch_edit_command(cmd, &mut appkit_shell::SystemClipboard));
            }
            crate::menu_handler::AppCommand::ClearRecentFiles => {
                self.workspace_services.clear_history();
                self.save_history();
            }
            crate::menu_handler::AppCommand::OpenRecentFile(idx) => {
                let recent_path = {
                    let guard = crate::native_menu::RECENT_FILES
                        .lock()
                        .expect("recent-file menu cache mutex should not be poisoned");
                    guard.get(idx).cloned()
                };
                if let Some(path) = recent_path {
                    match self.open_recent_file_path(&path) {
                        Ok(open_effect) => effect = effect.merge(open_effect),
                        Err(e) => eprintln!("open recent file failed: {e}"),
                    }
                }
            }
            crate::menu_handler::AppCommand::ZoomIn => {
                effect = effect.merge(self.apply_zoom(self.persisted_font_size() + 1.0));
            }
            crate::menu_handler::AppCommand::ZoomOut => {
                effect = effect.merge(self.apply_zoom((self.persisted_font_size() - 1.0).max(6.0)));
            }
            crate::menu_handler::AppCommand::ZoomReset => {
                effect = effect.merge(self.reset_canvas_view_or_font_size());
            }
            crate::menu_handler::AppCommand::ToggleStatusBar => {
                effect = effect
                    .merge(self.dispatch_settings_action(SettingsDispatchAction::ToggleStatusBar));
            }
            crate::menu_handler::AppCommand::ToggleTabBar => {
                let new_mode = match self.editor_runtime.settings().view_mode {
                    ui::view_mode::ViewMode::Tabs => ui::view_mode::ViewMode::Sidebar,
                    ui::view_mode::ViewMode::Sidebar => ui::view_mode::ViewMode::Tabs,
                };
                effect = effect.merge(
                    self.dispatch_settings_action(SettingsDispatchAction::SetViewMode(new_mode)),
                );
            }
            crate::menu_handler::AppCommand::OpenSettings => {
                effect = effect.merge(self.open_settings_overlay());
            }
            crate::menu_handler::AppCommand::OpenTablePicker => {
                effect = effect.merge(self.open_table_picker());
            }
            crate::menu_handler::AppCommand::SetThemeModeSystem => {
                effect = effect.merge(self.dispatch_settings_action(
                    SettingsDispatchAction::SetThemeMode(ui::settings::ThemeMode::System),
                ));
            }
            crate::menu_handler::AppCommand::SetThemeModeDark => {
                effect = effect.merge(self.dispatch_settings_action(
                    SettingsDispatchAction::SetThemeMode(ui::settings::ThemeMode::Dark),
                ));
            }
            crate::menu_handler::AppCommand::SetThemeModeLight => {
                effect = effect.merge(self.dispatch_settings_action(
                    SettingsDispatchAction::SetThemeMode(ui::settings::ThemeMode::Light),
                ));
            }
            crate::menu_handler::AppCommand::ToggleLineNumbers => {
                effect = effect.merge(
                    self.dispatch_settings_action(SettingsDispatchAction::ToggleLineNumbers),
                );
            }
            crate::menu_handler::AppCommand::ToggleWordWrap => {
                effect = effect
                    .merge(self.dispatch_settings_action(SettingsDispatchAction::ToggleWordWrap));
            }
            crate::menu_handler::AppCommand::SetViewModeSidebar => {
                effect = effect.merge(self.dispatch_settings_action(
                    SettingsDispatchAction::SetViewMode(ui::view_mode::ViewMode::Sidebar),
                ));
            }
            crate::menu_handler::AppCommand::SetViewModeTabs => {
                effect = effect.merge(self.dispatch_settings_action(
                    SettingsDispatchAction::SetViewMode(ui::view_mode::ViewMode::Tabs),
                ));
            }
        }
        effect
    }

    fn open_table_picker(&mut self) -> AppEffect {
        if self.active_plugin_name() != Some(ui::plugin::PLUGIN_MARKDOWN_EDITOR)
            || !self.active_allows_editing()
        {
            return AppEffect::NONE;
        }

        let Some(active_tab) = self.active_tab_session() else { return AppEffect::NONE };
        if active_tab.document().selection_range().is_some_and(|(start, end)| start < end) {
            return AppEffect::NONE;
        }

        self.sync_plugin_state();
        let Some(active_tab) = self.active_tab_session() else { return AppEffect::NONE };
        let insert_table_probe = active_tab.plan_semantic_edit(
            ui::plugin::SemanticEditCommand::InsertTable { columns: 1, rows: 2 },
            None,
        );
        if !matches!(insert_table_probe, ui::plugin::SemanticEditPlan::Apply(_)) {
            return AppEffect::NONE;
        }

        let mut picker = ui::table_picker::TablePickerWidget::new();
        picker.set_input(ui::table_picker::TablePickerInput { open: true });
        let frame = ui::modal_frame::ModalFrame::new("插入表格", Box::new(picker));
        self.ui_shell.clear_overlays();
        self.ui_shell.push_overlay_with_policy(
            Box::new(frame),
            ui::OverlayLayout::Centered {
                preferred_size: (
                    TABLE_PICKER_PREFERRED_WIDTH_LOGICAL,
                    TABLE_PICKER_PREFERRED_HEIGHT_LOGICAL,
                ),
                min_margin: TABLE_PICKER_MIN_MARGIN_LOGICAL,
                max_width_ratio: TABLE_PICKER_MAX_WIDTH_RATIO,
                max_height_ratio: TABLE_PICKER_MAX_HEIGHT_RATIO,
            },
            ui::OverlayInputPolicy::Modal,
            ui::DismissPolicy::EscapeOrExplicit,
        );
        if let Some(frame) =
            self.ui_shell.active_overlay_widget_mut::<ui::modal_frame::ModalFrame>()
        {
            ui::Widget::set_keyboard_focus(frame, Some(ui::table_picker::TABLE_PICKER_CONFIRM_ID));
        }
        AppEffect::REDRAW
    }
}

#[cfg(test)]
mod recent_file_tests {
    use std::path::Path;

    use appkit_core::file_history::FileHistoryEntry;

    use super::App;
    #[cfg(feature = "markdown")]
    use crate::document_fixture::DocumentFixture;

    #[cfg(feature = "markdown")]
    fn app_with_markdown_editor(source: &str) -> App {
        let document =
            DocumentFixture::new(source.split('\n').map(str::to_owned).collect(), 80, 15.0);
        let mut app = App::new(None);
        app.push_entry_for_test(
            document,
            Box::new(textora_markdown::view::MarkdownEditorView::new()),
        );
        app.switch_workspace_for_test(0);
        app.sync_plugin_state();
        app
    }

    fn history_entry(
        file_path: &Path,
        cursor_line: usize,
        cursor_column: usize,
        anchor_line: usize,
        anchor_offset: f32,
    ) -> FileHistoryEntry {
        FileHistoryEntry {
            file_path: file_path.to_owned(),
            workspace_root: None,
            last_closed_at: 1,
            last_cursor_line: cursor_line,
            last_cursor_col: cursor_column,
            scroll_anchor_line: anchor_line,
            scroll_anchor_offset: anchor_offset,
        }
    }

    #[test]
    fn recent_file_new_open_restores_view_state_and_installs_product_runtime() {
        let directory = tempfile::tempdir().expect("recent-file test directory should exist");
        let path = directory.path().join("recent.md");
        std::fs::write(&path, "zero\none\ntwo\nlast")
            .expect("recent-file fixture should be writable");
        let mut app = App::new_with_test_home(directory.path());
        app.workspace_services.record_history(history_entry(&path, 2, 2, 3, 8.5));

        let effect =
            app.open_recent_file_path(&path).expect("new recent file should prepare and open");

        let active_id = app.active_tab_id().expect("recent file should become active");
        {
            let tab = app
                .active_tab_session()
                .expect("recent file should have a matching product runtime");
            assert_eq!(tab.document().cursor_line(), 2);
            assert_eq!(tab.document().cursor_column(), 2);
            assert_eq!(tab.scroll_anchor_doc_line(), 3);
            assert_eq!(tab.scroll_anchor_pixel_offset(), 8.5);
            assert_eq!(tab.plugin_name(), crate::app_test_session::EXPECTED_MARKDOWN_PLUGIN);
        }
        assert!(app.tab_runtime(active_id).is_some());
        assert_eq!(
            app.editor_tab_ids_in_order().into_iter().collect::<std::collections::HashSet<_>>(),
            app.editor_runtime_tab_ids()
        );
        assert!(effect.reshape);
        assert!(effect.redraw);
        assert!(effect.update_title);
        assert!(effect.persist_workspace);
    }

    #[test]
    fn recent_file_existing_tab_short_circuits_loading_and_restores_view_state() {
        let directory = tempfile::tempdir().expect("recent-file test directory should exist");
        let path = directory.path().join("existing.txt");
        std::fs::write(&path, "first\nsecond\nthird")
            .expect("recent-file fixture should be writable");
        let mut app = App::new_with_test_home(directory.path());
        let _ = app.open_file(&path).expect("fixture file should open");
        let existing_id = app.active_tab_id().expect("fixture file should have a tab id");
        let _ = app.new_untitled_doc();
        let tab_count_before_reopen = app.editor_tab_count();
        app.workspace_services.record_history(history_entry(&path, 1, 3, 2, 4.25));
        std::fs::remove_file(&path)
            .expect("source deletion should prove existing-tab short-circuiting");

        let effect = app
            .open_recent_file_path(&path)
            .expect("existing recent tab should reactivate without reading the file");

        assert_eq!(app.editor_tab_count(), tab_count_before_reopen);
        assert_eq!(app.active_tab_id(), Some(existing_id));
        {
            let tab = app.active_tab_session().expect("existing runtime should remain installed");
            assert_eq!(tab.document().full_text(), "first\nsecond\nthird");
            assert_eq!(tab.document().cursor_line(), 1);
            assert_eq!(tab.document().cursor_column(), 3);
            assert_eq!(tab.scroll_anchor_doc_line(), 2);
            assert_eq!(tab.scroll_anchor_pixel_offset(), 4.25);
        }
        assert_eq!(
            app.editor_tab_ids_in_order().into_iter().collect::<std::collections::HashSet<_>>(),
            app.editor_runtime_tab_ids()
        );
        assert!(effect.reshape);
        assert!(effect.redraw);
        assert!(effect.update_title);
        assert!(effect.persist_workspace);
    }

    #[test]
    fn opening_table_picker_preserves_the_active_markdown_document() {
        let directory = tempfile::tempdir().expect("table-picker test directory should exist");
        let path = directory.path().join("table-picker.md");
        std::fs::write(&path, "existing text").expect("table-picker fixture should be writable");
        let mut app = App::new(None);
        let _ = app.open_file(&path).expect("Markdown fixture should open");
        let generation_before = app
            .active_tab_session()
            .expect("Markdown tab should be active")
            .document()
            .generation();

        let effect = app.open_table_picker();

        let tab = app.active_tab_session().expect("opened file should stay active");
        assert_eq!(tab.document().generation(), generation_before);
        assert_eq!(tab.document().full_text(), "existing text");
        if !cfg!(feature = "markdown") {
            assert_eq!(effect, crate::app_effect::AppEffect::NONE);
            assert!(!app.ui_shell.active_overlay_is_modal());
            return;
        }

        assert_eq!(effect, crate::app_effect::AppEffect::REDRAW);
        assert!(app.ui_shell.active_overlay_is_modal());
        assert_eq!(app.ui_shell.keyboard_focus(), crate::ui_shell::KeyboardFocusTarget::Overlay);
        let frame = app
            .ui_shell
            .active_overlay_widget_ref::<ui::modal_frame::ModalFrame>()
            .expect("table picker should be shown in a modal frame");
        assert!(frame.content_as_any().is::<ui::table_picker::TablePickerWidget>());
        let theme = app.editor_runtime.theme().clone();
        let dpi = app.ui_metrics().dpi;
        assert!(matches!(
            app.ui_shell.forward_key(ui::KeyCode::Right, ui::Modifiers::NONE, &theme, dpi),
            Some(ui::WidgetAction::TablePicker(
                ui::table_picker::TablePickerAction::PreviewChanged(Some(
                    ui::table_picker::TableSize { columns: 2, rows: 2 }
                ))
            ))
        ));
        let active_document = app.active_tab_session().expect("Markdown tab should remain active");
        assert_eq!(active_document.document().full_text(), "existing text");
        assert_eq!(active_document.document().generation(), generation_before);
    }

    #[test]
    #[cfg(feature = "markdown")]
    fn opening_table_picker_is_rejected_for_read_only_markdown_editor() {
        let mut app = app_with_markdown_editor("ordinary paragraph");
        app.active_runtime_mut()
            .expect("Markdown runtime should be active")
            .set_editing_access(appkit_shell::tab_runtime::DocumentEditingAccess::ReadOnly);
        let source_before =
            app.active_tab_session().expect("Markdown tab should be active").document().full_text();
        let generation_before = app
            .active_tab_session()
            .expect("Markdown tab should be active")
            .document()
            .generation();

        let effect = app.open_table_picker();

        assert_eq!(effect, crate::app_effect::AppEffect::NONE);
        assert!(!app.ui_shell.active_overlay_is_modal());
        let active = app.active_tab_session().expect("Markdown tab should remain active");
        assert_eq!(active.document().full_text(), source_before);
        assert_eq!(active.document().generation(), generation_before);
    }

    #[test]
    #[cfg(feature = "markdown")]
    fn opening_table_picker_is_rejected_for_nonempty_selection() {
        let source = "keep selected text";
        let mut app = app_with_markdown_editor(source);
        let selection_start = source.find("selected").expect("fixture has selected text");
        let selection_end = selection_start + "selected".len();
        {
            let mut tab = app.active_tab_session_mut().expect("Markdown tab should be active");
            tab.document_mut().cursor_move_to_offset(selection_end);
            tab.document_mut().cursor_mut().selection_anchor = Some(selection_start);
        }
        let generation_before = app
            .active_tab_session()
            .expect("Markdown tab should be active")
            .document()
            .generation();

        let effect = app.open_table_picker();

        assert_eq!(effect, crate::app_effect::AppEffect::NONE);
        assert!(!app.ui_shell.active_overlay_is_modal());
        let active = app.active_tab_session().expect("Markdown tab should remain active");
        assert_eq!(active.document().full_text(), source);
        assert_eq!(active.document().selection_range(), Some((selection_start, selection_end)));
        assert_eq!(active.document().generation(), generation_before);
    }

    #[test]
    #[cfg(feature = "markdown")]
    fn opening_table_picker_is_rejected_at_unsupported_code_block_position() {
        let source = "```text\ninside code\n```";
        let mut app = app_with_markdown_editor(source);
        let cursor = source.find("inside").expect("fixture has code-block content") + 2;
        app.active_tab_session_mut()
            .expect("Markdown tab should be active")
            .document_mut()
            .cursor_move_to_offset(cursor);
        let generation_before = app
            .active_tab_session()
            .expect("Markdown tab should be active")
            .document()
            .generation();

        let effect = app.open_table_picker();

        assert_eq!(effect, crate::app_effect::AppEffect::NONE);
        assert!(!app.ui_shell.active_overlay_is_modal());
        let active = app.active_tab_session().expect("Markdown tab should remain active");
        assert_eq!(active.document().full_text(), source);
        assert_eq!(active.document().cursor_offset().0, cursor);
        assert_eq!(active.document().generation(), generation_before);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document_fixture::DocumentFixture;
    use appkit_shell::canvas_viewport::CanvasViewportAction;

    struct CanvasCommandPlugin;

    impl ui::plugin::ViewPlugin for CanvasCommandPlugin {
        fn name(&self) -> &str {
            "canvas_command"
        }

        fn mode(&self) -> ui::plugin::PluginMode {
            ui::plugin::PluginMode::Canvas
        }

        fn render(
            &mut self,
            _doc: &dyn textora_core::document::DocView,
            _bounds: ui::core::geom::Rect,
            _theme: &ui::Theme,
            _shaper: &mut shaping::Shaper,
            _dpi_scale: f32,
        ) -> ui::core::paint::DrawList {
            ui::core::paint::DrawList::new()
        }
    }

    impl ui::plugin::ViewPluginCapabilities for CanvasCommandPlugin {}

    fn app_with_prepared_canvas_viewport() -> App {
        let mut app = App::new(None);
        let document = DocumentFixture::new(vec!["canvas".to_string()], 80, 10.0);
        app.push_entry_for_test(document, Box::new(CanvasCommandPlugin));
        app.switch_workspace_for_test(0);

        let tab = app.active_tab_session_mut().expect("test canvas tab must be active");
        let snapshot = tab.runtime.canvas_viewport.prepare(
            ui::plugin::CanvasContentMetrics {
                content_bounds: ui::core::geom::Rect::new(0.0, 0.0, 5_000.0, 5_000.0),
                focus_anchor: None,
            },
            ui::core::geom::Rect::new(0.0, 0.0, 1_000.0, 800.0),
            ui::canvas::CanvasViewportConfig::for_dpi(1.0),
        );
        assert!(snapshot.is_some(), "test canvas viewport must prepare a snapshot");
        app
    }

    #[test]
    fn canvas_zoom_reset_restores_view_without_changing_global_font_size() {
        let mut app = app_with_prepared_canvas_viewport();
        let initial = app
            .active_tab_session()
            .expect("test canvas tab must be active")
            .runtime
            .canvas_viewport
            .snapshot()
            .expect("prepared canvas viewport must retain a snapshot");
        let font_size_before = app.editor_runtime.settings().font_size;
        let _ = app.apply_canvas_viewport_action(CanvasViewportAction::ZoomBy {
            factor: 1.25,
            screen_anchor: ui::canvas::CanvasPoint::new(500.0, 400.0),
        });

        assert_eq!(app.reset_canvas_view_or_font_size(), AppEffect::REDRAW);

        let reset = app
            .active_tab_session()
            .expect("test canvas tab must be active")
            .runtime
            .canvas_viewport
            .snapshot()
            .expect("prepared canvas viewport must retain a snapshot");
        assert_eq!(reset, initial);
        assert_eq!(app.editor_runtime.settings().font_size, font_size_before);
    }

    #[test]
    fn non_canvas_zoom_reset_keeps_global_font_size_semantics() {
        let mut app = App::new(None);
        app.editor_runtime.edit_settings(|settings| settings.font_size = 20.0);

        let effect = app.reset_canvas_view_or_font_size();

        assert!(effect.reshape);
        assert_eq!(app.editor_runtime.settings().font_size, 15.0);
    }

    #[test]
    fn save_dialog_default_name_uses_typed_suggestion() {
        assert_eq!(save_dialog_default_name(Some("未命名.mmap.md".to_owned())), "未命名.mmap.md");
    }

    #[test]
    fn save_dialog_default_name_falls_back_when_title_is_absent() {
        assert_eq!(save_dialog_default_name(None), "未命名.txt");
    }
}
