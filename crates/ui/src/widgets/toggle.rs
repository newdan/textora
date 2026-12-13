use super::pressable::{PressBehavior, PressMode, Pressable};
use crate::core::interactive::{apply_alpha, blend_color, control_alpha};
use crate::core::widget::ControlAction;
use crate::core::{AccessibilityNode, AccessibilityRole, PaintCtx, WidgetId};

type Color = [f32; 4];

const BORDER_HOVER_BLEND: f32 = 0.22;
const BORDER_WIDTH_LOGICAL: f32 = 1.0;

pub enum CheckMark {}
pub enum SlidingThumb {}

pub(super) trait ToggleAppearance {
    const ROLE: AccessibilityRole;
    fn draw(&self, ctx: &mut PaintCtx, border_width: f32);
}

pub struct ToggleState<Style> {
    style: std::marker::PhantomData<Style>,
    checked: bool,
}

pub type Toggle<Style> = Pressable<ToggleState<Style>>;

impl<Style> Toggle<Style> {
    pub fn new(id: WidgetId, checked: bool) -> Self {
        Self::with_content(id, ToggleState { style: std::marker::PhantomData, checked })
    }

    pub fn checked(&self) -> bool {
        self.content.checked
    }

    pub fn set_checked(&mut self, checked: bool) {
        self.content.checked = checked;
    }

    pub(super) fn tint(&self, ctx: &PaintCtx, color: Color) -> Color {
        apply_alpha(color, control_alpha(ctx.global_alpha, self.is_enabled()))
    }

    pub(super) fn hover_color(
        &self,
        ctx: &PaintCtx,
        base: Color,
        target: Color,
        factor: f32,
    ) -> Color {
        let color =
            if self.pointer.hovered.is_some() { blend_color(base, target, factor) } else { base };
        self.tint(ctx, color)
    }

    pub(super) fn outline(&self, ctx: &PaintCtx, base: Color) -> Color {
        let theme = ctx.theme.application_theme();
        if self.focused() {
            return self.tint(ctx, theme.focus_ring);
        }
        self.hover_color(ctx, base, theme.text_primary, BORDER_HOVER_BLEND)
    }
}

impl<Style> PressBehavior for Toggle<Style>
where
    Self: ToggleAppearance,
{
    const ROLE: AccessibilityRole = <Self as ToggleAppearance>::ROLE;
    const MODE: PressMode = PressMode::Toggle;

    fn describe(&self, node: AccessibilityNode) -> AccessibilityNode {
        node.with_checked(self.checked())
    }

    fn activate(&mut self) -> ControlAction {
        self.set_checked(!self.checked());
        ControlAction::Toggled { id: self.id, checked: self.checked() }
    }

    fn render(&self, ctx: &mut PaintCtx) {
        if self.rect.w <= 0.0 || self.rect.h <= 0.0 {
            return;
        }
        let width = if self.focused() {
            ctx.theme.control_metrics().focus_ring_width_logical
        } else {
            BORDER_WIDTH_LOGICAL
        };
        self.draw(ctx, width * ctx.dpi);
    }
}

#[cfg(test)]
mod tests {
    use crate::core::{
        AccessibilityAction, AccessibilityActionRequest, AccessibilityContext, Widget, WidgetId,
    };
    use crate::widgets::{checkbox::Checkbox, switch::Switch};

    #[test]
    fn activation_is_scoped_to_the_target_and_preserves_concrete_widget_types() {
        let mut checkbox = Checkbox::new(WidgetId(1), false);
        let mut switch = Switch::new(WidgetId(2), false);
        let context = AccessibilityContext::new(0.0, 0.0);
        let mut controls: [&mut dyn Widget; 2] = [&mut checkbox, &mut switch];
        assert!(controls[0].as_any().is::<Checkbox>());
        assert!(!controls[0].as_any().is::<Switch>());
        assert!(controls[1].as_any_mut().is::<Switch>());
        for (target, expected) in [(WidgetId(1), [true, false]), (WidgetId(2), [true, true])] {
            let request =
                AccessibilityActionRequest::new(target.into(), AccessibilityAction::Activate);
            for (control, checked) in controls.iter_mut().zip(expected) {
                let targeted = control.id() == Some(target);
                assert_eq!(control.on_accessibility_action(&request).is_some(), targeted);
                let node = control.accessibility_node(&context).expect("toggle has a node");
                assert_eq!(node.state.checked, Some(checked));
            }
        }
    }
}
