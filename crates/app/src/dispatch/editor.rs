use crate::app::App;
use crate::app_effect::AppEffect;
use crate::menu_handler::EditorShortcut;
use crate::ui_shell::KeyboardFocusTarget;
use appkit_core::edit_command::EditCommand;
use appkit_shell::editor_runtime::{EditorNotification, EditorOutcome};
use appkit_shell::{DocumentClipboard, SystemClipboard};
use winit::event_loop::ActiveEventLoop;

/// Caret-moving commands that must split any ongoing undo coalescing run.
/// Includes selection extension and SelectAll:
/// anything that repositions the caret without editing text. Editing commands
/// never reach this predicate: they are handled earlier by the transactional
/// edit path.
fn is_cursor_navigation_command(cmd: &EditCommand) -> bool {
    matches!(
        cmd,
        EditCommand::MoveLeft
            | EditCommand::MoveRight
            | EditCommand::MoveUp
            | EditCommand::MoveDown
            | EditCommand::MoveWordLeft
            | EditCommand::MoveWordRight
            | EditCommand::MoveToLineStart
            | EditCommand::MoveToLineEnd
            | EditCommand::MoveToDocStart
            | EditCommand::MoveToDocEnd
            | EditCommand::PageUp
            | EditCommand::PageDown
            | EditCommand::ExtendLeft
            | EditCommand::ExtendRight
            | EditCommand::ExtendUp
            | EditCommand::ExtendDown
            | EditCommand::ExtendWordLeft
            | EditCommand::ExtendWordRight
            | EditCommand::ExtendToLineStart
            | EditCommand::ExtendToLineEnd
            | EditCommand::ExtendToDocStart
            | EditCommand::ExtendToDocEnd
            | EditCommand::SelectAll
    )
}

/// Visual-navigation commands are routed to the WYSIWYG plugin so it can
/// resolve the target from its own layout. Text-editing commands never reach
/// this predicate: they are handled earlier by the transactional edit path.
fn is_wysiwyg_navigation_command(cmd: &EditCommand) -> bool {
    matches!(
        cmd,
        EditCommand::MoveLeft
            | EditCommand::MoveRight
            | EditCommand::MoveUp
            | EditCommand::MoveDown
            | EditCommand::MoveToLineStart
            | EditCommand::MoveToLineEnd
            | EditCommand::MoveToDocStart
            | EditCommand::MoveToDocEnd
            | EditCommand::ExtendLeft
            | EditCommand::ExtendRight
            | EditCommand::ExtendUp
            | EditCommand::ExtendDown
            | EditCommand::ExtendToLineStart
            | EditCommand::ExtendToLineEnd
            | EditCommand::ExtendToDocStart
            | EditCommand::ExtendToDocEnd
            | EditCommand::PageUp
            | EditCommand::PageDown
    )
}

fn search_panel_receives_edit_commands(
    search_panel_visible: bool,
    keyboard_focus: KeyboardFocusTarget,
) -> bool {
    search_panel_visible
        && keyboard_focus == KeyboardFocusTarget::Widget(ui::core::widget::ids::SEARCH_BAR)
}

impl App {
    fn toggle_active_toc(&mut self) -> bool {
        if !self.active_handles_own_rendering() {
            return false;
        }
        let Some(mut tab) = self.active_tab_session_mut() else {
            return false;
        };
        tab.toggle_toc_visible();
        self.ui_shell.mark_dock_dirty();
        true
    }
}

fn apply_editor_dirty_notifications(
    app: &App,
    notifications: &[EditorNotification],
    fallback_dirty: bool,
) {
    let dirty = notifications
        .iter()
        .find_map(|notification| match notification {
            EditorNotification::DirtyChanged { dirty, .. } => Some(*dirty),
            _ => None,
        })
        .unwrap_or(fallback_dirty);
    app.update_document_edited(dirty);
}

impl App {
    pub(crate) fn dispatch_semantic_edit(
        &mut self,
        command: ui::plugin::SemanticEditCommand,
    ) -> AppEffect {
        self.editor_runtime.set_preferred_x(None);
        self.sync_plugin_state();

        let (_result, outcome) = self.editor_runtime.execute_semantic_edit(command);
        let current_dirty = self.active_tab_session().is_some_and(|tab| tab.document().dirty);
        apply_editor_dirty_notifications(self, &outcome.notifications, current_dirty);
        self.sync_plugin_state();

        outcome.shell_effect
    }

    fn dispatch_keyboard_tab_switch(&mut self, command: EditorShortcut) -> AppEffect {
        let index = match command {
            EditorShortcut::NextTab if !self.editor_is_empty() => {
                (self.active_editor_index().unwrap_or(0) + 1) % self.editor_tab_count()
            }
            EditorShortcut::PrevTab if !self.editor_is_empty() => {
                if self.active_editor_index().unwrap_or(0) == 0 {
                    self.editor_tab_count() - 1
                } else {
                    self.active_editor_index().unwrap_or(0) - 1
                }
            }
            EditorShortcut::SwitchTab(index) => index,
            _ => return AppEffect::NONE,
        };
        if let Some(id) = self.editor_tab_id_at(index) {
            self.dispatch_tab_switch(id)
        } else {
            AppEffect::NONE
        }
    }

    /// Splits the active document's undo coalescing run when `cmd` is a
    /// user-driven caret move, so typing after navigation starts a fresh undo
    /// entry even if the caret returns to the byte where the last edit ended.
    pub(crate) fn break_edit_merge_for_navigation(&mut self, cmd: &EditCommand) {
        if !is_cursor_navigation_command(cmd) {
            return;
        }
        self.break_active_edit_merge();
    }

    fn break_active_edit_merge(&mut self) {
        if let Some(mut tab) = self.active_tab_session_mut() {
            tab.document_mut().break_edit_merge();
        }
    }

    pub(crate) fn dispatch_edit_command(
        &mut self,
        cmd: EditCommand,
        event_loop: &ActiveEventLoop,
    ) -> AppEffect {
        let mut effect = AppEffect::NONE;

        // ── Markdown preview mode: block editing commands ──
        if !self.active_allows_editing() {
            match cmd {
                EditCommand::PageUp
                | EditCommand::PageDown
                | EditCommand::MoveUp
                | EditCommand::MoveDown
                | EditCommand::MoveLeft
                | EditCommand::MoveRight
                | EditCommand::MoveToLineStart
                | EditCommand::MoveToLineEnd
                | EditCommand::MoveToDocStart
                | EditCommand::MoveToDocEnd
                | EditCommand::Save
                | EditCommand::SaveAs
                | EditCommand::Copy
                | EditCommand::Cut
                | EditCommand::SelectAll
                | EditCommand::ExtendLeft
                | EditCommand::ExtendRight
                | EditCommand::ExtendUp
                | EditCommand::ExtendDown
                | EditCommand::ExtendToLineStart
                | EditCommand::ExtendToLineEnd
                | EditCommand::ExtendToDocStart
                | EditCommand::ExtendToDocEnd => {}
                _ => return effect,
            }
        }

        if !self.active_allows_editing() {
            match cmd {
                EditCommand::Copy | EditCommand::Cut => {
                    if let Some(tab) = self.active_tab_session()
                        && let text = tab.selected_text()
                        && !text.is_empty()
                    {
                        crate::clipboard::copy_to_clipboard(&text);
                    }
                    return effect;
                }
                EditCommand::SelectAll => {
                    if let Some(mut tab) = self.active_tab_session_mut() {
                        tab.select_all_in_plugin();
                        effect = effect.merge(AppEffect::REDRAW);
                    }
                    return effect;
                }
                EditCommand::ExtendLeft => {
                    if let Some(mut tab) = self.active_tab_session_mut() {
                        let cursor = tab.selection_cursor();
                        if let Some((li, cp)) = cursor {
                            let flat_lines = tab.flat_lines();
                            let mut new_li = li;
                            let mut new_cp = cp;
                            if cp > 0 {
                                new_cp -= 1;
                            } else if li > 0 {
                                new_li -= 1;
                                new_cp = flat_lines.get(new_li).map_or(0, |fl| fl.grapheme_count);
                            }
                            tab.set_plugin_selection_cursor(Some((new_li, new_cp)));
                        }
                        effect = effect.merge(AppEffect::REDRAW);
                    }
                    return effect;
                }
                EditCommand::ExtendRight => {
                    if let Some(mut tab) = self.active_tab_session_mut() {
                        if let Some((li, cp)) = tab.selection_cursor() {
                            let flat_lines = tab.flat_lines();
                            let line_len = flat_lines.get(li).map_or(0, |fl| fl.grapheme_count);
                            let total_lines = flat_lines.len();
                            let mut new_li = li;
                            let mut new_cp = cp;
                            if cp < line_len {
                                new_cp += 1;
                            } else if li + 1 < total_lines {
                                new_li += 1;
                                new_cp = 0;
                            }
                            tab.set_plugin_selection_cursor(Some((new_li, new_cp)));
                        }
                        effect = effect.merge(AppEffect::REDRAW);
                    }
                    return effect;
                }
                EditCommand::ExtendToLineStart => {
                    if let Some(mut tab) = self.active_tab_session_mut() {
                        if let Some((li, _cp)) = tab.selection_cursor() {
                            tab.set_plugin_selection_cursor(Some((li, 0)));
                        }
                        effect = effect.merge(AppEffect::REDRAW);
                    }
                    return effect;
                }
                EditCommand::ExtendToLineEnd => {
                    if let Some(mut tab) = self.active_tab_session_mut() {
                        if let Some((li, _cp)) = tab.selection_cursor() {
                            let flat_lines = tab.flat_lines();
                            let grapheme_count =
                                flat_lines.get(li).map_or(0, |fl| fl.grapheme_count);
                            tab.set_plugin_selection_cursor(Some((li, grapheme_count)));
                        }
                        effect = effect.merge(AppEffect::REDRAW);
                    }
                    return effect;
                }
                EditCommand::ExtendToDocStart => {
                    if let Some(mut tab) = self.active_tab_session_mut() {
                        tab.set_plugin_selection_cursor(Some((0, 0)));
                        effect = effect.merge(AppEffect::REDRAW);
                    }
                    return effect;
                }
                EditCommand::ExtendToDocEnd => {
                    if let Some(mut tab) = self.active_tab_session_mut() {
                        let flat_lines = tab.flat_lines();
                        let total = flat_lines.len();
                        if total > 0 {
                            let last_g = flat_lines.last().map_or(0, |fl| fl.grapheme_count);
                            tab.set_plugin_selection_cursor(Some((total - 1, last_g)));
                        }
                        effect = effect.merge(AppEffect::REDRAW);
                    }
                    return effect;
                }
                _ => {}
            }
        }

        if self.active_allows_editing() {
            self.sync_plugin_state();

            if cmd == EditCommand::Copy
                && self.active_plugin_name() == Some(ui::plugin::PLUGIN_MARKDOWN_EDITOR)
            {
                if let Some(tab) = self.active_tab_session() {
                    let text = tab.selected_text();
                    if !text.is_empty() {
                        crate::clipboard::copy_to_clipboard(&text);
                    }
                }
                return effect;
            }

            let mut clipboard = SystemClipboard;
            if let Some(effect) =
                self.dispatch_pre_navigation_edit_command(&cmd, &mut clipboard, Some(event_loop))
            {
                return effect;
            }

            // User-driven caret movement splits the undo coalescing run before
            // the move is routed to source mode, WYSIWYG mode, or paging.
            self.break_edit_merge_for_navigation(&cmd);

            if self.active_handles_own_rendering() && is_wysiwyg_navigation_command(&cmd) {
                return self.dispatch_wysiwyg_navigation(&cmd);
            }
        }

        match &cmd {
            EditCommand::MoveUp => {
                effect = effect.merge(self.move_cursor_visual(-1));
                return effect;
            }
            EditCommand::MoveDown => {
                effect = effect.merge(self.move_cursor_visual(1));
                return effect;
            }
            EditCommand::ExtendUp => {
                effect = effect.merge(self.extend_selection_visual(-1));
                return effect;
            }
            EditCommand::ExtendDown => {
                effect = effect.merge(self.extend_selection_visual(1));
                return effect;
            }
            EditCommand::PageUp => {
                effect = effect.merge(self.page_up());
                return effect;
            }
            EditCommand::PageDown => {
                effect = effect.merge(self.page_down());
                return effect;
            }
            EditCommand::Save => {
                effect = effect.merge(self.save_active_entry(false));
                return effect;
            }
            EditCommand::SaveAs => {
                effect = effect.merge(self.save_active_entry(true));
                return effect;
            }
            _ => {}
        }

        match &cmd {
            EditCommand::InsertChar(ch) => {
                let shell = &self.ui_shell;
                let keyboard_focus = shell.keyboard_focus();
                if let Some(mut tab) = self.active_tab_session_mut()
                    && search_panel_receives_edit_commands(
                        tab.search_state().panel_visible,
                        keyboard_focus,
                    )
                {
                    let search_state = tab.search_state_mut();
                    search_state.query.push_str(ch);
                    search_state.set_cursor_byte_pos(search_state.query.len());
                    tab.cursor_render_state_mut().cursor_blink_instant = std::time::Instant::now();
                    self.perform_search_for_active_doc();
                    effect = effect.merge(AppEffect::REDRAW);
                    return effect;
                }
            }
            EditCommand::Backspace => {
                let shell = &self.ui_shell;
                let keyboard_focus = shell.keyboard_focus();
                if let Some(mut tab) = self.active_tab_session_mut()
                    && search_panel_receives_edit_commands(
                        tab.search_state().panel_visible,
                        keyboard_focus,
                    )
                {
                    let search_state = tab.search_state_mut();
                    search_state.query.pop();
                    search_state.set_cursor_byte_pos(search_state.query.len());
                    tab.cursor_render_state_mut().cursor_blink_instant = std::time::Instant::now();
                    self.perform_search_for_active_doc();
                    effect = effect.merge(AppEffect::REDRAW);
                    return effect;
                }
            }
            EditCommand::InsertNewline => {
                let shell = &self.ui_shell;
                let keyboard_focus = shell.keyboard_focus();
                if let Some(mut tab) = self.active_tab_session_mut()
                    && search_panel_receives_edit_commands(
                        tab.search_state().panel_visible,
                        keyboard_focus,
                    )
                {
                    tab.search_state_mut().panel_visible = false;
                    effect = effect.merge(AppEffect::REDRAW);
                    return effect;
                }
            }
            EditCommand::Tab => {}
            _ => {}
        }

        let ws_effect = self.upgrade_active_editor_preview();
        effect = effect.merge(self.handle_nav_effect(ws_effect));

        let outcome = self.editor_runtime.execute_source_command(&cmd);
        let dirty = self.active_tab_session().is_some_and(|tab| tab.document().dirty);
        apply_editor_dirty_notifications(self, &outcome.notifications, dirty);
        if self.active_allows_editing() {
            self.sync_plugin_state();
            self.ensure_wysiwyg_cursor_visible();
        }
        effect.merge(outcome.shell_effect)
    }

    pub(crate) fn dispatch_editor_shortcut(
        &mut self,
        shortcut: EditorShortcut,
        event_loop: &ActiveEventLoop,
    ) -> AppEffect {
        let mut effect = AppEffect::NONE;
        let allows_editing = self.active_allows_editing();
        if !allows_editing && !shortcut.allowed_in_read_only() {
            return effect;
        }
        if allows_editing {
            self.sync_plugin_state();
            if shortcut.breaks_edit_merge() {
                self.break_active_edit_merge();
            }
        }

        match shortcut {
            EditorShortcut::ToggleSidebarPin => self.toggle_sidebar_pin_from_shortcut(),
            EditorShortcut::ToggleView => effect.merge(self.toggle_editor_view()),
            EditorShortcut::ToggleToc => {
                if self.toggle_active_toc() {
                    effect = effect.merge(AppEffect::REDRAW);
                }
                effect
            }
            EditorShortcut::NextChapter => {
                if let Some(mut tab) = self.active_tab_session_mut() {
                    tab.scroll_to_chapter(ui::plugin::ChapterDirection::Next);
                    effect = effect.merge(AppEffect::REDRAW);
                }
                effect
            }
            EditorShortcut::PrevChapter => {
                if let Some(mut tab) = self.active_tab_session_mut() {
                    tab.scroll_to_chapter(ui::plugin::ChapterDirection::Previous);
                    effect = effect.merge(AppEffect::REDRAW);
                }
                effect
            }
            EditorShortcut::OpenFile => effect.merge(self.open_file_dialog()),
            EditorShortcut::NewTab => effect.merge(self.new_untitled_doc()),
            EditorShortcut::CloseTab => {
                if let Some(id) = self.active_tab_id() {
                    effect = effect.merge(self.try_close_entry_with_prompt(id));
                }
                effect
            }
            EditorShortcut::NextTab | EditorShortcut::PrevTab | EditorShortcut::SwitchTab(_) => {
                self.dispatch_keyboard_tab_switch(shortcut)
            }
            EditorShortcut::NavigateBack => {
                let ws_effect = self.navigate_editor_back();
                effect.merge(self.handle_nav_effect(ws_effect))
            }
            EditorShortcut::NavigateForward => {
                let ws_effect = self.navigate_editor_forward();
                effect.merge(self.handle_nav_effect(ws_effect))
            }
            EditorShortcut::Find => {
                if let Some(mut tab) = self.active_tab_session_mut() {
                    let search_state = tab.search_state_mut();
                    search_state.panel_visible = !search_state.panel_visible;
                    if !search_state.panel_visible {
                        search_state.clear();
                        self.ui_shell.focus_editor();
                    } else {
                        self.ui_shell.focus_widget(ui::core::widget::ids::SEARCH_BAR);
                    }
                    effect = effect.merge(AppEffect::REDRAW);
                }
                effect
            }
            EditorShortcut::FindReplace => {
                if let Some(mut tab) = self.active_tab_session_mut() {
                    let search_state = tab.search_state_mut();
                    search_state.panel_visible = true;
                    if !search_state.replace_mode {
                        search_state.toggle_replace_mode();
                    }
                    search_state.focus_replace = true;
                    self.ui_shell.focus_widget(ui::core::widget::ids::SEARCH_BAR);
                    effect = effect.merge(AppEffect::REDRAW);
                }
                effect
            }
            EditorShortcut::FindNext => {
                if let Some(mut tab) = self.active_tab_session_mut()
                    && tab.search_state().is_active()
                {
                    tab.search_state_mut().next_match();
                    self.scroll_to_active_match();
                    effect = effect.merge(AppEffect::REDRAW);
                }
                effect
            }
            EditorShortcut::FindPrev => {
                if let Some(mut tab) = self.active_tab_session_mut()
                    && tab.search_state().is_active()
                {
                    tab.search_state_mut().prev_match();
                    self.scroll_to_active_match();
                    effect = effect.merge(AppEffect::REDRAW);
                }
                effect
            }
            EditorShortcut::Escape => self.dispatch_editor_escape(event_loop),
        }
    }

    fn dispatch_editor_escape(&mut self, event_loop: &ActiveEventLoop) -> AppEffect {
        if let Some(mut tab) = self.active_tab_session_mut()
            && tab.search_state().panel_visible
        {
            tab.search_state_mut().dismiss_or_clear();
            self.ui_shell.focus_editor();
            return AppEffect::REDRAW;
        }
        if matches!(self.editor_runtime.settings().view_mode, ui::view_mode::ViewMode::Sidebar)
            && let Some(action) = self.ui_shell.sidebar_on_key(ui::sidebar::SidebarKey::Escape)
        {
            return self.handle_sidebar_key_action(action);
        }
        self.quit_app(event_loop);
        AppEffect::NONE
    }

    fn toggle_sidebar_pin_from_shortcut(&mut self) -> AppEffect {
        if !matches!(self.editor_runtime.settings().view_mode, ui::view_mode::ViewMode::Sidebar) {
            return AppEffect::NONE;
        }
        let action = self.ui_shell.sidebar_on_key(ui::sidebar::SidebarKey::TogglePin);
        action.map_or(AppEffect::NONE, |action| self.handle_sidebar_key_action(action))
    }

    pub(crate) fn toggle_editor_view(&mut self) -> AppEffect {
        self.switch_active_plugin();
        let height = self.screen_height();
        let visible_rows = self.visible_rows(height);
        let viewport_height = self.visible_height_lines(height);
        if let Some(mut tab) = self.active_tab_session_mut() {
            tab.resize_presentation(visible_rows, viewport_height);
        }
        if let Some(active_index) = self.active_editor_index() {
            self.init_display_map(active_index);
        }
        if let Some(mut tab) = self.active_tab_session_mut() {
            tab.clear_advance_cache();
        }
        self.editor_runtime.clear_frame_cluster_pool();
        self.sync_plugin_state();
        self.ensure_wysiwyg_cursor_visible();
        AppEffect::REDRAW
    }

    pub(crate) fn dispatch_transactional_edit(
        &mut self,
        intent: ui::plugin::EditIntent,
        _event_loop: Option<&ActiveEventLoop>,
    ) -> AppEffect {
        if self.active_tab_id().is_none() {
            return AppEffect::NONE;
        }
        self.sync_plugin_state();
        let outcome = self.editor_runtime.edit_active_document(intent);
        self.finish_runtime_edit(outcome).merge(AppEffect::REDRAW)
    }

    pub(crate) fn dispatch_ime_commit(&mut self, text: String) -> AppEffect {
        let context = self.editor_input_context();
        if !self.editor_runtime.keyboard_input_allowed(context) {
            return AppEffect::NONE;
        }
        self.sync_plugin_state();
        let outcome = self.editor_runtime.commit_text(context, text);
        self.finish_runtime_edit(outcome)
    }

    pub(crate) fn finish_runtime_edit(&mut self, outcome: EditorOutcome) -> AppEffect {
        self.sync_plugin_state();
        if outcome.shell_effect != AppEffect::NONE {
            self.ensure_wysiwyg_cursor_visible();
        }

        let dirty = self.active_tab_session().is_some_and(|tab| tab.document().dirty);
        apply_editor_dirty_notifications(self, &outcome.notifications, dirty);
        outcome.shell_effect
    }

    fn dispatch_pre_navigation_edit_command(
        &mut self,
        command: &EditCommand,
        clipboard: &mut dyn DocumentClipboard,
        event_loop: Option<&ActiveEventLoop>,
    ) -> Option<AppEffect> {
        if matches!(command, EditCommand::Paste | EditCommand::PastePlainText) {
            return Some(self.dispatch_document_paste(command, clipboard, event_loop));
        }
        let intent = appkit_shell::edit_transaction::edit_intent_for_command(command)?;
        Some(self.dispatch_transactional_edit(intent, event_loop))
    }

    fn dispatch_document_paste(
        &mut self,
        command: &EditCommand,
        clipboard: &mut dyn DocumentClipboard,
        event_loop: Option<&ActiveEventLoop>,
    ) -> AppEffect {
        let request_kind = match command {
            EditCommand::Paste => crate::clipboard::PasteRequestKind::Smart,
            EditCommand::PastePlainText => crate::clipboard::PasteRequestKind::PlainText,
            _ => return AppEffect::NONE,
        };
        if !self.active_allows_editing() {
            return AppEffect::NONE;
        }
        let Some((preference, previous_content_revision)) = self
            .active_tab_session()
            .map(|tab| (tab.paste_preference(), tab.document().content_revision()))
        else {
            return AppEffect::NONE;
        };
        let Some(text) =
            crate::clipboard::prepare_document_paste(clipboard, preference, request_kind)
        else {
            return AppEffect::NONE;
        };

        if let Some(mut tab) = self.active_tab_session_mut() {
            tab.document_mut().break_edit_merge();
        }
        let effect =
            self.dispatch_transactional_edit(ui::plugin::EditIntent::InsertText(text), event_loop);
        if let Some(mut tab) = self.active_tab_session_mut() {
            tab.document_mut().break_edit_merge();
        }
        if self
            .active_tab_session()
            .is_some_and(|tab| tab.document().content_revision() != previous_content_revision)
        {
            effect.merge(AppEffect::RESHAPE)
        } else {
            effect
        }
    }

    #[cfg(test)]
    pub(crate) fn dispatch_document_paste_with_clipboard_for_test(
        &mut self,
        command: &EditCommand,
        clipboard: &mut dyn DocumentClipboard,
    ) -> AppEffect {
        self.dispatch_document_paste(command, clipboard, None)
    }

    #[cfg(test)]
    pub(crate) fn dispatch_pre_navigation_edit_command_with_clipboard_for_test(
        &mut self,
        command: &EditCommand,
        clipboard: &mut dyn DocumentClipboard,
    ) -> Option<AppEffect> {
        self.dispatch_pre_navigation_edit_command(command, clipboard, None)
    }

    #[cfg(test)]
    pub(crate) fn dispatch_transactional_edit_for_test(
        &mut self,
        command: appkit_core::edit_command::EditCommand,
    ) -> AppEffect {
        let intent = appkit_shell::edit_transaction::edit_intent_for_command(&command)
            .expect("Command should resolve to EditIntent");
        self.dispatch_transactional_edit(intent, None)
    }
}

#[cfg(test)]
pub(super) mod command_tests;

#[cfg(test)]
mod edit_tests {

    use super::*;
    use crate::clipboard::TestDocumentClipboard;
    use crate::dispatch::canvas_drag_test_support::{
        app_with_canvas_drag_tabs, cancel_request_count, document_texts, start_canvas_drag,
    };
    use crate::document_fixture::DocumentFixture;
    use appkit_core::edit_command::EditCommand;
    use appkit_shell::edit_transaction::EditOutcome;
    use appkit_shell::editor_commands::edit_requires_reshape;

    fn app_with_text(text: &str) -> App {
        let mut app = App::new(None);
        app.push_entry_for_test(
            DocumentFixture::new(vec![text.into()], 40, 40.0),
            Box::new(crate::plugins::editor::EditorPlugin::new()),
        );
        app.switch_workspace_for_test(0);
        app
    }

    #[cfg(feature = "markdown")]
    fn app_with_read_only_markdown(text: &str) -> App {
        let mut app = App::new(None);
        app.push_entry_for_test(
            DocumentFixture::new(vec![text.into()], 40, 40.0),
            Box::new(textora_markdown::view::MarkdownView::new()),
        );
        app.switch_workspace_for_test(0);
        app
    }

    #[cfg(feature = "markdown")]
    fn app_with_markdown_editor(text: &str) -> App {
        let mut app = App::new(None);
        app.push_entry_for_test(
            DocumentFixture::new(vec![text.into()], 40, 40.0),
            Box::new(textora_markdown::view::MarkdownEditorView::new()),
        );
        app.switch_workspace_for_test(0);
        app
    }

    #[cfg(feature = "markdown")]
    #[test]
    fn toggling_toc_projects_preview_bounds_beyond_the_new_panel_at_each_scale() {
        for dpi in [1.0, 2.0] {
            let mut app = app_with_read_only_markdown("# Heading");
            app.update_scale_factor(dpi);
            let inputs = app.build_shell_inputs();
            let screen = ui::core::Screen::new(app.screen_width(), app.screen_height());
            let mut measure = ui::core::NoopMeasure;
            app.ui_shell.update_frame(screen, app.editor_runtime.theme(), &mut measure, &inputs);
            app.ui_shell.update_frame(screen, app.editor_runtime.theme(), &mut measure, &inputs);
            assert!(!app.ui_shell.dock_is_dirty(), "测试前必须具有可复用的缓存编辑区边界");
            let closed_bounds = app.plugin_render_bounds();
            let toc_right = app.ui_shell.editor_rect().x + app.ui_metrics().toc_width;

            assert!(app.toggle_active_toc());
            let open_bounds = app.plugin_render_bounds();

            assert!(app.ui_shell.dock_is_dirty(), "TOC 改变 Dock 结构后必须废弃缓存边界");
            assert!(
                open_bounds.x >= toc_right,
                "{dpi}x 下正文起点必须位于 TOC 右边：正文 x={}，TOC 右边={toc_right}",
                open_bounds.x
            );
            assert!(open_bounds.x > closed_bounds.x, "打开 TOC 后正文必须右移");

            assert!(app.toggle_active_toc());
            assert_eq!(app.plugin_render_bounds(), closed_bounds, "关闭 TOC 后应恢复原正文边界");
        }
    }

    #[cfg(feature = "markdown")]
    #[test]
    fn switching_to_source_hides_toc_and_restores_it_in_markdown() {
        let test_directory = tempfile::tempdir().expect("temporary Textora profile");
        let mut app = App::new_with_test_home(test_directory.path());
        let markdown_path = test_directory.path().join("headings.md");
        app.push_entry_for_test(
            DocumentFixture::from_external_content(&markdown_path, "# Heading\n\nBody", 40, 40.0),
            Box::new(textora_markdown::view::MarkdownEditorView::new()),
        );
        app.switch_workspace_for_test(0);
        assert!(app.toggle_active_toc());
        let markdown_inputs = app.build_shell_inputs();
        assert!(markdown_inputs.toc_visible);
        assert!(markdown_inputs.toc_thickness > 0.0);

        let _ = app.toggle_editor_view();
        assert!(!app.active_handles_own_rendering());
        let source_inputs = app.build_shell_inputs();
        assert!(!source_inputs.toc_visible, "源码视图不能保留占据正文左侧的目录");
        assert_eq!(source_inputs.toc_thickness, 0.0);
        assert_eq!(app.toc_left_offset(), 0.0);

        let _ = app.toggle_editor_view();
        let restored_inputs = app.build_shell_inputs();
        assert!(restored_inputs.toc_visible);
        assert_eq!(restored_inputs.toc_thickness, markdown_inputs.toc_thickness);
    }

    fn set_active_selection(app: &mut App, anchor: usize, cursor: usize) {
        let mut tab = app.active_tab_session_mut().expect("active tab should exist");
        tab.document_mut().cursor_move_to_offset(cursor);
        tab.document_mut().cursor_mut().selection_anchor = Some(anchor);
    }

    fn active_text(app: &App) -> String {
        app.active_tab_session().expect("active tab should exist").document().full_text()
    }

    fn active_cursor(app: &App) -> usize {
        app.active_tab_session()
            .expect("active tab should exist")
            .document()
            .cursor_offset()
            .to_usize()
    }

    fn active_selection(app: &App) -> Option<(usize, usize)> {
        app.active_tab_session().expect("active tab should exist").document().selection_range()
    }

    fn dispatch_undo(app: &mut App) {
        app.active_tab_session_mut().expect("active tab should exist").document_mut().undo();
    }

    fn dispatch_redo(app: &mut App) {
        app.active_tab_session_mut().expect("active tab should exist").document_mut().redo();
    }

    #[derive(Debug, PartialEq, Eq)]
    struct ActiveDocumentSnapshot {
        text: String,
        cursor: usize,
        selection: Option<(usize, usize)>,
        content_revision: u64,
        dirty: bool,
    }

    fn active_document_snapshot(app: &App) -> ActiveDocumentSnapshot {
        let tab = app.active_tab_session().expect("active tab should exist");
        ActiveDocumentSnapshot {
            text: tab.document().full_text(),
            cursor: tab.document().cursor_offset().to_usize(),
            selection: tab.document().selection_range(),
            content_revision: tab.document().content_revision(),
            dirty: tab.document().dirty,
        }
    }

    fn active_content_revision(app: &App) -> u64 {
        app.active_tab_session().expect("active tab should exist").document().content_revision()
    }

    fn select_all_active_text(app: &mut App) {
        app.active_tab_session_mut().expect("active tab should exist").document_mut().select_all();
    }

    #[test]
    fn paste_is_an_independent_undo_entry_between_typing_runs() {
        let mut app = app_with_text("");

        let _ = app.dispatch_transactional_edit_for_test(EditCommand::InsertText("a".into()));
        let mut clipboard = TestDocumentClipboard::with_plain("b");
        let _ = app
            .dispatch_document_paste_with_clipboard_for_test(&EditCommand::Paste, &mut clipboard);
        let _ = app.dispatch_transactional_edit_for_test(EditCommand::InsertText("c".into()));

        assert_eq!(active_text(&app), "abc");
        dispatch_undo(&mut app);
        assert_eq!(active_text(&app), "ab");
        dispatch_undo(&mut app);
        assert_eq!(active_text(&app), "a");
        dispatch_undo(&mut app);
        assert_eq!(active_text(&app), "");
    }

    #[test]
    fn source_editor_smart_paste_reads_only_plain_text() {
        let mut app = app_with_text("");
        let mut clipboard = TestDocumentClipboard::with_all_formats();

        let _ = app
            .dispatch_document_paste_with_clipboard_for_test(&EditCommand::Paste, &mut clipboard);

        assert_eq!(active_text(&app), "plain\ntext");
        assert_eq!(clipboard.plain_reads, 1);
        assert_eq!(clipboard.snapshot_reads, 0);
    }

    #[cfg(feature = "markdown")]
    #[test]
    fn markdown_leading_spaces_type_and_undo_through_the_editor_transaction_route() {
        let mut app = app_with_markdown_editor("正文");
        for _ in 0..4 {
            let _ = app.dispatch_transactional_edit_for_test(EditCommand::InsertChar(" ".into()));
        }
        let edited = active_text(&app);
        assert_eq!(edited.replace('\u{a0}', " "), "    正文");
        assert_eq!(active_cursor(&app), "\u{a0}".len() * 4);

        let _ = app.dispatch_transactional_edit_for_test(EditCommand::Backspace);
        assert_eq!(active_text(&app).replace('\u{a0}', " "), "   正文");
        dispatch_undo(&mut app);
        assert_eq!(active_text(&app), edited);
        dispatch_redo(&mut app);
        assert_eq!(active_text(&app).replace('\u{a0}', " "), "   正文");
    }

    #[cfg(feature = "markdown")]
    #[test]
    fn markdown_leading_spaces_selection_replacement_undo_restores_original_source() {
        let original = "旧段落";
        let mut app = app_with_markdown_editor(original);
        select_all_active_text(&mut app);
        let _ =
            app.dispatch_transactional_edit_for_test(EditCommand::InsertText("    新段落".into()));
        let edited = active_text(&app);
        assert_eq!(edited.replace('\u{a0}', " "), "    新段落");
        assert_eq!(active_cursor(&app), edited.len());
        dispatch_undo(&mut app);
        assert_eq!(active_text(&app), original);
        dispatch_redo(&mut app);
        assert_eq!(active_text(&app), edited);
    }

    #[test]
    fn source_editor_leading_spaces_remain_ascii() {
        let mut app = app_with_text("正文");
        let _ = app.dispatch_transactional_edit_for_test(EditCommand::InsertText("    ".into()));
        assert_eq!(active_text(&app), "    正文");
    }

    #[cfg(feature = "markdown")]
    #[test]
    fn markdown_editor_smart_paste_respects_html_build_feature() {
        let mut app = app_with_markdown_editor("");
        let mut clipboard =
            TestDocumentClipboard::with_html("<p><strong>rich</strong></p>", "rich");

        let _ = app
            .dispatch_document_paste_with_clipboard_for_test(&EditCommand::Paste, &mut clipboard);

        let expected = if cfg!(feature = "markdown-rich") { "**rich**" } else { "rich" };
        assert_eq!(active_text(&app), expected);
        assert_eq!(clipboard.plain_reads, 0);
        assert_eq!(clipboard.snapshot_reads, 1);
    }

    #[cfg(feature = "markdown")]
    #[test]
    fn production_pre_navigation_route_intercepts_smart_paste() {
        let mut app = app_with_markdown_editor("");
        let mut clipboard =
            TestDocumentClipboard::with_html("<p><strong>rich</strong></p>", "rich");

        let effect = app
            .dispatch_pre_navigation_edit_command_with_clipboard_for_test(
                &EditCommand::Paste,
                &mut clipboard,
            )
            .expect("smart paste must be intercepted before the legacy executor");

        assert!(effect.redraw);
        let expected = if cfg!(feature = "markdown-rich") { "**rich**" } else { "rich" };
        assert_eq!(active_text(&app), expected);
        assert_eq!(clipboard.plain_reads, 0);
        assert_eq!(clipboard.snapshot_reads, 1);
    }

    #[cfg(feature = "markdown")]
    #[test]
    fn markdown_paste_into_empty_paragraph_preserves_rule_and_is_atomic() {
        let pasted = "联盟  三方\n\n2500w业绩";
        for (source, selection, suffix) in [
            ("\n---", None, "\n\n---"),
            (" \n---", Some((0, 1)), "\n\n---"),
            ("\n---", Some((1, 0)), "\n\n---"),
            ("\n\n---", Some((0, 1)), "\n\n\n---"),
            ("\n\n---", Some((2, 0)), "\n\n---"),
            ("原段落\n\n---", Some(("原段落".len(), 0)), "\n\n---"),
        ] {
            for command in [EditCommand::Paste, EditCommand::PastePlainText] {
                let mut app = app_with_markdown_editor(source);
                if let Some((anchor, cursor)) = selection {
                    set_active_selection(&mut app, anchor, cursor);
                }
                let mut clipboard = TestDocumentClipboard::with_plain(pasted);

                let _ =
                    app.dispatch_document_paste_with_clipboard_for_test(&command, &mut clipboard);

                let expected = format!("{pasted}{suffix}");
                assert_eq!(active_text(&app), expected, "{source:?}, {command:?}");
                assert_eq!(active_cursor(&app), pasted.len());
                assert_eq!(active_selection(&app), None);
                dispatch_undo(&mut app);
                assert_eq!(active_text(&app), source);
                dispatch_redo(&mut app);
                assert_eq!(active_text(&app), expected);
                assert_eq!(active_cursor(&app), pasted.len());
            }
        }
    }

    #[test]
    fn production_dispatch_routes_transactions_before_navigation_and_legacy_execution() {
        let source = include_str!("editor.rs");
        let dispatch_source = source
            .split_once("pub(crate) fn dispatch_edit_command(")
            .expect("production dispatch function must exist")
            .1
            .split_once("pub(crate) fn dispatch_transactional_edit(")
            .expect("transaction dispatcher must follow production dispatch")
            .0;
        let route_position = dispatch_source
            .find("self.dispatch_pre_navigation_edit_command(")
            .expect("production dispatch must invoke the injectable pre-navigation route");
        let navigation_position = dispatch_source
            .find("self.break_edit_merge_for_navigation(&cmd);")
            .expect("production dispatch must keep its navigation boundary");
        let legacy_position = dispatch_source
            .find("self.editor_runtime.execute_source_command(")
            .expect("production dispatch must keep its legacy fallback");

        assert!(route_position < navigation_position);
        assert!(route_position < legacy_position);
    }

    #[cfg(feature = "markdown")]
    #[test]
    fn forced_plain_paste_in_markdown_editor_reads_only_plain_text() {
        let mut app = app_with_markdown_editor("");
        let mut clipboard = TestDocumentClipboard::with_all_formats();

        let _ = app.dispatch_document_paste_with_clipboard_for_test(
            &EditCommand::PastePlainText,
            &mut clipboard,
        );

        assert_eq!(active_text(&app), "plain\ntext");
        assert_eq!(clipboard.plain_reads, 1);
        assert_eq!(clipboard.snapshot_reads, 0);
    }

    #[cfg(feature = "markdown")]
    #[test]
    fn production_pre_navigation_route_intercepts_forced_plain_paste() {
        let mut app = app_with_markdown_editor("");
        let mut clipboard = TestDocumentClipboard::with_all_formats();

        let effect = app
            .dispatch_pre_navigation_edit_command_with_clipboard_for_test(
                &EditCommand::PastePlainText,
                &mut clipboard,
            )
            .expect("forced plain paste must be intercepted before the legacy executor");

        assert!(effect.redraw);
        assert_eq!(active_text(&app), "plain\ntext");
        assert_eq!(clipboard.plain_reads, 1);
        assert_eq!(clipboard.snapshot_reads, 0);
    }

    #[test]
    fn production_paste_routes_reshape_same_line_content_changes() {
        for command in [EditCommand::Paste, EditCommand::PastePlainText] {
            let mut app = app_with_text("before");
            let mut clipboard = TestDocumentClipboard::with_plain(" after");

            let effect = app
                .dispatch_pre_navigation_edit_command_with_clipboard_for_test(
                    &command,
                    &mut clipboard,
                )
                .expect("paste must use the production pre-navigation route");

            assert_eq!(active_text(&app), " afterbefore", "{command:?}");
            assert!(effect.reshape, "{command:?}");
        }
    }

    #[test]
    fn production_paste_routes_do_not_reshape_without_content_change() {
        for mut clipboard in [TestDocumentClipboard::empty(), TestDocumentClipboard::with_plain("")]
        {
            let mut app = app_with_text("unchanged");
            let before = active_document_snapshot(&app);

            let effect = app
                .dispatch_pre_navigation_edit_command_with_clipboard_for_test(
                    &EditCommand::Paste,
                    &mut clipboard,
                )
                .expect("paste must use the production pre-navigation route");

            assert_eq!(active_document_snapshot(&app), before);
            assert!(!effect.reshape);
        }
    }

    #[cfg(feature = "markdown")]
    #[test]
    fn read_only_document_paste_does_not_modify_or_request_reshape() {
        let mut app = app_with_read_only_markdown("unchanged");
        let before = active_document_snapshot(&app);
        let mut clipboard = TestDocumentClipboard::with_plain(" changed");

        let effect = app
            .dispatch_document_paste_with_clipboard_for_test(&EditCommand::Paste, &mut clipboard);

        assert_eq!(active_document_snapshot(&app), before);
        assert!(!effect.reshape);
    }

    #[test]
    fn paste_replaces_forward_and_backward_selection_once() {
        for (anchor, cursor) in [(1, 4), (4, 1)] {
            let mut app = app_with_text("hello");
            set_active_selection(&mut app, anchor, cursor);
            let mut clipboard = TestDocumentClipboard::with_plain("X");

            let _ = app.dispatch_document_paste_with_clipboard_for_test(
                &EditCommand::Paste,
                &mut clipboard,
            );

            assert_eq!(active_text(&app), "hXo");
            assert_eq!(active_selection(&app), None);
            assert_eq!(active_cursor(&app), 2);
        }
    }

    #[test]
    fn failed_clipboard_read_preserves_selection_and_cursor() {
        let mut app = app_with_text("hello");
        set_active_selection(&mut app, 1, 4);
        let before = active_document_snapshot(&app);
        let mut clipboard = TestDocumentClipboard::empty();

        let _ = app
            .dispatch_document_paste_with_clipboard_for_test(&EditCommand::Paste, &mut clipboard);

        assert_eq!(active_document_snapshot(&app), before);
        assert_eq!(clipboard.plain_reads, 1);
        assert_eq!(clipboard.snapshot_reads, 0);
    }

    #[cfg(feature = "markdown")]
    #[test]
    fn text_mismatch_falls_back_and_undo_redo_remains_atomic() {
        let mut app = app_with_markdown_editor("old");
        select_all_active_text(&mut app);
        let mut clipboard =
            TestDocumentClipboard::with_html("<p><strong>different</strong></p>", "plain");

        let _ = app
            .dispatch_document_paste_with_clipboard_for_test(&EditCommand::Paste, &mut clipboard);

        assert_eq!(active_text(&app), "plain");
        let revision_after_paste = active_content_revision(&app);
        dispatch_undo(&mut app);
        assert_eq!(active_text(&app), "old");
        dispatch_redo(&mut app);
        assert_eq!(active_text(&app), "plain");
        assert!(active_content_revision(&app) > revision_after_paste);
    }

    fn execute_default_transaction_for_editor_test(
        command: &EditCommand,
        document: &mut DocumentFixture,
    ) -> appkit_shell::edit_transaction::TransactionalEditOutcome {
        let intent = match command {
            EditCommand::InsertChar(text) | EditCommand::InsertText(text) => {
                ui::plugin::EditIntent::InsertText(text.clone())
            }
            EditCommand::InsertNewline => ui::plugin::EditIntent::InsertParagraphBreak,
            EditCommand::Backspace => ui::plugin::EditIntent::DeleteBackward,
            EditCommand::DeleteForward => ui::plugin::EditIntent::DeleteForward,
            _ => panic!("editor transaction test requires a text edit command"),
        };
        let request = appkit_shell::edit_transaction::build_edit_request(&document.model, intent);
        let plan = appkit_shell::edit_transaction::default_edit_plan(&request, &document.model);

        appkit_shell::edit_transaction::execute_edit_plan(plan, &mut document.model)
            .expect("default transaction plan must execute for supported editor test commands")
    }

    #[test]
    fn insert_char_outcome_executed() {
        let mut dv = DocumentFixture::new(vec!["hello".to_string()], 40, 40.0);
        let outcome = execute_default_transaction_for_editor_test(
            &EditCommand::InsertChar("x".into()),
            &mut dv,
        );
        assert!(outcome.edit_outcome.executed, "InsertChar should execute");
    }

    #[test]
    fn wysiwyg_text_edit_clears_vertical_navigation_preferred_x() {
        use crate::dispatch::wysiwyg::semantic_test_support::{
            SemanticPluginState, app_with_semantic_plugin,
        };
        use std::cell::RefCell;
        use std::rc::Rc;

        let state = Rc::new(RefCell::new(SemanticPluginState::default()));
        let mut app = app_with_semantic_plugin("hello", state);
        app.editor_runtime.set_preferred_x(Some(120.0));

        let effect =
            app.dispatch_transactional_edit_for_test(EditCommand::InsertText(String::from("x")));

        assert!(effect.redraw, "text edit should redraw the WYSIWYG editor");
        assert_eq!(
            app.editor_runtime.preferred_x(),
            None,
            "editing must discard the horizontal column captured by earlier vertical movement"
        );
    }

    #[test]
    #[cfg(feature = "markdown")]
    fn markdown_semantic_edit_wraps_the_selection_in_one_transaction() {
        let mut app = App::new(None);
        let mut document = DocumentFixture::new(vec!["hello".to_owned()], 40, 40.0);
        document.cursor_move_to_offset("hello".len());
        document.cursor_mut().selection_anchor = Some(0);
        app.push_entry_for_test(
            document,
            Box::new(textora_markdown::view::MarkdownEditorView::new()),
        );
        app.switch_workspace_for_test(0);

        let effect = app.dispatch_semantic_edit(ui::plugin::SemanticEditCommand::ToggleBold);

        let tab = app.active_tab_session().expect("Markdown tab should remain active");
        assert_eq!(tab.document().full_text(), "**hello**");
        assert!(tab.document().dirty);
        assert!(effect.redraw);
    }

    #[test]
    fn backspace_outcome_executed() {
        let mut dv = DocumentFixture::new(vec!["hello".to_string()], 40, 40.0);
        dv.cursor_move_to_offset(5);
        let outcome = execute_default_transaction_for_editor_test(&EditCommand::Backspace, &mut dv);
        assert!(outcome.edit_outcome.executed, "Backspace should execute");
    }

    #[test]
    fn delete_forward_outcome_executed() {
        let mut dv = DocumentFixture::new(vec!["hello".to_string()], 40, 40.0);
        let outcome =
            execute_default_transaction_for_editor_test(&EditCommand::DeleteForward, &mut dv);
        assert!(outcome.edit_outcome.executed, "DeleteForward should execute");
    }

    #[test]
    fn visible_search_panel_only_receives_edit_commands_when_focused() {
        assert!(!search_panel_receives_edit_commands(true, KeyboardFocusTarget::Editor));
        assert!(search_panel_receives_edit_commands(
            true,
            KeyboardFocusTarget::Widget(ui::core::widget::ids::SEARCH_BAR)
        ));
    }

    #[test]
    fn insert_char_produces_dirty_lines() {
        let mut dv = DocumentFixture::new(vec!["hello".to_string()], 40, 40.0);
        let outcome = execute_default_transaction_for_editor_test(
            &EditCommand::InsertChar("x".into()),
            &mut dv,
        );
        assert!(
            outcome.edit_outcome.dirty_lines.is_some(),
            "InsertChar should produce dirty lines"
        );
    }

    #[test]
    fn same_line_insert_char_only_needs_redraw() {
        let mut dv = DocumentFixture::new(vec!["hello".to_string()], 40, 40.0);
        let outcome = execute_default_transaction_for_editor_test(
            &EditCommand::InsertChar("x".into()),
            &mut dv,
        );

        assert!(!edit_requires_reshape(
            &EditCommand::InsertChar("x".into()),
            &outcome.edit_outcome
        ));
    }

    #[test]
    fn insert_newline_still_needs_reshape() {
        let mut dv = DocumentFixture::new(vec!["hello".to_string()], 40, 40.0);
        let outcome =
            execute_default_transaction_for_editor_test(&EditCommand::InsertNewline, &mut dv);

        assert!(edit_requires_reshape(&EditCommand::InsertNewline, &outcome.edit_outcome));
    }

    #[test]
    fn both_paste_commands_require_reshape_without_line_count_change() {
        let same_line_edit = EditOutcome {
            executed: true,
            dirty_lines: Some(0..1),
            old_line_count: 1,
            new_line_count: 1,
        };

        for command in [EditCommand::Paste, EditCommand::PastePlainText] {
            assert!(edit_requires_reshape(&command, &same_line_edit), "{command:?}");
        }
    }

    #[test]
    fn wysiwyg_navigation_predicate_covers_visual_movement() {
        assert!(is_wysiwyg_navigation_command(&EditCommand::MoveRight));
        assert!(is_wysiwyg_navigation_command(&EditCommand::MoveDown));
        assert!(is_wysiwyg_navigation_command(&EditCommand::PageUp));
        assert!(is_wysiwyg_navigation_command(&EditCommand::ExtendToDocEnd));
    }

    #[test]
    fn wysiwyg_navigation_predicate_rejects_edits_and_word_navigation() {
        assert!(!is_wysiwyg_navigation_command(&EditCommand::MoveWordLeft));
        assert!(!is_wysiwyg_navigation_command(&EditCommand::MoveWordRight));
        assert!(!is_wysiwyg_navigation_command(&EditCommand::InsertNewline));
        assert!(!is_wysiwyg_navigation_command(&EditCommand::Backspace));
        assert!(!is_wysiwyg_navigation_command(&EditCommand::InsertChar("x".into())));
        assert!(!is_wysiwyg_navigation_command(&EditCommand::InsertText("中".into())));
    }

    #[test]
    fn cursor_navigation_predicate_covers_caret_moving_commands() {
        for command in [
            EditCommand::MoveLeft,
            EditCommand::MoveRight,
            EditCommand::MoveUp,
            EditCommand::MoveDown,
            EditCommand::MoveWordLeft,
            EditCommand::MoveWordRight,
            EditCommand::MoveToLineStart,
            EditCommand::MoveToLineEnd,
            EditCommand::MoveToDocStart,
            EditCommand::MoveToDocEnd,
            EditCommand::PageUp,
            EditCommand::PageDown,
            EditCommand::ExtendLeft,
            EditCommand::ExtendRight,
            EditCommand::ExtendUp,
            EditCommand::ExtendDown,
            EditCommand::ExtendWordLeft,
            EditCommand::ExtendWordRight,
            EditCommand::ExtendToLineStart,
            EditCommand::ExtendToLineEnd,
            EditCommand::ExtendToDocStart,
            EditCommand::ExtendToDocEnd,
            EditCommand::SelectAll,
        ] {
            assert!(is_cursor_navigation_command(&command), "{command:?} must break edit merge");
        }
    }

    #[test]
    fn cursor_navigation_predicate_rejects_editing_and_panel_commands() {
        for command in [
            EditCommand::InsertChar("x".into()),
            EditCommand::InsertText("中".into()),
            EditCommand::InsertNewline,
            EditCommand::Backspace,
            EditCommand::DeleteForward,
            EditCommand::Tab,
            EditCommand::Undo,
            EditCommand::Redo,
            EditCommand::Cut,
            EditCommand::Copy,
            EditCommand::Paste,
        ] {
            assert!(
                !is_cursor_navigation_command(&command),
                "{command:?} must not break edit merge"
            );
        }
    }

    #[test]
    fn cursor_navigation_between_typing_splits_undo_entries() {
        use crate::plugins::editor::EditorPlugin;

        let mut app = App::new(None);
        let dv = DocumentFixture::new(vec![String::new()], 40, 40.0);
        app.push_entry_for_test(dv, Box::new(EditorPlugin::new()));
        app.switch_workspace_for_test(0);

        let _ = app.dispatch_transactional_edit_for_test(EditCommand::InsertText("a".into()));
        // The caret leaves and returns to the exact byte where typing ended.
        app.break_edit_merge_for_navigation(&EditCommand::MoveLeft);
        {
            let Some(mut tab) = app.active_tab_session_mut() else {
                panic!("source editor tab should be active");
            };
            tab.document_mut().cursor_move_left();
        }
        app.break_edit_merge_for_navigation(&EditCommand::MoveRight);
        {
            let Some(mut tab) = app.active_tab_session_mut() else {
                panic!("source editor tab should be active");
            };
            tab.document_mut().cursor_move_right();
        }
        let _ = app.dispatch_transactional_edit_for_test(EditCommand::InsertText("b".into()));

        let Some(mut tab) = app.active_tab_session_mut() else {
            panic!("source editor tab should be active");
        };
        assert_eq!(tab.document().full_text(), "ab");
        tab.document_mut().undo();
        assert_eq!(
            tab.document().full_text(),
            "a",
            "first undo must only remove the text typed after navigating"
        );
        tab.document_mut().undo();
        assert_eq!(tab.document().full_text(), "");
    }

    #[test]
    fn keyboard_tab_switch_commands_cancel_started_canvas_drag_once() {
        for command in
            [EditorShortcut::NextTab, EditorShortcut::PrevTab, EditorShortcut::SwitchTab(1)]
        {
            let (mut app, state) = app_with_canvas_drag_tabs();
            start_canvas_drag(&mut app);

            let effect = app.dispatch_keyboard_tab_switch(command);

            assert_eq!(app.active_editor_index(), Some(1));
            assert!(effect.redraw);
            assert_eq!(cancel_request_count(&state.borrow()), 1);
            assert_eq!(document_texts(&app), ["abc", "def"]);

            let _ = app.dispatch_keyboard_tab_switch(command);

            assert_eq!(cancel_request_count(&state.borrow()), 1);
        }
    }

    #[test]
    fn keyboard_tab_switch_is_noop_without_an_active_tab() {
        let mut app = App::new(None);

        assert_eq!(app.dispatch_keyboard_tab_switch(EditorShortcut::NextTab), AppEffect::NONE);
        assert_eq!(app.dispatch_keyboard_tab_switch(EditorShortcut::PrevTab), AppEffect::NONE);
    }

    #[cfg(feature = "markdown")]
    #[test]
    fn editing_boundary_audit_undo_redo_restores_exact_source_and_cursor() {
        for newline in ["\n", "\r\n"] {
            for before in ["前段", "---", "```\ncode\n```", "# 标题", "> 引用", "- 条目"] {
                for after in ["后段", "---", "```\ncode\n```"] {
                    let before = before.replace('\n', newline);
                    let source =
                        format!("{before}{}{}", newline.repeat(3), after.replace('\n', newline));
                    for cursor in [before.len(), source.len() - after.replace('\n', newline).len()]
                    {
                        for command in [
                            EditCommand::InsertNewline,
                            EditCommand::Backspace,
                            EditCommand::InsertText("新".into()),
                        ] {
                            let mut app = app_with_editing_audit_document(&source);
                            app.active_tab_session_mut()
                                .expect("audit tab must exist")
                                .document_mut()
                                .cursor_move_to_offset(cursor);
                            assert_editing_audit_history(&mut app, command);
                        }
                    }
                }
            }
        }
    }

    #[cfg(feature = "markdown")]
    #[test]
    fn editing_boundary_audit_undo_redo_restores_selections_and_clears_redo_branch() {
        let mut checked = 0;
        for newline in ["\n", "\r\n"] {
            for before in ["前👩🏽‍💻", "---", "```rust\n# literal\n```"] {
                for after in ["后e\u{301}", "---", "~~~\ncode\n~~~"] {
                    let before = before.replace('\n', newline);
                    let source =
                        format!("{before}{}{}", newline.repeat(3), after.replace('\n', newline));
                    for (start, end) in
                        [(0, source.len()), (0, before.len()), (before.len(), source.len())]
                    {
                        for (anchor, cursor) in [(start, end), (end, start)] {
                            for command in [
                                EditCommand::Backspace,
                                EditCommand::DeleteForward,
                                EditCommand::InsertNewline,
                                EditCommand::InsertText("新\n\n---\n\n```\n文\n```".into()),
                            ] {
                                let mut app = app_with_editing_audit_document(&source);
                                set_active_selection(&mut app, anchor, cursor);
                                let before = (
                                    active_text(&app),
                                    active_cursor(&app),
                                    active_selection(&app),
                                );
                                let _ = app.dispatch_transactional_edit_for_test(command);
                                let after = (
                                    active_text(&app),
                                    active_cursor(&app),
                                    active_selection(&app),
                                );
                                dispatch_undo(&mut app);
                                assert_eq!(
                                    (
                                        active_text(&app),
                                        active_cursor(&app),
                                        active_selection(&app)
                                    ),
                                    before
                                );
                                dispatch_redo(&mut app);
                                assert_eq!(
                                    (
                                        active_text(&app),
                                        active_cursor(&app),
                                        active_selection(&app)
                                    ),
                                    after
                                );
                                dispatch_undo(&mut app);
                                let _ = app.dispatch_transactional_edit_for_test(
                                    EditCommand::InsertText("分支".into()),
                                );
                                let branch = (active_text(&app), active_cursor(&app));
                                dispatch_redo(&mut app);
                                assert_eq!(
                                    (active_text(&app), active_cursor(&app)),
                                    branch,
                                    "new edit must invalidate redo"
                                );
                                checked += 1;
                            }
                        }
                    }
                }
            }
        }
        println!("checked {checked} selection/history branches");
    }

    #[cfg(feature = "markdown")]
    #[test]
    fn editing_boundary_audit_undo_redo_consumed_keys_do_not_add_history() {
        for newline in ["\n", "\r\n"] {
            let source = format!("---{newline}after");
            let mut app = app_with_editing_audit_document(&source);
            app.active_tab_session_mut()
                .expect("audit document exists")
                .document_mut()
                .cursor_move_to_offset(source.len());
            let _ = app.dispatch_transactional_edit_for_test(EditCommand::InsertText("新".into()));
            app.active_tab_session_mut()
                .expect("audit document exists")
                .document_mut()
                .cursor_move_to_offset("---".len());
            for _ in 0..3 {
                let _ = app.dispatch_transactional_edit_for_test(EditCommand::DeleteForward);
            }
            assert_eq!(active_text(&app), format!("{source}新"));
            dispatch_undo(&mut app);
            assert_eq!((active_text(&app), active_cursor(&app)), (source.clone(), source.len()));
            dispatch_redo(&mut app);
            assert_eq!(active_text(&app), format!("{source}新"));
        }
    }

    #[cfg(feature = "markdown")]
    fn assert_editing_audit_history(app: &mut App, command: EditCommand) {
        let before = (active_text(app), active_cursor(app));
        let _ = app.dispatch_transactional_edit_for_test(command);
        let after = (active_text(app), active_cursor(app));
        if before == after {
            return;
        }
        dispatch_undo(app);
        assert_eq!(
            (active_text(app), active_cursor(app)),
            before,
            "Undo must restore the exact source and cursor"
        );
        dispatch_redo(app);
        assert_eq!(
            (active_text(app), active_cursor(app)),
            after,
            "Redo must restore the exact edited state"
        );
    }

    #[cfg(feature = "markdown")]
    fn app_with_editing_audit_document(source: &str) -> App {
        let directory = tempfile::tempdir().expect("loaded editing audit uses disposable files");
        let path = directory.path().join("audit.md");
        std::fs::write(&path, source)
            .expect("editing audit source must write without normalization");
        let mut document = DocumentFixture::from_file(&path, 40, 40.0)
            .expect("editing audit must use production loading");
        document.file_path = None;
        assert_eq!(document.full_text(), source);
        let mut app = App::new(None);
        app.push_entry_for_test(
            document,
            Box::new(textora_markdown::view::MarkdownEditorView::new()),
        );
        app.switch_workspace_for_test(0);
        app
    }

    #[test]
    fn editing_boundary_audit_file_open_save_preserves_source_bytes() {
        let directory =
            tempfile::tempdir().expect("file audit requires an isolated temporary directory");
        for newline in ["\n", "\r\n", "\r"] {
            for source in
                ["", "---\nafter", "before\n\n---", "```rust\ncode\n```\n\nafter", "中\n👨‍👩‍👧\n"]
            {
                for bom in ["", "\u{feff}"] {
                    let source = format!("{bom}{}", source.replace('\n', newline));
                    let path = directory.path().join("editing-audit.md");
                    std::fs::write(&path, &source).expect("audit fixture must be written");
                    let mut document = DocumentFixture::from_file(&path, 40, 40.0)
                        .expect("audit fixture must load");
                    document.save().expect("saving the disposable audit fixture must succeed");
                    assert_eq!(
                        std::fs::read(&path).expect("saved fixture must be readable"),
                        source.as_bytes(),
                        "loading and saving must preserve the exact original source bytes"
                    );
                    document.save().expect("repeated saves must succeed");
                    let mut reloaded = DocumentFixture::from_file(&path, 40, 40.0)
                        .expect("saved fixture must reload");
                    reloaded.save().expect("reloaded fixture must save");
                    assert_eq!(
                        std::fs::read(&path).expect("fixture remains readable"),
                        source.as_bytes()
                    );
                }
            }
        }
    }
}
