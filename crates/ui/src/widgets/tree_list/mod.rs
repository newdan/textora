//! 与产品领域无关的分层树列表。

mod layout;

use std::any::Any;
use std::collections::HashSet;

use crate::core::virtual_list::{
    ListEvent, RowHit, SelectionPolicy, VirtualListCore, VirtualListState, action_node,
};
use crate::core::widget::{ControlAction, TextPayload, WidgetId};
use crate::core::{
    AccessibilityAction, AccessibilityActionRequest, AccessibilityContext, AccessibilityId,
    AccessibilityNode, AccessibilityRole, Dock, DrawCmd, Event, EventCtx, KeyCode, LayoutCtx,
    MouseButton, PaintCtx, Rect, Widget, WidgetAction,
};
use crate::widgets::icon::draw_icon;
use crate::widgets::text_box::{TextBox, TextBoxChrome};
use crate::widgets::tooltip::TooltipHint;

use self::layout::{TreeGeometry, TreeListLayout, TreeRowLayout};

const TREE_LIST_EDITOR_WIDGET_ID_SALT: u64 = 0x7472_6565_6564_6974;

/// 仅在单帧 UI 输入中有效的树行键。
///
/// 产品层负责将此键映射到自己的领域动作；键不承载路径或领域 ID 语义。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TreeRowKey(pub u64);

/// 仅在单帧 UI 输入中有效的树行动作键。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TreeRowActionKey(pub u64);

/// 与产品领域无关的树行尾动作。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeRowActionInput {
    pub key: TreeRowActionKey,
    pub icon: String,
    pub tooltip: String,
    pub accessibility_label: String,
    pub enabled: bool,
}

impl TreeRowActionInput {
    pub fn enabled(key: u64, icon: impl Into<String>, label: impl Into<String>) -> Self {
        let label = label.into();
        Self {
            key: TreeRowActionKey(key),
            icon: icon.into(),
            tooltip: label.clone(),
            accessibility_label: label,
            enabled: true,
        }
    }
}

/// 树行的可展开状态。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TreeRowExpansion {
    #[default]
    Leaf,
    Collapsed,
    Expanded,
}

pub use crate::core::virtual_list::RowSelection as TreeRowSelection;

/// 一行树列表的纯展示输入。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeRowInput {
    pub key: TreeRowKey,
    pub label: String,
    pub icon: Option<String>,
    pub depth: usize,
    pub expansion: TreeRowExpansion,
    pub selection: TreeRowSelection,
    pub badge: Option<u32>,
    pub tooltip: Option<String>,
    pub trailing_actions: Vec<TreeRowActionInput>,
}

/// 插在父节点第一行子节点位置的单个行内编辑器。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeRowEditorInput {
    pub key: TreeRowKey,
    pub parent_key: TreeRowKey,
    pub depth: usize,
    pub value: String,
    pub placeholder: String,
}

/// 树列表的每帧输入。滚动和选择均由产品层独立持有。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TreeListInput {
    pub rows: Vec<TreeRowInput>,
    pub editor: Option<TreeRowEditorInput>,
    pub scroll_offset_px: f32,
}

/// 树列表向调用方返回的通用 UI 动作。
#[derive(Clone, Debug, PartialEq)]
pub enum TreeListAction {
    Selected(TreeRowKey),
    ExpansionToggled(TreeRowKey),
    ScrollOffsetChanged(f32),
    HoverChanged(Option<TreeRowKey>),
    TrailingActionActivated { row_key: TreeRowKey, action_key: TreeRowActionKey },
    EditorTextChanged { key: TreeRowKey, value: String },
    EditorCommitRequested { key: TreeRowKey, value: String },
    EditorCancelled { key: TreeRowKey },
}

/// 分层树列表组件。
pub struct TreeListWidget {
    state: VirtualListState,
    input: TreeListInput,
    geometry: TreeGeometry,
    section_starts: HashSet<TreeRowKey>,
    hovered_action: Option<(TreeRowKey, TreeRowActionKey)>,
    pressed_action: Option<(TreeRowKey, TreeRowActionKey)>,
    inline_editor: TextBox,
    accessibility_label: Option<String>,
}

impl Default for TreeListWidget {
    fn default() -> Self {
        Self::new()
    }
}

impl TreeListWidget {
    pub fn new() -> Self {
        Self {
            state: VirtualListState::default(),
            input: TreeListInput::default(),
            geometry: TreeGeometry::default(),
            section_starts: HashSet::new(),
            hovered_action: None,
            pressed_action: None,
            inline_editor: Self::inline_editor(WidgetId(TREE_LIST_EDITOR_WIDGET_ID_SALT)),
            accessibility_label: None,
        }
    }

    pub fn with_id(mut self, id: WidgetId) -> Self {
        self.state.id = Some(id);
        self.inline_editor = Self::inline_editor(WidgetId(id.0 ^ TREE_LIST_EDITOR_WIDGET_ID_SALT));
        self
    }

    fn inline_editor(id: WidgetId) -> TextBox {
        let mut editor = TextBox::with_id(id);
        editor.set_chrome(TextBoxChrome::Seamless);
        editor.set_accessibility_label(Some("新目录名称".to_owned()));
        editor.set_font_size_logical(layout::TREE_ROW_FONT_SIZE_LOGICAL);
        editor
    }

    pub fn set_accessibility_label(&mut self, label: Option<String>) {
        self.accessibility_label = label;
    }

    /// 在指定行之前加入 12 逻辑像素的分组间距。
    pub fn set_section_starts(&mut self, section_starts: Vec<TreeRowKey>) {
        self.section_starts = section_starts.into_iter().collect();
        self.refresh_rows();
    }

    /// 覆盖当前帧展示输入，并丢弃已不存在行的悬停状态。
    pub fn set_input(&mut self, mut input: TreeListInput) {
        debug_assert!(
            input.editor.as_ref().is_none_or(|editor| {
                input.rows.iter().all(|row| row.key != editor.key)
                    && input.rows.iter().any(|row| row.key == editor.parent_key)
            }),
            "tree editor key must be unique and its parent must exist"
        );
        self.state.sync_keyed_rows(
            &self.input.rows,
            &mut input.rows,
            |row| row.key,
            |row| &mut row.selection,
        );
        let action_enabled = |(row_key, action_key)| {
            let row = input.rows.iter().find(|row| row.key == row_key)?;
            row.trailing_actions
                .iter()
                .find(|action| action.key == action_key)
                .map(|action| action.enabled)
        };
        self.hovered_action = self.hovered_action.filter(|key| action_enabled(*key).is_some());
        self.pressed_action = self.pressed_action.filter(|key| action_enabled(*key) == Some(true));
        if let Some(editor) = &input.editor {
            if self.inline_editor.text() != editor.value {
                self.inline_editor.set_text(&editor.value);
            }
            self.inline_editor.set_placeholder(&editor.placeholder);
        }
        self.inline_editor.set_focus(self.state.focused && input.editor.is_some());
        self.input = input;
        self.refresh_rows();
    }

    pub fn input(&self) -> &TreeListInput {
        &self.input
    }

    /// 按需生成所有行的屏幕坐标快照，绘制与命中只访问可见行。
    pub fn layout(&self) -> &TreeListLayout {
        self.geometry.full(&self.input.rows)
    }

    pub fn hovered_key(&self) -> Option<TreeRowKey> {
        self.state.hovered().map(|index| self.input.rows[index].key)
    }

    pub fn selected_key(&self) -> Option<TreeRowKey> {
        self.state.active.map(|index| self.input.rows[index].key)
    }

    pub fn hovered_action(&self) -> Option<(TreeRowKey, TreeRowActionKey)> {
        self.hovered_action
    }

    pub fn ime_cursor_rect(&self) -> Option<Rect> {
        self.input.editor.as_ref()?;
        let bounds = self.editor_bounds();
        let caret = self.inline_editor.ime_cursor_rect();
        Some(Rect { x: bounds.x + caret.x, y: bounds.y + caret.y, ..caret })
    }

    fn editor_bounds(&self) -> Rect {
        self.geometry.editor.as_ref().map_or(Rect::ZERO, |editor| editor.text_box_rect)
    }

    pub fn set_editor_blink(&mut self, visible: bool) {
        self.inline_editor.set_blink(visible);
    }

    pub fn next_editor_cursor_blink_at(&self) -> Option<std::time::Instant> {
        self.input.editor.as_ref()?;
        self.inline_editor.next_cursor_blink_at()
    }

    pub fn advance_editor_cursor_blink(&mut self, now: std::time::Instant) -> bool {
        self.input.editor.is_some() && self.inline_editor.advance_cursor_blink(now)
    }

    fn row_at(&self, px: f32, py: f32) -> Option<usize> {
        self.geometry.row_at(px, py)
    }

    fn visible_rows(&self) -> impl Iterator<Item = (&TreeRowInput, &TreeRowLayout)> {
        self.geometry
            .viewport
            .visible_range
            .clone()
            .map(|i| (&self.input.rows[i], self.geometry.row(i)))
    }

    fn trailing_action(
        &self,
        index: usize,
        px: f32,
        py: f32,
    ) -> Option<(&TreeRowActionInput, &Rect)> {
        self.input.rows[index]
            .trailing_actions
            .iter()
            .zip(&self.geometry.row(index).action_rects)
            .find(|(_, rect)| rect.contains(px, py))
    }

    fn select_row(&mut self, index: usize) -> WidgetAction {
        self.state.select(index, &mut self.input.rows, |row| &mut row.selection);
        WidgetAction::TreeList(TreeListAction::Selected(self.input.rows[index].key))
    }

    fn refresh_rows(&mut self) {
        if self.geometry.dpi > 0.0 {
            self.geometry.measure(&self.input, &self.section_starts, self.geometry.dpi);
            self.project(self.geometry.viewport.viewport_rect);
        }
    }

    fn project(&mut self, rect: Rect) {
        self.geometry.scroll(&self.input, rect);
        self.input.scroll_offset_px = self.geometry.viewport.offset();
        self.state.page_size = self.geometry.viewport.page_size();
    }

    fn scroll_to(&mut self, offset: f32) {
        self.input.scroll_offset_px = offset;
        self.project(self.geometry.viewport.viewport_rect);
    }

    fn list_event(&mut self, event: &Event, ctx: &mut EventCtx) -> Option<WidgetAction> {
        let (target, expansion, trailing) = VirtualListCore::target(event, |px, py| {
            let index = self.row_at(px, py)?;
            let row = &self.input.rows[index];
            let expansion = (row.expansion != TreeRowExpansion::Leaf
                && self.geometry.row(index).expander_rect.contains(px, py))
            .then_some(row.key);
            let trailing = self
                .trailing_action(index, px, py)
                .map(|(action, _)| ((row.key, action.key), action.enabled));
            Some((Some(RowHit::Row(index)), expansion, trailing))
        })
        .unwrap_or_default();
        let mut redraw = false;
        match *event {
            Event::MouseMove { px, py } => {
                if self.hit(px, py) {
                    ctx.cursor_hint = Some(winit::window::CursorIcon::Pointer);
                }
                let hovered = trailing.map(|(key, _)| key);
                redraw = std::mem::replace(&mut self.hovered_action, hovered) != hovered;
            }
            Event::MouseDown { button: MouseButton::Left, .. } => {
                if let Some((key, enabled)) = trailing {
                    self.pressed_action = enabled.then_some(key);
                    return Some(WidgetAction::Consumed);
                }
                if let Some(key) = expansion {
                    return Some(WidgetAction::TreeList(TreeListAction::ExpansionToggled(key)));
                }
            }
            Event::MouseUp { button: MouseButton::Left, .. } => {
                let (row_key, action_key) = self.pressed_action.take()?;
                return Some(if trailing == Some(((row_key, action_key), true)) {
                    WidgetAction::TreeList(TreeListAction::TrailingActionActivated {
                        row_key,
                        action_key,
                    })
                } else {
                    WidgetAction::Consumed
                });
            }
            Event::PointerLeave | Event::InteractionCancel => {
                redraw =
                    self.hovered_action.take().is_some() | self.pressed_action.take().is_some();
            }
            Event::Wheel { px, py, .. } if !self.hit(px, py) => return None,
            Event::KeyDown(key @ (KeyCode::Left | KeyCode::Right), _) => {
                let row = &self.input.rows[self.state.active?];
                return matches!(
                    (key, row.expansion),
                    (KeyCode::Left, TreeRowExpansion::Expanded)
                        | (KeyCode::Right, TreeRowExpansion::Collapsed)
                )
                .then_some(WidgetAction::TreeList(TreeListAction::ExpansionToggled(row.key)));
            }
            _ => {}
        }
        let action = VirtualListCore::dispatch(
            &mut self.state,
            SelectionPolicy::Immediate,
            event,
            ctx,
            target,
            self.input.rows.len(),
            |_| true,
        );
        match action {
            Some(ListEvent::Select(index)) => {
                if matches!(event, Event::KeyDown(..))
                    && let Some(offset) = self.geometry.revealed(index)
                {
                    self.scroll_to(offset);
                }
                Some(self.select_row(index))
            }
            Some(ListEvent::Hover(_)) => {
                Some(WidgetAction::TreeList(TreeListAction::HoverChanged(self.hovered_key())))
            }
            Some(ListEvent::Scroll(delta)) => {
                let offset =
                    self.geometry.viewport.scrolled_from(self.input.scroll_offset_px, delta)?;
                self.scroll_to(offset);
                Some(WidgetAction::TreeList(TreeListAction::ScrollOffsetChanged(offset)))
            }
            _ => redraw.then_some(WidgetAction::Consumed),
        }
    }

    fn translate_editor_action(&mut self, action: WidgetAction) -> Option<WidgetAction> {
        use ControlAction::{FocusRequested, TextCommitted, TextEdited};
        let key = self.input.editor.as_ref()?.key;
        let editor_id = self.inline_editor.id();
        let action = match action {
            WidgetAction::Control(TextEdited { id, value: TextPayload::Plain(value) })
                if Some(id) == editor_id =>
            {
                TreeListAction::EditorTextChanged { key, value }
            }
            WidgetAction::Control(TextCommitted { id, value: TextPayload::Plain(value) })
                if Some(id) == editor_id =>
            {
                TreeListAction::EditorCommitRequested { key, value }
            }
            WidgetAction::Control(FocusRequested { id }) if Some(id) == editor_id => {
                self.inline_editor.set_focus(true);
                return Some(WidgetAction::Consumed);
            }
            WidgetAction::Consumed => return Some(WidgetAction::Consumed),
            _ => return None,
        };
        Some(WidgetAction::TreeList(action))
    }

    fn commit_or_cancel_editor(&self) -> Option<TreeListAction> {
        let editor = self.input.editor.as_ref()?;
        let value = self.inline_editor.text().to_owned();
        if value.trim().is_empty() {
            return Some(TreeListAction::EditorCancelled { key: editor.key });
        }
        Some(TreeListAction::EditorCommitRequested { key: editor.key, value })
    }
}

impl Widget for TreeListWidget {
    fn set_rect(&mut self, rect: Rect, ctx: &mut LayoutCtx) {
        if self.geometry.dpi != ctx.dpi {
            self.geometry.measure(&self.input, &self.section_starts, ctx.dpi);
            self.project(rect);
        } else if self.geometry.viewport.viewport_rect != rect
            || self.geometry.viewport.offset() != self.input.scroll_offset_px
        {
            self.project(rect);
        }
        if let Some(editor_layout) = &self.geometry.editor {
            self.inline_editor
                .set_rect(Rect { x: 0.0, y: 0.0, ..editor_layout.text_box_rect }, ctx);
        }
    }

    fn paint(&self, ctx: &mut PaintCtx) {
        let rect = self.geometry.viewport.viewport_rect;
        if rect.w <= 0.0 || rect.h <= 0.0 {
            return;
        }

        ctx.list.push_clip(rect);

        let palette = &ctx.theme.palette;
        for (row, row_layout) in self.visible_rows() {
            let is_hovered = self.hovered_key() == Some(row.key);
            let is_selected = row.selection == TreeRowSelection::Selected;
            if is_selected || is_hovered {
                let background =
                    if is_selected { palette.sidebar_active_bg } else { palette.sidebar_hover_bg };
                ctx.list.fill_menu_hover(row_layout.row_rect, background, ctx.dpi);
            }

            paint_expansion_indicator(ctx, row.expansion, row_layout.expander_rect);
            if let (Some(icon), Some(icon_rect)) = (&row.icon, row_layout.icon_rect) {
                draw_icon(
                    ctx.list,
                    icon,
                    icon_rect.x,
                    icon_rect.y,
                    icon_rect.w,
                    palette.text_muted,
                );
            }

            let text_color =
                if is_selected { palette.sidebar_active_fg } else { palette.text_main };
            let font_size = layout::TREE_ROW_FONT_SIZE_LOGICAL * ctx.dpi;
            let baseline =
                row_layout.label_rect.y + row_layout.label_rect.h * 0.5 + font_size * 0.35;
            if row_layout.label_rect.w > 0.0 {
                ctx.list.push_clip(row_layout.label_rect);
                ctx.text_with_font(
                    row_layout.label_rect.x,
                    baseline,
                    font_size,
                    text_color,
                    &row.label,
                    None,
                    if is_selected || is_hovered {
                        shaping::Weight::SEMIBOLD
                    } else {
                        shaping::Weight::NORMAL
                    },
                    shaping::Style::Normal,
                );
                ctx.list.cmds.push(DrawCmd::PopClip);
            }

            if let (Some(badge), Some(badge_rect)) = (row.badge, row_layout.badge_rect) {
                ctx.list.fill_rounded(badge_rect, palette.bg_elevated, badge_rect.h * 0.5);
                let badge_text = badge.to_string();
                let badge_baseline = badge_rect.y + badge_rect.h * 0.5 + font_size * 0.31;
                ctx.text(
                    badge_rect.x + layout::TREE_BADGE_HORIZONTAL_PADDING_LOGICAL * ctx.dpi,
                    badge_baseline,
                    font_size,
                    palette.text_muted,
                    &badge_text,
                );
            }

            if is_hovered {
                for (action, action_rect) in
                    row.trailing_actions.iter().zip(&row_layout.action_rects)
                {
                    let action_identity = (row.key, action.key);
                    if self.hovered_action == Some(action_identity)
                        || self.pressed_action == Some(action_identity)
                    {
                        ctx.list.fill_rounded(
                            *action_rect,
                            palette.sidebar_active_bg,
                            4.0 * ctx.dpi,
                        );
                    }
                    let mut color = palette.text_muted;
                    if !action.enabled {
                        color[3] *= 0.4;
                    }
                    let icon_size =
                        (layout::TREE_ACTION_ICON_SIZE_LOGICAL * ctx.dpi).min(action_rect.w);
                    draw_icon(
                        ctx.list,
                        &action.icon,
                        action_rect.x + (action_rect.w - icon_size) * 0.5,
                        action_rect.y + (action_rect.h - icon_size) * 0.5,
                        icon_size,
                        color,
                    );
                }
            }
        }

        if let Some(editor_layout) = &self.geometry.editor
            && editor_layout.row_rect.bottom() > rect.top()
            && editor_layout.row_rect.top() < rect.bottom()
        {
            let bounds = editor_layout.text_box_rect;
            ctx.with_offset(bounds.x, bounds.y, |ctx| self.inline_editor.paint(ctx));
        }

        ctx.list.cmds.push(DrawCmd::PopClip);
    }

    fn hit(&self, px: f32, py: f32) -> bool {
        self.geometry.viewport.viewport_rect.contains(px, py)
    }

    fn id(&self) -> Option<WidgetId> {
        self.state.id
    }

    fn is_focusable(&self) -> bool {
        self.state.id.is_some()
    }

    fn set_keyboard_focus(&mut self, focused_id: Option<WidgetId>) {
        self.state.focused = self.state.id.is_some_and(|id| focused_id == Some(id));
        self.inline_editor.set_focus(self.state.focused && self.input.editor.is_some());
    }

    fn accessibility_node(&self, ctx: &AccessibilityContext) -> Option<AccessibilityNode> {
        let mut root = self.state.accessibility_root(
            ctx,
            self.geometry.viewport.viewport_rect,
            AccessibilityRole::Tree,
            self.accessibility_label.as_deref().unwrap_or("树列表"),
        )?;
        for (row, row_layout) in self.visible_rows() {
            let row_id = root.id.child(row.key.0);
            let mut child = action_node(
                ctx,
                row_id,
                AccessibilityRole::TreeItem,
                row_layout.row_rect,
                &row.label,
            )
            .with_selected(row.selection == TreeRowSelection::Selected);
            if row.expansion != TreeRowExpansion::Leaf {
                child = child
                    .with_expanded(row.expansion == TreeRowExpansion::Expanded)
                    .with_action(AccessibilityAction::Toggle);
            }
            for (action, action_rect) in row.trailing_actions.iter().zip(&row_layout.action_rects) {
                let action_node = action_node(
                    ctx,
                    row_id.child(action.key.0),
                    AccessibilityRole::Button,
                    *action_rect,
                    &action.accessibility_label,
                )
                .with_disabled(!action.enabled);
                child.children.push(action_node);
            }
            root.children.push(child);
            if self.input.editor.as_ref().is_some_and(|editor| editor.parent_key == row.key)
                && let Some(mut editor_node) = self.inline_editor.accessibility_node(ctx)
            {
                editor_node.bounds = ctx.screen_bounds(self.editor_bounds());
                root.children.push(editor_node);
            }
        }
        Some(root)
    }

    fn on_accessibility_action(
        &mut self,
        request: &AccessibilityActionRequest,
    ) -> Option<WidgetAction> {
        if let Some(action) = self.state.focus_action(request) {
            return Some(action);
        }
        let root_id = AccessibilityId::from(self.state.id?);
        if self.input.editor.is_some()
            && let Some(action) = self.inline_editor.on_accessibility_action(request)
        {
            return self.translate_editor_action(action);
        }
        for row in &self.input.rows {
            for action in &row.trailing_actions {
                if request.target == root_id.child(row.key.0).child(action.key.0)
                    && request.action == AccessibilityAction::Activate
                    && action.enabled
                {
                    return Some(WidgetAction::TreeList(TreeListAction::TrailingActionActivated {
                        row_key: row.key,
                        action_key: action.key,
                    }));
                }
            }
        }
        let index =
            self.input.rows.iter().position(|row| root_id.child(row.key.0) == request.target)?;
        let row = &self.input.rows[index];
        let key = row.key;
        match request.action {
            AccessibilityAction::Activate => Some(self.select_row(index)),
            AccessibilityAction::Toggle if row.expansion != TreeRowExpansion::Leaf => {
                Some(WidgetAction::TreeList(TreeListAction::ExpansionToggled(key)))
            }
            _ => None,
        }
    }

    fn on_event(&mut self, event: &Event, ctx: &mut EventCtx) -> Option<WidgetAction> {
        if self.state.id.is_some() && !self.state.focused && matches!(event, Event::KeyDown(..)) {
            return None;
        }
        if let Some(editor) = self.input.editor.as_ref() {
            if matches!(event, Event::KeyDown(KeyCode::Escape, _)) {
                return Some(WidgetAction::TreeList(TreeListAction::EditorCancelled {
                    key: editor.key,
                }));
            }
            let pointer_inside_editor = VirtualListCore::target(event, |x, y| {
                self.geometry.editor.as_ref().map(|editor| editor.row_rect.contains(x, y))
            })
            .unwrap_or(false);
            let keyboard_or_ime = matches!(
                event,
                Event::KeyDown(..)
                    | Event::ImePreedit { .. }
                    | Event::ImeCommit(_)
                    | Event::ImeEnable
                    | Event::ImeDisable
            );
            if pointer_inside_editor || keyboard_or_ime || self.inline_editor.is_capturing() {
                let bounds = self.editor_bounds();
                let local_event = Dock::to_local(event, bounds.x, bounds.y);
                if let Some(action) = self.inline_editor.on_event(&local_event, ctx) {
                    return self.translate_editor_action(action);
                }
                if pointer_inside_editor {
                    return Some(WidgetAction::Consumed);
                }
            }
            if matches!(event, Event::MouseDown { button: MouseButton::Left, .. }) {
                return self.commit_or_cancel_editor().map(WidgetAction::TreeList);
            }
        }
        self.list_event(event, ctx)
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn is_capturing(&self) -> bool {
        self.pressed_action.is_some() || self.inline_editor.is_capturing()
    }

    fn tooltip_at(&self, px: f32, py: f32) -> Option<TooltipHint> {
        let row_index = self.row_at(px, py)?;
        let row = self.input.rows.get(row_index)?;
        let row_layout = self.geometry.row(row_index);
        if let Some((action, action_rect)) = self.trailing_action(row_index, px, py) {
            return Some(TooltipHint { label: action.tooltip.clone(), target_rect: *action_rect });
        }
        row.tooltip.as_ref().filter(|_| row_layout.label_rect.contains(px, py)).map(|tooltip| {
            TooltipHint { label: tooltip.clone(), target_rect: row_layout.label_rect }
        })
    }
}

fn paint_expansion_indicator(ctx: &mut PaintCtx, expansion: TreeRowExpansion, rect: Rect) {
    let color = ctx.theme.palette.text_muted;
    match expansion {
        TreeRowExpansion::Leaf => {}
        TreeRowExpansion::Collapsed => ctx.list.fill_triangle(
            [rect.x + rect.w * 0.35, rect.y + rect.h * 0.2],
            [rect.x + rect.w * 0.35, rect.y + rect.h * 0.8],
            [rect.x + rect.w * 0.75, rect.y + rect.h * 0.5],
            color,
        ),
        TreeRowExpansion::Expanded => ctx.list.fill_triangle(
            [rect.x + rect.w * 0.2, rect.y + rect.h * 0.35],
            [rect.x + rect.w * 0.8, rect.y + rect.h * 0.35],
            [rect.x + rect.w * 0.5, rect.y + rect.h * 0.75],
            color,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{EventCtx, Modifiers};
    use crate::test_support::{TreeListInputBuilder, default_theme, layout_widget};

    fn row(key: u64, depth: usize, expansion: TreeRowExpansion) -> TreeRowInput {
        TreeRowInput {
            key: TreeRowKey(key),
            label: format!("Row {key}"),
            icon: Some("folder".to_owned()),
            depth,
            expansion,
            selection: TreeRowSelection::Unselected,
            badge: None,
            tooltip: None,
            trailing_actions: Vec::new(),
        }
    }

    fn action(key: u64, enabled: bool) -> TreeRowActionInput {
        TreeRowActionInput {
            key: TreeRowActionKey(key),
            icon: "plus".to_owned(),
            tooltip: format!("Action {key}"),
            accessibility_label: format!("Activate action {key}"),
            enabled,
        }
    }

    fn layout(widget: &mut TreeListWidget, rect: Rect, dpi: f32) {
        let theme = default_theme();
        layout_widget(widget, rect, &theme, dpi);
    }

    fn event_context(theme: &crate::Theme) -> EventCtx<'_> {
        EventCtx::new(theme, 1.0)
    }

    fn painted_row_weights(
        widget: &TreeListWidget,
        theme: &crate::Theme,
        shaper: &mut shaping::Shaper,
    ) -> Vec<shaping::Weight> {
        let mut draw_list = crate::core::DrawList::new();
        let mut context = PaintCtx::new(&mut draw_list, theme, 1.0);
        context.shaper = Some(shaper);
        widget.paint(&mut context);
        draw_list
            .cmds
            .iter()
            .filter_map(|command| match command {
                DrawCmd::TextLayout { layout, .. } => Some(layout.font_weight),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn row_weight_tracks_selection_hover_and_pointer_leave() {
        use shaping::Weight;

        let mut selected = row(1, 0, TreeRowExpansion::Leaf);
        selected.selection = TreeRowSelection::Selected;
        let mut widget = TreeListWidget::new();
        widget.set_input(
            TreeListInputBuilder::new(vec![selected, row(2, 0, TreeRowExpansion::Leaf)]).build(),
        );
        layout(&mut widget, Rect::new(0.0, 0.0, 240.0, 100.0), 1.0);
        let second_label = widget.layout().rows[1].label_rect;
        let px = second_label.x + 1.0;
        let py = second_label.y + second_label.h * 0.5;
        let theme = default_theme();
        let mut shaper = shaping::Shaper::new().expect("row weight test requires system fonts");
        for (event, expected) in [
            (None, [Weight::SEMIBOLD, Weight::NORMAL]),
            (Some(Event::MouseMove { px, py }), [Weight::SEMIBOLD, Weight::SEMIBOLD]),
            (Some(Event::PointerLeave), [Weight::SEMIBOLD, Weight::NORMAL]),
            (
                Some(Event::MouseDown { px, py, button: MouseButton::Left }),
                [Weight::NORMAL, Weight::SEMIBOLD],
            ),
            (Some(Event::PointerLeave), [Weight::NORMAL, Weight::SEMIBOLD]),
        ] {
            if let Some(event) = event {
                widget.on_event(&event, &mut event_context(&theme));
            }
            assert_eq!(painted_row_weights(&widget, &theme, &mut shaper), expected);
        }
    }

    #[test]
    fn accessibility_exposes_tree_rows_and_expansion_action() {
        let id = crate::WidgetId(70);
        let mut widget = TreeListWidget::new().with_id(id);
        widget.set_accessibility_label(Some("工作区文件".into()));
        let mut expanded = row(1, 0, TreeRowExpansion::Expanded);
        expanded.selection = TreeRowSelection::Selected;
        widget.set_input(
            TreeListInputBuilder::new(vec![expanded, row(2, 1, TreeRowExpansion::Leaf)]).build(),
        );
        layout(&mut widget, Rect::new(0.0, 0.0, 240.0, 80.0), 1.0);
        let theme = default_theme();
        assert_eq!(
            widget.on_event(
                &Event::KeyDown(KeyCode::Down, Modifiers::NONE),
                &mut event_context(&theme),
            ),
            None
        );
        widget.set_keyboard_focus(Some(id));
        let node = widget
            .accessibility_node(&crate::core::AccessibilityContext::new(10.0, 20.0))
            .expect("identified tree should expose semantics");

        assert_eq!(node.role, crate::core::AccessibilityRole::Tree);
        assert_eq!(node.name.as_deref(), Some("工作区文件"));
        assert!(node.state.focused);
        assert_eq!(node.children.len(), 2);
        assert_eq!(node.children[0].role, crate::core::AccessibilityRole::TreeItem);
        assert_eq!(node.children[0].state.selected, Some(true));
        assert_eq!(node.children[0].state.expanded, Some(true));
        assert_eq!(
            widget.on_accessibility_action(&crate::core::AccessibilityActionRequest::new(
                node.children[0].id,
                crate::core::AccessibilityAction::Toggle,
            )),
            Some(WidgetAction::TreeList(TreeListAction::ExpansionToggled(TreeRowKey(1))))
        );
    }

    #[test]
    fn preserves_stable_selection_when_rows_are_replaced() {
        let mut widget = TreeListWidget::new();
        let mut selected = row(7, 0, TreeRowExpansion::Leaf);
        selected.selection = TreeRowSelection::Selected;
        widget.set_input(
            TreeListInputBuilder::new(vec![row(3, 0, TreeRowExpansion::Leaf), selected]).build(),
        );
        widget.set_input(
            TreeListInputBuilder::new(vec![
                row(9, 0, TreeRowExpansion::Leaf),
                row(7, 0, TreeRowExpansion::Leaf),
            ])
            .scroll_offset(42.0)
            .build(),
        );

        assert_eq!(widget.selected_key(), Some(TreeRowKey(7)));
        assert_eq!(
            widget
                .input()
                .rows
                .iter()
                .find(|row| row.key == TreeRowKey(7))
                .map(|row| row.selection),
            Some(TreeRowSelection::Selected)
        );
        assert_eq!(widget.input().scroll_offset_px, 42.0);
    }

    #[test]
    fn input_replacement_before_layout_updates_visible_paint_and_hit_geometry() {
        let mut widget = TreeListWidget::new();
        widget.set_section_starts(vec![TreeRowKey(2)]);
        let leaf = |key| row(key, 0, TreeRowExpansion::Leaf);
        widget.set_input(TreeListInputBuilder::new(vec![leaf(1), leaf(2)]).build());
        layout(&mut widget, Rect::new(0.0, 0.0, 240.0, 100.0), 1.0);
        let theme = default_theme();
        let mut shaper = shaping::Shaper::new().expect("tree paint requires system fonts");
        let mut ctx = event_context(&theme);

        let added =
            TreeRowInput { badge: Some(7), trailing_actions: vec![action(3, true)], ..leaf(3) };
        widget.set_input(TreeListInputBuilder::new(vec![leaf(2), added, leaf(1)]).build());
        assert_eq!(widget.row_at(1.0, 1.0), None);
        assert_eq!(widget.layout().rows.len(), 3);
        let second = &widget.layout().rows[1];
        assert!(second.badge_rect.is_some());
        let action_rect = second.action_rects[0];
        assert_eq!(
            widget.on_event(
                &Event::MouseDown {
                    button: MouseButton::Left,
                    px: action_rect.x + 1.0,
                    py: action_rect.y + 1.0
                },
                &mut ctx
            ),
            Some(WidgetAction::Consumed)
        );
        assert_eq!(painted_row_weights(&widget, &theme, &mut shaper).len(), 4);

        widget.set_input(TreeListInputBuilder::new(vec![leaf(3)]).build());
        assert_eq!(widget.row_at(1.0, 41.0), None);
        assert_eq!(widget.layout().rows.len(), 1);
        assert_eq!(painted_row_weights(&widget, &theme, &mut shaper).len(), 1);
    }

    #[test]
    fn input_replacement_before_layout_reveals_navigation_from_the_new_offset() {
        let mut widget = TreeListWidget::new();
        let mut rows: Vec<_> = (0..10).map(|key| row(key, 0, TreeRowExpansion::Leaf)).collect();
        rows[0].selection = TreeRowSelection::Selected;
        widget.set_input(TreeListInputBuilder::new(rows.clone()).build());
        let rect = Rect::new(0.0, 0.0, 240.0, 56.0);
        layout(&mut widget, rect, 1.0);
        widget.set_input(TreeListInputBuilder::new(rows).scroll_offset(140.0).build());

        assert_eq!(
            widget.on_event(
                &Event::KeyDown(KeyCode::Down, Modifiers::NONE),
                &mut event_context(&default_theme())
            ),
            Some(WidgetAction::TreeList(TreeListAction::Selected(TreeRowKey(1))))
        );
        layout(&mut widget, rect, 1.0);
        assert_eq!(widget.input().scroll_offset_px, layout::TREE_ROW_HEIGHT_LOGICAL);
        assert_eq!(widget.row_at(1.0, 1.0), Some(1));
    }

    #[test]
    fn paging_reveals_selected_row_and_keeps_the_full_layout_in_screen_coordinates() {
        let mut widget = TreeListWidget::new();
        let mut rows: Vec<_> = (0..10).map(|key| row(key, 0, TreeRowExpansion::Leaf)).collect();
        rows[0].selection = TreeRowSelection::Selected;
        widget.set_input(TreeListInputBuilder::new(rows).build());
        let rect = Rect::new(8.0, 12.0, 140.0, 2.0 * layout::TREE_ROW_HEIGHT_LOGICAL);
        layout(&mut widget, rect, 1.0);
        let theme = default_theme();

        assert_eq!(
            widget.on_event(
                &Event::KeyDown(KeyCode::PageDown, Modifiers::NONE),
                &mut event_context(&theme)
            ),
            Some(WidgetAction::TreeList(TreeListAction::Selected(TreeRowKey(2)))),
        );
        assert_eq!(widget.input().scroll_offset_px, layout::TREE_ROW_HEIGHT_LOGICAL);
        layout(&mut widget, rect, 1.0);
        assert_eq!(widget.layout().rows.len(), 10);
        assert_eq!(widget.layout().rows[0].row_rect.y, rect.y - layout::TREE_ROW_HEIGHT_LOGICAL);
        assert_eq!(widget.layout().rows[2].row_rect.bottom(), rect.bottom());
        assert_eq!(widget.row_at(rect.x, rect.y), Some(1));
    }

    #[test]
    fn reordered_rows_keep_hover_and_move_selection_from_the_stable_key() {
        let mut widget = TreeListWidget::new();
        let rows = |keys: [u64; 3]| {
            TreeListInputBuilder::new(keys.map(|key| row(key, 0, TreeRowExpansion::Leaf)).into())
                .build()
        };
        widget.set_input(rows([2, 3, 1]));
        layout(&mut widget, Rect::new(0.0, 0.0, 140.0, 60.0), 1.0);
        let theme = default_theme();
        let mut ctx = event_context(&theme);
        widget.on_event(&Event::MouseMove { px: 1.0, py: 1.0 }, &mut ctx);
        widget
            .on_event(&Event::MouseDown { px: 1.0, py: 1.0, button: MouseButton::Left }, &mut ctx);

        widget.set_input(rows([1, 2, 3]));
        assert_eq!(widget.hovered_key(), Some(TreeRowKey(2)));
        assert_eq!(widget.selected_key(), Some(TreeRowKey(2)));
        assert_eq!(
            widget.on_event(&Event::KeyDown(KeyCode::Down, Modifiers::NONE), &mut ctx),
            Some(WidgetAction::TreeList(TreeListAction::Selected(TreeRowKey(3)))),
        );
        assert_eq!(
            widget
                .input()
                .rows
                .iter()
                .filter(|row| row.selection == TreeRowSelection::Selected)
                .map(|row| row.key)
                .collect::<Vec<_>>(),
            [TreeRowKey(3)],
        );
    }

    #[test]
    fn section_gap_is_not_hittable_and_following_row_keeps_its_key() {
        let mut widget = TreeListWidget::new();
        widget.set_section_starts(vec![TreeRowKey(2)]);
        widget.set_input(
            TreeListInputBuilder::new(vec![
                row(1, 0, TreeRowExpansion::Leaf),
                row(2, 0, TreeRowExpansion::Leaf),
            ])
            .build(),
        );
        layout(&mut widget, Rect::new(0.0, 0.0, 240.0, 100.0), 1.0);
        let theme = default_theme();
        let mut context = event_context(&theme);

        assert_eq!(
            widget.on_event(
                &Event::MouseDown {
                    px: 4.0,
                    py: layout::TREE_ROW_HEIGHT_LOGICAL + 4.0,
                    button: MouseButton::Left,
                },
                &mut context,
            ),
            None,
        );
        assert_eq!(
            widget.on_event(
                &Event::MouseDown {
                    px: 4.0,
                    py: layout::TREE_ROW_HEIGHT_LOGICAL + layout::TREE_SECTION_GAP_LOGICAL + 4.0,
                    button: MouseButton::Left,
                },
                &mut context,
            ),
            Some(WidgetAction::TreeList(TreeListAction::Selected(TreeRowKey(2)))),
        );
    }

    #[test]
    fn deep_rows_use_dpi_scaled_indentation_and_badge_layout() {
        let mut widget = TreeListWidget::new();
        let mut deep_row = row(2, 4, TreeRowExpansion::Collapsed);
        deep_row.badge = Some(12);
        widget.set_input(TreeListInputBuilder::new(vec![deep_row]).build());
        layout(&mut widget, Rect::new(0.0, 0.0, 300.0, 80.0), 2.0);

        let geometry = &widget.layout().rows[0];
        assert!(geometry.label_rect.x > 100.0);
        assert!(geometry.badge_rect.is_some());
    }

    #[test]
    fn expansion_and_selection_emit_distinct_typed_actions() {
        let mut widget = TreeListWidget::new();
        widget.set_input(
            TreeListInputBuilder::new(vec![row(1, 0, TreeRowExpansion::Collapsed)]).build(),
        );
        layout(&mut widget, Rect::new(20.0, 30.0, 240.0, 80.0), 1.0);
        let expander_rect = widget.layout().rows[0].expander_rect;
        let label_rect = widget.layout().rows[0].label_rect;
        let theme = default_theme();
        let mut context = event_context(&theme);

        assert_eq!(
            widget.on_event(
                &Event::MouseDown {
                    px: expander_rect.x + 1.0,
                    py: expander_rect.y + 1.0,
                    button: MouseButton::Left
                },
                &mut context,
            ),
            Some(WidgetAction::TreeList(TreeListAction::ExpansionToggled(TreeRowKey(1))))
        );
        assert_eq!(
            widget.on_event(
                &Event::MouseDown {
                    px: label_rect.x + 1.0,
                    py: label_rect.y + 1.0,
                    button: MouseButton::Left
                },
                &mut context,
            ),
            Some(WidgetAction::TreeList(TreeListAction::Selected(TreeRowKey(1))))
        );
    }

    #[test]
    fn keyboard_selection_stays_within_available_rows() {
        let mut widget = TreeListWidget::new();
        let mut selected = row(1, 0, TreeRowExpansion::Leaf);
        selected.selection = TreeRowSelection::Selected;
        widget.set_input(
            TreeListInputBuilder::new(vec![selected, row(2, 0, TreeRowExpansion::Leaf)]).build(),
        );
        let theme = default_theme();
        let mut context = event_context(&theme);

        assert_eq!(
            widget.on_event(&Event::KeyDown(KeyCode::Up, Modifiers::NONE), &mut context),
            Some(WidgetAction::TreeList(TreeListAction::Selected(TreeRowKey(1))))
        );
        assert_eq!(
            widget.on_event(&Event::KeyDown(KeyCode::Down, Modifiers::NONE), &mut context),
            Some(WidgetAction::TreeList(TreeListAction::Selected(TreeRowKey(2))))
        );
    }

    #[test]
    fn trailing_action_click_takes_priority_over_row_selection() {
        let mut widget = TreeListWidget::new();
        let mut input_row = row(1, 0, TreeRowExpansion::Collapsed);
        input_row.trailing_actions = vec![action(9, true)];
        widget.set_input(TreeListInputBuilder::new(vec![input_row]).build());
        layout(&mut widget, Rect::new(0.0, 0.0, 240.0, 80.0), 1.0);
        let action_rect = widget.layout().rows[0].action_rects[0];
        let theme = default_theme();
        let mut context = event_context(&theme);
        let px = action_rect.x + action_rect.w * 0.5;
        let py = action_rect.y + action_rect.h * 0.5;

        assert_eq!(
            widget.on_event(&Event::MouseDown { px, py, button: MouseButton::Left }, &mut context,),
            Some(WidgetAction::Consumed),
        );
        assert_eq!(widget.selected_key(), None);
        assert_eq!(
            widget.on_event(&Event::MouseUp { px, py, button: MouseButton::Left }, &mut context,),
            Some(WidgetAction::TreeList(TreeListAction::TrailingActionActivated {
                row_key: TreeRowKey(1),
                action_key: TreeRowActionKey(9),
            })),
        );
    }

    #[test]
    fn long_row_label_is_clipped_before_trailing_actions_are_painted() {
        let mut widget = TreeListWidget::new();
        let mut input_row = row(1, 0, TreeRowExpansion::Leaf);
        input_row.label = "这是一个远远超过窄侧栏可用宽度的目录名称".repeat(4);
        input_row.selection = TreeRowSelection::Selected;
        input_row.trailing_actions = vec![action(9, true), action(10, true)];
        widget.set_input(TreeListInputBuilder::new(vec![input_row]).build());
        layout(&mut widget, Rect::new(0.0, 0.0, 150.0, 40.0), 1.0);
        let label_rect = widget.layout().rows[0].label_rect;
        let theme = default_theme();
        let mut draw_list = crate::core::DrawList::new();
        let mut shaper = shaping::Shaper::new().expect("test shaper should initialize");
        let mut paint_context = PaintCtx {
            list: &mut draw_list,
            theme: &theme,
            dpi: 1.0,
            global_alpha: 1.0,
            shaper: Some(&mut shaper),
        };

        widget.paint(&mut paint_context);

        assert!(
            draw_list
                .cmds
                .iter()
                .any(|command| matches!(command, DrawCmd::PushClip(rect) if *rect == label_rect))
        );
        assert!(label_rect.right() <= widget.layout().rows[0].action_rects[0].left());
    }

    #[test]
    fn selected_row_trailing_action_is_painted_only_while_hovered() {
        let mut widget = TreeListWidget::new();
        let mut input_row = row(1, 0, TreeRowExpansion::Leaf);
        input_row.icon = None;
        input_row.selection = TreeRowSelection::Selected;
        input_row.trailing_actions = vec![action(9, true)];
        widget.set_input(TreeListInputBuilder::new(vec![input_row]).build());
        layout(&mut widget, Rect::new(0.0, 0.0, 240.0, 80.0), 1.0);
        let theme = default_theme();

        let paint_triangle_count = |widget: &TreeListWidget| {
            let mut draw_list = crate::core::DrawList::new();
            let mut shaper = shaping::Shaper::new().expect("test shaper should initialize");
            let mut paint_context = PaintCtx {
                list: &mut draw_list,
                theme: &theme,
                dpi: 1.0,
                global_alpha: 1.0,
                shaper: Some(&mut shaper),
            };
            widget.paint(&mut paint_context);
            draw_list
                .cmds
                .iter()
                .filter(|command| matches!(command, DrawCmd::FillTriangle { .. }))
                .count()
        };

        assert_eq!(paint_triangle_count(&widget), 0);

        let row_rect = widget.layout().rows[0].row_rect;
        widget.on_event(
            &Event::MouseMove { px: row_rect.x + 1.0, py: row_rect.y + 1.0 },
            &mut event_context(&theme),
        );

        assert!(paint_triangle_count(&widget) > 0);
    }

    #[test]
    fn disabled_action_is_consumed_without_activation() {
        let mut widget = TreeListWidget::new();
        let mut input_row = row(1, 0, TreeRowExpansion::Leaf);
        input_row.trailing_actions = vec![action(9, false)];
        widget.set_input(TreeListInputBuilder::new(vec![input_row]).build());
        layout(&mut widget, Rect::new(0.0, 0.0, 240.0, 80.0), 1.0);
        let action_rect = widget.layout().rows[0].action_rects[0];
        let theme = default_theme();
        let mut context = event_context(&theme);
        let px = action_rect.x + 1.0;
        let py = action_rect.y + 1.0;

        assert_eq!(
            widget.on_event(&Event::MouseDown { px, py, button: MouseButton::Left }, &mut context,),
            Some(WidgetAction::Consumed),
        );
        assert_eq!(
            widget.on_event(&Event::MouseUp { px, py, button: MouseButton::Left }, &mut context,),
            None,
        );
        assert_eq!(widget.selected_key(), None);
    }

    #[test]
    fn pointer_leave_clears_hovered_and_pressed_action_state() {
        let mut widget = TreeListWidget::new();
        let mut input_row = row(1, 0, TreeRowExpansion::Leaf);
        input_row.trailing_actions = vec![action(9, true)];
        widget.set_input(TreeListInputBuilder::new(vec![input_row]).build());
        layout(&mut widget, Rect::new(0.0, 0.0, 240.0, 80.0), 1.0);
        let action_rect = widget.layout().rows[0].action_rects[0];
        let theme = default_theme();
        let mut context = event_context(&theme);
        let px = action_rect.x + 1.0;
        let py = action_rect.y + 1.0;

        widget.on_event(&Event::MouseMove { px, py }, &mut context);
        widget.on_event(&Event::MouseDown { px, py, button: MouseButton::Left }, &mut context);
        assert!(widget.hovered_action().is_some());
        assert!(widget.is_capturing());

        assert_eq!(
            widget.on_event(&Event::PointerLeave, &mut context),
            Some(WidgetAction::TreeList(TreeListAction::HoverChanged(None))),
        );
        assert_eq!(widget.hovered_action(), None);
        assert!(!widget.is_capturing());
    }

    #[test]
    fn tooltip_and_accessibility_identify_each_trailing_action() {
        let id = crate::WidgetId(71);
        let mut widget = TreeListWidget::new().with_id(id);
        let mut input_row = row(5, 0, TreeRowExpansion::Leaf);
        input_row.tooltip = Some("/workspace/root".to_owned());
        input_row.trailing_actions = vec![action(2, true), action(3, false)];
        widget.set_input(TreeListInputBuilder::new(vec![input_row]).build());
        layout(&mut widget, Rect::new(0.0, 0.0, 240.0, 80.0), 1.0);

        let first_action_rect = widget.layout().rows[0].action_rects[0];
        assert_eq!(
            widget
                .tooltip_at(first_action_rect.x + 1.0, first_action_rect.y + 1.0)
                .map(|hint| hint.label),
            Some("Action 2".to_owned()),
        );
        let label_rect = widget.layout().rows[0].label_rect;
        assert_eq!(
            widget.tooltip_at(label_rect.x + 1.0, label_rect.y + 1.0).map(|hint| hint.label),
            Some("/workspace/root".to_owned()),
        );

        let root = widget
            .accessibility_node(&crate::core::AccessibilityContext::default())
            .expect("identified tree should expose semantics");
        assert_eq!(root.children[0].children.len(), 2);
        assert_eq!(root.children[0].children[0].role, AccessibilityRole::Button);
        assert_eq!(root.children[0].children[0].name.as_deref(), Some("Activate action 2"));
        assert!(root.children[0].children[1].state.disabled);
        assert_eq!(
            widget.on_accessibility_action(&AccessibilityActionRequest::new(
                root.children[0].children[0].id,
                AccessibilityAction::Activate,
            )),
            Some(WidgetAction::TreeList(TreeListAction::TrailingActionActivated {
                row_key: TreeRowKey(5),
                action_key: TreeRowActionKey(2),
            })),
        );
    }

    fn inline_editor_widget(value: &str) -> TreeListWidget {
        let tree_id = WidgetId(90);
        let mut widget = TreeListWidget::new().with_id(tree_id);
        widget.set_input(
            TreeListInputBuilder::new(vec![
                row(1, 0, TreeRowExpansion::Expanded),
                row(2, 0, TreeRowExpansion::Leaf),
            ])
            .editor(TreeRowEditorInput {
                key: TreeRowKey(99),
                parent_key: TreeRowKey(1),
                depth: 1,
                value: value.to_owned(),
                placeholder: "新目录名称".to_owned(),
            })
            .build(),
        );
        widget.set_keyboard_focus(Some(tree_id));
        layout(&mut widget, Rect::new(0.0, 0.0, 240.0, 120.0), 1.0);
        widget
    }

    #[test]
    fn moving_the_editor_parent_updates_its_caret_and_accessible_bounds_before_layout() {
        let mut widget = inline_editor_widget("draft");
        let caret = widget.ime_cursor_rect().expect("editor has a caret");
        let mut input = widget.input().clone();
        input.rows.swap(0, 1);
        widget.set_input(input);

        let editor = widget.layout().editor.as_ref().expect("editor follows its parent");
        let root = widget
            .accessibility_node(&AccessibilityContext::default())
            .expect("tree exposes editor");
        assert_eq!(
            root.children.last().expect("editor follows its parent").bounds,
            editor.text_box_rect
        );
        assert_eq!(
            widget.ime_cursor_rect().expect("editor has a caret").y,
            caret.y + layout::TREE_ROW_HEIGHT_LOGICAL
        );
    }

    #[test]
    fn wheel_events_before_layout_keep_editor_hit_and_caret_together() {
        let mut widget = inline_editor_widget("draft");
        let rect = Rect::new(0.0, 0.0, 240.0, 56.0);
        layout(&mut widget, rect, 1.0);
        let theme = default_theme();
        let mut ctx = event_context(&theme);
        let caret = widget.ime_cursor_rect().expect("editor has a caret");
        let editor_y = widget.layout().editor.as_ref().expect("editor is laid out").row_rect.y;
        let wheel = Event::Wheel { dx: 0.0, dy: -5.0, px: 1.0, py: 1.0 };

        for expected_offset in [5.0, 10.0] {
            assert_eq!(
                widget.on_event(&wheel, &mut ctx),
                Some(WidgetAction::TreeList(TreeListAction::ScrollOffsetChanged(expected_offset)))
            );
            let editor = widget.layout().editor.as_ref().expect("editor is laid out");
            let current_caret = widget.ime_cursor_rect().expect("editor has a caret");
            assert_eq!(editor.row_rect.y - editor_y, current_caret.y - caret.y);
        }
        layout(&mut widget, rect, 1.0);
        assert_eq!(
            widget.ime_cursor_rect().expect("scrolled editor has a caret").y,
            caret.y - 10.0
        );
    }

    #[test]
    fn inline_editor_forwards_ime_text_and_enter_commit() {
        let mut widget = inline_editor_widget("");
        let theme = default_theme();
        let mut context = event_context(&theme);

        assert_eq!(
            widget.on_event(&Event::ImeCommit("计划".to_owned()), &mut context),
            Some(WidgetAction::TreeList(TreeListAction::EditorTextChanged {
                key: TreeRowKey(99),
                value: "计划".to_owned(),
            }))
        );
        assert_eq!(
            widget.on_event(&Event::KeyDown(KeyCode::Enter, Modifiers::NONE), &mut context),
            Some(WidgetAction::TreeList(TreeListAction::EditorCommitRequested {
                key: TreeRowKey(99),
                value: "计划".to_owned(),
            }))
        );
    }

    #[test]
    fn inline_editor_escape_cancels_without_committing() {
        let mut widget = inline_editor_widget("draft");
        let theme = default_theme();

        assert_eq!(
            widget.on_event(
                &Event::KeyDown(KeyCode::Escape, Modifiers::NONE),
                &mut event_context(&theme),
            ),
            Some(WidgetAction::TreeList(TreeListAction::EditorCancelled { key: TreeRowKey(99) }))
        );
    }

    #[test]
    fn clicking_outside_inline_editor_commits_non_empty_and_cancels_empty_values() {
        let theme = default_theme();
        for (value, expected) in [
            (
                "draft",
                TreeListAction::EditorCommitRequested {
                    key: TreeRowKey(99),
                    value: "draft".to_owned(),
                },
            ),
            ("", TreeListAction::EditorCancelled { key: TreeRowKey(99) }),
        ] {
            let mut widget = inline_editor_widget(value);
            let sibling_rect = widget.layout().rows[1].row_rect;

            assert_eq!(
                widget.on_event(
                    &Event::MouseDown {
                        px: sibling_rect.x + 1.0,
                        py: sibling_rect.y + 1.0,
                        button: MouseButton::Left,
                    },
                    &mut event_context(&theme),
                ),
                Some(WidgetAction::TreeList(expected))
            );
        }
    }
}
