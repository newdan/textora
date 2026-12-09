//! SplitButtonWidget — 主操作与菜单操作分离的通用按钮。

use std::any::Any;

use crate::core::interactive::{ControlPointer, PointerRelease, paint_focus_ring};
use crate::core::widget::{ControlAction, WidgetId};
use crate::core::{
    AccessibilityAction, AccessibilityActionRequest, AccessibilityContext, AccessibilityId,
    AccessibilityNode, AccessibilityRole, Event, EventCtx, KeyCode, LayoutCtx, Modifiers,
    MouseButton, PaintCtx, Rect, Widget, WidgetAction,
};
use crate::widgets::button::{ButtonMetrics, ButtonStyle, ButtonVisualState};
use crate::widgets::icon::draw_icon;
use crate::widgets::tooltip::TooltipHint;

/// 菜单区域的固定逻辑宽度。
pub const SPLIT_BUTTON_MENU_WIDTH_LOGICAL: f32 = ButtonMetrics::MENU_WIDTH;
/// 按钮内侧横向留白。
pub const SPLIT_BUTTON_HORIZONTAL_PADDING_LOGICAL: f32 = ButtonMetrics::HORIZONTAL_PADDING;
const SPLIT_BUTTON_ICON_SIZE_LOGICAL: f32 = 14.0;
const SPLIT_BUTTON_ICON_GAP_LOGICAL: f32 = ButtonMetrics::ICON_GAP;
const SPLIT_BUTTON_DIVIDER_INSET_LOGICAL: f32 = 6.0;

/// Split button 的纯展示输入。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SplitButtonInput {
    pub label: String,
    pub enabled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SplitButtonRegion {
    Main,
    Menu,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SplitButtonMenu {
    Hidden,
    Closed,
    Open,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SplitButtonPresentation {
    #[default]
    Standalone,
    Toolbar,
}

/// 主按钮和菜单按钮动作分别由调用方提供 `WidgetId` 映射。
pub struct SplitButtonWidget {
    rect: Rect,
    main_rect: Rect,
    menu_rect: Rect,
    input: SplitButtonInput,
    presentation: SplitButtonPresentation,
    main_action_id: WidgetId,
    menu_action_id: WidgetId,
    icon: Option<String>,
    menu: SplitButtonMenu,
    pointer: ControlPointer<SplitButtonRegion>,
    focused: bool,
}

impl Default for SplitButtonWidget {
    fn default() -> Self {
        Self::new()
    }
}

impl SplitButtonWidget {
    pub fn new() -> Self {
        Self {
            rect: Rect::ZERO,
            main_rect: Rect::ZERO,
            menu_rect: Rect::ZERO,
            input: SplitButtonInput { enabled: true, ..SplitButtonInput::default() },
            presentation: SplitButtonPresentation::default(),
            main_action_id: WidgetId(0),
            menu_action_id: WidgetId(0),
            icon: None,
            menu: SplitButtonMenu::Closed,
            pointer: ControlPointer::default(),
            focused: false,
        }
    }

    pub fn set_input(&mut self, input: SplitButtonInput) {
        self.input = input;
        if !self.input.enabled {
            self.pointer = ControlPointer::default();
            self.focused = false;
        }
    }

    pub fn set_presentation(&mut self, presentation: SplitButtonPresentation) {
        self.presentation = presentation;
    }

    pub fn set_action_ids(&mut self, main_action_id: WidgetId, menu_action_id: WidgetId) {
        self.main_action_id = main_action_id;
        self.menu_action_id = menu_action_id;
    }

    pub fn set_icon(&mut self, icon: Option<String>) {
        self.icon = icon;
    }

    pub fn set_menu_visible(&mut self, visible: bool) {
        match (visible, self.menu) {
            (true, SplitButtonMenu::Hidden) => self.menu = SplitButtonMenu::Closed,
            (false, _) => {
                self.menu = SplitButtonMenu::Hidden;
                self.pointer.hovered =
                    self.pointer.hovered.filter(|r| *r == SplitButtonRegion::Main);
                self.pointer.pressed =
                    self.pointer.pressed.filter(|r| *r == SplitButtonRegion::Main);
            }
            _ => {}
        }
    }

    pub fn set_menu_open(&mut self, menu_open: bool) {
        if !self.has_menu() {
            return;
        }
        self.menu = if menu_open { SplitButtonMenu::Open } else { SplitButtonMenu::Closed };
        if menu_open {
            self.pointer.pressed = None;
        }
    }

    fn has_menu(&self) -> bool {
        self.menu != SplitButtonMenu::Hidden
    }

    pub fn main_rect(&self) -> Rect {
        self.main_rect
    }

    pub fn menu_rect(&self) -> Rect {
        self.menu_rect
    }

    fn region_at(&self, px: f32, py: f32) -> Option<SplitButtonRegion> {
        if self.main_rect.contains(px, py) {
            Some(SplitButtonRegion::Main)
        } else if self.has_menu() && self.menu_rect.contains(px, py) {
            Some(SplitButtonRegion::Menu)
        } else {
            None
        }
    }

    fn action_id_for(&self, region: SplitButtonRegion) -> WidgetId {
        match region {
            SplitButtonRegion::Main => self.main_action_id,
            SplitButtonRegion::Menu => self.menu_action_id,
        }
    }

    fn region_state(&self, region: SplitButtonRegion) -> ButtonVisualState {
        if !self.input.enabled {
            return ButtonVisualState::Disabled;
        }
        if region == SplitButtonRegion::Menu && self.menu == SplitButtonMenu::Open {
            return ButtonVisualState::Selected;
        }
        if self.pointer.hovered != Some(region) {
            return ButtonVisualState::Normal;
        }
        if self.pointer.pressed == Some(region) {
            ButtonVisualState::Pressed
        } else {
            ButtonVisualState::Hovered
        }
    }
}

impl Widget for SplitButtonWidget {
    fn set_rect(&mut self, rect: Rect, ctx: &mut LayoutCtx) {
        self.rect = rect;
        let menu_width = if self.has_menu() {
            (SPLIT_BUTTON_MENU_WIDTH_LOGICAL * ctx.dpi).min(rect.w)
        } else {
            0.0
        };
        self.main_rect = Rect::new(rect.x, rect.y, (rect.w - menu_width).max(0.0), rect.h);
        self.menu_rect = Rect::new(rect.right() - menu_width, rect.y, menu_width, rect.h);
    }

    fn paint(&self, ctx: &mut PaintCtx) {
        if self.rect.w <= 0.0 || self.rect.h <= 0.0 {
            return;
        }

        let base_style = ButtonStyle::from_theme(ctx.theme);
        let style = match self.presentation {
            SplitButtonPresentation::Standalone => base_style.clone(),
            SplitButtonPresentation::Toolbar => base_style.clone().toolbar_item(),
        };
        let state = if self.input.enabled {
            ButtonVisualState::Normal
        } else {
            ButtonVisualState::Disabled
        };
        let alpha = ctx.global_alpha;
        let corner_radius = style.corner_radius_logical * ctx.dpi;

        for (region, rect) in
            [(SplitButtonRegion::Main, self.main_rect), (SplitButtonRegion::Menu, self.menu_rect)]
        {
            if region == SplitButtonRegion::Menu && !self.has_menu() {
                continue;
            }
            if self.presentation == SplitButtonPresentation::Toolbar {
                style.paint_background(ctx, rect, self.region_state(region));
                continue;
            }
            let region_color = style.background_color(self.region_state(region), alpha);
            if region_color[3] == 0.0 {
                continue;
            }
            ctx.list.clip(rect, |draw_list| {
                draw_list.fill_rounded(self.rect, region_color, corner_radius);
            });
        }

        if self.has_menu() && self.presentation == SplitButtonPresentation::Standalone {
            let divider_color = base_style.border_color(state, alpha);
            let divider_inset = SPLIT_BUTTON_DIVIDER_INSET_LOGICAL * ctx.dpi;
            ctx.list.fill(
                Rect::new(
                    self.menu_rect.x,
                    self.menu_rect.y + divider_inset,
                    ctx.dpi,
                    (self.menu_rect.h - divider_inset * 2.0).max(0.0),
                ),
                divider_color,
            );
        }
        let foreground = style.foreground_color(state, alpha);
        let font_size = style.font_size_logical * ctx.dpi;
        let baseline = self.main_rect.y + self.main_rect.h * 0.5 + font_size * 0.35;
        let content_x = self.main_rect.x + SPLIT_BUTTON_HORIZONTAL_PADDING_LOGICAL * ctx.dpi;
        let text_x = if let Some(icon) = &self.icon {
            let icon_size = SPLIT_BUTTON_ICON_SIZE_LOGICAL * ctx.dpi;
            draw_icon(
                ctx.list,
                icon,
                content_x,
                self.main_rect.y + (self.main_rect.h - icon_size) * 0.5,
                icon_size,
                foreground,
            );
            content_x + icon_size + SPLIT_BUTTON_ICON_GAP_LOGICAL * ctx.dpi
        } else {
            content_x
        };
        ctx.text(text_x, baseline, font_size, foreground, &self.input.label);
        if self.has_menu() {
            let center_x = self.menu_rect.x + self.menu_rect.w * 0.5;
            let center_y = self.menu_rect.y + self.menu_rect.h * 0.5;
            let arrow_radius = 4.0 * ctx.dpi;
            ctx.list.fill_triangle(
                [center_x - arrow_radius, center_y - arrow_radius * 0.4],
                [center_x + arrow_radius, center_y - arrow_radius * 0.4],
                [center_x, center_y + arrow_radius * 0.6],
                foreground,
            );
        }
        style.paint_outline(ctx, self.rect, state);
        if self.focused && self.input.enabled {
            paint_focus_ring(ctx, self.rect, corner_radius);
        }
    }

    fn hit(&self, px: f32, py: f32) -> bool {
        self.rect.contains(px, py)
    }

    fn id(&self) -> Option<WidgetId> {
        (self.main_action_id != WidgetId(0)).then_some(self.main_action_id)
    }

    fn is_focusable(&self) -> bool {
        self.input.enabled && self.id().is_some()
    }

    fn set_keyboard_focus(&mut self, focused_id: Option<WidgetId>) {
        self.focused = self.input.enabled && focused_id == self.id();
    }

    fn accessibility_node(&self, ctx: &AccessibilityContext) -> Option<AccessibilityNode> {
        let main_id = self.id()?;
        if self.rect.w <= 0.0 || self.rect.h <= 0.0 {
            return None;
        }
        let mut main = AccessibilityNode::new(
            AccessibilityId::from(main_id),
            AccessibilityRole::Button,
            ctx.screen_bounds(self.main_rect),
        )
        .with_name(self.input.label.clone())
        .with_disabled(!self.input.enabled)
        .with_focused(self.focused);
        if self.input.enabled {
            main = main
                .with_action(AccessibilityAction::Focus)
                .with_action(AccessibilityAction::Activate);
        }
        if !self.has_menu() {
            return Some(main);
        }
        let mut menu = AccessibilityNode::new(
            AccessibilityId::from(self.menu_action_id),
            AccessibilityRole::Button,
            ctx.screen_bounds(self.menu_rect),
        )
        .with_name(format!("{} 菜单", self.input.label))
        .with_disabled(!self.input.enabled)
        .with_expanded(self.menu == SplitButtonMenu::Open);
        if self.input.enabled {
            menu = menu.with_action(AccessibilityAction::Activate);
        }
        let root_id = AccessibilityId::from(main_id).named_child("split-button");
        Some(
            AccessibilityNode::new(root_id, AccessibilityRole::Group, ctx.screen_bounds(self.rect))
                .with_name(self.input.label.clone())
                .with_child(main)
                .with_child(menu),
        )
    }

    fn on_accessibility_action(
        &mut self,
        request: &AccessibilityActionRequest,
    ) -> Option<WidgetAction> {
        if !self.input.enabled {
            return None;
        }
        if request.target == AccessibilityId::from(self.main_action_id) {
            return match request.action {
                AccessibilityAction::Focus => {
                    Some(WidgetAction::Control(ControlAction::FocusRequested {
                        id: self.main_action_id,
                    }))
                }
                AccessibilityAction::Activate => {
                    Some(WidgetAction::Control(ControlAction::Activated {
                        id: self.main_action_id,
                    }))
                }
                _ => None,
            };
        }
        (self.has_menu()
            && request.target == AccessibilityId::from(self.menu_action_id)
            && request.action == AccessibilityAction::Activate)
            .then_some(WidgetAction::Control(ControlAction::Activated { id: self.menu_action_id }))
    }

    fn on_event(&mut self, event: &Event, ctx: &mut EventCtx) -> Option<WidgetAction> {
        if !self.input.enabled {
            return None;
        }

        match event {
            Event::PointerLeave => self.pointer.leave(),
            Event::InteractionCancel => self.pointer.cancel(),
            Event::MouseMove { px, py } => {
                let region = self.region_at(*px, *py);
                let hover_changed = self.pointer.update_hover(region, ctx);
                (region.is_some() || hover_changed).then_some(WidgetAction::Consumed)
            }
            Event::MouseDown { px, py, button: MouseButton::Left } => {
                self.pointer.pressed = self.region_at(*px, *py);
                self.pointer.hovered = self.pointer.pressed;
                self.pointer.pressed?;
                Some(WidgetAction::Consumed)
            }
            Event::MouseUp { px, py, button: MouseButton::Left } => {
                match self.pointer.release_at(self.region_at(*px, *py)) {
                    PointerRelease::Activated(region) => {
                        Some(WidgetAction::Control(ControlAction::Activated {
                            id: self.action_id_for(region),
                        }))
                    }
                    PointerRelease::Cancelled => Some(WidgetAction::Consumed),
                    PointerRelease::Uncaptured => None,
                }
            }
            Event::KeyDown(KeyCode::Enter, modifiers)
                if self.focused && *modifiers == Modifiers::NONE =>
            {
                Some(WidgetAction::Control(ControlAction::Activated { id: self.main_action_id }))
            }
            Event::KeyDown(KeyCode::Down, modifiers)
                if self.has_menu() && self.focused && *modifiers == Modifiers::NONE =>
            {
                Some(WidgetAction::Control(ControlAction::Activated { id: self.menu_action_id }))
            }
            _ => None,
        }
    }

    fn is_capturing(&self) -> bool {
        self.pointer.pressed.is_some()
    }

    fn tooltip_at(&self, px: f32, py: f32) -> Option<TooltipHint> {
        (self.has_menu() && self.menu_rect.contains(px, py)).then(|| TooltipHint {
            label: format!("更多{}选项", self.input.label),
            target_rect: self.menu_rect,
        })
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::paint::{DrawCmd, DrawList};
    use crate::core::{EventCtx, LayoutCtx, Modifiers, NoopMeasure};

    fn background_at(draw_list: &DrawList, bounds: Rect) -> [f32; 4] {
        draw_list
            .cmds
            .iter()
            .find_map(|command| match command {
                DrawCmd::FillRect { rect, color, .. } if *rect == bounds => Some(*color),
                _ => None,
            })
            .expect("悬停的操作区域应绘制背景")
    }

    #[test]
    fn new_document_button_and_popup_share_hover_draw_color_at_every_scale() {
        for mode in [crate::ThemeMode::Light, crate::ThemeMode::Dark] {
            let theme = crate::Theme::resolve_builtin(mode, winit::window::Theme::Light);
            for dpi in [1.0, 1.5, 2.0] {
                let settings = crate::settings::Settings::new();
                let metrics = crate::settings::UiMetrics::from_settings(&settings, dpi);
                let mut split = widget();
                split.set_presentation(SplitButtonPresentation::Toolbar);
                layout(&mut split, Rect::new(10.0 * dpi, 20.0 * dpi, 96.0 * dpi, 28.0 * dpi), dpi);
                let menu = crate::sidebar::build_new_document_menu(
                    split.rect,
                    (800.0 * dpi, 600.0 * dpi),
                    &metrics,
                    true,
                );
                for alpha in [1.0, 0.5] {
                    let mut menu_draws = DrawList::new();
                    let mut context = PaintCtx::new(&mut menu_draws, &theme, dpi);
                    context.global_alpha = alpha;
                    menu.paint(&mut context, Some(0));
                    let menu_color =
                        background_at(&menu_draws, menu.item_rects[0].shrink(dpi, dpi, dpi, dpi));
                    for region in [SplitButtonRegion::Main, SplitButtonRegion::Menu] {
                        split.pointer.hovered = Some(region);
                        let target = match region {
                            SplitButtonRegion::Main => split.main_rect(),
                            SplitButtonRegion::Menu => split.menu_rect(),
                        };
                        let inset =
                            ButtonStyle::from_theme(&theme).toolbar_item().background_inset_logical
                                * dpi;
                        let mut button_draws = DrawList::new();
                        let mut context = PaintCtx::new(&mut button_draws, &theme, dpi);
                        context.global_alpha = alpha;
                        split.paint(&mut context);
                        assert_eq!(
                            background_at(&button_draws, target.shrink(inset, inset, inset, inset)),
                            menu_color
                        );
                    }
                }
            }
        }
    }
    fn layout(widget: &mut SplitButtonWidget, rect: Rect, dpi: f32) {
        let theme = crate::theme::test_theme();
        let mut measure = NoopMeasure;
        let mut context = LayoutCtx { ui_measure: None, measure: &mut measure, theme: &theme, dpi };
        widget.set_rect(rect, &mut context);
    }

    fn widget() -> SplitButtonWidget {
        let mut widget = SplitButtonWidget::new();
        widget.set_action_ids(WidgetId(41), WidgetId(42));
        widget.set_input(SplitButtonInput { label: "New note".to_owned(), enabled: true });
        layout(&mut widget, Rect::new(10.0, 20.0, 160.0, 32.0), 1.0);
        widget.set_keyboard_focus(Some(WidgetId(41)));
        widget
    }

    fn event_context(theme: &crate::Theme) -> EventCtx<'_> {
        EventCtx::new(theme, 1.0)
    }

    #[test]
    fn accessibility_exposes_two_button_regions_and_requires_keyboard_focus() {
        let mut widget = widget();
        widget.set_menu_open(true);
        widget.set_keyboard_focus(None);
        let theme = crate::theme::test_theme();
        let mut context = event_context(&theme);

        assert_eq!(
            widget.on_event(&Event::KeyDown(KeyCode::Enter, Modifiers::NONE), &mut context),
            None
        );
        widget.set_keyboard_focus(Some(WidgetId(41)));
        let node = widget
            .accessibility_node(&crate::core::AccessibilityContext::new(100.0, 200.0))
            .expect("split button should expose semantics");

        assert_eq!(node.role, crate::core::AccessibilityRole::Group);
        assert_eq!(node.children.len(), 2);
        assert_eq!(node.children[0].name.as_deref(), Some("New note"));
        assert!(node.children[0].state.focused);
        assert_eq!(node.children[1].name.as_deref(), Some("New note 菜单"));
        assert_eq!(node.children[1].state.expanded, Some(true));
        assert_eq!(
            node.children[0].bounds,
            Rect::new(110.0, 220.0, 160.0 - SPLIT_BUTTON_MENU_WIDTH_LOGICAL, 32.0)
        );
        assert_eq!(
            widget.on_accessibility_action(&crate::core::AccessibilityActionRequest::new(
                node.children[1].id,
                crate::core::AccessibilityAction::Activate,
            )),
            Some(WidgetAction::Control(ControlAction::Activated { id: WidgetId(42) }))
        );
    }

    #[test]
    fn menu_region_exposes_a_tooltip_without_repeating_the_visible_main_label() {
        let widget = widget();
        let menu_rect = widget.menu_rect();

        assert_eq!(
            widget
                .tooltip_at(menu_rect.x + menu_rect.w * 0.5, menu_rect.y + menu_rect.h * 0.5,)
                .map(|hint| hint.label),
            Some("更多New note选项".to_owned())
        );
        assert_eq!(
            widget
                .tooltip_at(
                    widget.main_rect().x + widget.main_rect().w * 0.5,
                    widget.main_rect().y + widget.main_rect().h * 0.5,
                )
                .map(|hint| hint.label),
            None
        );
    }

    #[test]
    fn split_button_leave_preserves_press_and_cancel_clears_it() {
        let mut widget = widget();
        let theme = crate::theme::test_theme();
        let mut context = event_context(&theme);

        assert_eq!(
            widget.on_event(&Event::MouseMove { px: 20.0, py: 30.0 }, &mut context),
            Some(WidgetAction::Consumed)
        );
        assert_eq!(
            widget.on_event(
                &Event::MouseDown { px: 20.0, py: 30.0, button: MouseButton::Left },
                &mut context,
            ),
            Some(WidgetAction::Consumed)
        );
        assert!(widget.is_capturing());
        assert_eq!(
            widget.on_event(&Event::PointerLeave, &mut context),
            Some(WidgetAction::Consumed)
        );
        assert!(widget.is_capturing());
        assert_eq!(
            widget.on_event(&Event::InteractionCancel, &mut context),
            Some(WidgetAction::Consumed)
        );
        assert!(!widget.is_capturing());
        assert_eq!(widget.on_event(&Event::InteractionCancel, &mut context), None);
    }

    #[test]
    fn split_button_matches_standard_button_surface_when_enabled_or_disabled() {
        use crate::button::{Button, ButtonStyle};

        for (mode, system) in [
            (crate::settings::ThemeMode::Light, winit::window::Theme::Light),
            (crate::settings::ThemeMode::Dark, winit::window::Theme::Dark),
        ] {
            let theme = crate::Theme::resolve_builtin(mode, system);
            for dpi in [1.0, 1.5, 2.0] {
                for enabled in [true, false] {
                    let mut split = widget();
                    split.set_keyboard_focus(None);
                    split.set_input(SplitButtonInput { label: String::new(), enabled });
                    let mut regular = Button::new(WidgetId(90), ButtonStyle::from_theme(&theme));
                    regular.set_enabled(enabled);
                    let mut measure = NoopMeasure;
                    let mut layout_context =
                        LayoutCtx { ui_measure: None, measure: &mut measure, theme: &theme, dpi };
                    let rect = Rect::new(0.0, 0.0, 160.0 * dpi, 32.0 * dpi);
                    split.set_rect(rect, &mut layout_context);
                    regular.set_rect(rect, &mut layout_context);
                    let mut expected = DrawList::new();
                    let mut context = PaintCtx::new(&mut expected, &theme, dpi);
                    context.global_alpha = 0.5;
                    regular.paint(&mut context);
                    let mut actual = DrawList::new();
                    let mut context = PaintCtx::new(&mut actual, &theme, dpi);
                    context.global_alpha = 0.5;
                    split.paint(&mut context);
                    for command in &expected.cmds {
                        assert!(
                            actual.cmds.contains(command),
                            "分段按钮与普通按钮应共享背景和边框: {command:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn creates_a_split_button() {
        let widget = SplitButtonWidget::new();
        assert_eq!(widget.main_rect(), Rect::ZERO);
        assert_eq!(widget.menu_rect(), Rect::ZERO);
    }

    #[test]
    fn layout_scales_menu_region_with_dpi() {
        let mut widget = SplitButtonWidget::new();
        layout(&mut widget, Rect::new(0.0, 0.0, 200.0, 60.0), 2.0);

        assert_eq!(widget.menu_rect().w, SPLIT_BUTTON_MENU_WIDTH_LOGICAL * 2.0);
        assert_eq!(widget.main_rect().right(), widget.menu_rect().x);
    }

    #[test]
    fn main_and_menu_regions_emit_distinct_control_actions() {
        let mut widget = widget();
        let theme = crate::theme::test_theme();
        let mut context = event_context(&theme);

        assert_eq!(
            widget.on_event(
                &Event::MouseDown { px: 20.0, py: 30.0, button: MouseButton::Left },
                &mut context,
            ),
            Some(WidgetAction::Consumed)
        );
        assert_eq!(
            widget.on_event(
                &Event::MouseUp { px: 20.0, py: 30.0, button: MouseButton::Left },
                &mut context,
            ),
            Some(WidgetAction::Control(ControlAction::Activated { id: WidgetId(41) }))
        );
        assert_eq!(
            widget.on_event(
                &Event::MouseDown { px: 155.0, py: 30.0, button: MouseButton::Left },
                &mut context,
            ),
            Some(WidgetAction::Consumed)
        );
        assert_eq!(
            widget.on_event(
                &Event::MouseUp { px: 155.0, py: 30.0, button: MouseButton::Left },
                &mut context,
            ),
            Some(WidgetAction::Control(ControlAction::Activated { id: WidgetId(42) }))
        );
    }

    #[test]
    fn pointer_capture_prevents_activation_after_release_outside() {
        let mut widget = widget();
        let theme = crate::theme::test_theme();
        let mut context = event_context(&theme);

        let _ = widget.on_event(
            &Event::MouseDown { px: 20.0, py: 30.0, button: MouseButton::Left },
            &mut context,
        );
        assert!(widget.is_capturing());
        assert_eq!(
            widget.on_event(
                &Event::MouseUp { px: 500.0, py: 500.0, button: MouseButton::Left },
                &mut context,
            ),
            Some(WidgetAction::Consumed)
        );
        assert!(!widget.is_capturing());
    }

    #[test]
    fn moving_between_regions_before_release_does_not_activate_either() {
        let theme = crate::theme::test_theme();
        for (pressed_x, released_x) in [(20.0, 155.0), (155.0, 20.0)] {
            let mut widget = widget();
            let mut context = event_context(&theme);
            assert_eq!(
                widget.on_event(
                    &Event::MouseDown { px: pressed_x, py: 30.0, button: MouseButton::Left },
                    &mut context,
                ),
                Some(WidgetAction::Consumed)
            );
            assert_eq!(
                widget.on_event(&Event::MouseMove { px: released_x, py: 30.0 }, &mut context),
                Some(WidgetAction::Consumed)
            );
            assert!(widget.is_capturing());
            assert_eq!(
                widget.on_event(
                    &Event::MouseUp { px: released_x, py: 30.0, button: MouseButton::Left },
                    &mut context,
                ),
                Some(WidgetAction::Consumed)
            );
            assert!(!widget.is_capturing());
        }
    }

    #[test]
    fn keyboard_triggers_the_main_or_menu_action() {
        let mut widget = widget();
        let theme = crate::theme::test_theme();
        let mut context = event_context(&theme);

        assert_eq!(
            widget.on_event(&Event::KeyDown(KeyCode::Enter, Modifiers::NONE), &mut context),
            Some(WidgetAction::Control(ControlAction::Activated { id: WidgetId(41) }))
        );
        assert_eq!(
            widget.on_event(&Event::KeyDown(KeyCode::Down, Modifiers::NONE), &mut context),
            Some(WidgetAction::Control(ControlAction::Activated { id: WidgetId(42) }))
        );
    }

    #[test]
    fn moving_outside_clears_the_hovered_region() {
        let mut widget = widget();
        let theme = crate::theme::test_theme();
        let mut context = event_context(&theme);

        let _ = widget.on_event(&Event::MouseMove { px: 20.0, py: 30.0 }, &mut context);
        assert_eq!(widget.pointer.hovered, Some(SplitButtonRegion::Main));

        let _ = widget.on_event(&Event::MouseMove { px: 500.0, py: 500.0 }, &mut context);
        assert_eq!(widget.pointer.hovered, None);
    }

    #[test]
    fn toolbar_menu_arrow_stays_centered_in_its_interaction_background() {
        let theme = crate::theme::test_theme();
        for dpi in [1.0, 1.5, 2.0] {
            for width in [96.0, 12.0] {
                for state in [
                    ButtonVisualState::Hovered,
                    ButtonVisualState::Pressed,
                    ButtonVisualState::Selected,
                ] {
                    let mut widget = widget();
                    widget.set_presentation(SplitButtonPresentation::Toolbar);
                    widget.set_keyboard_focus(None);
                    layout(
                        &mut widget,
                        Rect::new(10.0 * dpi, 20.0 * dpi, width * dpi, 28.0 * dpi),
                        dpi,
                    );
                    widget.pointer.hovered = Some(SplitButtonRegion::Menu);
                    widget.pointer.pressed =
                        (state == ButtonVisualState::Pressed).then_some(SplitButtonRegion::Menu);
                    widget.set_menu_open(state == ButtonVisualState::Selected);
                    let mut draw_list = DrawList::new();
                    widget.paint(&mut PaintCtx::new(&mut draw_list, &theme, dpi));
                    let background = draw_list
                        .cmds
                        .iter()
                        .find_map(|command| match command {
                            DrawCmd::FillRect { rect, .. } => Some(*rect),
                            _ => None,
                        })
                        .expect("下拉按钮交互时应绘制背景");
                    let (arrow_left, arrow_right) = draw_list
                        .cmds
                        .iter()
                        .find_map(|command| match command {
                            DrawCmd::FillTriangle { p0, p1, .. } => Some((p0[0], p1[0])),
                            _ => None,
                        })
                        .expect("下拉按钮应绘制箭头");
                    let left_padding = arrow_left - background.x;
                    let right_padding = background.right() - arrow_right;
                    assert!(
                        (left_padding - right_padding).abs() < f32::EPSILON,
                        "{state:?}、{dpi}x、宽度 {width}：箭头左右留白应相等，实际为 {left_padding} / {right_padding}"
                    );
                }
            }
        }
    }

    #[test]
    fn toolbar_hover_keeps_background_inside_each_region_and_clear_of_the_outer_border() {
        let theme = crate::theme::test_theme();
        for dpi in [1.0, 1.5, 2.0] {
            for region in [SplitButtonRegion::Main, SplitButtonRegion::Menu] {
                let mut widget = widget();
                widget.set_presentation(SplitButtonPresentation::Toolbar);
                widget.set_keyboard_focus(None);
                layout(&mut widget, Rect::new(10.0 * dpi, 20.0 * dpi, 96.0 * dpi, 28.0 * dpi), dpi);
                widget.pointer.hovered = Some(region);
                let target = match region {
                    SplitButtonRegion::Main => widget.main_rect(),
                    SplitButtonRegion::Menu => widget.menu_rect(),
                };
                let mut draw_list = DrawList::new();
                widget.paint(&mut PaintCtx::new(&mut draw_list, &theme, dpi));
                let highlights: Vec<_> = draw_list
                    .cmds
                    .iter()
                    .filter_map(|command| match command {
                        DrawCmd::FillRect { rect, color, radius }
                            if *color == theme.application_theme().button_hover_surface =>
                        {
                            Some((*rect, *radius))
                        }
                        _ => None,
                    })
                    .collect();
                assert_eq!(highlights.len(), 1, "悬停区域只能绘制一次背景");
                let (background, radius) = highlights[0];
                assert!(
                    background.x > target.x
                        && background.y > target.y
                        && background.right() < target.right()
                        && background.bottom() < target.bottom(),
                    "工具栏悬停背景应缩进当前区域，不能覆盖外框或相邻区域：{background:?}，{target:?}"
                );
                assert!(radius > 0.0, "悬停背景应保持完整圆角");
            }
        }
    }

    #[test]
    fn hover_highlight_is_limited_to_the_target_region_and_keeps_an_outline() {
        let mut widget = widget();
        let theme = crate::theme::test_theme();
        let mut event_context = event_context(&theme);
        let _ = widget.on_event(&Event::MouseMove { px: 20.0, py: 30.0 }, &mut event_context);
        let mut draw_list = DrawList::new();

        widget.paint(&mut PaintCtx::new(&mut draw_list, &theme, 1.0));

        assert!(draw_list.cmds.windows(3).any(|commands| {
            matches!(commands[0], DrawCmd::PushClip(rect) if rect == widget.main_rect())
                && matches!(
                    commands[1],
                    DrawCmd::FillRect { rect, color, .. }
                        if rect == widget.rect && color == theme.application_theme().button_hover_surface
                )
                && matches!(commands[2], DrawCmd::PopClip)
        }));
        assert!(draw_list.cmds.iter().any(|command| {
            matches!(
                command,
                DrawCmd::StrokeRect { rect, color, .. }
                    if *rect == widget.rect
                        && *color == theme.application_theme().button_border
            )
        }));
        assert!(!draw_list.cmds.iter().any(|command| {
            matches!(
                command,
                DrawCmd::FillRect { rect, color, .. }
                    if *rect == widget.menu_rect()
                        && *color == theme.application_theme().button_hover_surface
            )
        }));
    }

    #[test]
    fn translucent_active_regions_each_paint_their_final_background_once() {
        let theme = crate::theme::test_theme();
        let style = ButtonStyle::from_theme(&theme);
        for region in [SplitButtonRegion::Main, SplitButtonRegion::Menu] {
            for state in [
                ButtonVisualState::Hovered,
                ButtonVisualState::Pressed,
                ButtonVisualState::Selected,
            ] {
                let mut widget = widget();
                widget.set_keyboard_focus(None);
                if state == ButtonVisualState::Selected {
                    if region == SplitButtonRegion::Main {
                        continue;
                    }
                    widget.set_menu_open(true);
                } else {
                    widget.pointer.hovered = Some(region);
                    widget.pointer.pressed =
                        (state == ButtonVisualState::Pressed).then_some(region);
                }
                let mut draw_list = DrawList::new();
                let mut context = PaintCtx::new(&mut draw_list, &theme, 1.0);
                context.global_alpha = 0.5;
                widget.paint(&mut context);
                for (target, rect) in [
                    (SplitButtonRegion::Main, widget.main_rect()),
                    (SplitButtonRegion::Menu, widget.menu_rect()),
                ] {
                    let target_state =
                        if target == region { state } else { ButtonVisualState::Normal };
                    let expected = style.background_color(target_state, 0.5);
                    assert!(draw_list.cmds.windows(3).any(|commands| {
                        matches!(commands[0], DrawCmd::PushClip(bounds) if bounds == rect)
                            && matches!(commands[1], DrawCmd::FillRect { color, .. } if color == expected)
                            && matches!(commands[2], DrawCmd::PopClip)
                    }), "每个分段应只绘制自身最终背景，不能叠加半透明底色");
                }
                assert_eq!(
                    draw_list
                        .cmds
                        .iter()
                        .filter(|command| matches!(command,
                            DrawCmd::FillRect { rect, .. } if *rect == widget.rect
                        ))
                        .count(),
                    2,
                    "每个区域只允许一次背景填充"
                );
            }
        }
    }

    #[test]
    fn translucent_hover_highlight_does_not_overlap_itself() {
        let mut widget = widget();
        let mut theme = crate::theme::test_theme();
        theme.palette.bg_hover[3] = 0.5;
        let mut event_context = event_context(&theme);
        let _ = widget.on_event(&Event::MouseMove { px: 20.0, py: 30.0 }, &mut event_context);
        let mut draw_list = DrawList::new();

        widget.paint(&mut PaintCtx::new(&mut draw_list, &theme, 1.0));

        let hover_fill_count = draw_list
            .cmds
            .iter()
            .filter(|command| {
                matches!(command, DrawCmd::FillRect { color, .. } if *color == theme.application_theme().button_hover_surface)
            })
            .count();
        assert_eq!(hover_fill_count, 1, "hover 色不得在同一区域重复合成");
    }

    #[test]
    fn open_menu_keeps_only_the_menu_region_active() {
        let mut widget = widget();
        widget.set_menu_open(true);
        let theme = crate::theme::test_theme();
        let mut draw_list = DrawList::new();

        widget.paint(&mut PaintCtx::new(&mut draw_list, &theme, 1.0));

        assert!(draw_list.cmds.windows(3).any(|commands| {
            matches!(commands[0], DrawCmd::PushClip(rect) if rect == widget.menu_rect())
                && matches!(
                    commands[1],
                    DrawCmd::FillRect { rect, color, .. }
                        if rect == widget.rect && color == theme.application_theme().button_pressed_surface
                )
                && matches!(commands[2], DrawCmd::PopClip)
        }));
        assert!(!draw_list.cmds.iter().any(|command| {
            matches!(
                command,
                DrawCmd::FillRect { rect, color, .. }
                    if *rect == widget.main_rect()
                        && *color == theme.application_theme().button_pressed_surface
            )
        }));
    }
}
