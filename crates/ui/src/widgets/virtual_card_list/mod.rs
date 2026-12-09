//! 与产品领域无关的虚拟化卡片列表。

mod layout;

use std::any::Any;

use crate::core::virtual_list::{
    ListEvent, RowHit, SelectionPolicy, VirtualListCore, VirtualListState,
};
use crate::core::widget::{ControlAction, WidgetId};
use crate::core::{
    AccessibilityAction, AccessibilityActionRequest, AccessibilityContext, AccessibilityId,
    AccessibilityNode, AccessibilityRole, DrawCmd, Event, EventCtx, LayoutCtx, PaintCtx, Rect,
    Widget, WidgetAction,
};
use crate::widgets::icon::draw_icon;
use crate::widgets::tooltip::TooltipHint;

pub use layout::{CardGeometry, VirtualCardListLayout};

use self::layout::card_text_lines;

/// 仅在单帧 UI 输入中有效的卡片键。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CardKey(pub u64);

/// 卡片的选择状态，由调用方基于稳定键持有。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CardSelection {
    #[default]
    Unselected,
    Selected,
}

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
        debug_assert!(has_unique_keys(&input.cards), "card keys must be unique per frame");
        let index_of = |key| input.cards.iter().position(|card| card.key == key);
        let hover = self.state.hovered().map(|i| self.input.cards[i].key);
        self.state.active = input
            .cards
            .iter()
            .position(|card| card.selection == CardSelection::Selected)
            .or_else(|| self.selected_key().and_then(index_of));
        self.state.hover = hover.and_then(index_of).map(RowHit::Row);
        // Position depends on wrapping, but not on selection, tags or scroll offset.
        if self.input.cards.len() != input.cards.len()
            || self.input.cards.iter().zip(&input.cards).any(|(a, b)| {
                a.closable != b.closable || a.title != b.title || a.excerpt != b.excerpt
            })
        {
            self.layout = VirtualCardListLayout::default();
        }
        for (i, card) in input.cards.iter_mut().enumerate() {
            card.selection = if Some(i) == self.state.active {
                CardSelection::Selected
            } else {
                CardSelection::Unselected
            };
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
        let i = self.layout.row_at(x, y)?;
        let card = self.input.cards.get(i)?;
        Some(
            if card.closable
                && self.state.hovered() == Some(i)
                && self.layout.card_geometry(i).close_rect.contains(x, y)
            {
                RowHit::Close(i)
            } else {
                RowHit::Row(i)
            },
        )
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
            let Some(card) = self.input.cards.get(index) else {
                continue;
            };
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
            paint_card_text(
                ctx,
                &card.title,
                geometry.title_rect,
                layout::CARD_TITLE_FONT_SIZE_LOGICAL * ctx.dpi,
                shaping::Weight::SEMIBOLD,
                layout::CARD_TITLE_LINE_HEIGHT_LOGICAL * ctx.dpi,
                layout::CARD_TITLE_MAX_LINES,
                title_color,
            );
            paint_card_text(
                ctx,
                &card.excerpt,
                geometry.excerpt_rect,
                layout::CARD_EXCERPT_FONT_SIZE_LOGICAL * ctx.dpi,
                shaping::Weight::NORMAL,
                layout::CARD_EXCERPT_LINE_HEIGHT_LOGICAL * ctx.dpi,
                layout::CARD_EXCERPT_MAX_LINES,
                ctx.theme.palette.text_muted,
            );
            ctx.text(
                geometry.metadata_rect.x,
                geometry.metadata_baseline,
                layout::CARD_METADATA_FONT_SIZE_LOGICAL * ctx.dpi,
                ctx.theme.palette.text_muted,
                &card.timestamp,
            );
            if !card.tag_summary.is_empty() {
                ctx.text(
                    geometry.tag_rect.x,
                    geometry.metadata_baseline,
                    layout::CARD_METADATA_FONT_SIZE_LOGICAL * ctx.dpi,
                    ctx.theme.palette.accent_text,
                    &card.tag_summary,
                );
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
        let id = self.state.id?;
        if self.rect.w <= 0.0 || self.rect.h <= 0.0 {
            return None;
        }
        let root_id = AccessibilityId::from(id);
        let mut root =
            AccessibilityNode::new(root_id, AccessibilityRole::List, ctx.screen_bounds(self.rect))
                .with_name(self.accessibility_label.as_deref().unwrap_or("卡片列表"))
                .with_focused(self.state.focused)
                .with_action(AccessibilityAction::Focus);
        for index in self.layout.visible_range.clone() {
            let Some(card) = self.input.cards.get(index) else {
                continue;
            };
            let geometry = self.layout.card_geometry(index);
            if geometry.card_rect.bottom() <= self.rect.top()
                || geometry.card_rect.top() >= self.rect.bottom()
            {
                continue;
            }
            let description =
                [card.excerpt.as_str(), card.timestamp.as_str(), card.tag_summary.as_str()]
                    .into_iter()
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join("，");
            let mut child = AccessibilityNode::new(
                root_id.child(card.key.0),
                AccessibilityRole::ListItem,
                ctx.screen_bounds(geometry.card_rect),
            )
            .with_name(card.title.clone())
            .with_selected(card.selection == CardSelection::Selected)
            .with_action(AccessibilityAction::Activate);
            if !description.is_empty() {
                child = child.with_description(description);
            }
            if card.closable {
                child.children.push(
                    AccessibilityNode::new(
                        root_id.child(card.key.0).child(1),
                        AccessibilityRole::Button,
                        ctx.screen_bounds(geometry.close_rect),
                    )
                    .with_name(format!("关闭 {}", card.title))
                    .with_action(AccessibilityAction::Activate),
                );
            }
            root.children.push(child);
        }
        Some(root)
    }

    fn on_accessibility_action(
        &mut self,
        request: &AccessibilityActionRequest,
    ) -> Option<WidgetAction> {
        let id = self.state.id?;
        let root_id = AccessibilityId::from(id);
        if request.target == root_id && request.action == AccessibilityAction::Focus {
            return Some(WidgetAction::Control(ControlAction::FocusRequested { id }));
        }
        if request.action == AccessibilityAction::Activate
            && let Some(card) =
                self.input.cards.iter().find(|card| {
                    card.closable && request.target == root_id.child(card.key.0).child(1)
                })
        {
            return Some(WidgetAction::VirtualCardList(VirtualCardListAction::CloseRequested(
                card.key,
            )));
        }
        let card =
            self.input.cards.iter().find(|card| root_id.child(card.key.0) == request.target)?;
        match request.action {
            AccessibilityAction::Activate => {
                Some(WidgetAction::VirtualCardList(VirtualCardListAction::Activated(card.key)))
            }
            _ => None,
        }
    }

    fn on_event(&mut self, event: &Event, ctx: &mut EventCtx) -> Option<WidgetAction> {
        if let Event::Wheel { px, py, .. } = event
            && !self.hit(*px, *py)
        {
            return None;
        }
        let target = VirtualListCore::target(event, |x, y| self.target(x, y));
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
                if let Some(old) = self.state.active.replace(i) {
                    cards[old].selection = CardSelection::Unselected;
                }
                cards[i].selection = CardSelection::Selected;
                VirtualCardListAction::Selected(cards[i].key)
            }
            ListEvent::Hover(i) => VirtualCardListAction::HoverChanged(i.map(|i| cards[i].key)),
            ListEvent::Close(i) => VirtualCardListAction::CloseRequested(cards[i].key),
            ListEvent::Activate(i) => VirtualCardListAction::Activated(cards[i].key),
            ListEvent::Scroll(delta) => {
                let offset = VirtualListCore::scroll_by(
                    &mut self.input.scroll_offset_px,
                    delta,
                    self.layout.content_height_px,
                    self.rect.h,
                )?;
                self.layout.update_viewport(self.rect, offset);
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

fn has_unique_keys(cards: &[CardInput]) -> bool {
    let mut keys = std::collections::HashSet::with_capacity(cards.len());
    cards.iter().all(|card| keys.insert(card.key))
}

#[allow(
    clippy::too_many_arguments,
    reason = "card text painting keeps its geometry and typography constraints explicit"
)]
fn paint_card_text(
    ctx: &mut PaintCtx<'_>,
    text: &str,
    rect: Rect,
    font_size_px: f32,
    font_weight: shaping::Weight,
    line_height_px: f32,
    max_lines: usize,
    color: [f32; 4],
) {
    let lines = card_text_lines(text, rect.w, font_size_px, max_lines);
    for (line_index, line) in lines.iter().enumerate() {
        let baseline = rect.y + font_size_px * 0.8 + line_index as f32 * line_height_px;
        ctx.text_with_font(
            rect.x,
            baseline,
            font_size_px,
            color,
            line,
            None,
            font_weight,
            shaping::Style::Normal,
        );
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

        let title_lines = card_text_lines(
            title,
            geometry.title_rect.w,
            layout::CARD_TITLE_FONT_SIZE_LOGICAL,
            layout::CARD_TITLE_MAX_LINES,
        );
        let excerpt_lines = card_text_lines(
            excerpt,
            geometry.excerpt_rect.w,
            layout::CARD_EXCERPT_FONT_SIZE_LOGICAL,
            layout::CARD_EXCERPT_MAX_LINES,
        );

        assert_eq!(title_lines.len(), layout::CARD_TITLE_MAX_LINES);
        assert_eq!(excerpt_lines.len(), layout::CARD_EXCERPT_MAX_LINES);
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
            cards: vec![card(9), card(7)],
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
