use std::any::Any;

use crate::core::interactive::{ControlPointer, PointerRelease};
use crate::core::widget::{ControlAction, WidgetId};
use crate::core::{
    AccessibilityAction, AccessibilityActionRequest, AccessibilityContext, AccessibilityId,
    AccessibilityNode, AccessibilityRole, Event, EventCtx, KeyCode, LayoutCtx, Modifiers,
    MouseButton, PaintCtx, Rect, Widget, WidgetAction,
};

#[derive(PartialEq)]
pub(super) enum PressMode {
    Activate,
    Toggle,
}

impl PressMode {
    fn action(&self) -> AccessibilityAction {
        match self {
            Self::Activate => AccessibilityAction::Activate,
            Self::Toggle => AccessibilityAction::Toggle,
        }
    }
}

pub(super) trait PressBehavior {
    const ROLE: AccessibilityRole;
    const MODE: PressMode;
    fn render(&self, ctx: &mut PaintCtx);
    fn describe(&self, node: AccessibilityNode) -> AccessibilityNode;
    fn activate(&mut self) -> ControlAction;
}

#[derive(PartialEq)]
enum Focus {
    Disabled,
    Unfocused,
    Focused,
}

pub struct Pressable<Content> {
    pub(super) content: Content,
    pub(super) id: WidgetId,
    pub(super) rect: Rect,
    pub(super) pointer: ControlPointer,
    focus: Focus,
    accessibility_label: Option<String>,
}

impl<Content> Pressable<Content> {
    pub(super) fn with_content(id: WidgetId, content: Content) -> Self {
        Self {
            id,
            content,
            rect: Rect::ZERO,
            pointer: ControlPointer::default(),
            focus: Focus::Unfocused,
            accessibility_label: None,
        }
    }

    pub(super) fn focused(&self) -> bool {
        self.focus == Focus::Focused
    }

    fn request_focus(&self) -> WidgetAction {
        WidgetAction::Control(ControlAction::FocusRequested { id: self.id })
    }

    pub fn is_enabled(&self) -> bool {
        self.focus != Focus::Disabled
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        if !enabled {
            self.focus = Focus::Disabled;
            self.pointer = ControlPointer::default();
        } else if !self.is_enabled() {
            self.focus = Focus::Unfocused;
        }
    }

    pub fn set_accessibility_label(&mut self, label: Option<String>) {
        self.accessibility_label = label;
    }
}

impl<Content: 'static> Widget for Pressable<Content>
where
    Self: PressBehavior,
{
    fn set_rect(&mut self, rect: Rect, _ctx: &mut LayoutCtx) {
        self.rect = rect;
    }

    fn paint(&self, ctx: &mut PaintCtx) {
        self.render(ctx);
    }

    fn hit(&self, px: f32, py: f32) -> bool {
        self.rect.contains(px, py)
    }

    fn id(&self) -> Option<WidgetId> {
        Some(self.id)
    }

    fn is_focusable(&self) -> bool {
        self.is_enabled()
    }

    fn set_keyboard_focus(&mut self, focused_id: Option<WidgetId>) {
        if self.is_enabled() {
            self.focus =
                if focused_id == Some(self.id) { Focus::Focused } else { Focus::Unfocused };
        }
    }

    fn accessibility_node(&self, ctx: &AccessibilityContext) -> Option<AccessibilityNode> {
        let mut node =
            AccessibilityNode::new(self.id.into(), Self::ROLE, ctx.screen_bounds(self.rect))
                .with_disabled(!self.is_enabled())
                .with_focused(self.focused());
        node.name = self.accessibility_label.clone();
        if self.is_enabled() {
            node.actions.extend([AccessibilityAction::Focus, Self::MODE.action()]);
        }
        Some(self.describe(node))
    }

    fn on_accessibility_action(
        &mut self,
        request: &AccessibilityActionRequest,
    ) -> Option<WidgetAction> {
        if !self.is_enabled() || request.target != AccessibilityId::from(self.id) {
            return None;
        }
        match request.action {
            AccessibilityAction::Focus => Some(self.request_focus()),
            action if action == Self::MODE.action() || action == AccessibilityAction::Activate => {
                Some(WidgetAction::Control(self.activate()))
            }
            _ => None,
        }
    }

    fn on_event(&mut self, event: &Event, ctx: &mut EventCtx) -> Option<WidgetAction> {
        if !self.is_enabled() {
            return None;
        }
        let toggles = Self::MODE == PressMode::Toggle;
        let region = |x, y| self.rect.contains(x, y).then_some(());
        match event {
            Event::MouseMove { px, py } => {
                self.pointer.update_hover(region(*px, *py), ctx).then_some(WidgetAction::Consumed)
            }
            Event::PointerLeave => self.pointer.leave(),
            Event::InteractionCancel => self.pointer.cancel(),
            Event::MouseDown { px, py, button: MouseButton::Left } => {
                let hit = region(*px, *py);
                if toggles {
                    self.pointer.update_hover(hit, ctx);
                } else if hit.is_none() {
                    return None;
                }
                self.pointer.pressed = hit;
                hit?;
                Some(if self.focused() { WidgetAction::Consumed } else { self.request_focus() })
            }
            Event::MouseUp { px, py, button: MouseButton::Left } => {
                let hit = region(*px, *py);
                if toggles {
                    self.pointer.update_hover(hit, ctx);
                }
                match self.pointer.release_at(hit) {
                    PointerRelease::Activated(()) => Some(WidgetAction::Control(self.activate())),
                    PointerRelease::Cancelled if !toggles => Some(WidgetAction::Consumed),
                    _ => None,
                }
            }
            Event::KeyDown(key, modifiers)
                if self.focused()
                    && *modifiers == Modifiers::NONE
                    && (*key == KeyCode::Char(' ') || (!toggles && *key == KeyCode::Enter)) =>
            {
                Some(WidgetAction::Control(self.activate()))
            }
            _ => None,
        }
    }

    fn is_capturing(&self) -> bool {
        self.pointer.pressed.is_some()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}
