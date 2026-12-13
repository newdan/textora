use winit::window::CursorIcon;

use super::{EventCtx, Rect, WidgetAction};

/// Tracks a hovered region separately from the region that captured the press.
pub(crate) struct ControlPointer<Region = ()> {
    pub(crate) hovered: Option<Region>,
    pub(crate) pressed: Option<Region>,
}

impl<Region> Default for ControlPointer<Region> {
    fn default() -> Self {
        Self { hovered: None, pressed: None }
    }
}

pub(crate) enum PointerRelease<Region> {
    Uncaptured,
    Cancelled,
    Activated(Region),
}

impl<Region: Copy + Eq> ControlPointer<Region> {
    pub(crate) fn update_hover(&mut self, region: Option<Region>, ctx: &mut EventCtx) -> bool {
        if region.is_some() {
            ctx.cursor_hint = Some(CursorIcon::Pointer);
        }
        std::mem::replace(&mut self.hovered, region) != region
    }

    pub(crate) fn leave(&mut self) -> Option<WidgetAction> {
        self.hovered.take().map(|_| WidgetAction::Consumed)
    }

    pub(crate) fn cancel(&mut self) -> Option<WidgetAction> {
        let changed = self.hovered.take().is_some() | self.pressed.take().is_some();
        changed.then_some(WidgetAction::Consumed)
    }

    pub(crate) fn release_at(&mut self, region: Option<Region>) -> PointerRelease<Region> {
        let Some(pressed) = self.pressed.take() else {
            return PointerRelease::Uncaptured;
        };
        self.hovered = region;
        if region == Some(pressed) {
            PointerRelease::Activated(pressed)
        } else {
            PointerRelease::Cancelled
        }
    }
}

pub(crate) fn blend_color(base: [f32; 4], target: [f32; 4], factor: f32) -> [f32; 4] {
    std::array::from_fn(|index| base[index] + (target[index] - base[index]) * factor)
}

pub(crate) fn apply_alpha(mut color: [f32; 4], alpha: f32) -> [f32; 4] {
    color[3] *= alpha;
    color
}

pub(crate) fn control_alpha(alpha: f32, enabled: bool) -> f32 {
    const DISABLED_ALPHA_FACTOR: f32 = 0.5;
    if enabled { alpha } else { alpha * DISABLED_ALPHA_FACTOR }
}

pub(crate) fn paint_focus_ring(ctx: &mut super::PaintCtx, rect: Rect, corner_radius: f32) {
    let color = apply_alpha(ctx.theme.application_theme().focus_ring, ctx.global_alpha);
    let width = ctx.theme.control_metrics().focus_ring_width_logical * ctx.dpi;
    ctx.list.stroke_rounded(rect, color, corner_radius, width);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_without_capture_preserves_hover() {
        let mut pointer = ControlPointer { hovered: Some(()), pressed: None };

        assert!(matches!(pointer.release_at(None), PointerRelease::Uncaptured));
        assert_eq!(pointer.hovered, Some(()));
    }
}
