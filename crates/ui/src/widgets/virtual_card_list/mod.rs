//! 与产品领域无关的虚拟化卡片列表。

mod layout;

use std::any::Any;

use crate::core::virtual_list::{
    ListEvent, RowHit, SelectionPolicy, VirtualListCore, VirtualListState, action_node,
};
use crate::core::widget::WidgetId;
use crate::core::{
    AccessibilityAction, AccessibilityActionRequest, AccessibilityContext, AccessibilityId,
    AccessibilityNode, AccessibilityRole, DrawCmd, Event, EventCtx, LayoutCtx, PaintCtx, Rect,
    Widget, WidgetAction,
};
use crate::widgets::icon::draw_icon;
use crate::widgets::tooltip::TooltipHint;

pub use layout::{CardGeometry, VirtualCardListLayout};

use crate::core::text_layout::wrap_text_to_lines;
use crate::core::text_util::estimate_text_width_px;

const CARD_CLOSE_ACTION_KEY: u64 = 1;

/// 调用方用于跨帧识别同一张卡片的稳定键。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CardKey(pub u64);

pub use crate::core::virtual_list::RowSelection as CardSelection;

/// 一张卡片的纯展示输入。字符串均由调用方预先准备。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CardInput {
    pub key: CardKey,
    pub title: String,
    pub excerpt: String,
    pub timestamp: String,
    pub icon: Option<String>,
    pub tag_summary: String,
    pub selection: CardSelection,
    pub closable: bool,
}

/// 虚拟列表每帧输入。选择和滚动状态分别由调用方维护。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VirtualCardListInput {
    pub cards: Vec<CardInput>,
    pub scroll_offset_px: f32,
}

/// 虚拟卡片列表向调用方返回的通用 UI 动作。
#[derive(Clone, Debug, PartialEq)]
pub enum VirtualCardListAction {
    Selected(CardKey),
    Activated(CardKey),
    ScrollOffsetChanged(f32),
    HoverChanged(Option<CardKey>),
    CloseRequested(CardKey),
}

/// 仅布局可见卡片范围的纵向列表组件。
#[derive(Default)]
pub struct VirtualCardListWidget {
    state: VirtualListState,
    rect: Rect,
    input: VirtualCardListInput,
    layout: VirtualCardListLayout,
    accessibility_label: Option<String>,
}

impl VirtualCardListWidget {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_id(mut self, id: WidgetId) -> Self {
        self.state.id = Some(id);
        self
    }

    pub fn set_accessibility_label(&mut self, label: Option<String>) {
        self.accessibility_label = label;
    }

    /// 更新当前帧输入，同时按稳定键保留仍存在的选择和悬停状态。
    pub fn set_input(&mut self, mut input: VirtualCardListInput) {
        self.state.sync_keyed_rows(
            &self.input.cards,
            &mut input.cards,
            |card| card.key,
            |card| &mut card.selection,
        );
        // Position depends on wrapping, but not on selection, tags or scroll offset.
        if self.input.cards.len() != input.cards.len()
            || self.input.cards.iter().zip(&input.cards).any(|(a, b)| {
                a.closable != b.closable || a.title != b.title || a.excerpt != b.excerpt
            })
        {
            self.layout = VirtualCardListLayout::default();
        } else if self.layout.card_count > 0 && self.layout.offset() != input.scroll_offset_px {
            self.layout.update_viewport(self.rect, input.scroll_offset_px);
        }
        self.input = input;
    }

    pub fn input(&self) -> &VirtualCardListInput {
        &self.input
    }

    pub fn layout(&self) -> &VirtualCardListLayout {
        &self.layout
    }

    pub fn selected_key(&self) -> Option<CardKey> {
        self.state.active.map(|i| self.input.cards[i].key)
    }

    fn target(&self, x: f32, y: f32) -> Option<RowHit> {
        let index = self.layout.row_at(x, y)?;
        if self.input.cards[index].closable
            && self.state.hovered() == Some(index)
            && self.layout.card_geometry(index).close_rect.contains(x, y)
        {
            return Some(RowHit::Close(index));
        }
        Some(RowHit::Row(index))
    }
}

impl Widget for VirtualCardListWidget {
    fn set_rect(&mut self, rect: Rect, ctx: &mut LayoutCtx) {
        self.rect = rect;
        self.input.scroll_offset_px =
            self.layout.layout(&self.input.cards, rect, self.input.scroll_offset_px, ctx.dpi);
    }

    fn paint(&self, ctx: &mut PaintCtx) {
        if self.rect.w <= 0.0 || self.rect.h <= 0.0 {
            return;
        }

        ctx.list.push_clip(self.rect);
        for index in self.layout.visible_range.clone() {
            let card = &self.input.cards[index];
            let geometry = self.layout.card_geometry(index);
            let is_selected = card.selection == CardSelection::Selected;
            let is_hovered = self.state.hovered() == Some(index);
            let background = if is_selected {
                Some(ctx.theme.palette.sidebar_active_bg)
            } else if is_hovered {
                Some(ctx.theme.palette.sidebar_hover_bg)
            } else {
                None
            };
            if let Some(background) = background {
                ctx.list.fill_rounded(
                    geometry.card_rect,
                    background,
                    layout::CARD_CORNER_RADIUS_LOGICAL * ctx.dpi,
                );
            }

            if let Some(icon) = &card.icon {
                let glyph_size = layout::CARD_ICON_GLYPH_SIZE_LOGICAL * ctx.dpi;
                draw_icon(
                    ctx.list,
                    icon,
                    geometry.icon_rect.x + (geometry.icon_rect.w - glyph_size) * 0.5,
                    geometry.icon_rect.y + (geometry.icon_rect.h - glyph_size) * 0.5,
                    glyph_size,
                    ctx.theme.palette.text_muted,
                );
            }
            let title_color = if is_selected {
                ctx.theme.palette.sidebar_active_fg
            } else {
                ctx.theme.palette.text_main
            };
            CARD_TITLE.paint(ctx, &card.title, geometry.title_rect, title_color);
            CARD_EXCERPT.paint(
                ctx,
                &card.excerpt,
                geometry.excerpt_rect,
                ctx.theme.palette.text_muted,
            );
            let metadata_size = layout::CARD_METADATA_FONT_SIZE_LOGICAL * ctx.dpi;
            for (text, rect, color) in [
                (&card.timestamp, geometry.metadata_rect, ctx.theme.palette.text_muted),
                (&card.tag_summary, geometry.tag_rect, ctx.theme.palette.accent_text),
            ] {
                ctx.text(rect.x, geometry.metadata_baseline, metadata_size, color, text);
            }
            if card.closable && is_hovered {
                let close_rect = geometry.close_rect;
                let close_icon_size = layout::CARD_CLOSE_ICON_SIZE_LOGICAL * ctx.dpi;
                draw_icon(
                    ctx.list,
                    "x",
                    close_rect.x + (close_rect.w - close_icon_size) * 0.5,
                    close_rect.y + (close_rect.h - close_icon_size) * 0.5,
                    close_icon_size,
                    ctx.theme.palette.text_muted,
                );
            }
        }
        ctx.list.cmds.push(DrawCmd::PopClip);
    }

    fn hit(&self, px: f32, py: f32) -> bool {
        self.rect.contains(px, py)
    }

    fn id(&self) -> Option<WidgetId> {
        self.state.id
    }

    fn is_focusable(&self) -> bool {
        self.state.id.is_some()
    }

    fn set_keyboard_focus(&mut self, focused_id: Option<WidgetId>) {
        self.state.focused = self.state.id.is_some_and(|id| focused_id == Some(id));
    }

    fn accessibility_node(&self, ctx: &AccessibilityContext) -> Option<AccessibilityNode> {
        let mut root = self.state.accessibility_root(
            ctx,
            self.rect,
            AccessibilityRole::List,
            self.accessibility_label.as_deref().unwrap_or("卡片列表"),
        )?;
        for index in self.layout.intersecting_range() {
            let card = &self.input.cards[index];
            let geometry = self.layout.card_geometry(index);
            let description =
                [card.excerpt.as_str(), card.timestamp.as_str(), card.tag_summary.as_str()]
                    .into_iter()
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join("，");
            let mut child = action_node(
                ctx,
                root.id.child(card.key.0),
                AccessibilityRole::ListItem,
                geometry.card_rect,
                &card.title,
            )
            .with_selected(card.selection == CardSelection::Selected);
            if !description.is_empty() {
                child = child.with_description(description);
            }
            if card.closable {
                child.children.push(action_node(
                    ctx,
                    child.id.child(CARD_CLOSE_ACTION_KEY),
                    AccessibilityRole::Button,
                    geometry.close_rect,
                    format!("关闭 {}", card.title),
                ));
            }
            root.children.push(child);
        }
        Some(root)
    }

    fn on_accessibility_action(
        &mut self,
        request: &AccessibilityActionRequest,
    ) -> Option<WidgetAction> {
        if request.action != AccessibilityAction::Activate {
            return self.state.focus_action(request);
        }
        let root_id = AccessibilityId::from(self.state.id?);
        self.input.cards.iter().find_map(|card| {
            let id = root_id.child(card.key.0);
            let action = if request.target == id {
                VirtualCardListAction::Activated(card.key)
            } else if card.closable && request.target == id.child(CARD_CLOSE_ACTION_KEY) {
                VirtualCardListAction::CloseRequested(card.key)
            } else {
                return None;
            };
            Some(WidgetAction::VirtualCardList(action))
        })
    }

    fn on_event(&mut self, event: &Event, ctx: &mut EventCtx) -> Option<WidgetAction> {
        if let Event::Wheel { px, py, .. } = event
            && !self.hit(*px, *py)
        {
            return None;
        }
        let target = VirtualListCore::target(event, |x, y| self.target(x, y));
        self.state.page_size = self.layout.page_size();
        let cards = &mut self.input.cards;
        let action = match VirtualListCore::dispatch(
            &mut self.state,
            SelectionPolicy::Immediate,
            event,
            ctx,
            target,
            cards.len(),
            |_| true,
        )? {
            ListEvent::Select(i) => {
                self.state.select(i, cards, |card| &mut card.selection);
                let key = cards[i].key;
                if matches!(event, Event::KeyDown(..))
                    && let Some(offset) = self.layout.reveal(i)
                {
                    self.input.scroll_offset_px = offset;
                }
                VirtualCardListAction::Selected(key)
            }
            ListEvent::Hover(i) => VirtualCardListAction::HoverChanged(i.map(|i| cards[i].key)),
            ListEvent::Close(i) => VirtualCardListAction::CloseRequested(cards[i].key),
            ListEvent::Activate(i) => VirtualCardListAction::Activated(cards[i].key),
            ListEvent::Scroll(delta) => {
                let offset = self.layout.scrolled_from(self.input.scroll_offset_px, delta)?;
                self.input.scroll_offset_px = self.layout.update_viewport(self.rect, offset);
                VirtualCardListAction::ScrollOffsetChanged(offset)
            }
            _ => return None,
        };
        Some(WidgetAction::VirtualCardList(action))
    }

    fn tooltip_at(&self, px: f32, py: f32) -> Option<TooltipHint> {
        let RowHit::Close(card_index) = self.target(px, py)? else { return None };
        let card = &self.input.cards[card_index];
        Some(TooltipHint {
            label: format!("关闭 {}", card.title),
            target_rect: self.layout.card_geometry(card_index).close_rect,
        })
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

struct CardTextStyle {
    font_size: f32,
    line_height: f32,
    max_lines: usize,
    weight: shaping::Weight,
}

const CARD_TITLE: CardTextStyle = CardTextStyle {
    font_size: 15.0,
    line_height: 20.0,
    max_lines: 2,
    weight: shaping::Weight::SEMIBOLD,
};
const CARD_EXCERPT: CardTextStyle = CardTextStyle {
    font_size: 13.0,
    line_height: 18.0,
    max_lines: 2,
    weight: shaping::Weight::NORMAL,
};

impl CardTextStyle {
    fn lines(&self, text: &str, width: f32, dpi: f32) -> Vec<String> {
        let font_size = self.font_size * dpi;
        wrap_text_to_lines(text, width, self.max_lines, |candidate| {
            estimate_text_width_px(candidate, font_size)
        })
    }

    fn paint(&self, ctx: &mut PaintCtx, text: &str, rect: Rect, color: [f32; 4]) {
        let size = self.font_size * ctx.dpi;
        let line_height = self.line_height * ctx.dpi;
        for (index, line) in self.lines(text, rect.w, ctx.dpi).iter().enumerate() {
            let baseline = rect.y + size * 0.8 + index as f32 * line_height;
            ctx.text_with_font(
                rect.x,
                baseline,
                size,
                color,
                line,
                None,
                self.weight,
                shaping::Style::Normal,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{EventCtx, KeyCode, LayoutCtx, Modifiers, MouseButton, NoopMeasure};
    use layout::build_virtual_card_layout;

    #[test]
    fn long_card_title_and_excerpt_wrap_within_their_visible_rows() {
        let title = "这是一个需要在卡片中自动换行显示的很长标题";
        let excerpt = "正文摘要也应该根据卡片宽度自动折行，避免文字越过卡片边界。";
        let mut input = card(1);
        input.title = title.to_owned();
        input.excerpt = excerpt.to_owned();
        let geometry =
            build_virtual_card_layout(&[input], Rect::new(0.0, 0.0, 180.0, 500.0), 0.0, 1.0)
                .card_geometry(0);

        let title_lines = CARD_TITLE.lines(title, geometry.title_rect.w, 1.0);
        let excerpt_lines = CARD_EXCERPT.lines(excerpt, geometry.excerpt_rect.w, 1.0);

        assert_eq!(title_lines.len(), CARD_TITLE.max_lines);
        assert_eq!(excerpt_lines.len(), CARD_EXCERPT.max_lines);
        assert!(title_lines.last().is_some_and(|line| line.ends_with('…')));
        assert!(excerpt_lines.last().is_some_and(|line| line.ends_with('…')));
    }

    fn card(key: u64) -> CardInput {
        CardInput {
            key: CardKey(key),
            title: format!("Card {key}"),
            excerpt: "Precomputed excerpt".to_owned(),
            timestamp: "Just now".to_owned(),
            icon: Some("file-text".to_owned()),
            tag_summary: "#work".to_owned(),
            selection: CardSelection::Unselected,
            closable: false,
        }
    }

    fn layout(widget: &mut VirtualCardListWidget, rect: Rect, dpi: f32) {
        let theme = crate::theme::test_theme();
        let mut measure = NoopMeasure;
        let mut context = LayoutCtx { ui_measure: None, measure: &mut measure, theme: &theme, dpi };
        widget.set_rect(rect, &mut context);
    }

    #[test]
    fn card_tag_uses_readable_accent_text() {
        let theme = crate::Theme::from_definition(&crate::theme::ThemeDefinition::default_light());
        let mut widget = VirtualCardListWidget::new();
        widget.set_input(VirtualCardListInput { cards: vec![card(1)], scroll_offset_px: 0.0 });
        layout(&mut widget, Rect::new(0.0, 0.0, 360.0, 220.0), 1.0);
        let mut draw_list = crate::core::paint::DrawList::new();
        let mut shaper = shaping::Shaper::new().expect("测试环境必须能创建文字塑形器");
        let mut paint_context = crate::core::PaintCtx::new(&mut draw_list, &theme, 1.0);
        paint_context.shaper = Some(&mut shaper);
        widget.paint(&mut paint_context);

        let tag_color = draw_list
            .cmds
            .iter()
            .find_map(|command| match command {
                DrawCmd::TextLayout { layout, color, .. } if layout.text == "#work" => Some(*color),
                _ => None,
            })
            .expect("card tag must be painted");
        assert_eq!(tag_color, theme.palette.accent_text);
    }

    #[test]
    fn accessibility_exposes_visible_cards_and_activation_action() {
        let id = crate::WidgetId(70);
        let mut widget = VirtualCardListWidget::new().with_id(id);
        widget.set_accessibility_label(Some("笔记卡片".into()));
        let mut selected = card(2);
        selected.selection = CardSelection::Selected;
        selected.closable = true;
        widget.set_input(VirtualCardListInput {
            cards: vec![card(1), selected],
            scroll_offset_px: 0.0,
        });
        layout(&mut widget, Rect::new(0.0, 0.0, 360.0, 220.0), 1.0);
        let theme = crate::theme::test_theme();
        let mut event_context = EventCtx::new(&theme, 1.0);
        assert_eq!(
            widget.on_event(&Event::KeyDown(KeyCode::Down, Modifiers::NONE), &mut event_context),
            None
        );
        widget.set_keyboard_focus(Some(id));
        let node = widget
            .accessibility_node(&crate::core::AccessibilityContext::new(10.0, 20.0))
            .expect("identified card list should expose semantics");

        assert_eq!(node.role, crate::core::AccessibilityRole::List);
        assert_eq!(node.name.as_deref(), Some("笔记卡片"));
        assert!(node.state.focused);
        assert_eq!(node.children.len(), 2);
        assert_eq!(node.children[0].name.as_deref(), Some("Card 1"));
        assert_eq!(node.children[1].state.selected, Some(true));
        assert_eq!(
            widget.on_accessibility_action(&AccessibilityActionRequest::new(
                node.children[1].children[0].id,
                AccessibilityAction::Activate,
            )),
            Some(WidgetAction::VirtualCardList(VirtualCardListAction::CloseRequested(CardKey(2))))
        );
        assert_eq!(
            widget.on_accessibility_action(&crate::core::AccessibilityActionRequest::new(
                node.children[0].id,
                crate::core::AccessibilityAction::Activate,
            )),
            Some(WidgetAction::VirtualCardList(VirtualCardListAction::Activated(CardKey(1))))
        );
    }

    #[test]
    fn lays_out_no_cards_for_an_empty_input() {
        let mut widget = VirtualCardListWidget::new();
        layout(&mut widget, Rect::new(0.0, 0.0, 360.0, 500.0), 1.0);

        assert_eq!(widget.layout().visible_range, 0..0);
        assert_eq!(widget.layout().content_height_px, 0.0);
    }

    #[test]
    fn card_icon_uses_muted_foreground_without_a_tile() {
        let mut widget = VirtualCardListWidget::new();
        let mut selected_card = card(1);
        selected_card.selection = CardSelection::Selected;
        widget
            .set_input(VirtualCardListInput { cards: vec![selected_card], scroll_offset_px: 0.0 });
        layout(&mut widget, Rect::new(0.0, 0.0, 360.0, 220.0), 1.0);
        let icon_rect = widget.layout().card_geometry(0).icon_rect;
        let theme = crate::theme::test_theme();
        let mut draw_list = crate::core::paint::DrawList::new();
        let mut paint_context = crate::core::PaintCtx::new(&mut draw_list, &theme, 1.0);

        widget.paint(&mut paint_context);

        assert!(!draw_list.cmds.iter().any(
            |command| matches!(command, DrawCmd::FillRect { rect, .. } if *rect == icon_rect)
        ));
        let icon_colors = draw_list.cmds.iter().filter_map(|command| match command {
            DrawCmd::FillTriangle { color, .. } => Some(*color),
            _ => None,
        });
        assert!(icon_colors.clone().next().is_some());
        assert!(icon_colors.into_iter().all(|color| color == theme.palette.text_muted));
    }

    #[test]
    fn ten_thousand_cards_only_layout_the_viewport_and_overscan() {
        let mut widget = VirtualCardListWidget::new();
        widget.set_input(VirtualCardListInput {
            cards: (0..10_000).map(card).collect(),
            scroll_offset_px: 48_000.0,
        });
        layout(&mut widget, Rect::new(10.0, 20.0, 360.0, 500.0), 1.0);

        assert!(widget.layout().visible_range.start > 0);
        assert!(widget.layout().visible_range.len() < 20);
        assert_eq!(widget.layout().card_count, 10_000);
    }

    #[test]
    fn card_height_grows_only_for_visible_content() {
        let mut empty_excerpt = card(1);
        empty_excerpt.excerpt.clear();
        let mut single_line_excerpt = card(2);
        single_line_excerpt.excerpt = "摘要".to_owned();
        let mut two_line_excerpt = card(3);
        two_line_excerpt.excerpt =
            "这是一段需要换行的摘要，用来验证卡片高度会随实际内容增长。".to_owned();
        let mut widget = VirtualCardListWidget::new();
        widget.set_input(VirtualCardListInput {
            cards: vec![empty_excerpt, single_line_excerpt, two_line_excerpt],
            scroll_offset_px: 0.0,
        });
        layout(&mut widget, Rect::new(0.0, 0.0, 180.0, 500.0), 1.0);

        let empty_height = widget.layout().card_geometry(0).card_rect.h;
        let single_line_height = widget.layout().card_geometry(1).card_rect.h;
        let two_line_height = widget.layout().card_geometry(2).card_rect.h;

        assert!(empty_height < single_line_height);
        assert!(single_line_height < two_line_height);
    }

    #[test]
    fn stable_selection_survives_card_replacement() {
        let mut widget = VirtualCardListWidget::new();
        let mut selected_card = card(7);
        selected_card.selection = CardSelection::Selected;
        widget.set_input(VirtualCardListInput {
            cards: vec![card(3), selected_card],
            scroll_offset_px: 0.0,
        });
        widget.set_input(VirtualCardListInput {
            cards: vec![card(7), card(9)],
            scroll_offset_px: 80.0,
        });

        assert_eq!(widget.selected_key(), Some(CardKey(7)));
        assert_eq!(widget.input().scroll_offset_px, 80.0);
        assert_eq!(
            widget
                .input()
                .cards
                .iter()
                .find(|card| card.key == CardKey(7))
                .map(|card| card.selection),
            Some(CardSelection::Selected)
        );
    }

    #[test]
    fn wheel_and_keyboard_continue_from_a_new_input_offset_before_relayout() {
        let theme = crate::theme::test_theme();
        let mut widget = VirtualCardListWidget::new();
        let mut input =
            VirtualCardListInput { cards: (0..9).map(card).collect(), scroll_offset_px: 0.0 };
        widget.set_input(input.clone());
        layout(&mut widget, Rect::new(0.0, 0.0, 360.0, 200.0), 1.0);
        input.scroll_offset_px = 100.0;
        widget.set_input(input);

        let wheel = Event::Wheel { px: 10.0, py: 10.0, dx: 0.0, dy: -30.0 };
        assert_eq!(
            widget.on_event(&wheel, &mut EventCtx::new(&theme, 1.0)),
            Some(WidgetAction::VirtualCardList(VirtualCardListAction::ScrollOffsetChanged(130.0)))
        );
        assert_eq!(widget.input().scroll_offset_px, 130.0);
        assert_eq!(widget.layout().offset(), 130.0);

        let mut pending = widget.input().clone();
        pending.scroll_offset_px = 0.0;
        widget.set_input(pending);
        let key = Event::KeyDown(KeyCode::Down, Modifiers::NONE);
        widget.on_event(&key, &mut EventCtx::new(&theme, 1.0));
        assert_eq!(widget.selected_key(), Some(CardKey(1)));
        assert_eq!(widget.input().scroll_offset_px, 0.0);
    }

    #[test]
    fn page_navigation_uses_visible_cards_without_overscan() {
        let mut widget = VirtualCardListWidget::new();
        let mut cards: Vec<_> = (0..9).map(card).collect();
        cards[0].selection = CardSelection::Selected;
        widget.set_input(VirtualCardListInput { cards, scroll_offset_px: 0.0 });
        let rect = Rect::new(20.0, 10.0, 360.0, 300.0);
        layout(&mut widget, rect, 1.0);
        let second_bottom = widget.layout().card_geometry(1).card_rect.bottom();
        let rect = Rect { h: second_bottom - rect.y, ..rect };
        layout(&mut widget, rect, 1.0);
        let theme = crate::theme::test_theme();
        let mut context = EventCtx::new(&theme, 1.0);

        for (key, expected) in [(KeyCode::PageDown, CardKey(2)), (KeyCode::PageUp, CardKey(0))] {
            assert_eq!(
                widget.on_event(&Event::KeyDown(key, Modifiers::NONE), &mut context),
                Some(WidgetAction::VirtualCardList(VirtualCardListAction::Selected(expected)))
            );
            assert_eq!(widget.selected_key(), Some(expected));
            assert_eq!(widget.input().scroll_offset_px, widget.layout().offset());
            let selected = widget.layout().card_geometry(expected.0 as usize).card_rect;
            assert!(selected.y >= rect.y && selected.bottom() <= rect.bottom());
        }
    }

    #[test]
    fn pointer_and_keyboard_emit_stable_card_keys() {
        let mut widget = VirtualCardListWidget::new();
        let mut first_card = card(1);
        first_card.selection = CardSelection::Selected;
        widget.set_input(VirtualCardListInput {
            cards: vec![first_card, card(2)],
            scroll_offset_px: 0.0,
        });
        layout(&mut widget, Rect::new(0.0, 0.0, 360.0, 500.0), 1.0);
        let card_rect = widget.layout().card_geometry(1).card_rect;
        let theme = crate::theme::test_theme();
        let mut context = EventCtx::new(&theme, 1.0);

        assert_eq!(
            widget.on_event(
                &Event::MouseDown {
                    px: card_rect.x + 1.0,
                    py: card_rect.y + 1.0,
                    button: MouseButton::Left
                },
                &mut context,
            ),
            Some(WidgetAction::VirtualCardList(VirtualCardListAction::Selected(CardKey(2))))
        );
        assert_eq!(
            widget.on_event(&Event::KeyDown(KeyCode::Up, Modifiers::NONE), &mut context),
            Some(WidgetAction::VirtualCardList(VirtualCardListAction::Selected(CardKey(1))))
        );
        assert_eq!(
            widget.on_event(&Event::KeyDown(KeyCode::Enter, Modifiers::NONE), &mut context),
            Some(WidgetAction::VirtualCardList(VirtualCardListAction::Activated(CardKey(1))))
        );
    }

    #[test]
    fn close_button_emits_its_card_key_without_selecting_the_card() {
        let mut widget = VirtualCardListWidget::new();
        let mut closable_card = card(2);
        closable_card.closable = true;
        widget.set_input(VirtualCardListInput {
            cards: vec![card(1), closable_card],
            scroll_offset_px: 0.0,
        });
        layout(&mut widget, Rect::new(0.0, 0.0, 360.0, 500.0), 1.0);
        let close_rect = widget.layout().card_geometry(1).close_rect;
        let theme = crate::theme::test_theme();
        let mut context = EventCtx::new(&theme, 1.0);
        let close_x = close_rect.x + close_rect.w * 0.5;
        let close_y = close_rect.y + close_rect.h * 0.5;

        assert!(!matches!(widget.target(close_x, close_y), Some(RowHit::Close(_))));
        assert_eq!(
            widget.on_event(&Event::MouseMove { px: close_x, py: close_y }, &mut context),
            Some(WidgetAction::VirtualCardList(VirtualCardListAction::HoverChanged(Some(
                CardKey(2),
            ))))
        );

        assert_eq!(
            widget.on_event(
                &Event::MouseDown { px: close_x, py: close_y, button: MouseButton::Left },
                &mut context,
            ),
            Some(WidgetAction::VirtualCardList(VirtualCardListAction::CloseRequested(CardKey(2)),))
        );
        assert_eq!(widget.selected_key(), None);
    }

    #[test]
    fn close_button_exposes_the_card_title_in_its_tooltip() {
        let mut widget = VirtualCardListWidget::new();
        let mut closable_card = card(2);
        closable_card.closable = true;
        widget
            .set_input(VirtualCardListInput { cards: vec![closable_card], scroll_offset_px: 0.0 });
        layout(&mut widget, Rect::new(0.0, 0.0, 360.0, 500.0), 1.0);
        let close_rect = widget.layout().card_geometry(0).close_rect;
        let theme = crate::theme::test_theme();
        let mut context = EventCtx::new(&theme, 1.0);
        let close_x = close_rect.x + close_rect.w * 0.5;
        let close_y = close_rect.y + close_rect.h * 0.5;
        let _ = widget.on_event(&Event::MouseMove { px: close_x, py: close_y }, &mut context);

        assert_eq!(
            widget.tooltip_at(close_x, close_y).map(|hint| hint.label),
            Some("关闭 Card 2".to_owned())
        );
    }
}
