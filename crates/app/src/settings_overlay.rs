use crate::app::App;
use crate::app::SettingsPersistenceState;
use crate::app_effect::AppEffect;

const SETTINGS_OVERLAY_PREFERRED_WIDTH_LOGICAL: f32 = 720.0;
const SETTINGS_OVERLAY_PREFERRED_HEIGHT_LOGICAL: f32 = 560.0;
const SETTINGS_OVERLAY_MIN_MARGIN_LOGICAL: f32 = 24.0;
const SETTINGS_OVERLAY_MAX_WIDTH_RATIO: f32 = 0.92;
const SETTINGS_OVERLAY_MAX_HEIGHT_RATIO: f32 = 0.90;

fn settings_overlay_layout() -> ui::OverlayLayout {
    ui::OverlayLayout::CenteredWithinBounds {
        preferred_size: (
            SETTINGS_OVERLAY_PREFERRED_WIDTH_LOGICAL,
            SETTINGS_OVERLAY_PREFERRED_HEIGHT_LOGICAL,
        ),
        min_margin: SETTINGS_OVERLAY_MIN_MARGIN_LOGICAL,
        max_width_ratio: SETTINGS_OVERLAY_MAX_WIDTH_RATIO,
        max_height_ratio: SETTINGS_OVERLAY_MAX_HEIGHT_RATIO,
    }
}

impl SettingsPersistenceState {
    pub(crate) fn to_view(&self) -> ui::settings_view::SettingsPersistenceView {
        match self {
            Self::Saved => ui::settings_view::SettingsPersistenceView::Saved,
            Self::SaveFailed { message } => {
                ui::settings_view::SettingsPersistenceView::SaveFailed { message: message.clone() }
            }
        }
    }
}

impl App {
    pub(crate) fn settings_view_input(&self) -> ui::settings_view::SettingsViewInput {
        let settings = self.editor_runtime.settings();
        ui::settings_view::SettingsViewInput {
            theme_mode: settings.theme_mode,
            font_family: settings.font_family.clone(),
            font_size: settings.font_size,
            line_height_ratio: settings.line_height_ratio,
            word_wrap: settings.word_wrap,
            markdown_first_line_indent: settings.markdown_first_line_indent,
            text_spacing_mode: settings.text_spacing_mode,
            show_line_numbers: settings.show_line_numbers,
            tab_width: settings.tab_width,
            view_mode: settings.view_mode,
            show_status_bar: settings.show_status_bar,
            persistence: self.settings_ui.persistence().to_view(),
        }
    }

    pub(crate) fn open_settings_overlay(&mut self) -> AppEffect {
        let frame = ui::modal_frame::ModalFrame::settings(self.settings_widget());
        self.ui_shell.clear_overlays();
        self.ui_shell.push_overlay_with_policy(
            Box::new(frame),
            settings_overlay_layout(),
            ui::OverlayInputPolicy::Modal,
            ui::DismissPolicy::EscapeBackdropOrExplicit,
        );
        AppEffect::REDRAW
    }

    fn settings_widget(&mut self) -> Box<dyn ui::core::Widget> {
        let input = self.settings_view_input();
        #[cfg(feature = "sync")]
        if self.product.edition() == crate::Edition::Standard {
            let sync_input = self
                .sync_controller_mut()
                .map(|controller| {
                    let notices = controller.drain_notices();
                    crate::sync_view_model::build_sync_settings_input(
                        controller.snapshot(),
                        &notices,
                    )
                })
                .unwrap_or_else(crate::sync_view_model::empty_sync_settings_input);
            return Box::new(crate::textora_settings_overlay::TextoraSettingsOverlay::new(
                input, sync_input,
            ));
        }

        let mut view = ui::settings_view::SettingsView::new(input);
        view.set_markdown_controls_visible(self.product.edition().supports_markdown_views());
        Box::new(view)
    }

    #[cfg(feature = "sync")]
    pub(crate) fn take_pending_sync_settings_action(
        &mut self,
    ) -> Option<crate::sync_settings_types::SyncSettingsAction> {
        self.ui_shell
            .active_overlay_widget_mut::<ui::modal_frame::ModalFrame>()?
            .content_as_any_mut()
            .downcast_mut::<crate::textora_settings_overlay::TextoraSettingsOverlay>()?
            .take_pending_sync_action()
    }

    pub(crate) fn refresh_settings_overlay(&mut self) {
        let input = self.settings_view_input();
        let Some(frame) = self.ui_shell.active_overlay_widget_mut::<ui::modal_frame::ModalFrame>()
        else {
            return;
        };
        let content = frame.content_as_any_mut();
        if let Some(view) = content.downcast_mut::<ui::settings_view::SettingsView>() {
            view.set_input(input);
        } else {
            #[cfg(feature = "sync")]
            if let Some(overlay) =
                content.downcast_mut::<crate::textora_settings_overlay::TextoraSettingsOverlay>()
            {
                overlay.set_settings_input(input);
            }
        }
    }

    #[cfg(feature = "sync")]
    pub(crate) fn refresh_sync_settings_overlay(&mut self) {
        let settings_overlay_is_active = self
            .ui_shell
            .active_overlay_widget_mut::<ui::modal_frame::ModalFrame>()
            .is_some_and(|frame| {
                frame
                    .content_as_any_mut()
                    .is::<crate::textora_settings_overlay::TextoraSettingsOverlay>()
            });
        if !settings_overlay_is_active {
            return;
        }

        let Some(sync_input) = self.sync_controller_mut().map(|controller| {
            let notices = controller.drain_notices();
            crate::sync_view_model::build_sync_settings_input(controller.snapshot(), &notices)
        }) else {
            return;
        };

        let Some(frame) = self.ui_shell.active_overlay_widget_mut::<ui::modal_frame::ModalFrame>()
        else {
            return;
        };
        let Some(overlay) = frame
            .content_as_any_mut()
            .downcast_mut::<crate::textora_settings_overlay::TextoraSettingsOverlay>(
        ) else {
            return;
        };
        overlay.set_sync_input(sync_input);
    }

    pub(crate) fn record_settings_persistence_result(&mut self, result: std::io::Result<()>) {
        let failed = result.is_err();
        self.settings_ui.record_persistence(result);
        self.refresh_settings_overlay();
        if failed {
            self.platform.schedule_redraw();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ui::core::paint::DrawCmd;
    use ui::core::{
        AccessibilityRole, Event, EventCtx, KeyCode, Modifiers, MouseButton, Rect, Screen,
        WidgetAction,
    };

    fn open_and_layout_settings(app: &mut App, window_size: (f32, f32), dpi: f32) {
        let _ = app.open_settings_overlay();
        let mut inputs = app.build_shell_inputs();
        inputs.metrics.dpi = dpi;
        app.ui_shell.mark_layout_initialized_for_test();
        app.ui_shell.update_frame(
            Screen::new(window_size.0 * dpi, window_size.1 * dpi),
            &ui::theme::test_theme(),
            &mut ui::core::measure::NoopMeasure,
            &inputs,
        );
    }

    fn assert_panel_surfaces(app: &App, panel: Rect, sidebar_width: f32, dpi: f32) {
        let theme = ui::theme::test_theme();
        let draws = app.ui_shell.paint_chrome(&theme, dpi, None);
        let settings = theme.settings_theme();
        let sidebar = Rect::new(panel.x, panel.y, sidebar_width, panel.h);
        let form = Rect::new(sidebar.right(), panel.y, panel.w - sidebar_width, panel.h);
        for (side, surface) in [(sidebar, settings.sidebar_surface), (form, settings.modal_surface)]
        {
            assert!(draws.cmds.windows(3).any(|commands| matches!(
                commands,
                [DrawCmd::PushClip(clip), DrawCmd::FillRect { rect, color, radius }, DrawCmd::PopClip]
                    if *clip == side && *rect == panel && *color == surface && *radius == 12.0 * dpi
            )));
        }
        assert!(!draws.cmds.iter().any(|command| matches!(
            command,
            DrawCmd::FillRect { rect, color, radius } if *radius == 0.0
                && *color == settings.sidebar_surface && rect.x == panel.x
                && rect.bottom() == panel.bottom()
        )));
    }

    #[test]
    fn settings_overlay_uses_notora_panel_geometry_and_split_surfaces() {
        let home = tempfile::tempdir().expect("settings test needs a temporary home");
        for edition in [crate::Edition::Standard, crate::Edition::Lite] {
            let mut app = App::new_for_edition_with_test_home(home.path(), edition);
            for (window_size, panel, sidebar_width, dpi) in [
                ((1200.0, 800.0), Rect::new(240.0, 120.0, 720.0, 560.0), 152.0, 1.0),
                ((750.0, 600.0), Rect::new(30.0, 30.0, 690.0, 540.0), 152.0, 1.0),
                ((500.0, 400.0), Rect::new(48.0, 48.0, 904.0, 704.0), 208.0, 2.0),
            ] {
                open_and_layout_settings(&mut app, window_size, dpi);
                let tree = app.ui_shell.accessibility_tree("Textora");
                let dialog = &tree.root.children[0];
                assert_eq!(dialog.role, AccessibilityRole::Dialog);
                assert_eq!(dialog.bounds, panel);
                let close = &dialog.children[1];
                assert_eq!(close.role, AccessibilityRole::Button);
                assert_eq!(close.name.as_deref(), Some("关闭设置"));
                assert_eq!(
                    close.bounds,
                    Rect::new(
                        panel.right() - 44.0 * dpi,
                        panel.y + 12.0 * dpi,
                        32.0 * dpi,
                        32.0 * dpi
                    ),
                );
                let appearance = &dialog.children[2];
                assert_eq!(appearance.name.as_deref(), Some("外观"));
                assert_eq!(
                    appearance.bounds,
                    Rect::new(
                        panel.x + 10.0 * dpi,
                        panel.y + 60.0 * dpi,
                        sidebar_width - 20.0 * dpi,
                        34.0 * dpi
                    ),
                );

                assert_panel_surfaces(&app, panel, sidebar_width, dpi);
            }
        }
    }

    #[test]
    fn settings_overlay_supports_notora_dismissal_gestures() {
        let mut app = App::new(None);
        open_and_layout_settings(&mut app, (1200.0, 800.0), 1.0);
        let theme = ui::theme::test_theme();
        let mut context = EventCtx::new(&theme, 1.0);
        let dismiss = WidgetAction::Overlay(ui::OverlayAction::DismissRequested);
        for (event, expected) in [
            (
                Event::MouseDown { px: 250.0, py: 130.0, button: MouseButton::Left },
                WidgetAction::Consumed,
            ),
            (
                Event::MouseDown { px: 200.0, py: 130.0, button: MouseButton::Right },
                WidgetAction::Consumed,
            ),
            (
                Event::MouseDown { px: 200.0, py: 130.0, button: MouseButton::Middle },
                WidgetAction::Consumed,
            ),
            (Event::MouseDown { px: 200.0, py: 130.0, button: MouseButton::Left }, dismiss.clone()),
            (Event::KeyDown(KeyCode::Escape, Modifiers::NONE), dismiss.clone()),
        ] {
            assert_eq!(app.ui_shell.dispatch(&event, &mut context), Some(expected));
        }
        let (px, py) = (932.0, 148.0);
        assert_ne!(
            app.ui_shell
                .dispatch(&Event::MouseDown { px, py, button: MouseButton::Left }, &mut context),
            Some(dismiss.clone()),
        );
        assert_eq!(
            app.ui_shell
                .dispatch(&Event::MouseUp { px, py, button: MouseButton::Left }, &mut context),
            Some(dismiss),
        );
    }

    fn has_direct_sync_controller_field_access(compact_source: &str) -> bool {
        let sync_controller_field = ["self.sync_", "controller"].concat();

        compact_source.match_indices(&sync_controller_field).any(|(index, _)| {
            let suffix = &compact_source[index + sync_controller_field.len()..];
            !suffix.starts_with("()") && !suffix.starts_with("_mut()")
        })
    }

    #[test]
    fn settings_overlay_routes_sync_controller_access_through_app_accessors() {
        let production_source = include_str!("settings_overlay.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("settings overlay production source should precede tests");
        let compact_production_source = production_source.split_whitespace().collect::<String>();

        assert!(
            !has_direct_sync_controller_field_access(&compact_production_source),
            "settings overlay must use App sync-controller accessors"
        );
    }

    #[test]
    fn sync_controller_boundary_rejects_fields_without_rejecting_accessors() {
        let sync_controller_field = ["self.sync_", "controller"].concat();

        assert!(has_direct_sync_controller_field_access(&format!(
            "{sync_controller_field}.as_ref()"
        )));
        assert!(has_direct_sync_controller_field_access(&format!("{sync_controller_field}=None;")));
        assert!(!has_direct_sync_controller_field_access(&format!("{sync_controller_field}()")));
        assert!(!has_direct_sync_controller_field_access(&format!(
            "{sync_controller_field}_mut()"
        )));
    }

    #[test]
    fn settings_overlay_uses_expanded_preferred_height() {
        assert_eq!(
            settings_overlay_layout().resolve(ui::Rect::new(0.0, 0.0, 1200.0, 800.0), 1.0),
            ui::Rect::new(240.0, 120.0, 720.0, 560.0),
        );
    }

    #[test]
    #[cfg(feature = "sync")]
    fn pending_sync_action_requires_an_active_textora_settings_modal() {
        let mut app = App::new(None);
        assert_eq!(app.take_pending_sync_settings_action(), None);

        let generic_settings_input = app.settings_view_input();
        app.ui_shell.push_overlay_with_policy(
            Box::new(ui::modal_frame::ModalFrame::new(
                "设置",
                Box::new(ui::settings_view::SettingsView::new(generic_settings_input)),
            )),
            ui::OverlayLayout::Fixed(ui::Rect::new(0.0, 0.0, 720.0, 560.0)),
            ui::OverlayInputPolicy::Modal,
            ui::DismissPolicy::ExplicitOnly,
        );

        assert_eq!(app.take_pending_sync_settings_action(), None);
    }

    #[test]
    #[cfg(feature = "sync")]
    fn opening_preferences_creates_one_modal_settings_overlay() {
        let mut app = App::new(None);
        let _ = app.open_settings_overlay();
        let _ = app.open_settings_overlay();

        assert_eq!(app.ui_shell.overlays_count(), 1);
        assert!(app.ui_shell.active_overlay_is_modal());
        let frame = app
            .ui_shell
            .active_overlay_widget_mut::<ui::modal_frame::ModalFrame>()
            .expect("settings overlay must use ModalFrame");
        assert!(
            frame
                .content_as_any_mut()
                .downcast_mut::<crate::textora_settings_overlay::TextoraSettingsOverlay>()
                .is_some()
        );
    }

    #[test]
    fn failed_persistence_keeps_runtime_value_and_exposes_retry() {
        let mut app = App::new(None);
        let _ = app.dispatch_settings_view_action(
            ui::settings_view::SettingsViewAction::SetFontSize(20.0),
        );
        app.record_settings_persistence_result(Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "permission denied",
        )));

        assert_eq!(app.editor_runtime.settings().font_size, 20.0);
        assert!(matches!(
            app.settings_ui.persistence(),
            SettingsPersistenceState::SaveFailed { .. }
        ));
        assert!(matches!(
            app.settings_view_input().persistence,
            ui::settings_view::SettingsPersistenceView::SaveFailed { .. }
        ));
    }
}
