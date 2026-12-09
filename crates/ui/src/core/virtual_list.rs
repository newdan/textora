use super::{Event, EventCtx, KeyCode, Modifiers, MouseButton, Rect, WidgetId};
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
        VirtualListCore::new(self.offset..self.offset + self.span()).fully_visible_uniform_rows(
            self.padding,
            self.extent,
            count,
        )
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

/// Immediate lists select on press and follow the keyboard. Deferred lists
/// move keyboard focus separately and commit only a matching press/release.
#[derive(Clone, Copy)]
pub(crate) enum SelectionPolicy {
    Immediate,
    Deferred(Orientation),
}

#[derive(Default)]
pub(crate) struct VirtualListState {
    pub id: Option<WidgetId>,
    pub focused: bool,
    pub active: Option<usize>,
    pub focus: Option<usize>,
    pub hover: Option<RowHit>,
    pressed: Option<RowHit>,
}

impl VirtualListState {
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

    fn keyboard(
        &mut self,
        policy: SelectionPolicy,
        key: KeyCode,
        modifiers: Modifiers,
        count: usize,
        selectable: impl Fn(usize) -> bool,
    ) -> Option<ListEvent> {
        use KeyCode::*;
        let (axis, current) = match policy {
            SelectionPolicy::Immediate if self.id.is_none() || self.focused => {
                (Orientation::Vertical, self.active)
            }
            SelectionPolicy::Deferred(axis) if self.focused && modifiers == Modifiers::NONE => {
                (axis, self.focus)
            }
            _ => return None,
        };
        let at = current.unwrap_or(0);
        let next = match (axis, key) {
            (_, Enter) => return current.map(ListEvent::Activate),
            (_, Char(' ')) if matches!(policy, SelectionPolicy::Deferred(_)) => {
                return current.map(ListEvent::Activate);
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
            SelectionPolicy::Deferred(_) => {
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
            SelectionPolicy::Deferred(_) => (previous != target).then_some(ListEvent::Consumed),
        }
    }
}

/// One-dimensional viewport in the same pixel coordinates as the item bounds.
pub(crate) struct VirtualListCore {
    viewport: Range<f32>,
}

impl VirtualListCore {
    pub fn target(event: &Event, hit: impl FnOnce(f32, f32) -> Option<RowHit>) -> Option<RowHit> {
        match *event {
            Event::MouseDown { px, py, .. }
            | Event::MouseUp { px, py, .. }
            | Event::MouseMove { px, py } => hit(px, py),
            _ => None,
        }
    }

    pub fn dispatch(
        state: &mut VirtualListState,
        policy: SelectionPolicy,
        event: &Event,
        ctx: &mut EventCtx,
        target: Option<RowHit>,
        count: usize,
        selectable: impl Fn(usize) -> bool,
    ) -> Option<ListEvent> {
        use MouseButton::{Left, Right};
        let deferred = matches!(policy, SelectionPolicy::Deferred(_));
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

    pub(crate) fn new(viewport: Range<f32>) -> Self {
        Self { viewport }
    }

    pub(crate) fn fully_visible_uniform_rows(
        &self,
        first_start: f32,
        row_extent: f32,
        count: usize,
    ) -> Range<usize> {
        if row_extent > 0.0 {
            let first = ((self.viewport.start - first_start) / row_extent).ceil().max(0.0) as usize;
            let end = ((self.viewport.end - first_start) / row_extent).floor() as usize;
            first.min(count)..end.min(count).max(first.min(count))
        } else {
            0..count
        }
    }

    /// The tested position must lie in the viewport and inside a row, excluding
    /// the row's trailing edge and any gaps between rows.
    pub(crate) fn row_at<R>(
        &self,
        rows: &[R],
        bounds: impl Fn(&R) -> Range<f32>,
        position: f32,
    ) -> Option<usize> {
        if !self.viewport.contains(&position) {
            return None;
        }

        let index = rows.partition_point(|row| bounds(row).end <= position);
        let row = rows.get(index)?;
        bounds(row).contains(&position).then_some(index)
    }

    /// Item starts and ends must each be ordered. Touching either viewport edge
    /// does not count as visible. Overscan extends the result by item count.
    pub(crate) fn intersecting_rows<R>(
        &self,
        rows: &[R],
        bounds: impl Fn(&R) -> Range<f32>,
        overscan: usize,
    ) -> Range<usize> {
        let first = rows.partition_point(|row| bounds(row).end <= self.viewport.start);
        let end = rows.partition_point(|row| bounds(row).start < self.viewport.end);
        let start = first.saturating_sub(overscan);
        start..end.saturating_add(overscan).min(rows.len()).max(start)
    }
}

pub(crate) fn adjacent_row<R>(
    rows: &[R],
    forward: bool,
    is_selected: impl FnMut(&R) -> bool,
) -> Option<&R> {
    let current = rows.iter().position(is_selected).unwrap_or(0);
    let next = if forward {
        (current + 1).min(rows.len().saturating_sub(1))
    } else {
        current.saturating_sub(1)
    };
    rows.get(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intersecting_rows_exclude_touching_edges_and_keep_overscan() {
        let rows = [0.0..10.0, 12.0..32.0, 35.0..45.0, 48.0..52.0, 55.0..65.0];
        let viewport = VirtualListCore::new(10.0..48.0);

        assert_eq!(viewport.intersecting_rows(&rows, Clone::clone, 0), 1..3);
        assert_eq!(viewport.intersecting_rows(&rows, Clone::clone, 2), 0..5);
        assert_eq!(
            VirtualListCore::new(100.0..150.0).intersecting_rows(&rows, Clone::clone, 2),
            3..5
        );
        assert_eq!(viewport.intersecting_rows(&rows[..0], Clone::clone, 2), 0..0);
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
    fn adjacent_selection_preserves_defaults_and_clamped_endpoints() {
        let rows = [4, 6, 9];
        assert_eq!(adjacent_row(&rows[..0], true, |_| false), None);
        assert_eq!(adjacent_row(&rows, false, |_| false), Some(&4));
        assert_eq!(adjacent_row(&rows, true, |_| false), Some(&6));
        assert_eq!(adjacent_row(&rows, false, |row| *row == 4), Some(&4));
        assert_eq!(adjacent_row(&rows, true, |row| *row == 9), Some(&9));
    }

    #[test]
    fn fully_visible_uniform_rows_filter_both_partial_ends() {
        let viewport = VirtualListCore::new(6.0..33.0);
        assert_eq!(viewport.fully_visible_uniform_rows(4.0, 10.0, 5), 1..2);

        let viewport = VirtualListCore::new(14.0..34.0);
        assert_eq!(viewport.fully_visible_uniform_rows(4.0, 10.0, 5), 1..3);
        assert_eq!(viewport.fully_visible_uniform_rows(4.0, 0.0, 5), 0..5);
    }

    #[test]
    fn row_hit_leaves_section_gaps_empty() {
        let rows = [0.0..10.0, 15.0..30.0];
        let viewport = VirtualListCore::new(5.0..25.0);

        for (position, expected) in
            [(4.0, None), (5.0, Some(0)), (10.0, None), (15.0, Some(1)), (25.0, None)]
        {
            assert_eq!(viewport.row_at(&rows, Clone::clone, position), expected);
        }
    }
}
