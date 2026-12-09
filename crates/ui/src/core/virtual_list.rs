use super::widget::ControlAction;
use super::{
    AccessibilityAction, AccessibilityActionRequest, AccessibilityContext, AccessibilityId,
    AccessibilityNode, AccessibilityRole, Event, EventCtx, KeyCode, Modifiers, MouseButton, Rect,
    WidgetAction, WidgetId,
};
use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Orientation {
    Vertical,
    Horizontal,
}

/// Uniform rows use the same axis for clipping, picking and layout.
pub(crate) struct UniformRows {
    pub rect: Rect,
    pub orientation: Orientation,
    pub padding: f32,
    pub extent: f32,
    pub offset: f32,
}

impl UniformRows {
    fn span(&self) -> f32 {
        match self.orientation {
            Orientation::Vertical => self.rect.h,
            Orientation::Horizontal => self.rect.w,
        }
    }

    pub fn visible(&self, count: usize) -> Range<usize> {
        if self.extent <= 0.0 {
            return 0..count;
        }
        let start = self.offset - self.padding;
        let first = ((start / self.extent).ceil() as usize).min(count);
        let end = (((start + self.span()) / self.extent).floor() as usize).min(count);
        first..end.max(first)
    }

    pub fn intersecting(&self, count: usize) -> Range<usize> {
        if self.extent <= 0.0 {
            return 0..0;
        }
        let start = self.offset - self.padding;
        let first = (start / self.extent).floor() as usize;
        let end = ((start + self.span()) / self.extent).ceil() as usize;
        first.min(count)..end.min(count)
    }

    pub fn bounds(&self, index: usize) -> Rect {
        let start = self.padding + index as f32 * self.extent - self.offset;
        let r = self.rect;
        match self.orientation {
            Orientation::Vertical => Rect::new(r.x, r.y + start, r.w, self.extent),
            Orientation::Horizontal => Rect::new(r.x + start, r.y, self.extent, r.h),
        }
    }

    pub fn hit(&self, x: f32, y: f32) -> Option<usize> {
        if !self.rect.contains(x, y) || self.extent <= 0.0 {
            return None;
        }
        let position = match self.orientation {
            Orientation::Vertical => y - self.rect.y,
            Orientation::Horizontal => x - self.rect.x,
        };
        let index = ((position + self.offset - self.padding) / self.extent).floor() as usize;
        self.bounds(index).contains(x, y).then_some(index)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RowHit {
    Row(usize),
    Close(usize),
}

impl RowHit {
    pub fn index(self) -> usize {
        match self {
            Self::Row(i) | Self::Close(i) => i,
        }
    }
    fn action(self) -> ListEvent {
        match self {
            Self::Row(i) => ListEvent::Select(i),
            Self::Close(i) => ListEvent::Close(i),
        }
    }
}

pub(crate) enum ListEvent {
    Consumed,
    Focus(WidgetId),
    Hover(Option<usize>),
    Select(usize),
    Activate(usize),
    Close(usize),
    Context(usize, (f32, f32)),
    Scroll(f32),
}

/// Shared by keyed tree and card rows, including their product input projections.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RowSelection {
    #[default]
    Unselected,
    Selected,
}
impl From<bool> for RowSelection {
    fn from(selected: bool) -> Self {
        if selected { Self::Selected } else { Self::Unselected }
    }
}

/// Immediate lists select on press and follow the keyboard. Deferred lists
/// move keyboard focus separately and commit only a matching press/release.
#[derive(Clone, Copy, Debug)]
pub(crate) enum SelectionPolicy {
    Immediate,
    Deferred(Orientation),
    RowOnPress(Orientation),
}

impl SelectionPolicy {
    pub(crate) fn orientation(self) -> Orientation {
        match self {
            Self::Immediate => Orientation::Vertical,
            Self::Deferred(axis) | Self::RowOnPress(axis) => axis,
        }
    }
}

#[derive(Default, Debug)]
pub(crate) struct VirtualListState {
    pub id: Option<WidgetId>,
    pub focused: bool,
    pub active: Option<usize>,
    pub focus: Option<usize>,
    pub hover: Option<RowHit>,
    pub(crate) pressed: Option<RowHit>,
    pub page_size: usize,
}

impl VirtualListState {
    pub fn accessibility_root(
        &self,
        ctx: &AccessibilityContext,
        rect: Rect,
        role: AccessibilityRole,
        label: &str,
    ) -> Option<AccessibilityNode> {
        let id = self.id?;
        (rect.w > 0.0 && rect.h > 0.0).then(|| {
            AccessibilityNode::new(id.into(), role, ctx.screen_bounds(rect))
                .with_name(label)
                .with_focused(self.focused)
                .with_action(AccessibilityAction::Focus)
        })
    }

    pub fn focus_action(&self, request: &AccessibilityActionRequest) -> Option<WidgetAction> {
        let id = self.id?;
        (request.target == id.into() && request.action == AccessibilityAction::Focus)
            .then_some(WidgetAction::Control(ControlAction::FocusRequested { id }))
    }

    pub fn capturing(&self) -> bool {
        self.pressed.is_some()
    }
    pub fn hovered(&self) -> Option<usize> {
        self.hover.map(RowHit::index)
    }
    pub fn reconcile(&mut self, count: usize, selectable: impl Fn(usize) -> bool) {
        let valid = |i: &usize| *i < count && selectable(*i);
        self.pressed = self.pressed.filter(|hit| valid(&hit.index()));
        self.hover = self.hover.filter(|hit| valid(&hit.index()));
        self.focus = self.focus.filter(valid).or_else(|| (0..count).find(valid));
    }

    /// Replace a keyed model without letting a reordered row inherit another row's state.
    pub fn sync_keyed_rows<R, K: Eq + std::hash::Hash>(
        &mut self,
        old: &[R],
        new: &mut [R],
        key: impl Fn(&R) -> K,
        selection: impl Fn(&mut R) -> &mut RowSelection,
    ) {
        debug_assert!(
            {
                let mut seen = std::collections::HashSet::new();
                new.iter().all(|row| seen.insert(key(row)))
            },
            "row keys must be unique"
        );
        let explicit = new.iter_mut().position(|row| *selection(row) == RowSelection::Selected);
        let remap = |index: usize| {
            let previous = key(old.get(index)?);
            new.iter().position(|row| key(row) == previous)
        };
        let remap_hit = |target: RowHit| {
            let i = remap(target.index())?;
            Some(match target {
                RowHit::Close(_) => RowHit::Close(i),
                RowHit::Row(_) => RowHit::Row(i),
            })
        };
        self.active = explicit.or_else(|| self.active.and_then(remap));
        self.focus = self.focus.and_then(remap);
        self.hover = self.hover.and_then(remap_hit);
        self.pressed = self.pressed.and_then(remap_hit);
        for (index, row) in new.iter_mut().enumerate() {
            *selection(row) = RowSelection::from(self.active == Some(index));
        }
    }

    pub fn select<R>(
        &mut self,
        index: usize,
        rows: &mut [R],
        selection: impl Fn(&mut R) -> &mut RowSelection,
    ) {
        if let Some(previous) = self.active.replace(index).and_then(|i| rows.get_mut(i)) {
            *selection(previous) = RowSelection::Unselected;
        }
        *selection(&mut rows[index]) = RowSelection::Selected;
    }

    fn keyboard(
        &mut self,
        policy: SelectionPolicy,
        key: KeyCode,
        modifiers: Modifiers,
        count: usize,
        selectable: impl Fn(usize) -> bool,
    ) -> Option<ListEvent> {
        use KeyCode::*;
        let current = match policy {
            SelectionPolicy::Immediate if self.id.is_none() || self.focused => self.active,
            SelectionPolicy::Deferred(_) | SelectionPolicy::RowOnPress(_)
                if self.focused && modifiers == Modifiers::NONE =>
            {
                self.focus
            }
            _ => return None,
        };
        let at = current.unwrap_or(0);
        let next = match (policy.orientation(), key) {
            (_, Enter) => return current.map(ListEvent::Activate),
            (_, Char(' ')) if !matches!(policy, SelectionPolicy::Immediate) => {
                return current.map(ListEvent::Activate);
            }
            (_, PageUp | PageDown) if matches!(policy, SelectionPolicy::Immediate) => {
                let step = self.page_size.max(1);
                let target = if key == PageDown {
                    at.saturating_add(step).min(count.saturating_sub(1))
                } else {
                    at.saturating_sub(step)
                };
                if key == PageDown {
                    (target..count)
                        .find(|&i| selectable(i))
                        .or_else(|| (at..target).rfind(|&i| selectable(i)))
                } else {
                    (0..=target)
                        .rev()
                        .find(|&i| i < count && selectable(i))
                        .or_else(|| (target..at.min(count)).find(|&i| selectable(i)))
                }
            }
            (_, Home) => (0..count).find(|&i| selectable(i)),
            (_, End) => (0..count).rfind(|&i| selectable(i)),
            (Orientation::Vertical, Down) | (Orientation::Horizontal, Right) => (at + 1..count)
                .find(|&i| selectable(i))
                .or_else(|| (at < count && selectable(at)).then_some(at)),
            (Orientation::Vertical, Up) | (Orientation::Horizontal, Left) => (0..at)
                .rfind(|&i| selectable(i))
                .or_else(|| (at < count && selectable(at)).then_some(at)),
            _ => return None,
        };
        match policy {
            SelectionPolicy::Immediate => next.map(ListEvent::Select),
            SelectionPolicy::Deferred(_) | SelectionPolicy::RowOnPress(_) => {
                self.focus = next;
                Some(ListEvent::Consumed)
            }
        }
    }

    fn hover_changed(
        &mut self,
        target: Option<RowHit>,
        policy: SelectionPolicy,
    ) -> Option<ListEvent> {
        let previous = std::mem::replace(&mut self.hover, target);
        match policy {
            SelectionPolicy::Immediate => (previous.map(RowHit::index) != self.hovered())
                .then(|| ListEvent::Hover(self.hovered())),
            SelectionPolicy::Deferred(_) | SelectionPolicy::RowOnPress(_) => {
                (previous != target).then_some(ListEvent::Consumed)
            }
        }
    }
}

/// Vertical viewport shared by variable-height lists. Row spans use content coordinates.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VirtualListCore {
    pub viewport_rect: Rect,
    pub content_height_px: f32,
    pub visible_range: Range<usize>,
    intersecting: Range<usize>,
    offset: f32,
}

impl VirtualListCore {
    pub(crate) fn target<T>(event: &Event, hit: impl FnOnce(f32, f32) -> Option<T>) -> Option<T> {
        match *event {
            Event::MouseDown { px, py, .. }
            | Event::MouseUp { px, py, .. }
            | Event::MouseMove { px, py } => hit(px, py),
            _ => None,
        }
    }

    pub(crate) fn dispatch(
        state: &mut VirtualListState,
        policy: SelectionPolicy,
        event: &Event,
        ctx: &mut EventCtx,
        target: Option<RowHit>,
        count: usize,
        selectable: impl Fn(usize) -> bool,
    ) -> Option<ListEvent> {
        use MouseButton::{Left, Right};
        let deferred = !matches!(policy, SelectionPolicy::Immediate);
        match *event {
            Event::KeyDown(key, modifiers) => {
                state.keyboard(policy, key, modifiers, count, selectable)
            }
            Event::MouseMove { .. } => {
                if target.is_some() {
                    ctx.cursor_hint = Some(winit::window::CursorIcon::Pointer);
                }
                state.hover_changed(target, policy)
            }
            Event::PointerLeave => state.hover_changed(None, policy),
            Event::InteractionCancel => {
                let pressed = state.pressed.take();
                state.hover_changed(None, policy).or_else(|| pressed.map(|_| ListEvent::Consumed))
            }
            Event::MouseDown { button: Right, px, py } if deferred => {
                Some(ListEvent::Context(target?.index(), (px, py)))
            }
            Event::MouseDown { button: Left, .. }
                if matches!(policy, SelectionPolicy::RowOnPress(_))
                    && matches!(target, Some(RowHit::Row(_))) =>
            {
                state.pressed = None;
                Some(target?.action())
            }
            Event::MouseDown { button: Left, .. } if !deferred => Some(target?.action()),
            Event::MouseDown { button: Left, .. } => {
                state.pressed = target;
                target?;
                Some(
                    state
                        .id
                        .filter(|_| !state.focused)
                        .map_or(ListEvent::Consumed, ListEvent::Focus),
                )
            }
            Event::MouseUp { button: Left, .. } => {
                let pressed = state.pressed.take()?;
                Some(if Some(pressed) == target { pressed.action() } else { ListEvent::Consumed })
            }
            Event::Wheel { dy, .. } if !deferred => Some(ListEvent::Scroll(-dy)),
            _ => None,
        }
    }

    pub(crate) fn clamp_scroll(offset: f32, content_extent: f32, viewport_extent: f32) -> f32 {
        offset.clamp(0.0, (content_extent - viewport_extent).max(0.0))
    }

    pub(crate) fn scroll_by(
        offset: &mut f32,
        delta: f32,
        content_extent: f32,
        viewport_extent: f32,
    ) -> Option<f32> {
        let next = Self::clamp_scroll(*offset + delta, content_extent, viewport_extent);
        if (next - *offset).abs() <= f32::EPSILON {
            return None;
        }
        *offset = next;
        Some(next)
    }

    pub(crate) fn update<R>(
        &mut self,
        rect: Rect,
        offset: f32,
        content_height: f32,
        rows: &[R],
        span: impl Fn(&R) -> Range<f32>,
        overscan: usize,
    ) {
        let offset = Self::clamp_scroll(offset, content_height, rect.h);
        self.viewport_rect = rect;
        self.content_height_px = content_height;
        self.offset = offset;
        let first = rows.partition_point(|row| span(row).end <= offset);
        let end = rows.partition_point(|row| span(row).start - offset < rect.h);
        self.intersecting = first..end.max(first);
        self.visible_range = self.intersecting.start.saturating_sub(overscan)
            ..self.intersecting.end.saturating_add(overscan).min(rows.len());
    }
    pub(crate) fn offset(&self) -> f32 {
        self.offset
    }
    pub(crate) fn intersecting_range(&self) -> Range<usize> {
        self.intersecting.clone()
    }
    pub(crate) fn page_size(&self) -> usize {
        self.intersecting.len().max(1)
    }
    pub(crate) fn scrolled(&self, delta: f32) -> Option<f32> {
        self.scrolled_from(self.offset, delta)
    }
    pub(crate) fn scrolled_from(&self, mut offset: f32, delta: f32) -> Option<f32> {
        VirtualListCore::scroll_by(&mut offset, delta, self.content_height_px, self.viewport_rect.h)
    }
    pub(crate) fn revealed(&self, span: Range<f32>) -> Option<f32> {
        let extent = self.viewport_rect.h;
        if extent <= 0.0 {
            return None;
        }
        let desired = if span.end - span.start >= extent || span.start < self.offset {
            span.start
        } else {
            (span.end - extent).max(self.offset)
        };
        self.scrolled(desired - self.offset)
    }
    pub(crate) fn row_rect(&self, span: Range<f32>) -> Rect {
        let rect = self.viewport_rect;
        Rect::new(rect.x, rect.y + (span.start - self.offset), rect.w, span.end - span.start)
    }
    pub(crate) fn hit<R>(
        &self,
        x: f32,
        y: f32,
        rows: &[R],
        span: impl Fn(&R) -> Range<f32>,
    ) -> Option<usize> {
        if !self.viewport_rect.contains(x, y) {
            return None;
        }
        let visible = &rows[self.intersecting.clone()];
        let position = y - self.viewport_rect.y;
        let index = visible.partition_point(|row| span(row).end - self.offset <= position);
        let row = visible.get(index)?;
        (span(row).start - self.offset <= position).then_some(self.intersecting.start + index)
    }
}

pub(crate) fn action_node(
    ctx: &AccessibilityContext,
    id: AccessibilityId,
    role: AccessibilityRole,
    rect: Rect,
    name: impl Into<String>,
) -> AccessibilityNode {
    AccessibilityNode::new(id, role, ctx.screen_bounds(rect))
        .with_name(name)
        .with_action(AccessibilityAction::Activate)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intersecting_rows_exclude_touching_edges_and_keep_overscan() {
        let rows = [0.0..10.0, 12.0..32.0, 35.0..45.0, 48.0..52.0, 55.0..65.0];
        let range = |start, end, rows: &[Range<f32>], overscan| {
            let mut viewport = VirtualListCore::default();
            viewport.update(
                Rect::new(0.0, 0.0, 40.0, end - start),
                start,
                150.0,
                rows,
                Clone::clone,
                overscan,
            );
            viewport.visible_range
        };
        assert_eq!(range(10.0, 48.0, &rows, 0), 1..3);
        assert_eq!(range(10.0, 48.0, &rows, 2), 0..5);
        assert_eq!(range(100.0, 150.0, &rows, 2), 3..5);
        assert_eq!(range(10.0, 48.0, &rows[..0], 2), 0..0);
    }

    #[test]
    fn scroll_clamps_and_reports_only_changes() {
        assert_eq!(VirtualListCore::clamp_scroll(-5.0, 100.0, 70.0), 0.0);
        assert_eq!(VirtualListCore::clamp_scroll(80.0, 100.0, 70.0), 30.0);
        assert_eq!(VirtualListCore::clamp_scroll(10.0, 20.0, 30.0), 0.0);
        let mut offset = 20.0;
        assert_eq!(VirtualListCore::scroll_by(&mut offset, 25.0, 100.0, 70.0), Some(30.0));
        assert_eq!(offset, 30.0);
        assert_eq!(VirtualListCore::scroll_by(&mut offset, 25.0, 100.0, 70.0), None);
        assert_eq!(offset, 30.0);
    }

    #[test]
    fn refresh_moves_capture_and_focus_by_key_and_clears_removed_targets() {
        use RowSelection::{Selected, Unselected};
        let old = [(10, Selected), (20, Unselected)];
        let mut reordered = [(20, Unselected), (10, Unselected)];
        let mut state = VirtualListState {
            active: Some(0),
            focus: Some(1),
            pressed: Some(RowHit::Close(0)),
            hover: Some(RowHit::Row(1)),
            ..Default::default()
        };
        state.sync_keyed_rows(&old, &mut reordered, |r| r.0, |r| &mut r.1);
        assert_eq!(reordered, [(20, Unselected), (10, Selected)]);
        assert_eq!((state.active, state.focus), (Some(1), Some(0)));
        assert_eq!((state.pressed, state.hover), (Some(RowHit::Close(1)), Some(RowHit::Row(0))));
        let mut replaced = [(30, Selected), (40, Selected)];
        state.sync_keyed_rows(&reordered, &mut replaced, |r| r.0, |r| &mut r.1);
        assert_eq!(replaced, [(30, Selected), (40, Unselected)]);
        assert_eq!(
            (state.active, state.focus, state.hover, state.pressed),
            (Some(0), None, None, None)
        );
    }

    #[test]
    fn adjacent_selection_preserves_defaults_and_clamped_endpoints() {
        let adjacent = |count, active, key| {
            let mut state = VirtualListState { active, ..Default::default() };
            match state.keyboard(SelectionPolicy::Immediate, key, Modifiers::NONE, count, |_| true)
            {
                Some(ListEvent::Select(i)) => Some(i),
                _ => None,
            }
        };
        use KeyCode::{Down, Up};
        assert_eq!(adjacent(0, None, Down), None);
        assert_eq!(adjacent(3, None, Up), Some(0));
        assert_eq!(adjacent(3, None, Down), Some(1));
        assert_eq!(adjacent(3, Some(0), Up), Some(0));
        assert_eq!(adjacent(3, Some(2), Down), Some(2));
    }

    #[test]
    fn fully_visible_uniform_rows_filter_both_partial_ends() {
        let visible = |start, end, extent| {
            UniformRows {
                rect: Rect::new(0.0, 0.0, 90.0, end - start),
                offset: start,
                orientation: Orientation::Vertical,
                padding: 4.0,
                extent,
            }
            .visible(5)
        };
        assert_eq!(visible(6.0, 33.0, 10.0), 1..2);
        assert_eq!(visible(14.0, 34.0, 10.0), 1..3);
        assert_eq!(visible(14.0, 34.0, 0.0), 0..5);
    }

    #[test]
    fn fractional_pointer_at_deep_scroll_hits_the_last_visible_row() {
        let rows: Vec<_> = (0..4096).map(|i| (28 * i) as f32..(28 * (i + 1)) as f32).collect();
        let mut viewport = VirtualListCore::default();
        viewport.update(
            Rect::new(0.0, 0.0, 200.0, 56.0),
            84_000.0,
            114_688.0,
            &rows,
            Clone::clone,
            0,
        );
        assert_eq!(viewport.visible_range, 3000..3002);
        assert_eq!(viewport.hit(10.0, 55.999, &rows, Clone::clone), Some(3001));
    }

    #[test]
    fn row_hit_leaves_section_gaps_empty() {
        let rows = [0.0..10.0, 15.0..30.0];
        let mut viewport = VirtualListCore::default();
        viewport.update(Rect::new(0.0, 5.0, 25.0, 20.0), 5.0, 30.0, &rows, Clone::clone, 0);

        for (position, expected) in
            [(4.0, None), (5.0, Some(0)), (10.0, None), (15.0, Some(1)), (25.0, None)]
        {
            assert_eq!(viewport.hit(1.0, position, &rows, Clone::clone), expected);
        }
    }
}
