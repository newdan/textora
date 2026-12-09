//! Allocates rectangles along a horizontal or vertical axis in physical pixels.

use super::geom::Rect;

#[derive(Clone, Copy)]
pub enum Size {
    Fixed(f32),
    Content(f32),
    Flex(f32),
}

#[derive(Clone, Copy)]
pub enum Align {
    Start(f32),
    Center(f32),
    End(f32),
    Stretch,
}

#[derive(Clone, Copy, Default)]
pub struct Padding {
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    pub left: f32,
}

impl Padding {
    pub fn inset(self, bounds: Rect) -> Rect {
        bounds.shrink(self.top, self.right, self.bottom, self.left)
    }
}

#[derive(Clone, Copy)]
pub enum Stack {
    Horizontal,
    Vertical,
}

impl Stack {
    /// Fixed and measured content keep their extents. Flex children divide any remaining space.
    pub fn layout<const N: usize>(
        self,
        bounds: Rect,
        spacing: f32,
        children: [(Size, Align); N],
    ) -> [Rect; N] {
        let primary_extent = match self {
            Self::Horizontal => bounds.w,
            Self::Vertical => bounds.h,
        };
        let mut fixed_extent = spacing * N.saturating_sub(1) as f32;
        let mut total_weight = 0.0;
        for (size, _) in children {
            match size {
                Size::Fixed(extent) | Size::Content(extent) => fixed_extent += extent.max(0.0),
                Size::Flex(weight) => total_weight += weight.max(0.0),
            }
        }
        let unit = if total_weight > 0.0 {
            (primary_extent - fixed_extent).max(0.0) / total_weight
        } else {
            0.0
        };
        let mut cursor = self.cursor(bounds, spacing);
        children.map(|(size, alignment)| {
            let extent = match size {
                Size::Fixed(extent) | Size::Content(extent) => extent,
                Size::Flex(weight) => weight * unit,
            };
            cursor.push(extent, alignment)
        })
    }

    pub fn reverse_cursor(self, bounds: Rect, spacing: f32) -> StackCursor {
        let mut cursor = self.cursor(bounds, spacing);
        cursor.position = match self {
            Self::Horizontal => bounds.right(),
            Self::Vertical => bounds.bottom(),
        };
        cursor.direction = StackDirection::Backward;
        cursor
    }

    pub fn cursor(self, bounds: Rect, spacing: f32) -> StackCursor {
        let (position, cross_origin, cross_extent) = match self {
            Self::Horizontal => (bounds.x, bounds.y, bounds.h),
            Self::Vertical => (bounds.y, bounds.x, bounds.w),
        };
        StackCursor {
            stack: self,
            direction: StackDirection::Forward,
            spacing,
            position,
            cross_origin,
            cross_extent,
        }
    }
}

enum StackDirection {
    Forward,
    Backward,
}

/// Places intrinsic children in order without collecting their sizes first.
pub struct StackCursor {
    stack: Stack,
    direction: StackDirection,
    spacing: f32,
    position: f32,
    cross_origin: f32,
    cross_extent: f32,
}

impl StackCursor {
    pub fn position(&self) -> f32 {
        self.position
    }

    pub fn skip(&mut self, extent: f32) {
        match self.direction {
            StackDirection::Forward => self.position += extent,
            StackDirection::Backward => self.position -= extent,
        }
    }

    pub fn set_spacing(&mut self, spacing: f32) {
        self.spacing = spacing;
    }

    pub fn push(&mut self, extent: f32, alignment: Align) -> Rect {
        let extent = extent.max(0.0);
        let cross = self.cross_extent.max(0.0);
        let (offset, cross_extent) = match alignment {
            Align::Stretch => (0.0, cross),
            Align::Start(size) => (0.0, size.clamp(0.0, cross)),
            Align::Center(size) => {
                let size = size.clamp(0.0, cross);
                ((cross - size) * 0.5, size)
            }
            Align::End(size) => {
                let size = size.clamp(0.0, cross);
                (cross - size, size)
            }
        };
        let cross_origin = self.cross_origin + offset;
        let origin = match self.direction {
            StackDirection::Forward => {
                let origin = self.position;
                self.position += extent + self.spacing;
                origin
            }
            StackDirection::Backward => {
                let origin = self.position - extent;
                self.position = origin - self.spacing;
                origin
            }
        };
        match self.stack {
            Stack::Horizontal => Rect::new(origin, cross_origin, extent, cross_extent),
            Stack::Vertical => Rect::new(cross_origin, origin, cross_extent, extent),
        }
    }
}

#[test]
fn horizontal_stack_reserves_content_and_allocates_weighted_flex_space() {
    let children = [
        (Size::Fixed(12.0), Align::Stretch),
        (Size::Content(16.0), Align::Center(8.0)),
        (Size::Flex(1.0), Align::End(10.0)),
        (Size::Flex(2.0), Align::Start(12.0)),
    ];
    assert_eq!(
        Stack::Horizontal.layout(Rect::new(10.0, 20.0, 100.0, 30.0), 4.0, children),
        [
            Rect::new(10.0, 20.0, 12.0, 30.0),
            Rect::new(26.0, 31.0, 16.0, 8.0),
            Rect::new(46.0, 40.0, 20.0, 10.0),
            Rect::new(70.0, 20.0, 40.0, 12.0),
        ]
    );
}

#[test]
fn vertical_stack_uses_zero_flex_when_fixed_children_overflow() {
    let children = [(Size::Fixed(20.0), Align::Stretch), (Size::Flex(1.0), Align::Stretch)];
    assert_eq!(
        Stack::Vertical.layout(Rect::new(5.0, 10.0, 25.0, 20.0), 3.0, children),
        [Rect::new(5.0, 10.0, 25.0, 20.0), Rect::new(5.0, 33.0, 25.0, 0.0)]
    );
}

#[test]
fn vertical_cursor_places_intrinsic_rows_outside_the_viewport() {
    let mut stack = Stack::Vertical.cursor(Rect::new(12.0, 15.0, 50.0, 20.0), 3.0);
    assert_eq!(stack.push(13.0, Align::Stretch), Rect::new(12.0, 15.0, 50.0, 13.0));
    assert_eq!(stack.push(17.0, Align::Stretch), Rect::new(12.0, 31.0, 50.0, 17.0));
}

#[test]
fn reverse_stack_places_trailing_controls_and_retains_the_remaining_position() {
    let mut stack = Stack::Horizontal.reverse_cursor(Rect::new(5.0, 10.0, 50.0, 20.0), 3.0);
    assert_eq!(stack.push(10.0, Align::Stretch), Rect::new(45.0, 10.0, 10.0, 20.0));
    stack.skip(2.0);
    stack.set_spacing(4.0);
    assert_eq!(stack.push(12.0, Align::Stretch), Rect::new(28.0, 10.0, 12.0, 20.0));
    assert_eq!(stack.position(), 24.0);
}

#[test]
fn padding_keeps_the_existing_empty_rect_contract() {
    let insets = Padding { top: 4.0, right: 3.0, bottom: 2.0, left: 1.0 };
    assert_eq!(insets.inset(Rect::new(5.0, 6.0, 15.0, 20.0)), Rect::new(6.0, 10.0, 11.0, 14.0));
    assert_eq!(insets.inset(Rect::new(5.0, 6.0, 4.0, 20.0)), Rect::ZERO);
}
