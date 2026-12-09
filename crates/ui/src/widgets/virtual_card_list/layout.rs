use std::ops::Range;

use crate::core::Rect;
use crate::core::text_layout::wrap_text_to_lines;
use crate::core::text_util::estimate_text_width_px;
use crate::core::virtual_list::VirtualListCore;

use super::CardInput;

pub const CARD_VERTICAL_GAP_LOGICAL: f32 = 4.0;
pub const CARD_HORIZONTAL_PADDING_LOGICAL: f32 = 8.0;
pub const CARD_VERTICAL_PADDING_LOGICAL: f32 = 10.0;
pub const CARD_ICON_SLOT_SIZE_LOGICAL: f32 = 18.0;
pub const CARD_ICON_GLYPH_SIZE_LOGICAL: f32 = 14.0;
pub const CARD_ICON_GAP_LOGICAL: f32 = 6.0;
pub const CARD_TITLE_FONT_SIZE_LOGICAL: f32 = 15.0;
pub const CARD_EXCERPT_FONT_SIZE_LOGICAL: f32 = 13.0;
pub const CARD_METADATA_FONT_SIZE_LOGICAL: f32 = 12.0;
pub const CARD_TITLE_LINE_HEIGHT_LOGICAL: f32 = 20.0;
pub const CARD_EXCERPT_LINE_HEIGHT_LOGICAL: f32 = 18.0;
pub const CARD_TITLE_MAX_LINES: usize = 2;
pub const CARD_EXCERPT_MAX_LINES: usize = 2;
pub const CARD_CORNER_RADIUS_LOGICAL: f32 = 8.0;
pub const CARD_METADATA_GAP_LOGICAL: f32 = 8.0;
pub const VIRTUAL_CARD_OVERSCAN_COUNT: usize = 2;
pub const CARD_CLOSE_BUTTON_SIZE_LOGICAL: f32 = 24.0;
pub const CARD_CLOSE_ICON_SIZE_LOGICAL: f32 = 16.0;

const CARD_TEXT_SECTION_GAP_LOGICAL: f32 = 6.0;
const CARD_CONTENT_METADATA_GAP_LOGICAL: f32 = 8.0;
const CARD_TITLE_CLOSE_GAP_LOGICAL: f32 = 6.0;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct CardPlacement {
    top_px: f32,
    height_px: f32,
    title_line_count: usize,
    excerpt_line_count: usize,
    closable: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CardGeometry {
    pub card_rect: Rect,
    /// 为图标预留的固定位置；没有图标的卡片仍保留该位置以保证标题对齐。
    pub icon_rect: Rect,
    pub title_rect: Rect,
    pub title_baseline: f32,
    pub close_rect: Rect,
    pub excerpt_rect: Rect,
    pub excerpt_baseline: f32,
    pub metadata_rect: Rect,
    pub metadata_baseline: f32,
    pub tag_rect: Rect,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct VirtualCardListLayout {
    pub viewport_rect: Rect,
    pub card_count: usize,
    pub visible_range: Range<usize>,
    pub content_height_px: f32,
    card_placements: Vec<CardPlacement>,
    scroll_offset_px: f32,
    dpi: f32,
}

impl VirtualCardListLayout {
    pub fn card_geometry(&self, index: usize) -> CardGeometry {
        debug_assert!(index < self.card_count, "card geometry requires an in-range card index");
        let placement = self.card_placements[index];
        let card_rect = Rect::new(
            self.viewport_rect.x,
            self.viewport_rect.y + placement.top_px - self.scroll_offset_px,
            self.viewport_rect.w,
            placement.height_px,
        );
        let horizontal_padding = CARD_HORIZONTAL_PADDING_LOGICAL * self.dpi;
        let vertical_padding = CARD_VERTICAL_PADDING_LOGICAL * self.dpi;
        let icon_size = CARD_ICON_SLOT_SIZE_LOGICAL * self.dpi;
        let title_line_height = CARD_TITLE_LINE_HEIGHT_LOGICAL * self.dpi;
        let title_font_size = CARD_TITLE_FONT_SIZE_LOGICAL * self.dpi;
        let title_y = card_rect.y + vertical_padding;
        let title_glyph_center_y = title_y + title_font_size * 0.5;
        let icon_rect = Rect::new(
            card_rect.x + horizontal_padding,
            title_glyph_center_y - icon_size * 0.5,
            icon_size,
            icon_size,
        );
        let title_x = icon_rect.right() + CARD_ICON_GAP_LOGICAL * self.dpi;
        let close_button_size = CARD_CLOSE_BUTTON_SIZE_LOGICAL * self.dpi;
        let close_rect = if placement.closable {
            Rect::new(
                card_rect.right() - horizontal_padding - close_button_size,
                card_rect.y + vertical_padding - (close_button_size - icon_size) * 0.5,
                close_button_size,
                close_button_size,
            )
        } else {
            Rect::ZERO
        };
        let excerpt_font_size = CARD_EXCERPT_FONT_SIZE_LOGICAL * self.dpi;
        let metadata_font_size = CARD_METADATA_FONT_SIZE_LOGICAL * self.dpi;
        let excerpt_line_height = CARD_EXCERPT_LINE_HEIGHT_LOGICAL * self.dpi;
        let title_height = title_line_height * placement.title_line_count as f32;
        let excerpt_height = excerpt_line_height * placement.excerpt_line_count as f32;
        let excerpt_y = title_y
            + title_height
            + usize::from(placement.excerpt_line_count > 0) as f32
                * CARD_TEXT_SECTION_GAP_LOGICAL
                * self.dpi;
        let metadata_y = card_rect.bottom() - vertical_padding - metadata_font_size;
        let title_width = card_title_width_px(card_rect.w, placement.closable, self.dpi);
        let secondary_text_right = card_rect.right() - horizontal_padding;
        let secondary_text_x = title_x;
        let metadata_width = (secondary_text_right - secondary_text_x) * 0.42;
        let metadata_rect =
            Rect::new(secondary_text_x, metadata_y, metadata_width.max(0.0), metadata_font_size);

        CardGeometry {
            card_rect,
            icon_rect,
            title_rect: Rect::new(title_x, title_y, title_width, title_height),
            title_baseline: title_y + title_font_size * 0.8,
            close_rect,
            excerpt_rect: Rect::new(
                secondary_text_x,
                excerpt_y,
                (secondary_text_right - secondary_text_x).max(0.0),
                excerpt_height,
            ),
            excerpt_baseline: excerpt_y + excerpt_font_size * 0.8,
            metadata_rect,
            metadata_baseline: metadata_y + metadata_font_size * 0.8,
            tag_rect: Rect::new(
                metadata_rect.right() + CARD_METADATA_GAP_LOGICAL * self.dpi,
                metadata_y,
                (secondary_text_right
                    - metadata_rect.right()
                    - CARD_METADATA_GAP_LOGICAL * self.dpi)
                    .max(0.0),
                metadata_font_size,
            ),
        }
    }
}

impl CardPlacement {
    fn span(&self) -> Range<f32> {
        self.top_px..self.top_px + self.height_px
    }
}

impl VirtualCardListLayout {
    fn viewport(&self) -> VirtualListCore {
        VirtualListCore::new(self.scroll_offset_px..self.scroll_offset_px + self.viewport_rect.h)
    }

    pub(super) fn row_at(&self, x: f32, y: f32) -> Option<usize> {
        if !self.viewport_rect.contains(x, y) {
            return None;
        }
        self.viewport().row_at(
            &self.card_placements,
            CardPlacement::span,
            y - self.viewport_rect.y + self.scroll_offset_px,
        )
    }

    pub(super) fn update_viewport(&mut self, rect: Rect, offset: f32) {
        self.viewport_rect = rect;
        self.scroll_offset_px =
            VirtualListCore::clamp_scroll(offset, self.content_height_px, rect.h);
        self.visible_range = self.viewport().intersecting_rows(
            &self.card_placements,
            CardPlacement::span,
            VIRTUAL_CARD_OVERSCAN_COUNT,
        );
    }

    pub(super) fn layout(&mut self, cards: &[CardInput], rect: Rect, offset: f32, dpi: f32) -> f32 {
        if self.card_count != cards.len() || self.viewport_rect.w != rect.w || self.dpi != dpi {
            self.card_placements = build_card_placements(cards, rect.w, dpi);
            self.content_height_px =
                self.card_placements.last().map_or(0.0, |last| last.span().end);
            self.card_count = cards.len();
            self.dpi = dpi;
        }
        self.update_viewport(rect, offset);
        self.scroll_offset_px
    }
}

#[cfg(test)]
pub(super) fn build_virtual_card_layout(
    cards: &[CardInput],
    rect: Rect,
    offset: f32,
    dpi: f32,
) -> VirtualCardListLayout {
    let mut layout = VirtualCardListLayout::default();
    layout.layout(cards, rect, offset, dpi);
    layout
}

fn build_card_placements(cards: &[CardInput], card_width_px: f32, dpi: f32) -> Vec<CardPlacement> {
    let secondary_text_width_px = card_title_width_px(card_width_px, false, dpi);
    let card_gap_px = CARD_VERTICAL_GAP_LOGICAL * dpi;
    let mut next_card_top_px = 0.0;

    cards
        .iter()
        .map(|card| {
            let title_line_count = card_text_lines(
                &card.title,
                card_title_width_px(card_width_px, card.closable, dpi),
                CARD_TITLE_FONT_SIZE_LOGICAL * dpi,
                CARD_TITLE_MAX_LINES,
            )
            .len()
            .max(1);
            let excerpt_line_count = card_text_lines(
                &card.excerpt,
                secondary_text_width_px,
                CARD_EXCERPT_FONT_SIZE_LOGICAL * dpi,
                CARD_EXCERPT_MAX_LINES,
            )
            .len();
            let height_px = card_height_px(title_line_count, excerpt_line_count, dpi);
            let placement = CardPlacement {
                top_px: next_card_top_px,
                height_px,
                title_line_count,
                excerpt_line_count,
                closable: card.closable,
            };
            next_card_top_px += height_px + card_gap_px;
            placement
        })
        .collect()
}

fn card_title_width_px(card_width_px: f32, closable: bool, dpi: f32) -> f32 {
    let close_slot_width =
        if closable { CARD_CLOSE_BUTTON_SIZE_LOGICAL + CARD_TITLE_CLOSE_GAP_LOGICAL } else { 0.0 };
    let reserved_width = CARD_HORIZONTAL_PADDING_LOGICAL * 2.0
        + CARD_ICON_SLOT_SIZE_LOGICAL
        + CARD_ICON_GAP_LOGICAL
        + close_slot_width;
    (card_width_px - reserved_width * dpi).max(0.0)
}

fn card_height_px(title_line_count: usize, excerpt_line_count: usize, dpi: f32) -> f32 {
    let title_height_px = title_line_count as f32 * CARD_TITLE_LINE_HEIGHT_LOGICAL * dpi;
    let excerpt_height_px = excerpt_line_count as f32 * CARD_EXCERPT_LINE_HEIGHT_LOGICAL * dpi;
    let text_section_gap_px =
        usize::from(excerpt_line_count > 0) as f32 * CARD_TEXT_SECTION_GAP_LOGICAL * dpi;

    CARD_VERTICAL_PADDING_LOGICAL * 2.0 * dpi
        + title_height_px
        + text_section_gap_px
        + excerpt_height_px
        + CARD_CONTENT_METADATA_GAP_LOGICAL * dpi
        + CARD_METADATA_FONT_SIZE_LOGICAL * dpi
}

pub(super) fn card_text_lines(
    text: &str,
    max_width_px: f32,
    font_size_px: f32,
    max_lines: usize,
) -> Vec<String> {
    wrap_text_to_lines(text, max_width_px, max_lines, |candidate| {
        estimate_text_width_px(candidate, font_size_px)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_secondary_text_uses_one_left_alignment() {
        let cards = vec![card("")];
        let layout =
            build_virtual_card_layout(&cards, Rect::new(20.0, 30.0, 300.0, 500.0), 0.0, 1.0);
        let geometry = layout.card_geometry(0);
        let expected_text_x = geometry.icon_rect.right() + CARD_ICON_GAP_LOGICAL;

        assert_eq!(geometry.title_rect.x, expected_text_x);
        assert_eq!(geometry.excerpt_rect.x, expected_text_x);
        assert_eq!(geometry.metadata_rect.x, expected_text_x);
    }

    #[test]
    fn closable_card_reserves_height_for_wrapped_filename() {
        const CARD_WIDTH_LOGICAL: f32 = 230.0;
        const VIEWPORT_HEIGHT_LOGICAL: f32 = 500.0;
        let title = "黑暗血时代(1-500章).txt";

        for dpi in [1.0, 1.5, 2.0] {
            for closable in [false, true] {
                let mut input = card("/Users/dan/Downloads/黑暗血时代(1-500章).txt");
                input.title = title.to_owned();
                input.closable = closable;
                let viewport =
                    Rect::new(0.0, 0.0, CARD_WIDTH_LOGICAL * dpi, VIEWPORT_HEIGHT_LOGICAL * dpi);
                let layout = build_virtual_card_layout(&[input], viewport, 0.0, dpi);
                let geometry = layout.card_geometry(0);
                let title_lines = card_text_lines(
                    title,
                    geometry.title_rect.w,
                    CARD_TITLE_FONT_SIZE_LOGICAL * dpi,
                    CARD_TITLE_MAX_LINES,
                );
                let expected_line_count = if closable { 2 } else { 1 };
                assert_eq!(title_lines.len(), expected_line_count);
                let painted_title_height =
                    title_lines.len() as f32 * CARD_TITLE_LINE_HEIGHT_LOGICAL * dpi;

                assert_eq!(geometry.title_rect.h, painted_title_height);
                assert!(
                    geometry.title_rect.y + painted_title_height < geometry.excerpt_rect.y,
                    "wrapped filename must remain above its path at DPI {dpi}"
                );
                assert!(geometry.excerpt_rect.bottom() < geometry.metadata_rect.y);
            }
        }
    }

    #[test]
    fn card_height_matches_its_measured_text_rows() {
        let cards = vec![card("一行摘要")];
        let layout = build_virtual_card_layout(&cards, Rect::new(0.0, 0.0, 300.0, 500.0), 0.0, 1.0);
        let geometry = layout.card_geometry(0);

        assert_eq!(geometry.card_rect.h, card_height_px(1, 1, 1.0));
        assert_eq!(geometry.title_rect.h, CARD_TITLE_LINE_HEIGHT_LOGICAL);
        assert_eq!(geometry.excerpt_rect.h, CARD_EXCERPT_LINE_HEIGHT_LOGICAL);
        assert!(geometry.excerpt_rect.bottom() < geometry.metadata_rect.top());
    }

    #[test]
    fn card_title_reserves_a_compact_icon_slot() {
        let cards = vec![card("")];
        let layout =
            build_virtual_card_layout(&cards, Rect::new(20.0, 30.0, 300.0, 500.0), 0.0, 1.0);
        let geometry = layout.card_geometry(0);

        assert_eq!(geometry.icon_rect.w, 18.0);
        assert_eq!(geometry.icon_rect.h, 18.0);
        assert_eq!(geometry.title_rect.x, geometry.icon_rect.right() + 6.0);
    }

    #[test]
    fn card_icon_is_vertically_centered_with_title_glyphs() {
        let cards = vec![card("")];
        let layout =
            build_virtual_card_layout(&cards, Rect::new(20.0, 30.0, 300.0, 500.0), 0.0, 1.0);
        let geometry = layout.card_geometry(0);
        let icon_center_y = geometry.icon_rect.y + geometry.icon_rect.h * 0.5;
        let title_glyph_center_y = geometry.title_rect.y + CARD_TITLE_FONT_SIZE_LOGICAL * 0.5;

        assert_eq!(icon_center_y, title_glyph_center_y);
    }

    fn card(excerpt: &str) -> CardInput {
        CardInput {
            key: super::super::CardKey(1),
            title: "标题".to_owned(),
            excerpt: excerpt.to_owned(),
            timestamp: "刚刚".to_owned(),
            icon: None,
            tag_summary: String::new(),
            selection: super::super::CardSelection::Unselected,
            closable: false,
        }
    }

    #[test]
    fn scrolling_reuses_measurements_but_changing_text_rebuilds_geometry() {
        use crate::test_support::{default_theme, layout_widget};
        use crate::virtual_card_list::{CardKey, VirtualCardListInput, VirtualCardListWidget};
        let theme = default_theme();
        let mut widget = VirtualCardListWidget::new();
        let mut cards = vec![card(""); 50];
        for (i, entry) in cards.iter_mut().enumerate() {
            entry.key = CardKey(i as u64);
        }
        let rect = Rect::new(0.0, 0.0, 190.0, 180.0);
        let mut input = VirtualCardListInput { cards, scroll_offset_px: 0.0 };
        widget.set_input(input.clone());
        layout_widget(&mut widget, rect, &theme, 1.0);
        let initial = widget.layout().card_placements.as_ptr();
        let height = widget.layout().content_height_px;
        input.scroll_offset_px = 900.0;
        widget.set_input(input.clone());
        layout_widget(&mut widget, rect, &theme, 1.0);
        assert_eq!(widget.layout().card_placements.as_ptr(), initial);
        assert!(widget.layout().visible_range.start > 0);
        widget.set_input(VirtualCardListInput { cards: vec![], scroll_offset_px: 0.0 });
        input.cards[0].excerpt = "longer excerpt ".repeat(20);
        widget.set_input(input);
        layout_widget(&mut widget, rect, &theme, 1.0);
        assert!(widget.layout().content_height_px > height);
    }
    #[test]
    fn oversized_scroll_position_is_clamped_before_the_next_wheel_event() {
        use crate::test_support::{default_theme, layout_widget};
        use crate::virtual_card_list::{VirtualCardListInput, VirtualCardListWidget};
        let mut widget = VirtualCardListWidget::new();
        widget.set_input(VirtualCardListInput { cards: vec![card("")], scroll_offset_px: 900.0 });
        layout_widget(&mut widget, Rect::new(0.0, 0.0, 190.0, 180.0), &default_theme(), 1.0);
        assert_eq!(widget.input().scroll_offset_px, 0.0);
    }
}
