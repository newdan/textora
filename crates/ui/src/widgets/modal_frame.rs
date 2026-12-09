use crate::constants::{BAR_HEIGHT, BODY_FONT_SIZE, CLOSE_BTN_SIZE, H_PADDING, SMALL_GAP};
use crate::core::stack::{Align, Size, Stack};
use crate::core::widget::{ControlAction, WidgetId};
use crate::core::{
    AccessibilityActionRequest, AccessibilityContext, AccessibilityId, AccessibilityNode,
    AccessibilityRole, ChildEventRouter, Event, EventCtx, KeyCode, LayoutCtx, MouseButton,
    OverlayLayout, PaintCtx, Rect, Widget, WidgetAction, dispatch_child_event_route,
};
use crate::theme::ApplicationTheme;
use crate::widgets::button::{Button, ButtonStyle};
use crate::widgets::label::{Label, LabelForeground, LabelStyle};
use std::any::Any;
use std::borrow::Cow;

const DEFAULT_MODAL_BORDER_WIDTH_LOGICAL: f32 = 1.0;
const DEFAULT_MODAL_CORNER_RADIUS_LOGICAL: f32 = 8.0;
const DEFAULT_MODAL_CONTENT_PADDING_LOGICAL: f32 = H_PADDING;
const DEFAULT_MODAL_HEADER_GAP_LOGICAL: f32 = SMALL_GAP;
const DEFAULT_MODAL_HEADER_HEIGHT_LOGICAL: f32 = BAR_HEIGHT;
const DEFAULT_MODAL_TITLE_FONT_SIZE_LOGICAL: f32 = BODY_FONT_SIZE;
const SETTINGS_PANEL_CORNER_RADIUS_LOGICAL: f32 = 12.0;
const SETTINGS_PANEL_HEADER_HEIGHT_LOGICAL: f32 = 48.0;
const SETTINGS_TITLE_INSET_LOGICAL: f32 = 20.0;
const SETTINGS_TITLE_FONT_SIZE_LOGICAL: f32 = 16.0;
const SETTINGS_CLOSE_BUTTON_SIZE_LOGICAL: f32 = 32.0;
const SETTINGS_CLOSE_BUTTON_INSET_LOGICAL: f32 = 12.0;
const SETTINGS_CLOSE_ICON_SIZE_LOGICAL: f32 = 16.0;
const SETTINGS_SIDEBAR_WIDTH_LOGICAL: f32 = 152.0;
const SETTINGS_COMPACT_SIDEBAR_WIDTH_LOGICAL: f32 = 104.0;
const SETTINGS_COMPACT_THRESHOLD_LOGICAL: f32 = 520.0;
const SETTINGS_FORM_INSET_LOGICAL: f32 = 20.0;
const SETTINGS_COMPACT_FORM_INSET_LOGICAL: f32 = 12.0;
const SETTINGS_FORM_GAP_LOGICAL: f32 = 12.0;
const SETTINGS_SIDEBAR_SEPARATOR_WIDTH_LOGICAL: f32 = 1.0;
const MODAL_FRAME_CLOSE_BUTTON_ID: WidgetId = WidgetId(0x6d6f_6461_6c5f_636c);
const MODAL_FRAME_ACCESSIBILITY_ID: AccessibilityId = AccessibilityId(0x6d6f_6461_6c5f_726f);

pub const SETTINGS_PANEL_LAYOUT: OverlayLayout = OverlayLayout::CenteredWithinBounds {
    preferred_size: (720.0, 560.0),
    min_margin: 24.0,
    max_width_ratio: 0.92,
    max_height_ratio: 0.90,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModalChildTarget {
    CloseButton,
    Content,
}

impl ModalChildTarget {
    const ALL: [Self; 2] = [Self::CloseButton, Self::Content];
}

/// Shared physical dimensions for a settings panel and its child views.
#[derive(Clone, Copy, Debug)]
pub struct SettingsPanelColumns {
    pub sidebar_width: f32,
    pub form_inset: f32,
    pub form_gap: f32,
}

impl SettingsPanelColumns {
    pub fn new(width: f32, dpi: f32) -> Self {
        let (sidebar_width, form_inset) = if width < SETTINGS_COMPACT_THRESHOLD_LOGICAL * dpi {
            (SETTINGS_COMPACT_SIDEBAR_WIDTH_LOGICAL, SETTINGS_COMPACT_FORM_INSET_LOGICAL)
        } else {
            (SETTINGS_SIDEBAR_WIDTH_LOGICAL, SETTINGS_FORM_INSET_LOGICAL)
        };
        Self {
            sidebar_width: (sidebar_width * dpi).min(width),
            form_inset: form_inset * dpi,
            form_gap: SETTINGS_FORM_GAP_LOGICAL * dpi,
        }
    }

    /// The settings form and optional footer share one inset column beside the navigation.
    pub fn form_and_footer(
        self,
        panel: Rect,
        navigation_visible: bool,
        header_height: f32,
        footer_height: f32,
        gap: f32,
    ) -> [Rect; 2] {
        let navigation_width =
            if navigation_visible { self.sidebar_width + self.form_gap } else { 0.0 };
        let column = Rect::new(
            panel.x + navigation_width + self.form_inset,
            panel.y + header_height + self.form_inset,
            (panel.w - navigation_width - self.form_inset * 2.0).max(0.0),
            (panel.h - header_height - self.form_inset * 2.0).max(0.0),
        );
        Stack::Vertical.layout(
            column,
            if footer_height > 0.0 { gap } else { 0.0 },
            [(Size::Flex(1.0), Align::Stretch), (Size::Fixed(footer_height), Align::Stretch)],
        )
    }

    pub fn paint_panel(rect: Rect, ctx: &mut PaintCtx, corner_radius: f32) {
        if rect.w <= 0.0 || rect.h <= 0.0 {
            return;
        }
        let settings = ctx.theme.settings_theme();
        let sidebar_width = Self::new(rect.w, ctx.dpi).sidebar_width;
        let [sidebar_rect, form_rect] = Stack::Horizontal.layout(
            rect,
            0.0,
            [(Size::Fixed(sidebar_width), Align::Stretch), (Size::Flex(1.0), Align::Stretch)],
        );
        for (clip, surface) in
            [(sidebar_rect, settings.sidebar_surface), (form_rect, settings.modal_surface)]
        {
            ctx.list.clip(clip, |list| list.fill_rounded(rect, surface, corner_radius));
        }

        if form_rect.w > 0.0 {
            let separator_width =
                (SETTINGS_SIDEBAR_SEPARATOR_WIDTH_LOGICAL * ctx.dpi).min(sidebar_width);
            ctx.list.fill(
                Rect::new(form_rect.x - separator_width, rect.y, separator_width, rect.h),
                settings.separator,
            );
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ModalFrameLayout {
    Dialog,
    Settings,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ModalFrameStyle {
    pub header_height_logical: f32,
    pub content_padding_logical: f32,
    pub header_gap_logical: f32,
    pub border_width_logical: f32,
    pub corner_radius_logical: f32,
    pub close_button_size_logical: f32,
    pub close_icon_size_logical: f32,
    pub title_font_size_logical: f32,
}

impl Default for ModalFrameStyle {
    fn default() -> Self {
        Self {
            header_height_logical: DEFAULT_MODAL_HEADER_HEIGHT_LOGICAL,
            content_padding_logical: DEFAULT_MODAL_CONTENT_PADDING_LOGICAL,
            header_gap_logical: DEFAULT_MODAL_HEADER_GAP_LOGICAL,
            border_width_logical: DEFAULT_MODAL_BORDER_WIDTH_LOGICAL,
            corner_radius_logical: DEFAULT_MODAL_CORNER_RADIUS_LOGICAL,
            close_button_size_logical: BAR_HEIGHT,
            close_icon_size_logical: CLOSE_BTN_SIZE,
            title_font_size_logical: DEFAULT_MODAL_TITLE_FONT_SIZE_LOGICAL,
        }
    }
}

pub struct ModalFrame {
    rect: Rect,
    header_rect: Rect,
    title_rect: Rect,
    close_button_rect: Rect,
    content_rect: Rect,
    title_text: String,
    title: Label,
    close_button: Button,
    content: Box<dyn Widget>,
    layout: ModalFrameLayout,
    style: ModalFrameStyle,
    event_router: ChildEventRouter<ModalChildTarget>,
}

impl ModalFrame {
    pub fn new(title: impl Into<String>, content: Box<dyn Widget>) -> Self {
        Self::with_style(title, content, ModalFrameStyle::default())
    }

    /// Hosts settings content with a full-height sidebar beside the form surface.
    pub fn settings(content: Box<dyn Widget>) -> Self {
        let mut frame = Self::with_style(
            "设置",
            content,
            ModalFrameStyle {
                header_height_logical: SETTINGS_PANEL_HEADER_HEIGHT_LOGICAL,
                corner_radius_logical: SETTINGS_PANEL_CORNER_RADIUS_LOGICAL,
                close_button_size_logical: SETTINGS_CLOSE_BUTTON_SIZE_LOGICAL,
                close_icon_size_logical: SETTINGS_CLOSE_ICON_SIZE_LOGICAL,
                title_font_size_logical: SETTINGS_TITLE_FONT_SIZE_LOGICAL,
                ..ModalFrameStyle::default()
            },
        );
        frame.layout = ModalFrameLayout::Settings;
        frame.close_button.set_accessibility_label(Some("关闭设置".into()));
        frame
    }

    pub fn with_style(
        title: impl Into<String>,
        content: Box<dyn Widget>,
        style: ModalFrameStyle,
    ) -> Self {
        let title_text = title.into();
        let mut title = Label::new(
            title_text.clone(),
            LabelStyle {
                font_size_logical: style.title_font_size_logical,
                foreground: LabelForeground::ThemeMain,
                ..LabelStyle::default()
            },
        );
        title.set_accessibility_id(Some(MODAL_FRAME_ACCESSIBILITY_ID.named_child("title")));
        let mut close_button = Self::build_close_button(&style, None);
        close_button.set_accessibility_label(Some(format!("关闭 {title_text}")));
        let mut event_router = ChildEventRouter::default();
        event_router.set_focused_target(Some(ModalChildTarget::Content));

        Self {
            rect: Rect::ZERO,
            header_rect: Rect::ZERO,
            title_rect: Rect::ZERO,
            close_button_rect: Rect::ZERO,
            content_rect: Rect::ZERO,
            title_text,
            title,
            close_button,
            content,
            layout: ModalFrameLayout::Dialog,
            style,
            event_router,
        }
    }

    pub fn content_as_any_mut(&mut self) -> &mut dyn Any {
        self.content.as_any_mut()
    }

    pub fn content_as_any(&self) -> &dyn Any {
        self.content.as_any()
    }

    pub fn content_rect(&self) -> Rect {
        self.content_rect
    }

    fn build_close_button(style: &ModalFrameStyle, tokens: Option<ApplicationTheme>) -> Button {
        let mut close_button = Button::new(
            MODAL_FRAME_CLOSE_BUTTON_ID,
            Self::close_button_style(
                style,
                tokens.unwrap_or_else(Self::fallback_application_theme),
            ),
        );
        close_button.set_icon(Some("x".into()));
        close_button.set_icon_size(style.close_icon_size_logical);
        close_button
    }

    fn fallback_application_theme() -> ApplicationTheme {
        crate::theme::test_theme().application_theme()
    }

    fn close_button_style(style: &ModalFrameStyle, application: ApplicationTheme) -> ButtonStyle {
        ButtonStyle {
            font_size_logical: style.title_font_size_logical,
            pad_x_logical: 0.0,
            foreground: application.text_secondary,
            selected_foreground: application.text_secondary,
            background: [0.0, 0.0, 0.0, 0.0],
            border: [0.0, 0.0, 0.0, 0.0],
            hover_background: application.control_surface,
            pressed_background: application.control_border,
            selected_background: application.control_surface,
            disabled_foreground: application.text_secondary,
            disabled_background: [0.0, 0.0, 0.0, 0.0],
            corner_radius_logical: style.corner_radius_logical * 0.5,
            background_inset_logical: 0.0,
        }
    }

    fn logical_to_px(logical_value: f32, dpi: f32) -> f32 {
        logical_value.max(0.0) * dpi
    }

    fn layout_settings_panel(&mut self, header_height: f32, dpi: f32) {
        let size = (self.style.close_button_size_logical * dpi).min(header_height).min(self.rect.w);
        let inset = SETTINGS_CLOSE_BUTTON_INSET_LOGICAL * dpi;
        let close_x = self.rect.w - size - inset.min((self.rect.w - size) * 0.5);
        let close_y = inset.min((self.rect.h - size) * 0.5);
        self.close_button_rect = Rect::new(close_x, close_y, size, size);

        let title_x = SETTINGS_TITLE_INSET_LOGICAL * dpi;
        let title_width = (close_x - title_x).max(0.0);
        self.title_rect = Rect::new(title_x, 0.0, title_width, header_height);
        self.content_rect = Rect::new(0.0, header_height, self.rect.w, self.rect.h - header_height);
    }

    fn layout_dialog(&mut self, header_height: f32, dpi: f32) {
        let content_padding = Self::logical_to_px(self.style.content_padding_logical, dpi);
        let header_gap = Self::logical_to_px(self.style.header_gap_logical, dpi);
        let close_button_size =
            Self::logical_to_px(self.style.close_button_size_logical, dpi).min(header_height);
        let close_x = (self.rect.w - content_padding - close_button_size).max(0.0);
        let close_y = (header_height - close_button_size) * 0.5;
        self.close_button_rect = Rect::new(close_x, close_y, close_button_size, close_button_size);

        let title_width = (close_x - content_padding - header_gap).max(0.0);
        self.title_rect = Rect::new(content_padding, 0.0, title_width, header_height);

        let content_y = header_height + content_padding;
        let content_width = (self.rect.w - content_padding * 2.0).max(0.0);
        let content_height = (self.rect.h - content_y - content_padding).max(0.0);
        self.content_rect = Rect::new(content_padding, content_y, content_width, content_height);
    }

    fn paint_dialog(&self, ctx: &mut PaintCtx, corner_radius: f32) {
        let settings = ctx.theme.settings_theme();
        let border_width = Self::logical_to_px(self.style.border_width_logical, ctx.dpi);
        let header_corner_radius =
            corner_radius.min(self.header_rect.h).min(self.header_rect.w * 0.5);

        ctx.list.fill_rounded(self.rect, settings.modal_surface, corner_radius);
        ctx.list.fill_rounded(self.header_rect, settings.sidebar_surface, header_corner_radius);
        if self.header_rect.h > header_corner_radius {
            ctx.list.fill(
                Rect::new(
                    self.header_rect.x,
                    self.header_rect.y + header_corner_radius,
                    self.header_rect.w,
                    self.header_rect.h - header_corner_radius,
                ),
                settings.sidebar_surface,
            );
        }
        if self.header_rect.h > 0.0 && self.header_rect.w > 0.0 {
            let separator_y = (self.header_rect.y + self.header_rect.h - border_width).max(0.0);
            ctx.list.fill(
                Rect::new(
                    self.header_rect.x,
                    separator_y,
                    self.header_rect.w,
                    border_width.max(1.0),
                ),
                settings.separator,
            );
        }
        ctx.list.stroke_rounded(
            self.rect,
            settings.section_border,
            corner_radius,
            border_width.max(1.0),
        );
    }

    fn local_event<'a>(event: &'a Event, child_rect: Rect) -> Cow<'a, Event> {
        crate::core::dock::Dock::to_local(event, child_rect.x, child_rect.y)
    }

    fn dispatch_to_close_button(
        &mut self,
        event: &Event,
        ctx: &mut EventCtx,
    ) -> Option<WidgetAction> {
        let local_event = Self::local_event(event, self.close_button_rect);
        let action = self.close_button.on_event(&local_event, ctx)?;

        match action {
            WidgetAction::Control(ControlAction::Activated { id })
                if id == MODAL_FRAME_CLOSE_BUTTON_ID =>
            {
                Some(WidgetAction::Overlay(crate::OverlayAction::DismissRequested))
            }
            WidgetAction::Control(ControlAction::FocusRequested {
                id: MODAL_FRAME_CLOSE_BUTTON_ID,
            }) => {
                self.set_keyboard_focus(Some(MODAL_FRAME_CLOSE_BUTTON_ID));
                Some(action)
            }
            _ => Some(action),
        }
    }

    fn dispatch_to_content(&mut self, event: &Event, ctx: &mut EventCtx) -> Option<WidgetAction> {
        let local_event = Self::local_event(event, self.content_rect);
        let action = self.content.on_event(&local_event, ctx)?;
        match action {
            WidgetAction::Control(ControlAction::FocusRequested { id }) => {
                self.set_keyboard_focus(Some(id));
                Some(WidgetAction::Control(ControlAction::FocusRequested { id }))
            }
            other => Some(other),
        }
    }

    fn child_target_at(&self, px: f32, py: f32) -> Option<ModalChildTarget> {
        if self.close_button_rect.contains(px, py) {
            return Some(ModalChildTarget::CloseButton);
        }
        if self.content_rect.contains(px, py) {
            return Some(ModalChildTarget::Content);
        }
        None
    }

    fn content_is_capturing(&self) -> bool {
        self.content.is_capturing()
    }

    fn dispatch_to_target(
        &mut self,
        target: ModalChildTarget,
        event: &Event,
        ctx: &mut EventCtx,
    ) -> Option<WidgetAction> {
        match target {
            ModalChildTarget::CloseButton => self.dispatch_to_close_button(event, ctx),
            ModalChildTarget::Content => self.dispatch_to_content(event, ctx),
        }
    }

    fn dispatch_route(
        &mut self,
        route: crate::core::ChildEventRoute<ModalChildTarget>,
        event: &Event,
        ctx: &mut EventCtx,
    ) -> Option<WidgetAction> {
        let dispatch = dispatch_child_event_route(
            route,
            event,
            ModalChildTarget::ALL,
            ctx,
            |target, event, ctx| self.dispatch_to_target(target, event, ctx),
        );
        dispatch.action.or_else(|| {
            let interaction_changed = dispatch.state_changed
                && (dispatch.broadcast
                    || matches!(event, Event::MouseMove { .. } | Event::PointerLeave));
            interaction_changed.then_some(WidgetAction::Consumed)
        })
    }

    fn child_target_for_focus(&self, focused_id: WidgetId) -> Option<ModalChildTarget> {
        if focused_id == MODAL_FRAME_CLOSE_BUTTON_ID {
            return Some(ModalChildTarget::CloseButton);
        }
        let mut content_focusable_ids = Vec::new();
        self.content.collect_focusable_ids(&mut content_focusable_ids);
        content_focusable_ids.contains(&focused_id).then_some(ModalChildTarget::Content)
    }
}

impl Widget for ModalFrame {
    fn set_rect(&mut self, rect: Rect, ctx: &mut LayoutCtx) {
        self.rect = Rect::new(0.0, 0.0, rect.w.max(0.0), rect.h.max(0.0));

        let application = ctx.theme.application_theme();
        self.close_button.set_style(Self::close_button_style(&self.style, application));

        let header_height =
            Self::logical_to_px(self.style.header_height_logical, ctx.dpi).min(self.rect.h);
        self.header_rect = Rect::new(0.0, 0.0, self.rect.w, header_height);
        match self.layout {
            ModalFrameLayout::Dialog => self.layout_dialog(header_height, ctx.dpi),
            ModalFrameLayout::Settings => self.layout_settings_panel(header_height, ctx.dpi),
        }
        let local_rect = |rect: Rect| Rect::new(0.0, 0.0, rect.w, rect.h);
        self.close_button.set_rect(local_rect(self.close_button_rect), ctx);
        self.title.set_rect(local_rect(self.title_rect), ctx);
        self.content.set_rect(local_rect(self.content_rect), ctx);
    }

    fn paint(&self, ctx: &mut PaintCtx) {
        let corner_radius = Self::logical_to_px(self.style.corner_radius_logical, ctx.dpi);
        match self.layout {
            ModalFrameLayout::Dialog => self.paint_dialog(ctx, corner_radius),
            ModalFrameLayout::Settings => {
                SettingsPanelColumns::paint_panel(self.rect, ctx, corner_radius)
            }
        }
        ctx.with_offset(self.title_rect.x, self.title_rect.y, |ctx| self.title.paint(ctx));
        ctx.with_offset(self.close_button_rect.x, self.close_button_rect.y, |ctx| {
            self.close_button.paint(ctx)
        });
        ctx.with_offset(self.content_rect.x, self.content_rect.y, |ctx| self.content.paint(ctx));
    }

    fn hit(&self, px: f32, py: f32) -> bool {
        self.rect.contains(px, py)
    }

    fn is_capturing(&self) -> bool {
        self.event_router.is_capturing() || self.content_is_capturing()
    }

    fn collect_focusable_ids(&self, output: &mut Vec<WidgetId>) {
        self.close_button.collect_focusable_ids(output);
        self.content.collect_focusable_ids(output);
    }

    fn set_keyboard_focus(&mut self, focused_id: Option<WidgetId>) {
        let focused_target = focused_id.and_then(|id| self.child_target_for_focus(id));
        self.event_router.set_focused_target(focused_target);
        self.close_button.set_keyboard_focus(focused_id);
        self.content.set_keyboard_focus(focused_id);
    }

    fn accessibility_node(&self, ctx: &AccessibilityContext) -> Option<AccessibilityNode> {
        if self.rect.w <= 0.0 || self.rect.h <= 0.0 {
            return None;
        }

        let mut node = AccessibilityNode::new(
            MODAL_FRAME_ACCESSIBILITY_ID,
            AccessibilityRole::Dialog,
            ctx.screen_bounds(self.rect),
        )
        .with_name(self.title_text.clone());
        self.title.collect_accessibility_nodes(
            &ctx.offset_by(self.title_rect.x, self.title_rect.y),
            &mut node.children,
        );
        self.close_button.collect_accessibility_nodes(
            &ctx.offset_by(self.close_button_rect.x, self.close_button_rect.y),
            &mut node.children,
        );
        self.content.collect_accessibility_nodes(
            &ctx.offset_by(self.content_rect.x, self.content_rect.y),
            &mut node.children,
        );
        Some(node)
    }

    fn on_accessibility_action(
        &mut self,
        request: &AccessibilityActionRequest,
    ) -> Option<WidgetAction> {
        if request.target == AccessibilityId::from(MODAL_FRAME_CLOSE_BUTTON_ID) {
            let action = self.close_button.on_accessibility_action(request)?;
            return match action {
                WidgetAction::Control(ControlAction::Activated { id })
                    if id == MODAL_FRAME_CLOSE_BUTTON_ID =>
                {
                    Some(WidgetAction::Overlay(crate::OverlayAction::DismissRequested))
                }
                _ => Some(action),
            };
        }
        self.content.on_accessibility_action(request)
    }

    fn on_event(&mut self, event: &Event, ctx: &mut EventCtx) -> Option<WidgetAction> {
        if matches!(event, Event::KeyDown(KeyCode::Escape, _)) {
            return Some(WidgetAction::Overlay(crate::OverlayAction::DismissRequested));
        }
        if matches!(
            event,
            Event::MouseDown { button: MouseButton::Right | MouseButton::Middle, .. }
        ) {
            return None;
        }
        if self.content_is_capturing()
            && matches!(
                event,
                Event::MouseMove { .. } | Event::MouseUp { .. } | Event::Wheel { .. }
            )
            && !self.event_router.is_capturing()
        {
            self.event_router.set_pointer_capture_target(Some(ModalChildTarget::Content));
        }

        let hit_target = match event {
            Event::MouseDown { px, py, .. }
            | Event::MouseMove { px, py }
            | Event::MouseUp { px, py, .. }
            | Event::Wheel { px, py, .. } => self.child_target_at(*px, *py),
            _ => None,
        };
        if matches!(event, Event::MouseDown { button: MouseButton::Left, .. })
            && let Some(target) = hit_target
        {
            self.event_router.set_focused_target(Some(target));
        }
        let route = self.event_router.route_event(event, hit_target);
        self.dispatch_route(route, event, ctx)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::measure::NoopMeasure;
    use crate::core::paint::{DrawCmd, DrawList};
    use crate::core::{
        AccessibilityAction, AccessibilityActionRequest, AccessibilityContext, AccessibilityId,
        AccessibilityRole, AccessibilityTree, Event, EventCtx, KeyCode, LayoutCtx, Modifiers,
        MouseButton, PaintCtx,
    };
    use crate::widgets::text_box::TextBox;
    use winit::window::CursorIcon;

    #[derive(Default)]
    struct StubContent {
        rect: Rect,
        events: Vec<Event>,
        next_action: Option<WidgetAction>,
        paint_count: usize,
        capture_active: bool,
        consume_mouse_move: bool,
        cursor_on_mouse_move: Option<CursorIcon>,
    }

    impl StubContent {
        fn consuming_mouse_move(mut self) -> Self {
            self.consume_mouse_move = true;
            self
        }

        fn with_capture(mut self, capture_active: bool) -> Self {
            self.capture_active = capture_active;
            self
        }

        fn with_mouse_move_cursor(mut self, cursor: CursorIcon) -> Self {
            self.cursor_on_mouse_move = Some(cursor);
            self
        }
    }

    impl Widget for StubContent {
        fn set_rect(&mut self, rect: Rect, _ctx: &mut LayoutCtx) {
            self.rect = rect;
        }

        fn paint(&self, _ctx: &mut PaintCtx) {}

        fn hit(&self, px: f32, py: f32) -> bool {
            self.rect.contains(px, py)
        }

        fn on_event(&mut self, event: &Event, ctx: &mut EventCtx) -> Option<WidgetAction> {
            self.events.push(event.clone());
            if matches!(event, Event::MouseMove { .. }) {
                if let Some(cursor) = self.cursor_on_mouse_move {
                    ctx.cursor_hint = Some(cursor);
                }
                if self.consume_mouse_move {
                    return Some(WidgetAction::Consumed);
                }
            }
            self.next_action.clone()
        }

        fn is_capturing(&self) -> bool {
            self.capture_active
        }

        fn as_any(&self) -> &dyn Any {
            self
        }

        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }
    }

    fn fixture_modal_with_content(content: Box<dyn Widget>) -> ModalFrame {
        let theme = crate::theme::test_theme();
        let mut measure = NoopMeasure;
        let mut layout_ctx =
            LayoutCtx { ui_measure: None, measure: &mut measure, theme: &theme, dpi: 1.0 };
        let mut modal = ModalFrame::new("Settings", content);
        modal.set_rect(Rect::new(0.0, 0.0, 320.0, 180.0), &mut layout_ctx);
        modal
    }

    fn fixture_modal() -> ModalFrame {
        fixture_modal_with_content(Box::new(StubContent::default()))
    }

    #[test]
    fn modal_frame_exposes_dialog_tree_and_routes_accessibility_actions() {
        let content_id = WidgetId(902);
        let mut modal = fixture_modal_with_content(Box::new(TextBox::with_id(content_id)));
        modal.set_keyboard_focus(Some(content_id));

        let node = modal
            .accessibility_node(&AccessibilityContext::new(30.0, 40.0))
            .expect("modal frame should expose dialog semantics");

        assert_eq!(node.role, AccessibilityRole::Dialog);
        assert_eq!(node.name.as_deref(), Some("Settings"));
        assert_eq!(node.children.len(), 3);
        assert_eq!(node.children[0].role, AccessibilityRole::StaticText);
        assert_eq!(node.children[1].role, AccessibilityRole::Button);
        assert_eq!(node.children[2].role, AccessibilityRole::TextField);
        assert_eq!(node.children[1].name.as_deref(), Some("关闭 Settings"));
        assert_eq!(node.children[2].bounds.x, 30.0 + modal.content_rect().x);
        assert_eq!(
            AccessibilityTree::new(node, Some(AccessibilityId::from(content_id))).validate(),
            Ok(())
        );

        assert_eq!(
            modal.on_accessibility_action(&AccessibilityActionRequest::new(
                AccessibilityId::from(MODAL_FRAME_CLOSE_BUTTON_ID),
                AccessibilityAction::Activate,
            )),
            Some(WidgetAction::Overlay(crate::OverlayAction::DismissRequested))
        );
    }

    #[test]
    fn ime_content_routing_reuses_the_original_text_allocation() {
        let event = Event::ImeCommit("modal-sensitive-ime-route".to_owned());
        let original_allocation = match &event {
            Event::ImeCommit(text) => text.as_ptr(),
            _ => unreachable!("test event is an IME commit"),
        };

        let local_event = ModalFrame::local_event(&event, Rect::new(8.0, 12.0, 100.0, 60.0));
        let local_allocation = match local_event.as_ref() {
            Event::ImeCommit(text) => text.as_ptr(),
            _ => unreachable!("local event must remain an IME commit"),
        };

        assert_eq!(local_allocation, original_allocation);
    }

    fn paint_for_test(modal: &ModalFrame) -> DrawList {
        let theme = crate::theme::test_theme();
        let mut draw_list = DrawList::new();
        let mut shaper = shaping::Shaper::new().expect("test shaper should initialize");
        let mut paint_ctx = PaintCtx {
            global_alpha: 1.0,
            list: &mut draw_list,
            theme: &theme,
            dpi: 1.0,
            shaper: Some(&mut shaper),
        };
        modal.paint(&mut paint_ctx);
        draw_list
    }

    fn click_close(modal: &mut ModalFrame) -> Option<WidgetAction> {
        let theme = crate::theme::test_theme();
        let mut ctx = EventCtx::new(&theme, 1.0);
        modal.on_event(
            &Event::MouseDown { px: 294.0, py: 14.0, button: MouseButton::Left },
            &mut ctx,
        );
        modal.on_event(&Event::MouseUp { px: 294.0, py: 14.0, button: MouseButton::Left }, &mut ctx)
    }

    fn key_escape(modal: &mut ModalFrame) -> Option<WidgetAction> {
        let theme = crate::theme::test_theme();
        let mut ctx = EventCtx::new(&theme, 1.0);
        modal.on_event(&Event::KeyDown(KeyCode::Escape, Modifiers::NONE), &mut ctx)
    }

    fn stub_content(modal: &mut ModalFrame) -> &mut StubContent {
        modal
            .content_as_any_mut()
            .downcast_mut::<StubContent>()
            .expect("modal test content should be downcastable")
    }

    fn is_modal_surface(cmd: &DrawCmd) -> bool {
        matches!(cmd, DrawCmd::FillRect { rect, .. } if *rect == Rect::new(0.0, 0.0, 320.0, 180.0))
    }

    #[test]
    fn modal_close_icon_is_centered_in_its_button_at_multiple_scales() {
        const CENTER_TOLERANCE_PX: f32 = 0.001;
        let theme = crate::theme::test_theme();
        for dpi in [1.0, 1.25, 1.5, 2.0] {
            let mut modal = fixture_modal();
            let mut measure = NoopMeasure;
            modal.set_rect(
                Rect::new(0.0, 0.0, 320.0 * dpi, 180.0 * dpi),
                &mut LayoutCtx { ui_measure: None, measure: &mut measure, theme: &theme, dpi },
            );
            let mut draw_list = DrawList::new();
            modal.paint(&mut PaintCtx {
                global_alpha: 1.0,
                list: &mut draw_list,
                theme: &theme,
                dpi,
                shaper: None,
            });
            let vertices: Vec<_> = draw_list
                .cmds
                .iter()
                .filter_map(|command| match command {
                    DrawCmd::FillTriangle { p0, p1, p2, .. } => Some([*p0, *p1, *p2]),
                    _ => None,
                })
                .flatten()
                .collect();
            assert!(!vertices.is_empty(), "close icon must be painted");
            let button = modal.close_button_rect;
            for (axis, expected_center) in
                [button.x + button.w * 0.5, button.y + button.h * 0.5].into_iter().enumerate()
            {
                let minimum =
                    vertices.iter().map(|point| point[axis]).fold(f32::INFINITY, f32::min);
                let maximum =
                    vertices.iter().map(|point| point[axis]).fold(f32::NEG_INFINITY, f32::max);
                let icon_center = (minimum + maximum) * 0.5;
                assert!(
                    (icon_center - expected_center).abs() < CENTER_TOLERANCE_PX,
                    "close icon center {icon_center} must match button center {expected_center} on axis {axis} at scale {dpi}"
                );
            }
        }
    }

    #[test]
    fn modal_frame_paints_surface_and_requests_close() {
        let mut modal = fixture_modal();

        assert!(paint_for_test(&modal).cmds.iter().any(is_modal_surface));
        assert_eq!(
            click_close(&mut modal),
            Some(WidgetAction::Overlay(crate::OverlayAction::DismissRequested))
        );
        assert_eq!(
            key_escape(&mut modal),
            Some(WidgetAction::Overlay(crate::OverlayAction::DismissRequested))
        );
    }

    #[test]
    fn modal_close_button_is_focusable_and_activates_from_keyboard() {
        let mut modal = fixture_modal();
        let mut focusable_ids = Vec::new();
        modal.collect_focusable_ids(&mut focusable_ids);
        assert_eq!(focusable_ids.first(), Some(&MODAL_FRAME_CLOSE_BUTTON_ID));

        modal.set_keyboard_focus(Some(MODAL_FRAME_CLOSE_BUTTON_ID));
        let theme = crate::theme::test_theme();
        let mut ctx = EventCtx::new(&theme, 1.0);
        for key in [KeyCode::Enter, KeyCode::Char(' ')] {
            assert_eq!(
                modal.on_event(&Event::KeyDown(key, Modifiers::NONE), &mut ctx),
                Some(WidgetAction::Overlay(crate::OverlayAction::DismissRequested))
            );
        }
    }

    #[test]
    fn modal_frame_routes_keyboard_and_ime_to_the_content_focus_scope_by_default() {
        let mut modal = fixture_modal();
        let theme = crate::theme::test_theme();
        let mut ctx = EventCtx::new(&theme, 1.0);

        assert_eq!(
            modal.on_event(&Event::KeyDown(KeyCode::Char('x'), Modifiers::NONE), &mut ctx),
            None
        );
        assert_eq!(modal.on_event(&Event::ImeCommit("输入".to_owned()), &mut ctx), None);

        assert_eq!(
            stub_content(&mut modal).events,
            vec![
                Event::KeyDown(KeyCode::Char('x'), Modifiers::NONE),
                Event::ImeCommit("输入".to_owned()),
            ]
        );
    }

    #[test]
    fn modal_frame_passes_child_actions_through_without_rewriting() {
        let mut modal = fixture_modal();
        let child = modal
            .content_as_any_mut()
            .downcast_mut::<StubContent>()
            .expect("modal test content should be downcastable");
        child.next_action = Some(WidgetAction::Consumed);

        let theme = crate::theme::test_theme();
        let mut ctx = EventCtx::new(&theme, 1.0);
        let action = modal.on_event(
            &Event::MouseDown { px: 20.0, py: 60.0, button: MouseButton::Left },
            &mut ctx,
        );

        assert_eq!(action, Some(WidgetAction::Consumed));
    }

    #[test]
    fn content_as_any_mut_exposes_inner_widget() {
        let mut modal = fixture_modal();
        let child = modal
            .content_as_any_mut()
            .downcast_mut::<StubContent>()
            .expect("modal test content should be downcastable");

        child.paint_count = 42;

        let updated = modal
            .content_as_any_mut()
            .downcast_mut::<StubContent>()
            .expect("modal test content should remain downcastable");
        assert_eq!(updated.paint_count, 42);
    }

    #[test]
    fn modal_frame_reports_capture_and_releases_pressed_content_after_mouse_up_outside_frame() {
        let mut modal = fixture_modal();
        let theme = crate::theme::test_theme();
        let mut ctx = EventCtx::new(&theme, 1.0);
        let down_px = modal.content_rect.x + 18.0;
        let down_py = modal.content_rect.y + 10.0;
        let outside_px = modal.rect.w + 24.0;
        let outside_py = modal.rect.h + 16.0;

        assert!(!modal.is_capturing());
        assert_eq!(
            modal.on_event(
                &Event::MouseDown { px: down_px, py: down_py, button: MouseButton::Left },
                &mut ctx,
            ),
            None
        );
        assert!(modal.is_capturing());

        assert_eq!(
            modal.on_event(&Event::MouseMove { px: outside_px, py: outside_py }, &mut ctx),
            None
        );
        assert!(modal.is_capturing());

        assert_eq!(
            modal.on_event(
                &Event::MouseUp { px: outside_px, py: outside_py, button: MouseButton::Left },
                &mut ctx,
            ),
            None
        );
        assert!(!modal.is_capturing());

        let expected_events = vec![
            Event::MouseDown {
                px: down_px - modal.content_rect.x,
                py: down_py - modal.content_rect.y,
                button: MouseButton::Left,
            },
            Event::MouseMove {
                px: outside_px - modal.content_rect.x,
                py: outside_py - modal.content_rect.y,
            },
            Event::MouseUp {
                px: outside_px - modal.content_rect.x,
                py: outside_py - modal.content_rect.y,
                button: MouseButton::Left,
            },
        ];
        let child = stub_content(&mut modal);
        assert_eq!(child.events, expected_events);
    }

    #[test]
    fn modal_leave_preserves_close_press_and_cancel_clears_all_pointer_state() {
        let mut modal = fixture_modal();
        let theme = crate::theme::test_theme();
        let mut ctx = EventCtx::new(&theme, 1.0);
        let close_px = modal.close_button_rect.x + modal.close_button_rect.w * 0.5;
        let close_py = modal.close_button_rect.y + modal.close_button_rect.h * 0.5;

        assert!(
            modal
                .on_event(
                    &Event::MouseDown { px: close_px, py: close_py, button: MouseButton::Left },
                    &mut ctx,
                )
                .is_some()
        );
        assert!(modal.is_capturing());

        assert_eq!(modal.on_event(&Event::PointerLeave, &mut ctx), Some(WidgetAction::Consumed));
        assert!(modal.is_capturing());

        assert_eq!(
            modal.on_event(&Event::InteractionCancel, &mut ctx),
            Some(WidgetAction::Consumed)
        );
        assert!(!modal.is_capturing());
        assert_eq!(modal.on_event(&Event::InteractionCancel, &mut ctx), None);
        assert_eq!(
            modal.on_event(
                &Event::MouseUp { px: close_px, py: close_py, button: MouseButton::Left },
                &mut ctx,
            ),
            None
        );

        assert_eq!(
            stub_content(&mut modal).events,
            vec![Event::InteractionCancel, Event::InteractionCancel]
        );
    }

    #[test]
    fn modal_frame_reflects_content_capture_and_routes_mouse_move_directly_to_content() {
        let mut modal = fixture_modal_with_content(Box::new(
            StubContent::default()
                .with_capture(true)
                .consuming_mouse_move()
                .with_mouse_move_cursor(CursorIcon::Crosshair),
        ));
        let theme = crate::theme::test_theme();
        let mut ctx = EventCtx::new(&theme, 1.0);
        let move_px = modal.close_button_rect.x + modal.close_button_rect.w * 0.5;
        let move_py = modal.close_button_rect.y + modal.close_button_rect.h * 0.5;

        assert!(modal.is_capturing());
        assert_eq!(
            modal.on_event(&Event::MouseMove { px: move_px, py: move_py }, &mut ctx),
            Some(WidgetAction::Consumed)
        );
        assert_eq!(ctx.cursor_hint, Some(CursorIcon::Crosshair));

        let expected_events = vec![Event::MouseMove {
            px: move_px - modal.content_rect.x,
            py: move_py - modal.content_rect.y,
        }];
        let child = stub_content(&mut modal);
        assert_eq!(child.events, expected_events);
    }

    #[test]
    fn modal_frame_sends_pointer_leave_before_switching_hover_to_close_button() {
        let mut modal = fixture_modal_with_content(Box::new(
            StubContent::default()
                .consuming_mouse_move()
                .with_mouse_move_cursor(CursorIcon::Crosshair),
        ));
        let theme = crate::theme::test_theme();
        let mut first_ctx = EventCtx::new(&theme, 1.0);
        let content_px = modal.content_rect.x + 12.0;
        let content_py = modal.content_rect.y + 8.0;
        let close_px = modal.close_button_rect.x + modal.close_button_rect.w * 0.5;
        let close_py = modal.close_button_rect.y + modal.close_button_rect.h * 0.5;

        assert_eq!(
            modal.on_event(&Event::MouseMove { px: content_px, py: content_py }, &mut first_ctx),
            Some(WidgetAction::Consumed)
        );
        assert_eq!(first_ctx.cursor_hint, Some(CursorIcon::Crosshair));

        let mut second_ctx = EventCtx::new(&theme, 1.0);
        assert_eq!(
            modal.on_event(&Event::MouseMove { px: close_px, py: close_py }, &mut second_ctx),
            Some(WidgetAction::Consumed)
        );
        assert_eq!(second_ctx.cursor_hint, Some(CursorIcon::Pointer));

        let expected_events = vec![
            Event::MouseMove {
                px: content_px - modal.content_rect.x,
                py: content_py - modal.content_rect.y,
            },
            Event::PointerLeave,
        ];
        let child = stub_content(&mut modal);
        assert_eq!(child.events, expected_events);
    }

    #[test]
    fn modal_frame_clears_hover_when_pointer_moves_into_header_gap() {
        let mut modal = fixture_modal_with_content(Box::new(
            StubContent::default()
                .consuming_mouse_move()
                .with_mouse_move_cursor(CursorIcon::Crosshair),
        ));
        let theme = crate::theme::test_theme();
        let content_px = modal.content_rect.x + 10.0;
        let content_py = modal.content_rect.y + 10.0;
        let header_gap_px = modal.title_rect.x + 8.0;
        let header_gap_py = modal.header_rect.y + modal.header_rect.h * 0.5;

        let mut first_ctx = EventCtx::new(&theme, 1.0);
        assert_eq!(
            modal.on_event(&Event::MouseMove { px: content_px, py: content_py }, &mut first_ctx),
            Some(WidgetAction::Consumed)
        );

        let mut second_ctx = EventCtx::new(&theme, 1.0);
        assert_eq!(
            modal.on_event(
                &Event::MouseMove { px: header_gap_px, py: header_gap_py },
                &mut second_ctx,
            ),
            Some(WidgetAction::Consumed)
        );
        assert_eq!(second_ctx.cursor_hint, None);

        let mut third_ctx = EventCtx::new(&theme, 1.0);
        assert_eq!(
            modal.on_event(
                &Event::MouseMove { px: header_gap_px, py: header_gap_py },
                &mut third_ctx,
            ),
            None
        );

        let expected_events = vec![
            Event::MouseMove {
                px: content_px - modal.content_rect.x,
                py: content_py - modal.content_rect.y,
            },
            Event::PointerLeave,
        ];
        let child = stub_content(&mut modal);
        assert_eq!(child.events, expected_events);
    }

    #[test]
    fn modal_frame_paints_header_with_rounded_top_fill_and_square_bottom_cover() {
        let modal = fixture_modal();
        let draw_list = paint_for_test(&modal);
        let corner_radius = ModalFrame::logical_to_px(modal.style.corner_radius_logical, 1.0);
        let square_cover_rect = Rect::new(
            modal.header_rect.x,
            modal.header_rect.y + corner_radius,
            modal.header_rect.w,
            modal.header_rect.h - corner_radius,
        );

        assert!(draw_list.cmds.iter().any(|cmd| {
            matches!(
                cmd,
                DrawCmd::FillRect { rect, radius, .. }
                    if *rect == modal.header_rect && *radius == corner_radius
            )
        }));
        assert!(draw_list.cmds.iter().any(|cmd| {
            matches!(
                cmd,
                DrawCmd::FillRect { rect, radius, .. }
                    if *rect == square_cover_rect && *radius == 0.0
            )
        }));
    }
}
