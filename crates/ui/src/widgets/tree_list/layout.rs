use std::cell::OnceCell;
use std::collections::HashSet;
use std::ops::Range;

use crate::core::Rect;
use crate::core::virtual_list::VirtualListCore;

use super::{TreeListInput, TreeRowInput, TreeRowKey};

pub const TREE_ROW_HEIGHT_LOGICAL: f32 = 28.0;
pub const TREE_ROW_FONT_SIZE_LOGICAL: f32 = 13.0;
pub const TREE_ROW_HORIZONTAL_PADDING_LOGICAL: f32 = 8.0;
pub const TREE_ROW_INDENT_LOGICAL: f32 = 16.0;
pub const TREE_EXPANDER_SIZE_LOGICAL: f32 = 14.0;
pub const TREE_ICON_SIZE_LOGICAL: f32 = 16.0;
pub const TREE_ICON_GAP_LOGICAL: f32 = 6.0;
pub const TREE_BADGE_HORIZONTAL_PADDING_LOGICAL: f32 = 6.0;
pub const TREE_BADGE_MINIMUM_WIDTH_LOGICAL: f32 = 20.0;
pub const TREE_BADGE_DIGIT_WIDTH_RATIO: f32 = 0.65;
pub const TREE_ACTION_SIZE_LOGICAL: f32 = 22.0;
pub const TREE_ACTION_ICON_SIZE_LOGICAL: f32 = 14.0;
pub const TREE_ACTION_GAP_LOGICAL: f32 = 2.0;
pub const TREE_SECTION_GAP_LOGICAL: f32 = 12.0;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TreeRowLayout {
    pub row_rect: Rect,
    pub expander_rect: Rect,
    pub icon_rect: Option<Rect>,
    pub label_rect: Rect,
    pub badge_rect: Option<Rect>,
    pub action_rects: Vec<Rect>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TreeListLayout {
    pub rows: Vec<TreeRowLayout>,
    pub editor: Option<TreeRowEditorLayout>,
    pub content_height_px: f32,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TreeRowEditorLayout {
    pub row_rect: Rect,
    pub text_box_rect: Rect,
}

#[derive(Default)]
pub(super) struct TreeGeometry {
    spans: Vec<Range<f32>>,
    editor_span: Option<Range<f32>>,
    pub viewport: VirtualListCore,
    pub editor: Option<TreeRowEditorLayout>,
    visible: Vec<TreeRowLayout>,
    snapshot: OnceCell<TreeListLayout>,
    pub dpi: f32,
}

impl TreeGeometry {
    pub fn measure(&mut self, input: &TreeListInput, sections: &HashSet<TreeRowKey>, dpi: f32) {
        self.spans.clear();
        self.editor_span = None;
        let height = TREE_ROW_HEIGHT_LOGICAL * dpi;
        let section_gap = TREE_SECTION_GAP_LOGICAL * dpi;
        let mut section_count = 0;
        for row in &input.rows {
            section_count += usize::from(sections.contains(&row.key));
            let index = self.spans.len() + usize::from(self.editor_span.is_some());
            let top = index as f32 * height + section_count as f32 * section_gap;
            self.spans.push(top..top + height);
            if input.editor.as_ref().is_some_and(|editor| editor.parent_key == row.key) {
                self.editor_span = Some(top + height..top + 2.0 * height);
            }
        }
        let count = self.spans.len() + usize::from(self.editor_span.is_some());
        self.viewport.content_height_px =
            count as f32 * height + section_count as f32 * section_gap;
        self.dpi = dpi;
    }

    pub fn scroll(&mut self, input: &TreeListInput, rect: Rect) {
        self.viewport.update(
            rect,
            input.scroll_offset_px,
            self.viewport.content_height_px,
            &self.spans,
            Clone::clone,
            0,
        );
        self.snapshot.take();
        self.visible.clear();
        let visible = self.viewport.visible_range.clone();
        self.visible.extend(
            self.spans[visible.clone()]
                .iter()
                .zip(&input.rows[visible])
                .map(|(span, row)| layout_row(row, self.viewport.row_rect(span.clone()), self.dpi)),
        );
        self.editor = self.editor_span.as_ref().zip(input.editor.as_ref()).map(|(span, editor)| {
            let row_rect = self.viewport.row_rect(span.clone());
            let inset = TREE_ROW_HORIZONTAL_PADDING_LOGICAL * self.dpi;
            let left = inset + editor.depth as f32 * TREE_ROW_INDENT_LOGICAL * self.dpi;
            let text_box_rect = Rect::new(
                row_rect.x + left,
                row_rect.y + 2.0 * self.dpi,
                (row_rect.w - inset - left).max(0.0),
                (row_rect.h - 4.0 * self.dpi).max(0.0),
            );
            TreeRowEditorLayout { row_rect, text_box_rect }
        });
    }

    pub fn full(&self, rows: &[TreeRowInput]) -> &TreeListLayout {
        self.snapshot.get_or_init(|| TreeListLayout {
            rows: self
                .spans
                .iter()
                .zip(rows)
                .map(|(span, row)| layout_row(row, self.viewport.row_rect(span.clone()), self.dpi))
                .collect(),
            editor: self.editor.clone(),
            content_height_px: self.viewport.content_height_px,
        })
    }

    pub fn row_at(&self, x: f32, y: f32) -> Option<usize> {
        self.viewport.hit(x, y, &self.spans, Clone::clone)
    }

    pub fn row(&self, index: usize) -> &TreeRowLayout {
        &self.visible[index - self.viewport.visible_range.start]
    }

    pub fn revealed(&self, index: usize) -> Option<f32> {
        self.viewport.revealed(self.spans.get(index)?.clone())
    }
}

fn layout_row(row: &TreeRowInput, row_rect: Rect, dpi: f32) -> TreeRowLayout {
    let centered = |left, width, height| {
        Rect::new(left, row_rect.y + (row_rect.h - height) * 0.5, width, height)
    };
    let inset = TREE_ROW_HORIZONTAL_PADDING_LOGICAL * dpi;
    let icon_gap = TREE_ICON_GAP_LOGICAL * dpi;
    let icon_size = TREE_ICON_SIZE_LOGICAL * dpi;
    let expander_size = TREE_EXPANDER_SIZE_LOGICAL * dpi;
    let indent = row_rect.x + inset + row.depth as f32 * TREE_ROW_INDENT_LOGICAL * dpi;
    let expander_rect = centered(indent, expander_size, expander_size);
    let icon_left = expander_rect.right() + icon_gap;
    let icon_rect = row.icon.is_some().then(|| centered(icon_left, icon_size, icon_size));
    let text_start = icon_rect.map_or(icon_left, |icon| icon.right() + icon_gap);

    let count = row.trailing_actions.len();
    let gap = TREE_ACTION_GAP_LOGICAL * dpi;
    let gaps_width = gap * count.saturating_sub(1) as f32;
    let available = (row_rect.w - inset * 2.0 - gaps_width).max(0.0);
    let size = (TREE_ACTION_SIZE_LOGICAL * dpi).min(available / count.max(1) as f32);
    let end = row_rect.right() - inset;
    let actions_left = end - (size * count as f32 + gaps_width);
    let action_rects: Vec<_> = (0..count)
        .map(|index| centered(actions_left + index as f32 * (size + gap), size, size))
        .collect();
    let badge_right = action_rects.first().map_or(end, |action| action.x - gap);
    let badge_padding = TREE_BADGE_HORIZONTAL_PADDING_LOGICAL * dpi;
    let badge_rect = row.badge.map(|badge| {
        let digits = badge.checked_ilog10().unwrap_or(0) + 1;
        let width =
            (digits as f32 * TREE_ROW_FONT_SIZE_LOGICAL * TREE_BADGE_DIGIT_WIDTH_RATIO * dpi
                + 2.0 * badge_padding)
                .max(TREE_BADGE_MINIMUM_WIDTH_LOGICAL * dpi)
                .min((badge_right - text_start).max(0.0));
        centered(badge_right - width, width, (TREE_ROW_FONT_SIZE_LOGICAL + 6.0) * dpi)
    });
    let text_end = badge_rect.map_or(badge_right, |badge| badge.x - badge_padding);
    let label_rect = Rect::new(
        text_start.min(text_end),
        row_rect.y,
        (text_end - text_start).max(0.0),
        row_rect.h,
    );
    TreeRowLayout { row_rect, expander_rect, icon_rect, label_rect, badge_rect, action_rects }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::widgets::tree_list::{
        TreeRowEditorInput, TreeRowExpansion, TreeRowKey, TreeRowSelection,
    };

    fn build_tree_layout(
        rows: &[TreeRowInput],
        editor: Option<&TreeRowEditorInput>,
        sections: &[TreeRowKey],
        rect: Rect,
        offset: f32,
        dpi: f32,
    ) -> TreeListLayout {
        let input = TreeListInput {
            rows: rows.to_vec(),
            editor: editor.cloned(),
            scroll_offset_px: offset,
        };
        let mut geometry = TreeGeometry::default();
        geometry.measure(&input, &sections.iter().copied().collect(), dpi);
        geometry.scroll(&input, rect);
        geometry.full(&input.rows).clone()
    }

    fn row(depth: usize) -> TreeRowInput {
        TreeRowInput {
            key: TreeRowKey(1),
            label: "Nested".to_owned(),
            icon: None,
            depth,
            expansion: TreeRowExpansion::Leaf,
            selection: TreeRowSelection::Unselected,
            badge: Some(10_000),
            tooltip: None,
            trailing_actions: Vec::new(),
        }
    }

    #[test]
    fn scrolling_projects_only_visible_rows_until_a_full_layout_is_requested() {
        let mut geometry = TreeGeometry::default();
        let rows: Vec<_> =
            (0..4096).map(|key| TreeRowInput { key: TreeRowKey(key), ..row(0) }).collect();
        let mut input = TreeListInput { rows, ..Default::default() };
        geometry.measure(&input, &HashSet::new(), 1.0);
        let viewport = Rect::new(0.0, 0.0, 200.0, TREE_ROW_HEIGHT_LOGICAL * 2.0);
        for first in [0, 256, 4094] {
            input.scroll_offset_px = first as f32 * TREE_ROW_HEIGHT_LOGICAL;
            geometry.scroll(&input, viewport);
            assert_eq!(geometry.visible.len(), 2);
            assert_eq!(geometry.row_at(1.0, 1.0), Some(first));
            assert!(geometry.snapshot.get().is_none());
        }
        assert_eq!(geometry.full(&input.rows).rows.len(), input.rows.len());
        assert_eq!(geometry.full(&input.rows).rows[4094].row_rect, geometry.visible[0].row_rect);
    }

    #[test]
    fn layout_keeps_rows_inside_their_scrolled_content_space() {
        let layout =
            build_tree_layout(&[row(3)], None, &[], Rect::new(20.0, 10.0, 180.0, 32.0), 8.0, 1.5);

        assert_eq!(layout.content_height_px, TREE_ROW_HEIGHT_LOGICAL * 1.5);
        assert_eq!(layout.rows[0].row_rect.y, 2.0);
        assert!(layout.rows[0].label_rect.x > 90.0);
        assert!(
            layout.rows[0].badge_rect.expect("badge input should produce badge geometry").w
                > TREE_BADGE_MINIMUM_WIDTH_LOGICAL * 1.5
        );
    }

    #[test]
    fn leaf_icon_reserves_an_empty_expander_slot_for_sibling_alignment() {
        let mut leaf = row(0);
        leaf.icon = Some("file".to_owned());
        let list_rect = Rect::new(12.0, 20.0, 180.0, 100.0);

        let layout = build_tree_layout(&[leaf], None, &[], list_rect, 0.0, 1.0);

        assert_eq!(
            layout.rows[0].icon_rect.expect("leaf icon should have layout").x,
            list_rect.x
                + TREE_ROW_HORIZONTAL_PADDING_LOGICAL
                + TREE_EXPANDER_SIZE_LOGICAL
                + TREE_ICON_GAP_LOGICAL
        );
    }

    #[test]
    fn trailing_actions_are_right_anchored_and_keep_label_clear_at_narrow_widths() {
        let mut input = row(0);
        input.trailing_actions = vec![
            crate::widgets::tree_list::TreeRowActionInput::enabled(1, "plus", "新建"),
            crate::widgets::tree_list::TreeRowActionInput::enabled(2, "folder-open", "打开"),
            crate::widgets::tree_list::TreeRowActionInput::enabled(3, "folder-plus", "新建目录"),
        ];
        let list_rect = Rect::new(12.0, 20.0, 88.0, 100.0);

        let layout = build_tree_layout(&[input], None, &[], list_rect, 0.0, 2.0);
        let row_layout = &layout.rows[0];

        assert_eq!(row_layout.action_rects.len(), 3);
        assert!(
            row_layout.action_rects.iter().all(|rect| {
                rect.left() >= list_rect.left() && rect.right() <= list_rect.right()
            })
        );
        assert!(row_layout.label_rect.right() <= row_layout.action_rects[0].left());
        assert!(row_layout.action_rects.windows(2).all(|pair| pair[0].x < pair[1].x));
    }

    #[test]
    fn editor_is_inserted_immediately_after_its_parent_and_shifts_following_rows() {
        let parent = row(0);
        let mut sibling = row(0);
        sibling.key = TreeRowKey(2);
        let editor = TreeRowEditorInput {
            key: TreeRowKey(99),
            parent_key: parent.key,
            depth: 1,
            value: String::new(),
            placeholder: "新目录名称".to_owned(),
        };

        let layout = build_tree_layout(
            &[parent, sibling],
            Some(&editor),
            &[],
            Rect::new(0.0, 0.0, 240.0, 100.0),
            0.0,
            1.0,
        );

        assert_eq!(layout.rows[0].row_rect.y, 0.0);
        assert_eq!(layout.editor.expect("editor should be laid out").row_rect.y, 28.0);
        assert_eq!(layout.rows[1].row_rect.y, 56.0);
        assert_eq!(layout.content_height_px, 84.0);
    }

    #[test]
    fn section_gap_accounts_for_editor_scroll_and_total_height() {
        let parent = row(0);
        let mut section_row = row(0);
        section_row.key = TreeRowKey(2);
        let editor = TreeRowEditorInput {
            key: TreeRowKey(99),
            parent_key: parent.key,
            depth: 1,
            value: String::new(),
            placeholder: "新目录名称".to_owned(),
        };

        let layout = build_tree_layout(
            &[parent, section_row],
            Some(&editor),
            &[TreeRowKey(2)],
            Rect::new(0.0, 0.0, 240.0, 80.0),
            5.0,
            1.0,
        );

        assert_eq!(layout.rows[0].row_rect.y, -5.0);
        assert_eq!(layout.editor.expect("editor should be laid out").row_rect.y, 23.0);
        assert_eq!(layout.rows[1].row_rect.y, 63.0);
        assert_eq!(layout.content_height_px, 96.0);
    }
}
