use super::toggle::{CheckMark, Toggle, ToggleAppearance};
use crate::core::{AccessibilityRole, PaintCtx, Rect};

pub type Checkbox = Toggle<CheckMark>;

const CHECK_ICON_INSET_LOGICAL: f32 = 5.0;
const CHECK_MARK_POINTS: [[f32; 2]; 3] = [[0.14, 0.52], [0.38, 0.76], [0.84, 0.22]];
const CHECK_MARK_THICKNESS_RATIO: f32 = 0.14;
const SURFACE_HOVER_BLEND: f32 = 0.08;

impl Checkbox {
    fn outline_color(&self, ctx: &PaintCtx) -> [f32; 4] {
        self.outline(ctx, ctx.theme.application_theme().control_border)
    }

    fn surface_color(&self, ctx: &PaintCtx) -> [f32; 4] {
        let theme = ctx.theme.application_theme();
        let base = if self.checked() { theme.accent } else { theme.control_surface };
        self.hover_color(ctx, base, theme.text_primary, SURFACE_HOVER_BLEND)
    }

    fn check_icon_color(&self, ctx: &PaintCtx) -> [f32; 4] {
        self.tint(ctx, ctx.theme.application_theme().on_accent)
    }
}

fn draw_check_mark(ctx: &mut PaintCtx, rect: Rect, color: [f32; 4]) {
    let [start, bend, end] =
        CHECK_MARK_POINTS.map(|[x, y]| [rect.x + rect.w * x, rect.y + rect.h * y]);
    let thickness = rect.w.min(rect.h) * CHECK_MARK_THICKNESS_RATIO;
    let offset = |[x, y]: [f32; 2]| [x + thickness, y - thickness];
    for (start, end) in [(start, bend), (bend, end)] {
        ctx.list.fill_triangle(start, offset(start), end, color);
        ctx.list.fill_triangle(offset(start), offset(end), end, color);
    }
}

impl ToggleAppearance for Checkbox {
    const ROLE: AccessibilityRole = AccessibilityRole::CheckBox;

    fn draw(&self, ctx: &mut PaintCtx, outline_width: f32) {
        let dpi = ctx.dpi;
        let corner_radius = ctx.theme.control_metrics().compact_corner_radius_logical * dpi;
        ctx.list.fill_rounded(self.rect, self.surface_color(ctx), corner_radius);
        ctx.list.stroke_rounded(self.rect, self.outline_color(ctx), corner_radius, outline_width);

        let inset = CHECK_ICON_INSET_LOGICAL * dpi;
        let width = self.rect.w - inset * 2.0;
        let height = self.rect.h - inset * 2.0;
        if self.checked() && width > 0.0 && height > 0.0 {
            let icon = Rect::new(self.rect.x + inset, self.rect.y + inset, width, height);
            draw_check_mark(ctx, icon, self.check_icon_color(ctx));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::widget::{ControlAction, WidgetId};

    #[test]
    fn checked_checkbox_mark_remains_visible_across_themes_and_hover_states() {
        const MINIMUM_MARK_CONTRAST: f32 = 3.0;
        const CONTRAST_LUMINANCE_OFFSET: f32 = 0.05;
        let luminance = |color: [f32; 4]| color[0] * 0.2126 + color[1] * 0.7152 + color[2] * 0.0722;
        for definition in [
            crate::theme::ThemeDefinition::default_light(),
            crate::theme::ThemeDefinition::default_dark(),
        ] {
            let theme = crate::theme::Theme::from_definition(&definition);
            for hovered in [false, true] {
                let mut checkbox = Checkbox::new(WidgetId(91), true);
                checkbox.pointer.hovered = hovered.then_some(());
                let mut draw_list = DrawList::new();
                let context = PaintCtx::new(&mut draw_list, &theme, 1.0);
                let mark_luminance = luminance(checkbox.check_icon_color(&context));
                let surface_luminance = luminance(checkbox.surface_color(&context));
                let contrast = (mark_luminance.max(surface_luminance) + CONTRAST_LUMINANCE_OFFSET)
                    / (mark_luminance.min(surface_luminance) + CONTRAST_LUMINANCE_OFFSET);
                assert!(
                    contrast >= MINIMUM_MARK_CONTRAST,
                    "{} hovered={hovered}: {contrast}",
                    theme.name
                );
            }
        }
    }

    #[test]
    fn checked_checkbox_hover_preserves_mark_and_updates_surface_and_border() {
        for definition in [
            crate::theme::ThemeDefinition::default_light(),
            crate::theme::ThemeDefinition::default_dark(),
        ] {
            let theme = crate::theme::Theme::from_definition(&definition);
            let idle = Checkbox::new(WidgetId(93), true);
            let mut hovered = Checkbox::new(WidgetId(94), true);
            hovered.pointer.hovered = Some(());
            let mut draw_list = DrawList::new();
            let context = PaintCtx::new(&mut draw_list, &theme, 1.0);

            assert_eq!(hovered.check_icon_color(&context), theme.application_theme().on_accent);
            assert_ne!(hovered.surface_color(&context), idle.surface_color(&context));
            assert_ne!(hovered.outline_color(&context), idle.outline_color(&context));
        }
    }

    const CHECKBOX_SIZE_LOGICAL: f32 = 20.0;

    use crate::core::measure::NoopMeasure;
    use crate::core::widget::{LayoutCtx, Modifiers};
    use crate::core::{
        DrawCmd, DrawList, Event, EventCtx, KeyCode, MouseButton, PaintCtx, Rect, Widget,
        WidgetAction,
    };

    fn focused_checkbox(id: WidgetId, checked: bool) -> Checkbox {
        let theme = crate::theme::test_theme();
        let mut measure = NoopMeasure;
        let mut layout_ctx =
            LayoutCtx { ui_measure: None, measure: &mut measure, theme: &theme, dpi: 1.0 };
        let mut checkbox = Checkbox::new(id, checked);
        checkbox.set_rect(
            Rect::new(0.0, 0.0, CHECKBOX_SIZE_LOGICAL, CHECKBOX_SIZE_LOGICAL),
            &mut layout_ctx,
        );
        checkbox.set_keyboard_focus(Some(id));
        checkbox
    }

    fn event_ctx() -> EventCtx<'static> {
        let theme = Box::leak(Box::new(crate::theme::test_theme()));
        EventCtx::new(theme, 1.0)
    }

    fn key_space(checkbox: &mut Checkbox) -> Option<WidgetAction> {
        let mut ctx = event_ctx();
        checkbox.on_event(&Event::KeyDown(KeyCode::Char(' '), Modifiers::NONE), &mut ctx)
    }

    fn mouse_down(checkbox: &mut Checkbox, focused: bool) -> Option<WidgetAction> {
        checkbox.set_keyboard_focus(focused.then_some(checkbox.id));
        let mut ctx = event_ctx();
        checkbox.on_event(
            &Event::MouseDown {
                px: CHECKBOX_SIZE_LOGICAL * 0.5,
                py: CHECKBOX_SIZE_LOGICAL * 0.5,
                button: MouseButton::Left,
            },
            &mut ctx,
        )
    }

    fn mouse_up(checkbox: &mut Checkbox) -> Option<WidgetAction> {
        let mut ctx = event_ctx();
        checkbox.on_event(
            &Event::MouseUp {
                px: CHECKBOX_SIZE_LOGICAL * 0.5,
                py: CHECKBOX_SIZE_LOGICAL * 0.5,
                button: MouseButton::Left,
            },
            &mut ctx,
        )
    }

    fn assert_focus_requested(action: Option<WidgetAction>, id: WidgetId) {
        assert_eq!(action, Some(WidgetAction::Control(ControlAction::FocusRequested { id })));
    }

    fn assert_toggle(action: Option<WidgetAction>, id: WidgetId, checked: bool) {
        assert_eq!(action, Some(WidgetAction::Control(ControlAction::Toggled { id, checked })));
    }

    fn paint_for_test(checkbox: &Checkbox) -> DrawList {
        let theme = crate::theme::test_theme();
        let mut draw_list = DrawList::new();
        let mut paint_ctx = PaintCtx::new(&mut draw_list, &theme, 1.0);
        checkbox.paint(&mut paint_ctx);
        draw_list
    }

    #[test]
    fn accessibility_exposes_checkbox_state_and_toggles_through_typed_action() {
        let id = WidgetId(90);
        let mut checkbox = focused_checkbox(id, false);
        checkbox.set_accessibility_label(Some("显示行号".into()));
        let context = crate::core::AccessibilityContext::new(4.0, 8.0);
        let node = checkbox.accessibility_node(&context).expect("checkbox should expose semantics");

        assert_eq!(node.role, crate::core::AccessibilityRole::CheckBox);
        assert_eq!(node.name.as_deref(), Some("显示行号"));
        assert_eq!(node.bounds, Rect::new(4.0, 8.0, 20.0, 20.0));
        assert!(node.state.focused);
        assert_eq!(node.state.checked, Some(false));
        assert!(node.actions.contains(&crate::core::AccessibilityAction::Toggle));
        assert_eq!(
            checkbox.on_accessibility_action(&crate::core::AccessibilityActionRequest::new(
                node.id,
                crate::core::AccessibilityAction::Toggle,
            )),
            Some(WidgetAction::Control(ControlAction::Toggled { id, checked: true }))
        );
        assert!(checkbox.checked());

        checkbox.set_enabled(false);
        let disabled_node =
            checkbox.accessibility_node(&context).expect("disabled checkbox remains discoverable");
        assert!(disabled_node.state.disabled);
        assert!(disabled_node.actions.is_empty());
    }

    fn is_checkbox_outline(cmd: &DrawCmd) -> bool {
        let corner_radius = crate::theme::ControlMetrics::default().compact_corner_radius_logical;
        matches!(
            cmd,
            DrawCmd::StrokeRect { rect, radius, .. }
                if rect.w == CHECKBOX_SIZE_LOGICAL
                    && rect.h == CHECKBOX_SIZE_LOGICAL
                    && *radius == corner_radius
        )
    }

    #[test]
    fn checkbox_uses_box_visual_and_toggle_action() {
        let mut checkbox = focused_checkbox(WidgetId(21), false);
        assert_toggle(key_space(&mut checkbox), WidgetId(21), true);
        assert!(paint_for_test(&checkbox).cmds.iter().any(is_checkbox_outline));
    }

    #[test]
    fn checkbox_mouse_down_requests_focus_when_not_focused() {
        let mut checkbox = focused_checkbox(WidgetId(22), false);
        assert_focus_requested(mouse_down(&mut checkbox, false), WidgetId(22));
    }

    #[test]
    fn checkbox_mouse_click_toggles_when_press_and_release_hit() {
        let mut checkbox = focused_checkbox(WidgetId(23), false);
        assert_eq!(mouse_down(&mut checkbox, true), Some(WidgetAction::Consumed));
        assert_toggle(mouse_up(&mut checkbox), WidgetId(23), true);
    }

    #[test]
    fn checked_checkbox_paint_emits_check_mark_triangles() {
        let draw_list = paint_for_test(&focused_checkbox(WidgetId(24), true));
        assert!(draw_list.cmds.iter().any(is_checkbox_outline));
        assert!(
            draw_list.cmds.iter().any(|cmd| matches!(cmd, DrawCmd::FillTriangle { .. })),
            "checked checkbox should emit triangle commands for check mark"
        );
    }

    #[test]
    fn checked_checkbox_uses_semantic_icon_and_focus_metrics_across_themes_and_dpi() {
        for theme in [
            crate::theme::Theme::resolve_builtin(
                crate::settings::ThemeMode::Light,
                winit::window::Theme::Light,
            ),
            crate::theme::Theme::resolve_builtin(
                crate::settings::ThemeMode::Dark,
                winit::window::Theme::Dark,
            ),
        ] {
            for dpi in [1.0, 2.0] {
                let metrics = theme.control_metrics();
                let application = theme.application_theme();
                let mut checkbox = Checkbox::new(WidgetId(91), true);
                checkbox.set_keyboard_focus(Some(WidgetId(91)));
                checkbox.rect =
                    Rect::new(0.0, 0.0, CHECKBOX_SIZE_LOGICAL * dpi, CHECKBOX_SIZE_LOGICAL * dpi);

                let mut draw_list = DrawList::new();
                checkbox.paint(&mut PaintCtx::new(&mut draw_list, &theme, dpi));

                let outline = draw_list
                    .cmds
                    .iter()
                    .find_map(|command| match command {
                        DrawCmd::StrokeRect { radius, line_width, .. } => {
                            Some((*radius, *line_width))
                        }
                        _ => None,
                    })
                    .expect("checkbox should paint an outline");
                assert_eq!(outline.0, metrics.compact_corner_radius_logical * dpi);
                assert_eq!(outline.1, metrics.focus_ring_width_logical * dpi);
                assert!(draw_list.cmds.iter().any(|command| matches!(
                    command,
                    DrawCmd::FillTriangle { color, .. } if *color == application.on_accent
                )));
            }
        }
    }

    #[test]
    fn checkbox_external_state_sync_is_silent_and_idempotent() {
        let mut checkbox = focused_checkbox(WidgetId(25), false);

        assert!(!checkbox.checked());
        checkbox.set_checked(true);
        checkbox.set_checked(true);

        assert!(checkbox.checked());
        assert_toggle(key_space(&mut checkbox), WidgetId(25), false);
        checkbox.set_checked(false);
        assert!(!checkbox.checked());
    }

    #[test]
    fn disabled_checkbox_clears_interaction_and_rejects_all_input() {
        let id = WidgetId(26);
        let mut checkbox = focused_checkbox(id, false);
        assert_eq!(mouse_down(&mut checkbox, true), Some(WidgetAction::Consumed));
        checkbox.set_enabled(false);

        assert!(!checkbox.is_enabled());
        assert!(!checkbox.is_focusable());
        assert!(!checkbox.is_capturing());
        assert_eq!(key_space(&mut checkbox), None);
        assert_eq!(mouse_up(&mut checkbox), None);

        let mut ctx = event_ctx();
        assert_eq!(
            checkbox.on_event(
                &Event::MouseMove {
                    px: CHECKBOX_SIZE_LOGICAL * 0.5,
                    py: CHECKBOX_SIZE_LOGICAL * 0.5,
                },
                &mut ctx,
            ),
            None
        );
        assert_eq!(ctx.cursor_hint, None);
    }

    #[test]
    fn checkbox_leave_preserves_press_and_cancel_is_idempotent() {
        let id = WidgetId(27);
        let mut checkbox = focused_checkbox(id, false);
        let mut ctx = event_ctx();

        assert_eq!(
            checkbox.on_event(
                &Event::MouseMove {
                    px: CHECKBOX_SIZE_LOGICAL * 0.5,
                    py: CHECKBOX_SIZE_LOGICAL * 0.5,
                },
                &mut ctx,
            ),
            Some(WidgetAction::Consumed)
        );
        assert_eq!(mouse_down(&mut checkbox, true), Some(WidgetAction::Consumed));
        assert!(checkbox.is_capturing());
        assert_eq!(checkbox.on_event(&Event::PointerLeave, &mut ctx), Some(WidgetAction::Consumed));
        assert!(checkbox.pointer.hovered.is_none());
        assert!(checkbox.is_capturing());

        assert_eq!(
            checkbox.on_event(&Event::InteractionCancel, &mut ctx),
            Some(WidgetAction::Consumed)
        );
        assert!(!checkbox.is_capturing());
        assert!(!checkbox.checked());
        assert_eq!(checkbox.on_event(&Event::InteractionCancel, &mut ctx), None);
        assert_eq!(mouse_up(&mut checkbox), None);
    }
}
