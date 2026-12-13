//! Button Widget — icon + optional text label.
//! Icon and text are both optional; whichever is set gets drawn.

use super::pressable::{PressBehavior, PressMode, Pressable};
use crate::core::interactive::paint_focus_ring;
use crate::core::text_layout::UiTextLayout;
use crate::core::widget::{ControlAction, WidgetId};
use crate::core::{AccessibilityNode, AccessibilityRole, PaintCtx, Rect};
use crate::widgets::icon::draw_icon;
use std::sync::Arc;

mod collection;
mod metrics;
mod style;

pub use collection::ButtonCollection;
pub use metrics::ButtonMetrics;
pub use style::{ButtonStyle, ButtonVisualState};

pub type Button = Pressable<ButtonContent>;

pub struct ButtonContent {
    icon: Option<String>,
    icon_size_logical: f32,
    text: Option<String>,
    style: ButtonStyle,
    selected: bool,
}

impl Button {
    pub fn new(id: WidgetId, style: ButtonStyle) -> Self {
        Self::with_content(
            id,
            ButtonContent {
                icon: None,
                icon_size_logical: crate::constants::BUTTON_SIZE,
                text: None,
                style,
                selected: false,
            },
        )
    }

    pub fn set_icon(&mut self, name: Option<String>) {
        self.content.icon = name;
    }
    pub fn set_text(&mut self, text: Option<String>) {
        self.content.text = text;
    }
    pub fn set_selected(&mut self, selected: bool) {
        self.content.selected = selected;
    }
    pub fn set_active(&mut self, active: bool) {
        self.set_selected(active);
    }
    pub fn set_icon_size(&mut self, size: f32) {
        self.content.icon_size_logical = size;
    }
    pub fn set_style(&mut self, style: ButtonStyle) {
        self.content.style = style;
    }
    pub fn rect(&self) -> Rect {
        self.rect
    }

    fn visual_state(&self) -> ButtonVisualState {
        if !self.is_enabled() {
            ButtonVisualState::Disabled
        } else if self.content.selected {
            ButtonVisualState::Selected
        } else if self.pointer.pressed.is_some() {
            ButtonVisualState::Pressed
        } else if self.pointer.hovered.is_some() {
            ButtonVisualState::Hovered
        } else {
            ButtonVisualState::Normal
        }
    }
}

impl PressBehavior for Button {
    const ROLE: AccessibilityRole = AccessibilityRole::Button;
    const MODE: PressMode = PressMode::Activate;

    fn describe(&self, mut node: AccessibilityNode) -> AccessibilityNode {
        if node.name.is_none() {
            node.name = self.content.text.clone();
        }
        node.with_selected(self.content.selected)
    }

    fn activate(&mut self) -> ControlAction {
        ControlAction::Activated { id: self.id }
    }

    fn render(&self, ctx: &mut PaintCtx) {
        let content = &self.content;
        let dpi = ctx.dpi;
        let corner_radius = content.style.corner_radius_logical * dpi;
        let fg = content.style.paint(ctx, self.rect, self.visual_state());
        let font_size = content.style.font_size_logical * dpi;
        let icon_size = content.icon_size_logical * dpi;
        let pad_x = content.style.pad_x_logical * dpi;
        if self.focused() {
            paint_focus_ring(ctx, self.rect, corner_radius);
        }

        let icon_gap = ButtonMetrics::ICON_GAP * dpi;
        let mut cursor_x = self.rect.x + pad_x;

        if let Some(ref icon_name) = content.icon {
            if content.text.is_none() {
                cursor_x = self.rect.x + (self.rect.w - icon_size) * 0.5;
            }
            let icon_y = self.rect.y + (self.rect.h - icon_size) * 0.5;
            draw_icon(ctx.list, icon_name, cursor_x, icon_y, icon_size, fg);
            cursor_x += icon_size + icon_gap;
        }

        if let Some(ref text) = content.text {
            let baseline = self.rect.y + self.rect.h * 0.5 + font_size * 0.35;
            if let Some(ref mut shaper) = ctx.shaper {
                let layout = UiTextLayout::new(
                    text,
                    font_size,
                    None,
                    shaping::Weight::NORMAL,
                    shaping::Style::Normal,
                    false,
                    shaper,
                );
                if let Some(layout) = layout {
                    let text_x = if content.icon.is_some() {
                        cursor_x
                    } else {
                        self.rect.x + (self.rect.w - layout.shaped.width) * 0.5
                    };
                    ctx.list.text_layout(Arc::new(layout), text_x, baseline, fg);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{Event, EventCtx, MouseButton, Widget, WidgetAction};

    use crate::core::measure::NoopMeasure;
    use crate::core::paint::{DrawCmd, DrawList};
    use crate::core::widget::{ControlAction, KeyCode, LayoutCtx, Modifiers, WidgetId};

    fn test_style() -> ButtonStyle {
        ButtonStyle {
            font_size_logical: 14.0,
            pad_x_logical: 8.0,
            foreground: [0.9, 0.9, 0.9, 1.0],
            selected_foreground: [1.0, 1.0, 1.0, 1.0],
            background: [0.0, 0.0, 0.0, 0.0],
            border: [0.0, 0.0, 0.0, 0.0],
            hover_background: [0.2, 0.2, 0.2, 1.0],
            pressed_background: [0.25, 0.25, 0.25, 1.0],
            selected_background: [0.3, 0.3, 0.3, 1.0],
            disabled_foreground: [0.5, 0.5, 0.5, 1.0],
            disabled_background: [0.0, 0.0, 0.0, 0.0],
            corner_radius_logical: 4.0,
            background_inset_logical: 0.0,
        }
    }

    fn make_button_with_rect(id: WidgetId, rect: Rect) -> Button {
        let theme = crate::theme::test_theme();
        let mut m = NoopMeasure;
        let mut lc = LayoutCtx { ui_measure: None, measure: &mut m, theme: &theme, dpi: 1.0 };
        let mut b = Button::new(id, test_style());
        b.set_rect(rect, &mut lc);
        b
    }

    fn make_button(id: WidgetId) -> Button {
        make_button_with_rect(id, Rect::new(0.0, 0.0, 100.0, 28.0))
    }

    #[test]
    fn buttons_and_toggles_keep_distinct_keyboard_and_release_rules() {
        use crate::widgets::{checkbox::Checkbox, switch::Switch};
        let theme = crate::theme::test_theme();
        let mut measure = NoopMeasure;
        let mut layout =
            LayoutCtx { ui_measure: None, measure: &mut measure, theme: &theme, dpi: 1.0 };
        let id = WidgetId(93);
        let mut button = make_button(id);
        let mut checkbox = Checkbox::new(id, false);
        let mut switch = Switch::new(id, false);
        let controls: [&mut dyn Widget; 3] = [&mut button, &mut checkbox, &mut switch];
        for control in controls {
            let is_button = control.as_any().is::<Button>();
            control.set_rect(Rect::new(0.0, 0.0, 20.0, 20.0), &mut layout);
            control.set_keyboard_focus(Some(id));
            let mut ctx = EventCtx::new(&theme, 1.0);
            let enter = Event::KeyDown(KeyCode::Enter, Modifiers::NONE);
            assert_eq!(
                control.on_event(&enter, &mut ctx),
                is_button.then_some(WidgetAction::Control(ControlAction::Activated { id }))
            );
            let down = Event::MouseDown { px: 10.0, py: 10.0, button: MouseButton::Left };
            let outside = Event::MouseUp { px: 30.0, py: 10.0, button: MouseButton::Left };
            assert_eq!(control.on_event(&down, &mut ctx), Some(WidgetAction::Consumed));
            assert_eq!(ctx.cursor_hint.is_some(), !is_button);
            assert_eq!(
                control.on_event(&outside, &mut ctx),
                is_button.then_some(WidgetAction::Consumed)
            );
            assert!(!control.is_capturing());
        }
        assert!(!checkbox.checked() && !switch.checked());
    }

    fn mouse_down(button: &mut Button, px: f32, py: f32) -> Option<WidgetAction> {
        let theme = crate::theme::test_theme();
        let mut event_ctx = EventCtx::new(&theme, 1.0);
        button.on_event(&Event::MouseDown { px, py, button: MouseButton::Left }, &mut event_ctx)
    }

    fn mouse_up(button: &mut Button, px: f32, py: f32) -> Option<WidgetAction> {
        let theme = crate::theme::test_theme();
        let mut event_ctx = EventCtx::new(&theme, 1.0);
        button.on_event(&Event::MouseUp { px, py, button: MouseButton::Left }, &mut event_ctx)
    }

    #[test]
    fn accessibility_exposes_button_semantics_and_reuses_control_actions() {
        let id = WidgetId(90);
        let mut button = make_button_with_rect(id, Rect::new(5.0, 6.0, 100.0, 28.0));
        button.set_text(Some("保存".into()));
        button.set_selected(true);
        button.set_keyboard_focus(Some(id));
        let context = crate::core::AccessibilityContext::new(10.0, 20.0);
        let node = button.accessibility_node(&context).expect("button should expose semantics");

        assert_eq!(node.id, crate::core::AccessibilityId::from(id));
        assert_eq!(node.role, crate::core::AccessibilityRole::Button);
        assert_eq!(node.name.as_deref(), Some("保存"));
        assert_eq!(node.bounds, Rect::new(15.0, 26.0, 100.0, 28.0));
        assert!(node.state.focused);
        assert_eq!(node.state.selected, Some(true));
        assert!(node.actions.contains(&crate::core::AccessibilityAction::Focus));
        assert!(node.actions.contains(&crate::core::AccessibilityAction::Activate));
        assert_eq!(
            button.on_accessibility_action(&crate::core::AccessibilityActionRequest::new(
                node.id,
                crate::core::AccessibilityAction::Activate,
            )),
            Some(WidgetAction::Control(ControlAction::Activated { id }))
        );

        button.set_enabled(false);
        let disabled_node =
            button.accessibility_node(&context).expect("disabled button remains discoverable");
        assert!(disabled_node.state.disabled);
        assert!(disabled_node.actions.is_empty());
    }

    #[test]
    fn pressing_a_selected_button_preserves_its_contrasting_color_pair() {
        let mut button = make_button(WidgetId(92));
        button.set_selected(true);
        mouse_down(&mut button, 10.0, 10.0);
        assert_eq!(
            button.content.style.background_color(button.visual_state(), 1.0),
            button.content.style.selected_background
        );
        assert_eq!(
            button.content.style.foreground_color(button.visual_state(), 1.0),
            button.content.style.selected_foreground
        );
    }

    #[test]
    fn disabled_button_border_obeys_local_and_global_alpha() {
        let theme = crate::theme::test_theme();
        let style = ButtonStyle::from_theme(&theme);
        let mut button = make_button(WidgetId(90));
        button.set_style(style.clone());
        button.set_enabled(false);
        let mut draw_list = DrawList::new();
        let mut context = PaintCtx::new(&mut draw_list, &theme, 2.0);
        context.global_alpha = 0.5;
        button.paint(&mut context);
        let border = draw_list
            .cmds
            .iter()
            .find_map(|command| match command {
                DrawCmd::StrokeRect { color, .. } => Some(*color),
                _ => None,
            })
            .expect("standard buttons must have an outline");
        assert_eq!(border[3], style.border[3] * 0.45 * 0.5);
    }

    #[test]
    fn disabled_button_does_not_advertise_pointer_interaction() {
        let theme = crate::theme::test_theme();
        let mut button = make_button(WidgetId(91));
        button.set_enabled(false);
        let mut context = EventCtx::new(&theme, 1.0);
        assert_eq!(button.on_event(&Event::MouseMove { px: 10.0, py: 10.0 }, &mut context), None);
        assert_eq!(context.cursor_hint, None);
    }

    #[test]
    fn standard_style_uses_shared_metrics_and_semantic_theme_colors() {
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
            let metrics = theme.control_metrics();
            let application = theme.application_theme();
            let style = ButtonStyle::from_theme(&theme);

            assert_eq!(style.font_size_logical, metrics.font_size_logical);
            assert_eq!(style.pad_x_logical, ButtonMetrics::HORIZONTAL_PADDING);
            assert_eq!(style.corner_radius_logical, metrics.corner_radius_logical);
            assert_eq!(style.background, application.button_surface);
            assert_eq!(style.foreground, application.text_primary);
            assert_eq!(style.hover_background, application.button_hover_surface);
        }
    }

    #[test]
    fn paint_text_only_emits_text() {
        let theme = crate::theme::test_theme();
        let mut b = make_button(WidgetId(1));
        b.set_text(Some("Hello".into()));
        let mut dl = DrawList::new();
        let mut shaper = shaping::Shaper::new().unwrap();
        let mut pc = PaintCtx {
            global_alpha: 1.0,
            list: &mut dl,
            theme: &theme,
            dpi: 1.0,
            shaper: Some(&mut shaper),
        };
        b.paint(&mut pc);
        let text_count = dl.cmds.iter().filter(|c| matches!(c, DrawCmd::TextLayout { .. })).count();
        assert_eq!(text_count, 1);
    }

    #[test]
    fn paint_text_only_centers_text_in_button() {
        let theme = crate::theme::test_theme();
        let button_rect = Rect::new(0.0, 0.0, 100.0, 28.0);
        let mut button = make_button_with_rect(WidgetId(14), button_rect);
        button.set_text(Some("Hello".into()));
        let mut draw_list = DrawList::new();
        let mut shaper = shaping::Shaper::new().unwrap();
        let mut paint_ctx = PaintCtx {
            global_alpha: 1.0,
            list: &mut draw_list,
            theme: &theme,
            dpi: 1.0,
            shaper: Some(&mut shaper),
        };

        button.paint(&mut paint_ctx);

        let DrawCmd::TextLayout { layout, x, .. } = draw_list
            .cmds
            .iter()
            .find(|command| matches!(command, DrawCmd::TextLayout { .. }))
            .expect("text-only button should emit a text layout")
        else {
            unreachable!("text layout was checked above");
        };
        let expected_x = (button_rect.w - layout.shaped.width) * 0.5;
        assert!((x - expected_x).abs() < 0.01, "text x {x} should be {expected_x}");
    }

    #[test]
    fn paint_icon_only_emits_triangle() {
        let theme = crate::theme::test_theme();
        let mut b = make_button_with_rect(WidgetId(2), Rect::new(0.0, 0.0, 32.0, 28.0));
        b.set_icon(Some("plus".into()));
        let mut dl = DrawList::new();
        let mut shaper = shaping::Shaper::new().unwrap();
        let mut pc = PaintCtx {
            global_alpha: 1.0,
            list: &mut dl,
            theme: &theme,
            dpi: 1.0,
            shaper: Some(&mut shaper),
        };
        b.paint(&mut pc);
        let tri_count =
            dl.cmds.iter().filter(|c| matches!(c, DrawCmd::FillTriangle { .. })).count();
        assert!(tri_count > 0, "icon should emit fill triangles");
    }

    #[test]
    fn paint_hover_emits_bg() {
        let theme = crate::theme::test_theme();
        let mut b = make_button(WidgetId(3));
        b.set_text(Some("X".into()));
        // Force hovered state
        let mut ec = EventCtx::new(&theme, 1.0);
        b.on_event(&Event::MouseMove { px: 50.0, py: 14.0 }, &mut ec);
        let mut dl = DrawList::new();
        let mut shaper = shaping::Shaper::new().unwrap();
        let mut pc = PaintCtx {
            global_alpha: 1.0,
            list: &mut dl,
            theme: &theme,
            dpi: 1.0,
            shaper: Some(&mut shaper),
        };
        b.paint(&mut pc);
        let rect_count = dl.cmds.iter().filter(|c| matches!(c, DrawCmd::FillRect { .. })).count();
        assert!(rect_count >= 1, "hover should emit background fill rect");
    }

    #[test]
    fn paint_active_emits_bg() {
        let theme = crate::theme::test_theme();
        let mut b = make_button(WidgetId(4));
        b.set_active(true);
        let mut dl = DrawList::new();
        let mut shaper = shaping::Shaper::new().unwrap();
        let mut pc = PaintCtx {
            global_alpha: 1.0,
            list: &mut dl,
            theme: &theme,
            dpi: 1.0,
            shaper: Some(&mut shaper),
        };
        b.paint(&mut pc);
        let rect_count = dl.cmds.iter().filter(|c| matches!(c, DrawCmd::FillRect { .. })).count();
        assert!(rect_count >= 1, "active should emit background fill rect");
    }

    #[test]
    fn button_activates_only_after_inside_press_and_release() {
        let mut button = make_button(WidgetId(7));

        assert_eq!(
            mouse_down(&mut button, 20.0, 10.0),
            Some(WidgetAction::Control(ControlAction::FocusRequested { id: WidgetId(7) }))
        );
        assert_eq!(
            mouse_up(&mut button, 20.0, 10.0),
            Some(WidgetAction::Control(ControlAction::Activated { id: WidgetId(7) }))
        );
    }

    #[test]
    fn dragging_outside_cancels_button_activation() {
        let mut button = make_button(WidgetId(8));

        mouse_down(&mut button, 20.0, 10.0);
        assert_eq!(mouse_up(&mut button, 200.0, 200.0), Some(WidgetAction::Consumed));
    }

    #[test]
    fn hit_contains() {
        let b = make_button_with_rect(WidgetId(9), Rect::new(10.0, 10.0, 80.0, 20.0));
        assert!(b.hit(50.0, 20.0));
        assert!(!b.hit(5.0, 20.0));
    }

    #[test]
    fn mouse_move_updates_hovered() {
        let theme = crate::theme::test_theme();
        let mut b = make_button(WidgetId(10));
        let mut ec = EventCtx::new(&theme, 1.0);
        let r = b.on_event(&Event::MouseMove { px: 50.0, py: 14.0 }, &mut ec);
        assert!(r.is_some()); // Consumed on hover state change
        assert!(matches!(r.unwrap(), WidgetAction::Consumed));
    }

    #[test]
    fn paint_empty_button_emits_nothing() {
        let theme = crate::theme::test_theme();
        let b = make_button(WidgetId(11));
        // No icon, no text
        let mut dl = DrawList::new();
        let mut shaper = shaping::Shaper::new().unwrap();
        let mut pc = PaintCtx {
            global_alpha: 1.0,
            list: &mut dl,
            theme: &theme,
            dpi: 1.0,
            shaper: Some(&mut shaper),
        };
        b.paint(&mut pc);
        // Empty button with no hover should emit nothing
        assert_eq!(dl.cmds.len(), 0, "Empty button without hover should emit no draw commands");
    }

    #[test]
    fn paint_zero_rect_emits_nothing() {
        let theme = crate::theme::test_theme();
        let mut b = make_button_with_rect(WidgetId(12), Rect::ZERO);
        b.set_text(Some("Hello".into()));
        let mut dl = DrawList::new();
        let mut shaper = shaping::Shaper::new().unwrap();
        let mut pc = PaintCtx {
            global_alpha: 1.0,
            list: &mut dl,
            theme: &theme,
            dpi: 1.0,
            shaper: Some(&mut shaper),
        };
        b.paint(&mut pc);
        // Zero-size rect: bg fill has zero area, text is still emitted
        // This verifies no panic on zero rect
    }

    #[test]
    fn mousedown_right_button_no_action() {
        let theme = crate::theme::test_theme();
        let mut b = make_button(WidgetId(13));
        let mut ec = EventCtx::new(&theme, 1.0);
        b.on_event(&Event::MouseMove { px: 50.0, py: 14.0 }, &mut ec);
        let result = b.on_event(
            &Event::MouseDown { px: 50.0, py: 14.0, button: MouseButton::Right },
            &mut ec,
        );
        assert!(result.is_none(), "Right-click should not trigger button action");
    }

    #[test]
    fn mouseup_event_ignored() {
        let theme = crate::theme::test_theme();
        let mut b = make_button(WidgetId(14));
        let mut ec = EventCtx::new(&theme, 1.0);
        let result =
            b.on_event(&Event::MouseUp { px: 50.0, py: 14.0, button: MouseButton::Left }, &mut ec);
        assert!(result.is_none(), "MouseUp should be ignored");
    }

    #[test]
    fn hover_exit_clears_hovered() {
        let theme = crate::theme::test_theme();
        let mut b = make_button(WidgetId(15));
        let mut ec = EventCtx::new(&theme, 1.0);
        // Enter
        b.on_event(&Event::MouseMove { px: 50.0, py: 14.0 }, &mut ec);
        assert!(b.pointer.hovered.is_some());
        // Exit
        b.on_event(&Event::MouseMove { px: 200.0, py: 200.0 }, &mut ec);
        assert!(b.pointer.hovered.is_none());
    }

    #[test]
    fn inside_press_outside_release_does_not_activate() {
        let mut button = make_button(WidgetId(16));

        assert_eq!(
            mouse_down(&mut button, 50.0, 14.0),
            Some(WidgetAction::Control(ControlAction::FocusRequested { id: WidgetId(16) }))
        );
        assert_eq!(mouse_up(&mut button, 150.0, 140.0), Some(WidgetAction::Consumed));
    }

    #[test]
    fn enabled_button_is_collected_as_focusable() {
        let mut button = make_button(WidgetId(17));
        let mut focusable_ids = Vec::new();

        button.collect_focusable_ids(&mut focusable_ids);
        assert_eq!(focusable_ids, vec![WidgetId(17)]);

        button.set_enabled(false);
        focusable_ids.clear();
        button.collect_focusable_ids(&mut focusable_ids);
        assert!(focusable_ids.is_empty());
    }

    #[test]
    fn button_keyboard_activation_requires_focus() {
        let id = WidgetId(18);
        let mut button = make_button(id);
        let theme = crate::theme::test_theme();
        let mut event_ctx = EventCtx::new(&theme, 1.0);

        for key in [KeyCode::Enter, KeyCode::Char(' ')] {
            assert_eq!(
                button.on_event(&Event::KeyDown(key, Modifiers::NONE), &mut event_ctx),
                None
            );
        }

        button.set_keyboard_focus(Some(id));
        for key in [KeyCode::Enter, KeyCode::Char(' ')] {
            assert_eq!(
                button.on_event(&Event::KeyDown(key, Modifiers::NONE), &mut event_ctx),
                Some(WidgetAction::Control(ControlAction::Activated { id }))
            );
        }
    }

    #[test]
    fn button_mouse_down_requests_focus_and_release_still_activates() {
        let id = WidgetId(19);
        let mut button = make_button(id);

        assert_eq!(
            mouse_down(&mut button, 20.0, 10.0),
            Some(WidgetAction::Control(ControlAction::FocusRequested { id }))
        );
        assert_eq!(
            mouse_up(&mut button, 20.0, 10.0),
            Some(WidgetAction::Control(ControlAction::Activated { id }))
        );
    }

    #[test]
    fn disabling_button_clears_focus_and_pressed_state() {
        let id = WidgetId(20);
        let mut button = make_button(id);
        button.set_keyboard_focus(Some(id));
        assert_eq!(mouse_down(&mut button, 20.0, 10.0), Some(WidgetAction::Consumed));

        button.set_enabled(false);
        assert!(!button.is_capturing());
        button.set_enabled(true);

        let theme = crate::theme::test_theme();
        let mut event_ctx = EventCtx::new(&theme, 1.0);
        assert_eq!(
            button.on_event(&Event::KeyDown(KeyCode::Enter, Modifiers::NONE), &mut event_ctx),
            None
        );
        assert_eq!(mouse_up(&mut button, 20.0, 10.0), None);
    }

    #[test]
    fn button_leave_preserves_press_and_cancel_is_idempotent() {
        let id = WidgetId(22);
        let mut button = make_button(id);
        button.set_keyboard_focus(Some(id));
        let theme = crate::theme::test_theme();
        let mut event_ctx = EventCtx::new(&theme, 1.0);

        assert_eq!(
            button.on_event(&Event::MouseMove { px: 20.0, py: 10.0 }, &mut event_ctx),
            Some(WidgetAction::Consumed)
        );
        assert_eq!(mouse_down(&mut button, 20.0, 10.0), Some(WidgetAction::Consumed));
        assert!(button.is_capturing());
        assert_eq!(
            button.on_event(&Event::PointerLeave, &mut event_ctx),
            Some(WidgetAction::Consumed)
        );
        assert!(button.pointer.hovered.is_none());
        assert!(button.is_capturing());

        assert_eq!(
            button.on_event(&Event::InteractionCancel, &mut event_ctx),
            Some(WidgetAction::Consumed)
        );
        assert!(!button.is_capturing());
        assert_eq!(button.on_event(&Event::InteractionCancel, &mut event_ctx), None);
        assert_eq!(mouse_up(&mut button, 20.0, 10.0), None);
    }

    #[test]
    fn focused_button_paints_theme_focus_ring() {
        let id = WidgetId(21);
        let mut button = make_button(id);
        button.set_keyboard_focus(Some(id));
        let theme = crate::theme::test_theme();
        let focus_ring = theme.application_theme().focus_ring;
        let mut draw_list = DrawList::new();
        let mut paint_ctx = PaintCtx::new(&mut draw_list, &theme, 1.0);

        button.paint(&mut paint_ctx);

        assert!(draw_list.cmds.iter().any(
            |command| matches!(command, DrawCmd::StrokeRect { color, .. } if *color == focus_ring)
        ));
    }
}
