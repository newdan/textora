//! ListWidget — 通用列表 primitive（支持 Vertical/Horizontal 方向）。
//!
//! 不知道"tab/menu"概念。调用方喂入 ListItem，命中后返回 ListAction::Selected(index)。
//! 调用方负责把 index 翻译成自己的强类型 action。

use crate::core::text_util::truncate_title_precise;
pub use crate::core::virtual_list::Orientation;
use crate::core::virtual_list::{
    ListEvent, RowHit, SelectionPolicy, UniformRows, VirtualListCore, VirtualListState,
};
use crate::core::widget::ControlAction;
use crate::core::{
    AccessibilityAction, AccessibilityActionRequest, AccessibilityContext, AccessibilityId,
    AccessibilityNode, AccessibilityRole, DrawCmd, Event, EventCtx, LayoutCtx, PaintCtx, Rect,
    Widget, WidgetAction, WidgetId,
};

/// 固定标签左侧竖线宽度（逻辑像素）
const PIN_BAR_WIDTH_LOGICAL: f32 = 2.0;
/// 固定标签左侧竖线右边距（逻辑像素）
const PIN_BAR_MARGIN_LOGICAL: f32 = 6.0;
/// 关闭按钮尺寸（逻辑像素）
const CLOSE_BTN_SIZE_LOGICAL: f32 = 12.0;

/// 关闭按钮与 label 文字之间的间距（逻辑像素）
const CLOSE_BTN_LABEL_GAP_LOGICAL: f32 = 2.0;
/// extra_label 预留宽度（逻辑像素）
const EXTRA_LABEL_WIDTH_LOGICAL: f32 = 40.0;

/// 行类型修饰：影响视觉与命中。
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default)]
pub enum ListItemKind {
    #[default]
    Normal,
    /// 不可点击的分割行（仅画分隔线）。
    Separator,
    /// 不可点击的标题/分组（与 normal 同样画文字，不响应 click）。
    Header,
}

/// 行尾右侧小指示符：dirty 圆点 / conflict 等。语义化、不知道领域。
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default)]
pub enum ListItemIndicator {
    #[default]
    None,
    /// 行尾画一个"未保存"圆点。
    Dot,
}

#[derive(Clone, Debug, Default)]
pub struct ListItem {
    pub label: String,
    pub kind: ListItemKind,
    pub icon: Option<String>,
    pub indicator: ListItemIndicator,
    pub pinned: bool,
    pub extra_label: Option<String>,
    pub is_active: bool,
    pub closeable: bool,
}

#[derive(Copy, Clone, Debug, Default)]
pub struct ListStyle {
    pub row_h_logical: f32,     // 例如 24
    pub item_w_logical: f32,    // Horizontal 模式列宽（Vertical 忽略）
    pub pad_x_logical: f32,     // 行内左右内边距
    pub pad_y_logical: f32,     // 列表上下内边距
    pub font_size_logical: f32, // 字号（未乘 dpi）
    pub bg: [f32; 4],           // 列表背景；调用方决定（0 alpha 即透明）
    pub item_active_bg: [f32; 4],
    pub item_hover_bg: [f32; 4],
    pub item_fg: [f32; 4],
    pub item_active_fg: [f32; 4],
    pub item_hover_fg: [f32; 4],
    pub item_accent: [f32; 4],
    pub separator: [f32; 4],
    pub indicator_color: [f32; 4],
}

impl ListStyle {
    pub fn from_theme(theme: &crate::theme::Theme) -> Self {
        let metrics = theme.control_metrics();
        let application = theme.application_theme();
        Self {
            row_h_logical: metrics.control_height_logical,
            item_w_logical: crate::constants::SIDEBAR_MIN_WIDTH,
            pad_x_logical: metrics.horizontal_padding_logical,
            pad_y_logical: 0.0,
            font_size_logical: metrics.font_size_logical,
            bg: application.navigation_surface,
            item_active_bg: application.navigation_selected_surface,
            item_hover_bg: application.navigation_hover_surface,
            item_fg: application.text_primary,
            item_active_fg: application.navigation_selected_text,
            item_hover_fg: application.text_primary,
            item_accent: application.accent,
            separator: application.divider,
            indicator_color: application.warning,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ListAction {
    /// 用户单击了第 index 行（已过滤 Separator/Header）
    Selected(usize),
    /// 鼠标移入/移出某行（用于上层做悬停 tooltip 等；不强制处理）
    HoverChanged(Option<usize>),
    /// 用户点击了关闭按钮
    CloseRequested(usize),
    /// 用户请求了某行的上下文菜单。
    ContextRequested { index: usize, anchor_px: (f32, f32) },
}

#[derive(Debug)]
pub struct ListWidget {
    policy: SelectionPolicy,
    state: VirtualListState,
    rect: Rect,
    items: Vec<ListItem>,
    style: ListStyle,
    scroll_offset: f32,
    first_measured: usize,
    labels: Vec<String>,
    dpi: f32,
    accessibility_label: Option<String>,
}

impl ListWidget {
    pub fn new(style: ListStyle, orientation: Orientation) -> Self {
        Self {
            state: VirtualListState::default(),
            policy: SelectionPolicy::Deferred(orientation),
            rect: Rect::ZERO,
            items: Vec::new(),
            style,
            scroll_offset: 0.0,
            first_measured: 0,
            labels: Vec::new(),
            dpi: 1.0,
            accessibility_label: None,
        }
    }

    pub(crate) fn select_on_press(mut self) -> Self {
        self.policy = SelectionPolicy::RowOnPress(self.policy.orientation());
        self
    }
    pub(crate) fn detach_layout(&mut self) {
        self.rect = Rect::ZERO;
        self.state.hover = None;
    }

    pub(crate) fn pressed_close_index(&self) -> Option<usize> {
        match self.state.pressed {
            Some(RowHit::Close(index)) => Some(index),
            _ => None,
        }
    }

    pub(crate) fn cancel_press(&mut self) {
        self.state.pressed = None;
    }

    pub(crate) fn scroll_offset(&self) -> f32 {
        self.scroll_offset
    }
    #[cfg(test)]
    pub(crate) fn active_index(&self) -> Option<usize> {
        self.state.active
    }
    pub(crate) fn scroll_by(
        &mut self,
        delta: f32,
        content_extent: f32,
        viewport_extent: f32,
    ) -> Option<f32> {
        VirtualListCore::scroll_by(&mut self.scroll_offset, delta, content_extent, viewport_extent)
    }
    pub(crate) fn clamp_scroll(&mut self, content_extent: f32, viewport_extent: f32) {
        self.scroll_offset =
            VirtualListCore::clamp_scroll(self.scroll_offset, content_extent, viewport_extent);
    }

    pub fn with_id(mut self, id: WidgetId) -> Self {
        self.state.id = Some(id);
        self
    }

    pub fn set_scroll_offset(&mut self, off: f32) {
        self.scroll_offset = off;
    }

    pub fn set_items(&mut self, items: Vec<ListItem>) {
        self.items = items;
        self.state.reconcile(self.items.len(), |i| self.items[i].kind == ListItemKind::Normal);
    }
    pub fn set_active(&mut self, idx: Option<usize>) {
        self.state.active = idx;
    }
    pub fn set_style(&mut self, s: ListStyle) {
        self.style = s;
    }
    pub fn set_accessibility_label(&mut self, label: Option<String>) {
        self.accessibility_label = label;
    }
    pub fn rect(&self) -> Rect {
        self.rect
    }
    pub fn items(&self) -> &[ListItem] {
        &self.items
    }
    pub fn hovered_index(&self) -> Option<usize> {
        self.state.hovered()
    }
    pub fn set_hovered_index(&mut self, idx: Option<usize>) {
        self.state.hover = idx.map(RowHit::Row);
    }

    pub fn focused_index(&self) -> Option<usize> {
        self.state.focus
    }

    fn is_selectable(&self, index: usize) -> bool {
        self.items.get(index).is_some_and(|item| item.kind == ListItemKind::Normal)
    }

    /// pinned item 左侧竖线占用的总宽度（0 表示非 pinned 或 Horizontal 模式）
    fn pinned_left_offset(&self, item: &ListItem, dpi: f32) -> f32 {
        if item.pinned && self.policy.orientation() == Orientation::Vertical {
            PIN_BAR_WIDTH_LOGICAL * dpi + PIN_BAR_MARGIN_LOGICAL * dpi
        } else {
            0.0
        }
    }

    fn rows(&self, dpi: f32) -> UniformRows {
        let (padding, extent) = match self.policy.orientation() {
            Orientation::Vertical => (self.style.pad_y_logical, self.style.row_h_logical),
            Orientation::Horizontal => (self.style.pad_x_logical, self.style.item_w_logical),
        };
        UniformRows {
            rect: self.rect,
            orientation: self.policy.orientation(),
            padding: padding * dpi,
            extent: extent * dpi,
            offset: self.scroll_offset,
        }
    }

    pub(crate) fn item_rect(&self, i: usize, dpi: f32) -> Rect {
        self.rows(dpi).bounds(i)
    }

    pub(crate) fn hit_row(&self, px: f32, py: f32, dpi: f32) -> Option<usize> {
        self.rows(dpi).hit(px, py).filter(|&i| self.is_selectable(i))
    }

    /// 检查点击是否在 close button 区域内（仅 hovered 的 closeable item）。
    /// 返回 Some(sorted_index) 表示命中。item_rect 已内含 scroll_offset。
    pub(crate) fn hit_close_btn(&self, px: f32, py: f32, dpi: f32) -> Option<usize> {
        self.close_at(self.state.hovered()?, px, py, dpi)
    }

    fn close_at(&self, i: usize, px: f32, py: f32, dpi: f32) -> Option<usize> {
        if !self.rect.contains(px, py) {
            return None;
        }
        let item = self.items.get(i)?;
        if !item.closeable || item.kind != ListItemKind::Normal {
            return None;
        }
        let pad_x = self.style.pad_x_logical * dpi;
        let btn_size = CLOSE_BTN_SIZE_LOGICAL * dpi;
        let row_rect = self.item_rect(i, dpi);
        // Close button 位于行右侧
        let btn_x = row_rect.x + row_rect.w - pad_x - btn_size;
        let btn_y = row_rect.y + (row_rect.h - btn_size) * 0.5;
        let minimum_hit_target = crate::theme::ControlMetrics::default().minimum_hit_target_logical;
        let hit_pad = ((minimum_hit_target - CLOSE_BTN_SIZE_LOGICAL) * 0.5).max(0.0) * dpi;
        let btn_rect = Rect::new(
            btn_x - hit_pad,
            btn_y - hit_pad,
            btn_size + hit_pad * 2.0,
            btn_size + hit_pad * 2.0,
        );
        if !row_rect.contains(px, py) {
            return None;
        }
        if btn_rect.contains(px, py) { Some(i) } else { None }
    }
}

fn faded(mut color: [f32; 4], alpha: f32) -> [f32; 4] {
    color[3] *= alpha;
    color
}

impl ListWidget {
    fn paint_row(&self, ctx: &mut PaintCtx, i: usize, r: Rect) {
        let item = &self.items[i];
        let dpi = ctx.dpi;
        let pad = self.style.pad_x_logical * dpi;
        let alpha = ctx.global_alpha;
        let metrics = ctx.theme.control_metrics();
        if item.kind == ListItemKind::Separator {
            let t = dpi.max(1.0);
            let separator = match self.policy.orientation() {
                Orientation::Vertical => {
                    Rect::new(r.x + pad, r.y + (r.h - t) * 0.5, r.w - 2.0 * pad, t)
                }
                Orientation::Horizontal => {
                    Rect::new(r.x + (r.w - t) * 0.5, r.y + pad, t, r.h - 2.0 * pad)
                }
            };
            ctx.list.fill(separator, faded(self.style.separator, alpha));
            return;
        }
        let active = item.is_active || self.state.active == Some(i);
        let focused = self.state.focused && self.state.focus == Some(i);
        let hovered = self.state.hovered() == Some(i) || focused;
        let style = &self.style;
        let (fg, bg) = match (active, hovered) {
            (true, _) => (style.item_active_fg, Some(style.item_active_bg)),
            (_, true) => (style.item_hover_fg, Some(style.item_hover_bg)),
            _ => (style.item_fg, None),
        };
        if item.kind == ListItemKind::Normal {
            if let Some(color) = bg {
                ctx.list.fill_menu_hover(r, faded(color, alpha), dpi);
            }
            if focused {
                let radius = metrics.compact_corner_radius_logical * dpi;
                ctx.list.stroke_rounded(
                    r,
                    ctx.theme.application_theme().focus_ring,
                    radius,
                    metrics.focus_ring_width_logical * dpi,
                );
            }
        }
        if item.pinned {
            let width = PIN_BAR_WIDTH_LOGICAL * dpi;
            let inset = metrics.content_spacing_logical * dpi;
            let bar = match self.policy.orientation() {
                Orientation::Vertical => {
                    Rect::new(r.x + pad, r.y + inset, width, r.h - 2.0 * inset)
                }
                Orientation::Horizontal => {
                    Rect::new(r.x + inset, r.y + pad, r.w - 2.0 * inset, width)
                }
            };
            ctx.list.fill_rounded(bar, faded(style.item_accent, alpha), width * 0.5);
        }
        self.paint_label(ctx, i, r, faded(fg, alpha), active, hovered);
    }

    fn paint_label(
        &self,
        ctx: &mut PaintCtx,
        i: usize,
        r: Rect,
        fg: [f32; 4],
        active: bool,
        hovered: bool,
    ) {
        let item = &self.items[i];
        let dpi = ctx.dpi;
        let size = self.style.font_size_logical * dpi;
        let pad = self.style.pad_x_logical * dpi;
        let mut x = r.x + pad + self.pinned_left_offset(item, dpi);
        if let Some(icon) = &item.icon {
            crate::widgets::icon::draw_icon(ctx.list, icon, x, r.y + (r.h - size) * 0.5, size, fg);
            x += size + ctx.theme.control_metrics().compact_spacing_logical * dpi;
        }
        let Some(shaper) = &mut ctx.shaper else {
            return;
        };
        let baseline = r.y + r.h * 0.5 + size * 0.35;
        let label = i
            .checked_sub(self.first_measured)
            .and_then(|slot| self.labels.get(slot))
            .filter(|text| !text.is_empty())
            .unwrap_or(&item.label);
        if active {
            shaper.set_font_weight(shaping::Weight::MEDIUM);
        }
        let width = ctx.list.text_shaped(x, baseline, size, fg, label, shaper);
        if active {
            shaper.set_font_weight(shaping::Weight::NORMAL);
        }
        if item.indicator == ListItemIndicator::Dot {
            let color = faded(self.style.indicator_color, ctx.global_alpha);
            let star_y = baseline + size * 0.22;
            ctx.list.text_shaped(x + width + 2.0 * dpi, star_y, size, color, "*", shaper);
        }
        let right = r.right() - pad;
        if let Some(extra) = &item.extra_label {
            let left = right - EXTRA_LABEL_WIDTH_LOGICAL * dpi;
            ctx.list.text_shaped(left, baseline, size, fg, extra, shaper);
        }
        if item.closeable && hovered {
            let theme = ctx.theme.application_theme();
            let color = if self.state.hover == Some(RowHit::Close(i)) {
                theme.text_primary
            } else {
                theme.text_secondary
            };
            let center = right - CLOSE_BTN_SIZE_LOGICAL * dpi * 0.5;
            ctx.list.text_shaped(
                center,
                baseline,
                size,
                faded(color, ctx.global_alpha),
                "x",
                shaper,
            );
        }
    }
}

impl Widget for ListWidget {
    fn set_rect(&mut self, rect: Rect, ctx: &mut LayoutCtx) {
        self.rect = rect;
        let dpi = ctx.dpi;
        self.dpi = dpi;
        let font_size = self.style.font_size_logical * dpi;
        let visible = self.rows(dpi).visible(self.items.len());
        self.first_measured = visible.start;
        self.labels.clear();
        for i in visible {
            let item = &self.items[i];
            if item.kind == ListItemKind::Separator {
                self.labels.push(String::new());
                continue;
            }
            let mut available = self.item_rect(i, dpi).w
                - self.style.pad_x_logical * dpi * 2.0
                - self.pinned_left_offset(item, dpi);
            if matches!(item.indicator, ListItemIndicator::Dot) {
                available -= (font_size * 0.18).max(2.0) * 2.0 + 4.0 * dpi;
            }
            if item.icon.is_some() {
                available -= font_size + 4.0 * dpi;
            }
            if item.closeable {
                available -= (CLOSE_BTN_SIZE_LOGICAL + CLOSE_BTN_LABEL_GAP_LOGICAL) * dpi;
            }
            let label =
                truncate_title_precise(&item.label, available.max(0.0), font_size, ctx.measure);
            self.labels.push(label);
        }
    }

    fn paint(&self, ctx: &mut PaintCtx) {
        if self.rect.w <= 0.0 || self.rect.h <= 0.0 {
            return;
        }

        if self.style.bg[3] > 0.0 {
            ctx.list.fill(self.rect, faded(self.style.bg, ctx.global_alpha));
        }
        ctx.list.push_clip(self.rect);
        let rows = self.rows(ctx.dpi);
        for i in rows.visible(self.items.len()) {
            self.paint_row(ctx, i, rows.bounds(i));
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
        if self.state.focused
            && let Some(active) = self.state.active.filter(|&i| self.is_selectable(i))
        {
            self.state.focus = Some(active);
        }
    }

    fn accessibility_node(&self, ctx: &AccessibilityContext) -> Option<AccessibilityNode> {
        let mut root = self
            .state
            .accessibility_root(
                ctx,
                self.rect,
                AccessibilityRole::List,
                self.accessibility_label.as_deref().unwrap_or("列表"),
            )?
            .with_focused(self.state.focused && self.state.focus.is_none());
        let root_id = root.id;
        let rows = self.rows(self.dpi);
        for index in rows.intersecting(self.items.len()) {
            let item = &self.items[index];
            if item.kind != ListItemKind::Normal {
                continue;
            }
            let item_rect = rows.bounds(index);
            let selected = item.is_active || self.state.active == Some(index);
            let child = AccessibilityNode::new(
                root_id.child(index as u64 + 1),
                AccessibilityRole::ListItem,
                ctx.screen_bounds(item_rect),
            )
            .with_name(item.label.clone())
            .with_selected(selected)
            .with_focused(self.state.focused && self.state.focus == Some(index))
            .with_action(AccessibilityAction::Focus)
            .with_action(AccessibilityAction::Activate);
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
        if let Some(action) = self.state.focus_action(request) {
            return Some(action);
        }
        let index = (0..self.items.len()).find(|index| {
            root_id.child(*index as u64 + 1) == request.target && self.is_selectable(*index)
        })?;
        match request.action {
            AccessibilityAction::Focus => {
                self.state.focus = Some(index);
                Some(WidgetAction::Control(ControlAction::FocusRequested { id }))
            }
            AccessibilityAction::Activate => Some(WidgetAction::List(ListAction::Selected(index))),
            _ => None,
        }
    }

    fn on_event(&mut self, ev: &Event, ctx: &mut EventCtx) -> Option<WidgetAction> {
        let target = VirtualListCore::target(ev, |x, y| {
            let close_row = match ev {
                Event::MouseUp { button: crate::MouseButton::Left, .. } => {
                    self.pressed_close_index().or(self.state.hovered())
                }
                _ => self.state.hovered(),
            };
            close_row
                .and_then(|index| self.close_at(index, x, y, ctx.dpi))
                .map(RowHit::Close)
                .or_else(|| self.hit_row(x, y, ctx.dpi).map(RowHit::Row))
        });
        let event = VirtualListCore::dispatch(
            &mut self.state,
            self.policy,
            ev,
            ctx,
            target,
            self.items.len(),
            |i| self.items[i].kind == ListItemKind::Normal,
        )?;
        Some(match event {
            ListEvent::Focus(id) => WidgetAction::Control(ControlAction::FocusRequested { id }),
            ListEvent::Select(i) | ListEvent::Activate(i) => {
                WidgetAction::List(ListAction::Selected(i))
            }
            ListEvent::Close(i) => WidgetAction::List(ListAction::CloseRequested(i)),
            ListEvent::Context(index, anchor_px) => {
                WidgetAction::List(ListAction::ContextRequested { index, anchor_px })
            }
            ListEvent::Consumed => WidgetAction::Consumed,
            _ => return None,
        })
    }

    fn is_capturing(&self) -> bool {
        self.state.capturing()
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Theme;
    use crate::core::{DrawCmd, NoopMeasure, TextMeasure};
    use crate::test_support::{
        CharWidthMeasure, ListItemBuilder, WidgetDriver, default_theme, layout_context,
        layout_widget, paint_with_shaper,
    };

    fn style() -> ListStyle {
        ListStyle {
            row_h_logical: 24.0,
            item_w_logical: 120.0,
            pad_x_logical: 8.0,
            pad_y_logical: 4.0,
            font_size_logical: 13.0,
            bg: [0.1, 0.1, 0.1, 1.0],
            item_active_bg: [0.2; 4],
            item_hover_bg: [0.15; 4],
            item_fg: [0.9; 4],
            item_active_fg: [1.0; 4],
            item_hover_fg: [0.95; 4],
            item_accent: [0.5, 0.5, 0.8, 1.0],
            separator: [0.3; 4],
            indicator_color: [1.0, 0.5, 0.0, 1.0],
        }
    }

    fn make_list(items: Vec<ListItem>, rect: Rect) -> ListWidget {
        let theme = default_theme();
        let mut w = ListWidget::new(style(), Orientation::Vertical);
        w.set_items(items);
        layout_widget(&mut w, rect, &theme, 1.0);
        w
    }

    #[test]
    fn standard_list_style_uses_shared_metrics_and_semantic_colors() {
        for theme in [
            crate::theme::Theme::resolve_builtin(
                crate::settings::ThemeMode::Light,
                winit::window::Theme::Light,
            ),
            crate::theme::Theme::resolve_builtin(
                crate::settings::ThemeMode::Dark,
                winit::window::Theme::Dark,
            ),
        ] {
            let metrics = theme.control_metrics();
            let application = theme.application_theme();
            let style = ListStyle::from_theme(&theme);

            assert_eq!(style.row_h_logical, metrics.control_height_logical);
            assert_eq!(style.pad_x_logical, metrics.horizontal_padding_logical);
            assert_eq!(style.font_size_logical, metrics.font_size_logical);
            assert_eq!(style.item_fg, application.text_primary);
            assert_eq!(style.item_hover_bg, application.navigation_hover_surface);
        }
    }

    #[test]
    fn close_icon_uses_semantic_colors_at_two_times_dpi() {
        for theme in [
            crate::theme::Theme::resolve_builtin(
                crate::settings::ThemeMode::Light,
                winit::window::Theme::Light,
            ),
            crate::theme::Theme::resolve_builtin(
                crate::settings::ThemeMode::Dark,
                winit::window::Theme::Dark,
            ),
        ] {
            let application = theme.application_theme();
            assert_eq!(painted_close_icon_color(&theme, false), application.text_secondary);
            assert_eq!(painted_close_icon_color(&theme, true), application.text_primary);
        }
    }

    fn painted_close_icon_color(theme: &Theme, close_hovered: bool) -> [f32; 4] {
        let mut widget = ListWidget::new(ListStyle::from_theme(theme), Orientation::Vertical);
        widget.set_items(vec![item("Document")]);
        widget.state.hover = Some(if close_hovered { RowHit::Close(0) } else { RowHit::Row(0) });

        layout_widget(&mut widget, Rect::new(0.0, 0.0, 440.0, 80.0), theme, 2.0);
        let draw_list = paint_with_shaper(&widget, theme, 2.0);

        draw_list
            .cmds
            .iter()
            .find_map(|command| match command {
                DrawCmd::TextLayout { layout, color, .. } if layout.text == "x" => Some(*color),
                _ => None,
            })
            .expect("hovered closeable row should paint a close icon")
    }

    fn separator() -> ListItem {
        ListItemBuilder::new("").kind(ListItemKind::Separator).build()
    }

    fn item(label: &str) -> ListItem {
        ListItemBuilder::new(label).closeable().build()
    }

    #[test]
    fn accessibility_exposes_list_items_and_selection_action() {
        let id = WidgetId(70);
        let mut widget = ListWidget::new(style(), Orientation::Vertical).with_id(id);
        widget.set_accessibility_label(Some("打开的文档".into()));
        widget.set_items(vec![item("a.rs"), item("b.rs")]);
        widget.set_active(Some(1));
        let theme = default_theme();
        layout_widget(&mut widget, Rect::new(0.0, 0.0, 220.0, 100.0), &theme, 1.0);
        widget.set_keyboard_focus(Some(id));
        let node = widget
            .accessibility_node(&crate::core::AccessibilityContext::new(10.0, 20.0))
            .expect("identified list should expose semantics");

        assert_eq!(node.role, crate::core::AccessibilityRole::List);
        assert_eq!(node.name.as_deref(), Some("打开的文档"));
        assert_eq!(node.children.len(), 2);
        assert_eq!(node.children[0].name.as_deref(), Some("a.rs"));
        assert_eq!(node.children[1].state.selected, Some(true));
        assert!(node.children[1].state.focused);
        assert_eq!(node.children[0].bounds, Rect::new(10.0, 24.0, 220.0, 24.0));
        assert_eq!(
            widget.on_accessibility_action(&crate::core::AccessibilityActionRequest::new(
                node.children[0].id,
                crate::core::AccessibilityAction::Activate,
            )),
            Some(WidgetAction::List(ListAction::Selected(0)))
        );
    }

    fn pinned_item(label: &str) -> ListItem {
        ListItemBuilder::new(label).pinned().build()
    }

    #[test]
    fn paint_emits_bg_plus_text_per_visible_row() {
        let theme = default_theme();
        let w = make_list(
            vec![item("a.rs"), item("b.rs"), item("c.rs")],
            Rect::new(0.0, 0.0, 220.0, 100.0),
        );
        let list = paint_with_shaper(&w, &theme, 1.0);
        // bg + PushClip + 3 text + PopClip = 6
        assert_eq!(list.cmds.len(), 6);
    }

    #[test]
    fn rows_overflowing_rect_are_truncated() {
        // rect 高 60px, pad_y=4, row=24 → 可见行: item0(y=4..28), item1(y=28..52) ✓; item2(y=52..76) ✗
        let theme = default_theme();
        let w = make_list(
            vec![item("a"), item("b"), item("c"), item("d")],
            Rect::new(0.0, 0.0, 220.0, 60.0),
        );
        let list = paint_with_shaper(&w, &theme, 1.0);
        // bg + PushClip + 2 text + PopClip = 5
        assert_eq!(list.cmds.len(), 5);
    }

    #[test]
    fn click_in_row_returns_selected_index() {
        let mut w =
            make_list(vec![item("a"), item("b"), item("c")], Rect::new(0.0, 0.0, 220.0, 100.0));
        let theme = default_theme();
        let mut ctx = EventCtx::new(&theme, 1.0);
        // 第二行：top = 4 + 24 = 28；中线 40
        assert_eq!(
            WidgetDriver::new(&mut w, &mut ctx).mouse_down((100.0, 40.0)),
            Some(WidgetAction::Consumed)
        );
        assert!(w.is_capturing());
        assert_eq!(
            WidgetDriver::new(&mut w, &mut ctx).mouse_up((100.0, 40.0)),
            Some(WidgetAction::List(ListAction::Selected(1)))
        );
        assert!(!w.is_capturing());
    }

    #[test]
    fn releasing_on_another_row_or_outside_cancels_selection() {
        let mut w =
            make_list(vec![item("a"), item("b"), item("c")], Rect::new(0.0, 0.0, 220.0, 100.0));
        let theme = default_theme();
        let mut ctx = EventCtx::new(&theme, 1.0);

        let mut driver = WidgetDriver::new(&mut w, &mut ctx);
        for release_position in [(100.0, 40.0), (300.0, 160.0)] {
            assert_eq!(driver.mouse_down((100.0, 16.0)), Some(WidgetAction::Consumed));
            assert_eq!(driver.mouse_up(release_position), Some(WidgetAction::Consumed));
        }
    }

    #[test]
    fn list_leave_preserves_press_and_cancel_is_idempotent() {
        let mut widget = make_list(vec![item("a"), item("b")], Rect::new(0.0, 0.0, 220.0, 100.0));
        let theme = default_theme();
        let mut ctx = EventCtx::new(&theme, 1.0);

        assert_eq!(
            WidgetDriver::new(&mut widget, &mut ctx).hover((100.0, 16.0)),
            Some(WidgetAction::Consumed)
        );
        assert_eq!(
            WidgetDriver::new(&mut widget, &mut ctx).mouse_down((100.0, 16.0)),
            Some(WidgetAction::Consumed)
        );
        assert_eq!(widget.on_event(&Event::PointerLeave, &mut ctx), Some(WidgetAction::Consumed));
        assert_eq!(widget.hovered_index(), None);
        assert_eq!(widget.state.hover, None);
        assert!(widget.is_capturing());

        assert_eq!(
            widget.on_event(&Event::InteractionCancel, &mut ctx),
            Some(WidgetAction::Consumed)
        );
        assert!(!widget.is_capturing());
        assert_eq!(widget.on_event(&Event::InteractionCancel, &mut ctx), None);
        assert_eq!(WidgetDriver::new(&mut widget, &mut ctx).mouse_up((100.0, 16.0)), None);
    }

    #[test]
    fn close_press_release_emits_only_close_action() {
        let mut w = make_list(vec![item("a")], Rect::new(0.0, 0.0, 220.0, 40.0));
        let theme = default_theme();
        let mut ctx = EventCtx::new(&theme, 1.0);
        let row_rect = w.item_rect(0, 1.0);
        let close_x = row_rect.right() - style().pad_x_logical - CLOSE_BTN_SIZE_LOGICAL * 0.5;
        let close_y = row_rect.y + row_rect.h * 0.5;
        let mut driver = WidgetDriver::new(&mut w, &mut ctx);
        driver.hover((close_x, close_y));
        let (pressed, released) = driver.click((close_x, close_y));

        assert_eq!(pressed, Some(WidgetAction::Consumed));
        assert_eq!(released, Some(WidgetAction::List(ListAction::CloseRequested(0))));
    }

    #[test]
    fn focusable_vertical_list_skips_non_selectable_rows_and_activates_focused_row() {
        let list_id = crate::WidgetId(41);
        let mut w = ListWidget::new(style(), Orientation::Vertical).with_id(list_id);
        w.set_items(vec![
            ListItemBuilder::new("Header").kind(ListItemKind::Header).build(),
            item("a"),
            separator(),
            item("b"),
        ]);
        let theme = default_theme();
        layout_widget(&mut w, Rect::new(0.0, 0.0, 220.0, 120.0), &theme, 1.0);
        let mut focusable_ids = Vec::new();
        w.collect_focusable_ids(&mut focusable_ids);
        assert_eq!(focusable_ids, vec![list_id]);

        let mut ctx = EventCtx::new(&theme, 1.0);
        assert_eq!(
            WidgetDriver::new(&mut w, &mut ctx).press(crate::KeyCode::Down, crate::Modifiers::NONE),
            None
        );
        w.set_keyboard_focus(Some(list_id));
        assert_eq!(w.focused_index(), Some(1));
        assert_eq!(
            WidgetDriver::new(&mut w, &mut ctx).press(crate::KeyCode::Down, crate::Modifiers::NONE),
            Some(WidgetAction::Consumed)
        );
        assert_eq!(w.focused_index(), Some(3));
        assert_eq!(
            WidgetDriver::new(&mut w, &mut ctx)
                .press(crate::KeyCode::Enter, crate::Modifiers::NONE),
            Some(WidgetAction::List(ListAction::Selected(3)))
        );
        assert_eq!(
            WidgetDriver::new(&mut w, &mut ctx)
                .press(crate::KeyCode::Char(' '), crate::Modifiers::NONE),
            Some(WidgetAction::List(ListAction::Selected(3)))
        );
    }

    #[test]
    fn horizontal_list_uses_left_right_and_home_end() {
        let list_id = crate::WidgetId(42);
        let mut w = ListWidget::new(style(), Orientation::Horizontal).with_id(list_id);
        w.set_items(vec![item("a"), item("b"), item("c")]);
        w.set_keyboard_focus(Some(list_id));
        let theme = default_theme();
        let mut ctx = EventCtx::new(&theme, 1.0);

        assert_eq!(w.focused_index(), Some(0));
        assert_eq!(
            WidgetDriver::new(&mut w, &mut ctx)
                .press(crate::KeyCode::Right, crate::Modifiers::NONE),
            Some(WidgetAction::Consumed)
        );
        assert_eq!(w.focused_index(), Some(1));
        let _ =
            WidgetDriver::new(&mut w, &mut ctx).press(crate::KeyCode::End, crate::Modifiers::NONE);
        assert_eq!(w.focused_index(), Some(2));
        let _ =
            WidgetDriver::new(&mut w, &mut ctx).press(crate::KeyCode::Home, crate::Modifiers::NONE);
        assert_eq!(w.focused_index(), Some(0));
        let _ =
            WidgetDriver::new(&mut w, &mut ctx).press(crate::KeyCode::Left, crate::Modifiers::NONE);
        assert_eq!(w.focused_index(), Some(0));
    }

    #[test]
    fn focused_row_is_normalized_when_items_change() {
        let list_id = crate::WidgetId(43);
        let mut w = ListWidget::new(style(), Orientation::Vertical).with_id(list_id);
        w.set_items(vec![item("a"), item("b"), item("c")]);
        w.set_active(Some(1));
        w.set_keyboard_focus(Some(list_id));
        assert_eq!(w.focused_index(), Some(1));

        w.set_items(vec![
            item("replacement"),
            ListItem { kind: ListItemKind::Header, ..ListItem::default() },
        ]);

        assert_eq!(w.focused_index(), Some(0));
    }

    #[test]
    fn pointer_press_on_focusable_list_requests_focus_and_keeps_release_selection() {
        let list_id = crate::WidgetId(44);
        let mut w = ListWidget::new(style(), Orientation::Vertical).with_id(list_id);
        w.set_items(vec![item("a")]);
        let theme = default_theme();
        layout_widget(&mut w, Rect::new(0.0, 0.0, 220.0, 40.0), &theme, 1.0);
        let mut ctx = EventCtx::new(&theme, 1.0);

        assert_eq!(
            WidgetDriver::new(&mut w, &mut ctx).mouse_down((100.0, 16.0)),
            Some(WidgetAction::Control(crate::core::widget::ControlAction::FocusRequested {
                id: list_id,
            }))
        );
        w.set_keyboard_focus(Some(list_id));
        assert_eq!(
            WidgetDriver::new(&mut w, &mut ctx).mouse_up((100.0, 16.0)),
            Some(WidgetAction::List(ListAction::Selected(0)))
        );
    }

    macro_rules! rows {
        ($($name:ident: $case:expr),+ $(,)?) => {
            $(#[test] fn $name() { $case; })+
        };
    }

    fn dirty(label: &str) -> ListItem {
        ListItemBuilder::new(label).indicator(ListItemIndicator::Dot).closeable().build()
    }

    fn header() -> ListItem {
        ListItemBuilder::new("Section").kind(ListItemKind::Header).build()
    }

    fn misses_row(items: Vec<ListItem>, y: f32) {
        let list = make_list(items, Rect::new(0.0, 0.0, 220.0, 100.0));
        assert_eq!(list.hit_row(100.0, y, 1.0), None);
    }

    fn ignores_click(items: Vec<ListItem>, y: f32) {
        let mut list = make_list(items, Rect::new(0.0, 0.0, 220.0, 100.0));
        let theme = default_theme();
        let mut ctx = EventCtx::new(&theme, 1.0);
        assert!(WidgetDriver::new(&mut list, &mut ctx).mouse_down((100.0, y)).is_none());
    }

    fn full_width(items: Vec<ListItem>, index: usize, height: f32) {
        let list = make_list(items, Rect::new(0.0, 0.0, 300.0, height));
        assert_eq!(list.item_rect(index, 1.0).w, 300.0);
    }

    fn one_row(item: ListItem) -> ListWidget {
        make_list(vec![item], Rect::new(0.0, 0.0, 220.0, 40.0))
    }

    fn painted_labels(draw: &crate::DrawList) -> Vec<&str> {
        draw.cmds
            .iter()
            .filter_map(|cmd| match cmd {
                DrawCmd::TextLayout { layout, .. } => Some(layout.text.as_str()),
                _ => None,
            })
            .collect()
    }

    rows! {
        click_on_separator_returns_none: ignores_click(vec![item("a.rs"),separator(),item("b.rs")],40.0),
        click_on_header_returns_none: ignores_click(vec![header(),item("a.rs")],16.0),
        hit_row_returns_none_for_separator: misses_row(vec![item("a.rs"),separator(),item("b.rs")],40.0),
        hit_row_returns_none_for_header: misses_row(vec![header(),item("a.rs")],16.0),
        separator_item_rect_spans_full_width: full_width(vec![item("a"),separator()],1,80.0),
        indicator_dot_item_rect_spans_full_width: full_width(vec![dirty("main.rs")],0,40.0),
        pinned_item_rect_spans_full_width: full_width(vec![pinned_item("main.rs")],0,40.0),
        indicator_dot_hit_center_returns_index: assert_eq!(one_row(dirty("x")).hit_row(110.0,16.0,1.0),Some(0)),
        pinned_item_hit_center_returns_index: assert_eq!(one_row(pinned_item("main.rs")).hit_row(110.0,16.0,1.0),Some(0)),
        active_item_gets_active_bg: {
            let mut list = make_list(vec![item("a.rs"), item("b.rs"), item("c.rs")], Rect::new(0.0,0.0,220.0,100.0));
            list.set_active(Some(1));
            assert_eq!(paint_with_shaper(&list, &default_theme(), 1.0).cmds.len(), 7);
        },
        separator_item_does_not_emit_text: {
            let list = make_list(vec![item("before"), separator(), item("after")], Rect::new(0.0,0.0,220.0,100.0));
            assert_eq!(painted_labels(&paint_with_shaper(&list, &default_theme(), 1.0)), ["before", "after"]);
        },
        indicator_dot_emits_asterisk_after_label: {
            let draw = paint_with_shaper(&one_row(dirty("x")), &default_theme(), 1.0);
            assert_eq!(painted_labels(&draw), ["x", "*"]);
        },
        pinned_item_has_accent_bar: {
            let draw = paint_with_shaper(&one_row(pinned_item("main.rs")), &default_theme(), 1.0);
            assert!(draw.cmds.iter().any(|c| matches!(c, DrawCmd::FillRect { radius, .. } if *radius > 0.0)));
        },
    }

    #[test]
    fn pinned_bar_position_changes_with_pad_x() {
        let theme = default_theme();

        let s1 = ListStyle { pad_x_logical: 4.0, ..style() };
        let mut w1 = ListWidget::new(s1, Orientation::Vertical);
        w1.set_items(vec![pinned_item("x.rs")]);
        layout_widget(&mut w1, Rect::new(0.0, 0.0, 220.0, 40.0), &theme, 1.0);
        let list1 = paint_with_shaper(&w1, &theme, 1.0);
        let bar1 = list1
            .cmds
            .iter()
            .find(|c| matches!(c, DrawCmd::FillRect { radius, .. } if *radius > 0.0))
            .unwrap();

        let s2 = ListStyle { pad_x_logical: 20.0, ..style() };
        let mut w2 = ListWidget::new(s2, Orientation::Vertical);
        w2.set_items(vec![pinned_item("x.rs")]);
        layout_widget(&mut w2, Rect::new(0.0, 0.0, 220.0, 40.0), &theme, 1.0);
        let list2 = paint_with_shaper(&w2, &theme, 1.0);
        let bar2 = list2
            .cmds
            .iter()
            .find(|c| matches!(c, DrawCmd::FillRect { radius, .. } if *radius > 0.0))
            .unwrap();

        // Both bars should be at their respective pad_x positions, so they differ
        match (bar1, bar2) {
            (DrawCmd::FillRect { rect: r1, .. }, DrawCmd::FillRect { rect: r2, .. }) => {
                assert!(
                    r2.x > r1.x,
                    "Bar with larger pad_x should be further right: pad4={} pad20={}",
                    r1.x,
                    r2.x
                );
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn pinned_item_label_starts_after_bar() {
        let theme = default_theme();
        let mut w = ListWidget::new(style(), Orientation::Vertical);
        w.set_items(vec![pinned_item("main.rs")]);
        layout_widget(&mut w, Rect::new(0.0, 0.0, 220.0, 40.0), &theme, 1.0);

        let list = paint_with_shaper(&w, &theme, 1.0);

        let bar = list
            .cmds
            .iter()
            .find(|c| matches!(c, DrawCmd::FillRect { radius, .. } if *radius > 0.0))
            .unwrap();
        let text = list.cmds.iter().find(|c| matches!(c, DrawCmd::TextLayout { .. })).unwrap();

        let bar_x = match bar {
            DrawCmd::FillRect { rect, .. } => rect.x,
            _ => unreachable!(),
        };
        let text_x = match text {
            DrawCmd::TextLayout { x, .. } => *x,
            _ => unreachable!(),
        };

        assert!(
            text_x > bar_x,
            "Label text ({}) should start after the pin bar ({})",
            text_x,
            bar_x
        );
    }

    fn truncated(row: ListItem, hovered: bool) -> String {
        let theme = default_theme();
        let mut list = ListWidget::new(style(), Orientation::Vertical);
        let original = row.label.clone();
        list.set_items(vec![row]);
        list.set_rect(
            Rect::new(0.0, 0.0, 120.0, 40.0),
            &mut layout_context(&theme, &mut CharWidthMeasure, 1.0),
        );
        list.set_hovered_index(hovered.then_some(0));
        let draw = paint_with_shaper(&list, &theme, 1.0);
        let label = painted_labels(&draw)
            .into_iter()
            .find(|s| !matches!(*s, "x" | "*"))
            .expect("file label");
        assert!(label.contains('…') || label.len() < original.len(), "{label}");
        label.into()
    }

    fn close_hits(items: Vec<ListItem>, checks: &[(Option<usize>, usize, Option<usize>)]) {
        let height = if items.len() == 1 { 40.0 } else { 100.0 };
        let mut list = make_list(items, Rect::new(0.0, 0.0, 220.0, height));
        for &(hovered, index, expected) in checks {
            list.set_hovered_index(hovered);
            let row = list.item_rect(index, 1.0);
            let x = row.right() - style().pad_x_logical - CLOSE_BTN_SIZE_LOGICAL * 0.5;
            assert_eq!(list.hit_close_btn(x, row.y + row.h * 0.5, 1.0), expected);
        }
    }

    const FILENAME: &str = "abcdefghijklmnop.rs";
    rows! {
        long_label_is_truncated_with_ellipsis: truncated(pinned_item("very_long_filename_that_exceeds_width.rs"), false),
        truncation_considers_close_button_space: truncated(item(FILENAME), false),
        hover_truncation_same_as_nonhover_for_nonpinned: {
            let label = truncated(item(FILENAME), false);
            assert_eq!(label, truncated(item(FILENAME), true));
            assert!(label.contains('…'));
        },
        pinned_item_close_button_not_shown: close_hits(vec![pinned_item("pinned.rs")], &[(Some(0), 0, None)]),
        nonpinned_item_close_button_shown_on_hover: close_hits(vec![item("file.rs")], &[(Some(0), 0, Some(0))]),
        nonpinned_item_close_button_not_shown_without_hover: close_hits(vec![item("file.rs")], &[(None, 0, None)]),
        all_pinned_items_no_close_button: close_hits(vec![pinned_item("a.rs"), pinned_item("b.rs")], &[(Some(0), 0, None)]),
        mixed_pinned_close_btn_only_on_unpinned:
            close_hits(vec![pinned_item("pinned.rs"), item("normal.rs")], &[(Some(0), 0, None), (Some(1), 1, Some(1))]),
    }

    #[test]
    fn pinned_dirty_dot_not_covered_by_filename() {
        let theme = default_theme();
        let mut m = NoopMeasure;
        let mut layout = layout_context(&theme, &mut m, 1.0);
        let mut w = ListWidget::new(style(), Orientation::Vertical);
        w.set_items(vec![
            ListItemBuilder::new("main.rs").indicator(ListItemIndicator::Dot).pinned().build(),
        ]);
        w.set_rect(Rect::new(0.0, 0.0, 220.0, 100.0), &mut layout);

        let list = paint_with_shaper(&w, &theme, 1.0);

        // Find label text and dot text commands
        let text_cmds: Vec<(f32, &str)> = list
            .cmds
            .iter()
            .filter_map(|c| match c {
                DrawCmd::TextLayout { x, layout, .. } => Some((*x, layout.text.as_str())),
                _ => None,
            })
            .collect();
        let label_cmd = text_cmds.iter().find(|(_, s)| *s == "main.rs").expect("label");
        let dot_cmd = text_cmds.iter().find(|(_, s)| *s == "*").expect("dot");

        // Dot must be to the right of the label start
        assert!(
            dot_cmd.0 > label_cmd.0,
            "Dot x ({}) should be > label x ({})",
            dot_cmd.0,
            label_cmd.0
        );

        // Dot must be outside the label text area: label_x + some_min_offset < dot_x
        // With left_offset = (2+6)*1 = 8, label starts at pad_x(8) + 8 = 16
        // Dot should be at 16 + label_w + 2, well past the label
        let pad_x = 8.0f32; // style pad_x_logical * dpi
        let left_offset = (2.0 + 6.0) * 1.0; // PIN_BAR_WIDTH + PIN_BAR_MARGIN
        let label_start = pad_x + left_offset;
        assert!(
            dot_cmd.0 >= label_start + 1.0,
            "Dot x ({}) should be past pinned label start ({})",
            dot_cmd.0,
            label_start
        );
    }

    fn horizontal(items: Vec<ListItem>) -> ListWidget {
        let mut list = ListWidget::new(style(), Orientation::Horizontal);
        list.set_items(items);
        layout_widget(&mut list, Rect::new(0.0, 0.0, 400.0, 28.0), &default_theme(), 1.0);
        list
    }

    rows! {
        horizontal_item_rects_layout_left_to_right: {
            let list = horizontal(vec![item("a"), item("b"), item("c")]);
            for (index, x) in [8.0, 128.0, 248.0].into_iter().enumerate() {
                assert_eq!(list.item_rect(index, 1.0), Rect::new(x, 0.0, 120.0, 28.0));
            }
        },
        horizontal_hit_row: {
            let list = horizontal(vec![item("a"), item("b")]);
            assert_eq!(list.hit_row(68.0, 14.0, 1.0), Some(0));
            assert_eq!(list.hit_row(188.0, 14.0, 1.0), Some(1));
        },
        horizontal_pinned_item_has_no_left_offset: {
            let list = horizontal(vec![pinned_item("pinned.rs")]);
            assert_eq!(list.pinned_left_offset(&list.items()[0], 1.0), 0.0);
        },
    }

    #[test]
    fn hit_close_btn_clipped_by_row_rect() {
        let theme = default_theme();
        let mut w = ListWidget::new(style(), Orientation::Vertical);
        w.set_items(vec![item("file.rs")]);
        layout_widget(&mut w, Rect::new(0.0, 0.0, 220.0, 40.0), &theme, 1.0);
        w.set_hovered_index(Some(0));

        let dpi = 1.0f32;
        let row_rect = w.item_rect(0, dpi);
        let pad_x = 8.0f32;
        let btn_size = 12.0f32;
        let hit_pad = 6.0f32;

        // btn_rect extends beyond row_rect top/bottom by hit_pad
        // But row_rect.contains should clip it
        let btn_center_x = row_rect.x + row_rect.w - pad_x - btn_size + hit_pad;

        // Just above row_rect — in btn_rect hit_pad zone but outside row_rect
        let above_y = row_rect.y - hit_pad * 0.5;
        assert_eq!(
            w.hit_close_btn(btn_center_x, above_y, dpi),
            None,
            "Click above row_rect should be clipped even if in btn hit_pad zone"
        );

        // Just below row_rect
        let below_y = row_rect.y + row_rect.h + hit_pad * 0.5;
        assert_eq!(
            w.hit_close_btn(btn_center_x, below_y, dpi),
            None,
            "Click below row_rect should be clipped even if in btn hit_pad zone"
        );

        // Inside row_rect at btn center — should hit
        let inside_y = row_rect.y + row_rect.h * 0.5;
        assert_eq!(
            w.hit_close_btn(btn_center_x, inside_y, dpi),
            Some(0),
            "Click at btn center inside row_rect should hit"
        );
    }

    #[test]
    fn horizontal_viewport_measures_and_paints_only_visible_columns() {
        #[derive(Default)]
        struct Counter(usize);
        impl TextMeasure for Counter {
            fn measure(&mut self, text: &str, _: f32) -> f32 {
                self.0 += 1;
                text.len() as f32
            }
        }
        let theme = default_theme();
        let mut list = ListWidget::new(style(), Orientation::Horizontal);
        list.set_items((0..10_000).map(|i| item(&i.to_string())).collect());
        let mut measure = Counter::default();
        list.set_scroll_offset(120.0 * 100.0);
        list.set_rect(
            Rect::new(0.0, 0.0, 368.0, 28.0),
            &mut layout_context(&theme, &mut measure, 1.0),
        );
        assert!(measure.0 < 20, "measured {} strings", measure.0);
        let draw = paint_with_shaper(&list, &theme, 1.0);
        let labels = painted_labels(&draw);
        assert_eq!(labels, ["100", "101", "102"]);
        assert_eq!(list.hit_row(128.0, 10.0, 1.0), Some(101));
    }
}
