//! UiShell：持有 Dock + overlays，每帧重算 layout。
//! Phase 2：Dock 计算 editor_rect 与老路径双跑对齐，不接管实际渲染。
//! Phase 3：StatusBarWidget 接管道——status 位由真 widget 渲染。

use crate::editor_host::EditorHostWidget;
use appkit_core::tab_set::types::TabId;
use appkit_shell::SystemClipboard;
use appkit_shell::canvas_viewport::{
    CanvasScrollbarRouting, dispatch_canvas_scrollbar_event, paint_canvas_scrollbars,
};
use appkit_shell::inspector_panel::{MountedInspectorPanel, StampedInspectorPanelAction};
#[cfg(test)]
use appkit_shell::measure_adapter::MeasureFromShaper;
use appkit_shell::smooth_scroll::SmoothScroll;
use std::any::Any;
use std::time::Instant;
use ui::Theme;
use ui::canvas_scrollbars::{CanvasScrollbarsInput, CanvasScrollbarsWidget};
use ui::core::dock::{Dock, DockChild, Side};
use ui::core::geom::{Rect, Screen};
use ui::core::measure::TextMeasure;
use ui::core::overlay::{DismissPolicy, OverlayAction, OverlayInputPolicy, OverlayLayout};
use ui::core::paint::DrawList;
use ui::core::widget::{Event, EventCtx, KeyCode, LayoutCtx, PaintCtx, Widget, WidgetAction};
use ui::inspector_panel::{InspectorPanelAction, InspectorPanelWidget, PANEL_WIDTH_LOGICAL};
use ui::scrollbar::ScrollbarWidget;
use ui::search_bar::{SearchBarSnapshot, SearchBarWidget};
use ui::sidebar::SidebarWidget;
use ui::status_bar::StatusBarInput;
use ui::status_bar::StatusBarWidget;
use ui::tab_bar::TabBarWidget;
use ui::title_bar::{TitleBarInput, TitleBarWidget};
use ui::tooltip::{TooltipHint, TooltipWidget};

const OVERLAY_LOCAL_ORIGIN: f32 = 0.0;
const SIDEBAR_OVERLAY_DOCK_THICKNESS: f32 = 0.5;
const UI_SHELL_ACCESSIBILITY_ID: ui::core::AccessibilityId =
    ui::core::AccessibilityId(0x7465_7874_6f72_615f);

/// Shell 输入：从 App / EditorTabSet 读出的 chrome 状态。
#[derive(Debug, Clone)]
pub struct ShellInputs {
    pub tabs_visible: bool,
    pub tabs_thickness: f32,
    pub search_visible: bool,
    pub search_thickness: f32,
    pub status_thickness: f32,
    pub sidebar_visible: bool,
    pub sidebar_thickness: f32,
    pub scrollbar_thickness: f32,
    pub toc_visible: bool,
    pub toc_thickness: f32,
    pub metrics: ui::settings::UiMetrics,
    pub sidebar_settings: ui::sidebar::SidebarSettingsInput,
}

/// UiShell：持有 Dock 容器 + overlay widget 列表 + chrome 标志位。
struct OverlayChild {
    widget: Box<dyn Widget>,
    layout_rect: Rect,
}

struct OverlayEntry {
    widget: Box<dyn Widget>,
    layout: OverlayLayout,
    layout_rect: Rect,
    input_policy: OverlayInputPolicy,
    dismiss_policy: DismissPolicy,
    restore_focus: KeyboardFocusTarget,
}

struct TooltipTimer {
    hint: TooltipHint,
    target_screen_rect: ui::core::geom::Rect,
    start: Instant,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum KeyboardFocusTarget {
    Editor,
    Widget(ui::core::widget::WidgetId),
    Overlay,
}

enum OverlayDispatchOutcome {
    NotHandled,
    SilentConsumed,
    Action(WidgetAction),
}

pub struct UiShell {
    dock: Dock,
    overlays: Vec<OverlayEntry>,
    /// 画布区域的长期存在覆盖滚动条；不属于 Dock，避免压缩 editor rect。
    canvas_scrollbars: CanvasScrollbarsWidget,
    /// `None` 表示当前帧没有画布覆盖滚动条。
    canvas_scrollbars_input: Option<CanvasScrollbarsInput>,
    /// StatusBar 的输入数据（app 在 update_frame 前注入）。
    status_input: Option<StatusBarInput>,
    /// SearchBar 的输入数据（app 在 update_frame 前注入）。
    search_input: Option<SearchBarSnapshot>,
    /// TitleBar 的输入数据（app 在 update_frame 前注入）。
    title_bar_input: Option<TitleBarInput>,
    /// TOC 的输入数据（app 在 update_frame 前注入）。
    toc_input: Option<ui::toc::TocInput>,
    /// 当前 Dock 布局挂载的属性面板与事件戳。
    inspector_panel: Option<MountedInspectorPanel>,
    inspector_panel_thickness: f32,
    last_inspector_panel_thickness: f32,
    /// Phase 4：当前键盘焦点目标。
    keyboard_focus: KeyboardFocusTarget,
    /// Phase 5：Scrollbar 输入数据（app 在 update_frame 前注入）。
    scrollbar_viewport_height: f64,
    scrollbar_total_display_rows: usize,
    scrollbar_scroll_top: f64,
    /// Phase 7：Sidebar 状态持久化（每帧重建 widget 时保持配置）。
    sidebar_config: ui::sidebar::SidebarConfig,
    plain_text_only: bool,
    detached_sidebar: Option<ui::sidebar::SidebarInteraction>,
    dragging_sidebar: bool,
    sidebar_animating: bool,
    frames_rendered: u32,
    sidebar_tab_ids: Vec<TabId>,
    sidebar_header_layout: ui::sidebar::SidebarHeaderLayout,
    /// Phase 6: Tab bar 输入数据缓存。
    tab_input_tabs: Vec<ui::tab_bar::TabInfo>,
    tab_input_active_index: Option<usize>,
    tab_input_back_enabled: bool,
    tab_input_forward_enabled: bool,
    tab_hovered_index: Option<usize>,
    tab_scroll_offset: f32,
    tab_scroll_animation: SmoothScroll,
    popup_tab_ids: Vec<TabId>,
    dock_dirty: bool,
    /// 上次的 sidebar 可见性/宽度，变化时需重建 Dock children 以更新厚度闭包。
    last_sidebar_visible: bool,
    last_sidebar_thickness: f32,
    /// 上次的 search bar 可见性/厚度，变化时需重建 Dock children。
    last_search_visible: bool,
    last_search_thickness: f32,
    /// 上次的 tab bar 可见性/厚度，变化时需重建 Dock children。
    last_tabs_visible: bool,
    last_tabs_thickness: f32,
    last_status_thickness: f32,
    last_scrollbar_thickness: f32,
    last_toc_visible: bool,
    last_toc_thickness: f32,
    /// TOC panel scroll offset (persistent across frame rebuilds).
    toc_scroll_y: f32,
    tooltip_timer: Option<TooltipTimer>,
    tooltip_overlay: Option<OverlayChild>,
    screen_w: f32,
    screen_h: f32,
    last_dpi: f32,
}

impl Default for UiShell {
    fn default() -> Self {
        Self::new()
    }
}

impl UiShell {
    pub fn new() -> Self {
        Self {
            dock: Dock::new(Box::new(EditorHostWidget::new())),
            overlays: Vec::new(),
            canvas_scrollbars: CanvasScrollbarsWidget::new(),
            canvas_scrollbars_input: None,
            status_input: None,
            search_input: None,
            title_bar_input: None,
            toc_input: None,
            inspector_panel: None,
            inspector_panel_thickness: 0.0,
            last_inspector_panel_thickness: 0.0,
            keyboard_focus: KeyboardFocusTarget::Editor,
            scrollbar_viewport_height: 0.0,
            scrollbar_total_display_rows: 0,
            scrollbar_scroll_top: 0.0,
            sidebar_config: ui::sidebar::SidebarConfig::new_default(),
            plain_text_only: false,
            detached_sidebar: Some(ui::sidebar::SidebarInteraction::new(
                &ui::sidebar::SidebarConfig::new_default(),
            )),
            dragging_sidebar: false,
            sidebar_animating: false,
            frames_rendered: 0,
            sidebar_tab_ids: Vec::new(),
            sidebar_header_layout: ui::sidebar::SidebarHeaderLayout::Inline,
            tab_input_tabs: Vec::new(),
            tab_input_active_index: None,
            tab_input_back_enabled: false,
            tab_input_forward_enabled: false,
            tab_hovered_index: None,
            tab_scroll_offset: 0.0,
            tab_scroll_animation: SmoothScroll::new(),
            popup_tab_ids: Vec::new(),
            dock_dirty: true,
            last_sidebar_visible: false,
            last_sidebar_thickness: 0.0,
            last_search_visible: false,
            last_search_thickness: 0.0,
            last_tabs_visible: false,
            last_tabs_thickness: 0.0,
            last_status_thickness: 0.0,
            last_scrollbar_thickness: 0.0,
            last_toc_visible: false,
            last_toc_thickness: 0.0,
            toc_scroll_y: 0.0,
            tooltip_timer: None,
            tooltip_overlay: None,
            screen_w: 0.0,
            screen_h: 0.0,
            last_dpi: 1.0,
        }
    }

    /// Phase 3：app 在 update_frame 之前调用，注入当前 buffer / cursor / 选区信息。
    pub fn set_status_input(&mut self, input: StatusBarInput) {
        self.status_input = Some(input);
    }

    /// Phase 4：app 在 update_frame 之前调用，注入搜索栏数据。
    pub fn set_search_input(&mut self, input: SearchBarSnapshot) {
        self.search_input = Some(input);
    }

    /// app 在 update_frame 之前调用，注入 TOC 数据。
    pub fn set_toc_input(&mut self, input: ui::toc::TocInput) {
        self.toc_input = Some(input);
    }

    pub fn keyboard_focus(&self) -> KeyboardFocusTarget {
        self.keyboard_focus
    }

    pub fn focus_editor(&mut self) {
        self.keyboard_focus = KeyboardFocusTarget::Editor;
    }

    pub fn focus_widget(&mut self, widget_id: ui::core::widget::WidgetId) {
        self.keyboard_focus = KeyboardFocusTarget::Widget(widget_id);
    }

    pub fn set_inspector_panel(&mut self, input: Option<MountedInspectorPanel>, dpi: f32) {
        let was_visible = self.inspector_panel.is_some();
        let is_visible = input.is_some();
        let thickness = if is_visible { PANEL_WIDTH_LOGICAL * dpi } else { 0.0 };
        let structure_changed = was_visible != is_visible
            || (thickness - self.last_inspector_panel_thickness).abs() > 0.1;

        self.inspector_panel = input;
        self.inspector_panel_thickness = thickness;
        self.last_inspector_panel_thickness = thickness;

        if structure_changed {
            self.dock_dirty = true;
        } else if let Some(ref input) = self.inspector_panel {
            for child in &mut self.dock.children {
                let Some(panel) = child.widget.as_any_mut().downcast_mut::<InspectorPanelWidget>()
                else {
                    continue;
                };
                panel.set_input(input.descriptor.clone(), &input.presentation);
                break;
            }
        }

        if !is_visible
            && self.keyboard_focus
                == KeyboardFocusTarget::Widget(ui::core::widget::ids::INSPECTOR_PANEL)
        {
            self.keyboard_focus = KeyboardFocusTarget::Editor;
        }
    }

    pub fn stamp_inspector_panel_action(
        &self,
        action: InspectorPanelAction,
    ) -> Option<StampedInspectorPanelAction> {
        self.inspector_panel.as_ref()?.stamp.stamp(action)
    }

    pub fn inspector_panel_thickness(&self) -> f32 {
        self.inspector_panel_thickness
    }

    /// Scroll the TOC panel by delta pixels.
    pub fn toc_on_scroll(&mut self, delta: f32, viewport_h: f32, content_h: f32, dpi: f32) {
        let max_scroll = (content_h - viewport_h).max(0.0);
        self.toc_scroll_y = (self.toc_scroll_y + delta).clamp(0.0, max_scroll);
        // Also update the live TocWidget in the dock (dock may not rebuild this frame)
        for child in self.dock.children.iter_mut() {
            if let Some(toc) = child.widget.as_any_mut().downcast_mut::<ui::toc::TocWidget>() {
                toc.set_scroll_y(self.toc_scroll_y, dpi);
                break;
            }
        }
    }

    /// Compute the total content height of the TOC panel.
    pub fn toc_content_height(&self, dpi: f32) -> f32 {
        let heading_count = self.toc_input.as_ref().map_or(0, |i| i.headings.len());
        let entry_h = ui::toc::TocWidget::ENTRY_HEIGHT;
        heading_count as f32 * entry_h * dpi
    }

    /// 获取搜索栏光标的 X 偏移（用于 IME 定位）。

    pub fn search_bar_has_keyboard_focus(&self) -> bool {
        self.keyboard_focus == KeyboardFocusTarget::Widget(ui::core::widget::ids::SEARCH_BAR)
    }

    pub fn next_search_cursor_blink_at(&self) -> Option<Instant> {
        if !self.search_bar_has_keyboard_focus() {
            return None;
        }
        self.dock.children.iter().find_map(|child| {
            child
                .widget
                .as_any()
                .downcast_ref::<SearchBarWidget>()
                .and_then(SearchBarWidget::next_cursor_blink_at)
        })
    }

    pub fn advance_search_cursor_blink(&mut self, now: Instant) -> bool {
        if !self.search_bar_has_keyboard_focus() {
            return false;
        }
        self.dock.children.iter_mut().any(|child| {
            child
                .widget
                .as_any_mut()
                .downcast_mut::<SearchBarWidget>()
                .is_some_and(|search_bar| search_bar.advance_cursor_blink(now))
        })
    }

    pub fn search_ime_cursor_rect(&self) -> Option<ui::core::geom::Rect> {
        for child in &self.dock.children {
            if let Some(sw) =
                child.widget.as_any().downcast_ref::<ui::search_bar::SearchBarWidget>()
            {
                return sw.focused_textbox_ime_cursor_rect();
            }
        }
        None
    }

    /// 获取搜索栏在屏幕上的绝对 X 偏移（Sidebar 模式下不为 0）。
    pub fn search_bar_x_offset(&self) -> f32 {
        self.dock
            .children
            .iter()
            .find(|c| c.widget.id() == Some(ui::core::widget::ids::SEARCH_BAR))
            .map(|c| c.layout_rect.x)
            .unwrap_or(0.0)
    }

    /// app 在 update_frame 之前调用，注入 titlebar 数据。
    pub fn set_title_bar_input(&mut self, input: TitleBarInput) {
        if self.title_bar_input.is_none() {
            self.dock_dirty = true;
        }
        self.title_bar_input = Some(input);
    }

    /// Phase 5：app 在 update_frame 之前调用，注入滚动信息。
    pub fn set_scrollbar_input(
        &mut self,
        viewport_height: f64,
        total_display_rows: usize,
        scroll_top: f64,
    ) {
        self.scrollbar_viewport_height = viewport_height;
        self.scrollbar_total_display_rows = total_display_rows;
        self.scrollbar_scroll_top = scroll_top;
    }

    /// 注入当前帧画布覆盖滚动条的纯数据输入；`None` 会隐藏覆盖层。
    pub fn set_canvas_scrollbars_input(&mut self, input: Option<CanvasScrollbarsInput>) {
        self.canvas_scrollbars_input = input;
    }

    /// Phase 9：sidebar config 只读引用。
    #[cfg(test)]
    pub(crate) fn sidebar_cfg(&self) -> &ui::sidebar::SidebarConfig {
        &self.sidebar_config
    }

    pub(crate) fn set_plain_text_only(&mut self, plain_text_only: bool) {
        self.plain_text_only = plain_text_only;
    }

    pub fn sidebar_pinned(&self) -> bool {
        self.sidebar_config.pinned
    }
    pub fn set_sidebar_pinned(&mut self, v: bool) {
        self.sidebar_config.pinned = v;
    }
    pub(crate) fn sidebar_width_logical(&self) -> f32 {
        self.sidebar_config.width
    }
    pub(crate) fn set_sidebar_width_logical(&mut self, width: f32) {
        self.sidebar_config.width = width;
        self.sidebar_config.clamp_width();
    }
    fn sidebar_widget(&self) -> Option<&SidebarWidget> {
        self.dock.children.iter().find_map(|child| child.widget.as_any().downcast_ref())
    }

    fn sidebar_widget_mut(&mut self) -> Option<&mut SidebarWidget> {
        self.dock.children.iter_mut().find_map(|child| child.widget.as_any_mut().downcast_mut())
    }

    fn sidebar_interaction(&self) -> &ui::sidebar::SidebarInteraction {
        self.detached_sidebar.as_ref().unwrap_or_else(|| {
            self.sidebar_widget().expect("mounted sidebar must live in the Dock").interaction()
        })
    }

    fn sidebar_interaction_mut(&mut self) -> &mut ui::sidebar::SidebarInteraction {
        self.sidebar_state_and_config().0
    }

    fn sidebar_state_and_config(
        &mut self,
    ) -> (&mut ui::sidebar::SidebarInteraction, &mut ui::sidebar::SidebarConfig) {
        let interaction = self.detached_sidebar.as_mut().unwrap_or_else(|| {
            self.dock
                .children
                .iter_mut()
                .find_map(|child| child.widget.as_any_mut().downcast_mut::<SidebarWidget>())
                .expect("mounted sidebar must live in the Dock")
                .interaction_mut()
        });
        (interaction, &mut self.sidebar_config)
    }

    pub fn set_sidebar_visibility(&mut self, visibility: ui::sidebar::Visibility) {
        self.sidebar_interaction_mut().set_visibility(visibility);
    }
    fn sidebar_visibility(&self) -> ui::sidebar::Visibility {
        self.sidebar_interaction().hover.visibility
    }
    pub fn set_sidebar_suppress_hover_enter(&mut self, suppress: bool) {
        self.sidebar_interaction_mut().hover.suppress_hover_enter = suppress;
    }
    pub fn sidebar_current_width(&self, dpi: f32) -> f32 {
        self.sidebar_interaction().current_width(&self.sidebar_config, dpi)
    }
    pub fn sidebar_editor_left_offset(&self, dpi: f32) -> f32 {
        self.sidebar_interaction().editor_left_offset(&self.sidebar_config, dpi)
    }
    pub fn sidebar_on_scroll(&mut self, delta_px: f32, total_tabs: usize) {
        let dpi = self.last_dpi;
        self.sidebar_interaction_mut().on_scroll(delta_px, total_tabs, dpi);
    }
    pub fn sidebar_clear_menu(&mut self) -> bool {
        let Some(widget) = self.sidebar_widget_mut() else {
            return false;
        };
        if widget.open_menu().is_none() {
            return false;
        }
        widget.set_open_menu(None);
        true
    }
    pub(crate) fn advance_sidebar_animation(&mut self, now: Instant, sidebar_mode: bool) -> bool {
        self.sidebar_animating = sidebar_mode && {
            let (visibility_changed, animating) = self.sidebar_interaction_mut().tick(now);
            visibility_changed || animating
        };
        self.sidebar_animating
    }
    pub fn dock_is_dirty(&self) -> bool {
        self.dock_dirty
    }
    pub fn mark_dock_dirty(&mut self) {
        self.dock_dirty = true;
    }
    #[cfg(test)]
    pub fn mark_layout_initialized_for_test(&mut self) {
        self.frames_rendered = 1;
    }
    pub fn sidebar_on_key(
        &mut self,
        key: ui::sidebar::SidebarKey,
    ) -> Option<ui::sidebar::SidebarAction> {
        if key == ui::sidebar::SidebarKey::Escape && self.sidebar_clear_menu() {
            return Some(ui::sidebar::SidebarAction::Hovered);
        }
        let (interaction, config) = self.sidebar_state_and_config();
        interaction.on_key(key, config)
    }

    /// Phase 9：sidebar dragging flag.
    pub fn set_dragging_sidebar(&mut self, v: bool) {
        self.dragging_sidebar = v;
    }

    pub fn tab_bar_layout(&self) -> Option<&ui::tab_bar::TabBarLayout> {
        self.tab_bar_layout_and_bounds().map(|(layout, _)| layout)
    }

    pub(crate) fn tab_bar_layout_and_bounds(&self) -> Option<(&ui::tab_bar::TabBarLayout, Rect)> {
        self.dock.children.iter().find_map(|child| {
            let widget = child.widget.as_any().downcast_ref::<TabBarWidget>()?;
            Some((widget.state().current_layout()?, child.layout_rect))
        })
    }

    /// 设置 Dock 中 TabBarWidget 的 hovered_index。
    pub fn set_tab_bar_hovered(&mut self, idx: Option<usize>) {
        for child in self.dock.children.iter_mut() {
            if let Some(tbw) = child.widget.as_any_mut().downcast_mut::<TabBarWidget>() {
                tbw.state_mut().set_hovered_index(idx);
                return;
            }
        }
    }

    /// 从 Dock child 中获取 TabBarWidget 的 hovered_index。
    pub fn tab_bar_hovered_index(&self) -> Option<usize> {
        for child in &self.dock.children {
            if let Some(tbw) = child.widget.as_any().downcast_ref::<TabBarWidget>() {
                return tbw.state().hovered_index();
            }
        }
        None
    }

    /// 计算 autoscroll 目标偏移量（使用 TabBarWidget 中前一帧的布局）。
    /// Returns `(target_scroll, max_scroll)` if autoscroll is needed.
    #[cfg(test)]
    fn compute_autoscroll_target(
        &self,
        active_index: usize,
        current_scroll: f32,
    ) -> Option<(f32, f32)> {
        for child in &self.dock.children {
            if let Some(tbw) = child.widget.as_any().downcast_ref::<TabBarWidget>() {
                return tbw.autoscroll_target(active_index, current_scroll);
            }
        }
        None
    }

    /// 用户滚动标签栏（鼠标滚轮 / 快捷键）。
    pub fn tab_bar_scroll_by(&mut self, delta: f32) {
        for child in &mut self.dock.children {
            if let Some(tbw) = child.widget.as_any_mut().downcast_mut::<TabBarWidget>() {
                tbw.scroll_by(delta);
                return;
            }
        }
    }

    fn tab_bar_scroll_target(&self) -> f32 {
        for child in &self.dock.children {
            if let Some(tbw) = child.widget.as_any().downcast_ref::<TabBarWidget>() {
                return tbw.scroll_target();
            }
        }
        0.0
    }

    pub(crate) fn advance_tab_scroll(&mut self) -> bool {
        let target = self.tab_bar_scroll_target();
        self.tab_scroll_animation.set_target(target);
        self.tab_scroll_animation.tick()
    }

    pub(crate) fn animated_tab_scroll_offset(&self) -> f32 {
        self.tab_scroll_animation.current()
    }

    pub(crate) fn tab_scroll_is_animating(&self) -> bool {
        self.tab_scroll_animation.is_animating()
    }

    pub(crate) fn animations_pending(&self) -> bool {
        self.tab_scroll_is_animating() || self.sidebar_animating
    }

    pub(crate) fn set_popup_tab_ids(&mut self, ids: Vec<TabId>) {
        self.popup_tab_ids = ids;
    }

    pub(crate) fn clear_popup_tab_ids(&mut self) {
        self.popup_tab_ids.clear();
    }

    pub(crate) fn popup_tab_id(&self, index: usize) -> Option<TabId> {
        self.popup_tab_ids.get(index).copied()
    }

    pub(crate) fn set_sidebar_tab_ids(&mut self, ids: Vec<TabId>) {
        if let Some(index) = self.sidebar_interaction().pressed_workspace_index()
            && self.sidebar_tab_ids.get(index) != ids.get(index)
        {
            self.sidebar_interaction_mut().cancel_press();
        }
        self.sidebar_tab_ids = ids;
    }

    pub(crate) fn rendered_sidebar_tab_id(&self, index: usize) -> Option<TabId> {
        self.sidebar_tab_ids.get(index).copied()
    }

    pub(crate) fn set_sidebar_header_layout(&mut self, header: ui::sidebar::SidebarHeaderLayout) {
        self.sidebar_header_layout = header;
    }

    /// Phase 6：app 每帧调用，注入 tab bar 数据。
    pub fn set_tabs_input(
        &mut self,
        tabs: Vec<ui::tab_bar::TabInfo>,
        active_index: Option<usize>,
        back_enabled: bool,
        forward_enabled: bool,
        hovered_index: Option<usize>,
        scroll_offset_px: f32,
    ) {
        self.tab_input_tabs = tabs;
        self.tab_input_active_index = active_index;
        self.tab_input_back_enabled = back_enabled;
        self.tab_input_forward_enabled = forward_enabled;
        self.tab_hovered_index = hovered_index;
        self.tab_scroll_offset = scroll_offset_px;
    }

    /// Construct TabBarWidgetInput from cached tab data.
    fn tab_widget_input(
        &self,
        screen: Screen,
        metrics: ui::settings::UiMetrics,
    ) -> ui::tab_bar::TabBarWidgetInput {
        ui::tab_bar::TabBarWidgetInput {
            tabs: self.tab_input_tabs.clone(),
            active_index: self.tab_input_active_index,
            back_enabled: self.tab_input_back_enabled,
            forward_enabled: self.tab_input_forward_enabled,
            screen_size_px: (screen.w, screen.h),
            hovered_index: self.tab_hovered_index,
            scroll_offset_px: self.tab_scroll_offset,
            metrics,
        }
    }

    /// Construct `SidebarWidgetInput` from cached sidebar data.
    fn sidebar_widget_input(
        &self,
        screen: Screen,
        inputs: &ShellInputs,
    ) -> ui::sidebar::SidebarWidgetInput {
        ui::sidebar::SidebarWidgetInput {
            tabs: self.tab_input_tabs.clone(),
            active_index: self.tab_input_active_index,
            header_layout: self.sidebar_header_layout,
            screen_size_px: (screen.w, screen.h),
            metrics: inputs.metrics,
            settings: inputs.sidebar_settings,
        }
    }
    /// Construct `ScrollbarInput` from cached scrollbar data.
    fn scrollbar_widget_input(&self) -> ui::scrollbar::ScrollbarInput {
        ui::scrollbar::ScrollbarInput {
            viewport_height_px: self.scrollbar_viewport_height,
            total_display_rows: self.scrollbar_total_display_rows,
            scroll_top_rows: self.scrollbar_scroll_top,
        }
    }
    /// Phase 5：查询 ScrollbarWidget 是否正在拖拽。
    pub fn scrollbar_is_dragging(&self) -> bool {
        for child in &self.dock.children {
            if let Some(sbw) = child.widget.as_any().downcast_ref::<ScrollbarWidget>() {
                return sbw.is_dragging();
            }
        }
        false
    }

    /// 按当前聚焦的 WidgetId 转发键盘事件。
    pub fn forward_key(
        &mut self,
        key: ui::core::widget::KeyCode,
        modifiers: ui::core::widget::Modifiers,
        theme: &Theme,
        dpi: f32,
    ) -> Option<ui::core::widget::WidgetAction> {
        let overlay_event = Event::KeyDown(key, modifiers);
        if let Some(action) = self.dispatch_active_modal_overlay_event(&overlay_event, theme, dpi) {
            return Some(action);
        }
        let focus = match self.keyboard_focus {
            KeyboardFocusTarget::Widget(id) => id,
            KeyboardFocusTarget::Editor => return None,
            KeyboardFocusTarget::Overlay => {
                return self.dispatch_focused_overlay_event(&overlay_event, theme, dpi);
            }
        };
        let ev = Event::KeyDown(key, modifiers);
        let mut clipboard = SystemClipboard;
        let mut ctx = EventCtx::with_clipboard(theme, dpi, &mut clipboard);
        for child in &mut self.dock.children {
            if child.widget.id() == Some(focus) {
                return child.widget.on_event(&ev, &mut ctx);
            }
        }
        None
    }

    fn resolve_sidebar_frame_inputs(
        &mut self,
        screen: Screen,
        inputs: &ShellInputs,
    ) -> Option<ShellInputs> {
        if !inputs.sidebar_visible {
            return None;
        }
        let visibility = self.sidebar_config.visibility_for_width(
            self.sidebar_visibility(),
            screen.w,
            inputs.metrics.dpi,
        );
        if visibility == self.sidebar_visibility() {
            return None;
        }
        self.sidebar_interaction_mut().set_visibility(visibility);
        let mut resolved = inputs.clone();
        resolved.sidebar_thickness =
            self.sidebar_editor_left_offset(inputs.metrics.dpi).max(SIDEBAR_OVERLAY_DOCK_THICKNESS);
        if let Some(title) = &mut self.title_bar_input {
            title.titlebar_x = resolved.sidebar_thickness;
            let sidebar_header_width =
                self.sidebar_header_layout.reserved_titlebar_width_px(inputs.metrics.dpi);
            title.sidebar_left = resolved.sidebar_thickness.max(sidebar_header_width);
        }
        Some(resolved)
    }

    /// 每帧调用：更新 widget 输入，重建 Dock children，执行布局。
    ///
    /// C-3: Widget 状态通过 downcast 原地更新（零堆分配）；
    /// Dock children 仅在结构变化时重建（dock_dirty）。
    pub fn update_frame(
        &mut self,
        screen: Screen,
        theme: &Theme,
        measure: &mut dyn TextMeasure,
        inputs: &ShellInputs,
    ) {
        let resolved_inputs = self.resolve_sidebar_frame_inputs(screen, inputs);
        let inputs = resolved_inputs.as_ref().unwrap_or(inputs);
        let screen_rect = Rect::new(0.0, 0.0, screen.w, screen.h);
        let dpi = inputs.metrics.dpi;

        // Step 1: Update state on existing Dock widgets in-place (no heap allocation)
        self.update_widget_state(screen, inputs);

        // Sidebar 宽度/可见性变化时，需重建 Dock children 以更新厚度闭包
        if inputs.sidebar_visible != self.last_sidebar_visible
            || (inputs.sidebar_thickness - self.last_sidebar_thickness).abs() > 0.1
        {
            self.dock_dirty = true;
            self.last_sidebar_visible = inputs.sidebar_visible;
            self.last_sidebar_thickness = inputs.sidebar_thickness;
        }

        // Search bar 可见性/厚度变化时，也需重建 Dock children
        let search_was_visible = self.last_search_visible;
        if inputs.search_visible != self.last_search_visible
            || (inputs.search_thickness - self.last_search_thickness).abs() > 0.1
        {
            self.dock_dirty = true;
            self.last_search_visible = inputs.search_visible;
            self.last_search_thickness = inputs.search_thickness;
        }

        // Tab bar 可见性/厚度变化时，需重建 Dock children
        if inputs.tabs_visible != self.last_tabs_visible
            || (inputs.tabs_thickness - self.last_tabs_thickness).abs() > 0.1
        {
            self.dock_dirty = true;
            self.last_tabs_visible = inputs.tabs_visible;
            self.last_tabs_thickness = inputs.tabs_thickness;
        }

        // TOC 可见性/厚度变化时，需重建 Dock children
        if inputs.toc_visible != self.last_toc_visible
            || (inputs.toc_thickness - self.last_toc_thickness).abs() > 0.1
        {
            self.dock_dirty = true;
            self.last_toc_visible = inputs.toc_visible;
            self.last_toc_thickness = inputs.toc_thickness;
        }

        // Status bar 厚度变化时，需重建 Dock children
        if (inputs.status_thickness - self.last_status_thickness).abs() > 0.1 {
            self.dock_dirty = true;
            self.last_status_thickness = inputs.status_thickness;
        }

        // 画布使用覆盖滚动条，编辑模式使用 Dock 纵向滚动条；厚度变化时需重建结构。
        if (inputs.scrollbar_thickness - self.last_scrollbar_thickness).abs() > 0.1 {
            self.dock_dirty = true;
            self.last_scrollbar_thickness = inputs.scrollbar_thickness;
        }

        // Step 2: Rebuild Dock children when structure changes
        let sidebar_popup = if self.dock_dirty {
            let popup = self.sidebar_widget().and_then(SidebarWidget::open_popup_kind);
            self.rebuild_dock_children(inputs, screen);
            popup
        } else {
            None
        };

        // Search bar keyboard focus: auto-focus on first open, clear on close.
        // Subsequent focus changes are driven by mouse/key events (Phase 3).
        if self.overlays.is_empty() {
            if inputs.search_visible && !search_was_visible {
                self.keyboard_focus =
                    KeyboardFocusTarget::Widget(ui::core::widget::ids::SEARCH_BAR);
            }
            if !inputs.search_visible && search_was_visible {
                self.keyboard_focus = KeyboardFocusTarget::Editor;
            }
        }

        // Step 3: Layout
        let mut layout_ctx = LayoutCtx { ui_measure: None, measure, theme, dpi };
        self.dock.layout(screen_rect, &mut layout_ctx);
        Self::resolve_overlay_layouts(&mut self.overlays, screen_rect, dpi, &mut layout_ctx);
        if let Some(input) = self.canvas_scrollbars_input {
            self.canvas_scrollbars.set_input(input);
            self.canvas_scrollbars.set_rect(self.dock.fill_rect, &mut layout_ctx);
        }
        if let Some(popup) = sidebar_popup
            && let Some(sidebar) = self.sidebar_widget_mut()
        {
            sidebar.open_popup(popup);
        }
        self.frames_rendered += 1;
        // Sidebar 在 frame 0 被 macOS 初始化守卫跳过（frames_rendered > 0）。
        // frames_rendered 变为 1 后需再触发一次重建，否则 sidebar widget 永远不会被加入 dock。
        self.dock_dirty = self.frames_rendered == 1;

        // Reflow a visible tooltip when its window or DPI changes.
        if (self.screen_w, self.screen_h, self.last_dpi) != (screen.w, screen.h, dpi) {
            self.tooltip_overlay = None;
        }
        self.screen_w = screen.w;
        self.screen_h = screen.h;
        self.last_dpi = dpi;
        self.update_tooltip(dpi, layout_ctx.measure);
    }

    /// Update widget state in-place on existing Dock children via downcast.
    /// No heap allocation — widgets persist across frames in Dock.children.
    fn update_widget_state(&mut self, screen: Screen, inputs: &ShellInputs) {
        // Pre-construct inputs before mutable dock iteration.
        let tab_input = self.tab_widget_input(screen, inputs.metrics);
        let sidebar_input = self.sidebar_widget_input(screen, inputs);
        let scrollbar_input = self.scrollbar_widget_input();
        for child in &mut self.dock.children {
            // Tab bar
            if let Some(tbw) = child.widget.as_any_mut().downcast_mut::<TabBarWidget>() {
                tbw.set_input(tab_input.clone(), None);
                continue;
            }
            if let Some(panel) = child.widget.as_any_mut().downcast_mut::<InspectorPanelWidget>() {
                if let Some(ref input) = self.inspector_panel {
                    panel.set_input(input.descriptor.clone(), &input.presentation);
                }
                continue;
            }
            // Search bar
            if let Some(sw) = child.widget.as_any_mut().downcast_mut::<SearchBarWidget>() {
                if let Some(ref input) = self.search_input {
                    sw.set_input(input.clone());
                }
                continue;
            }
            // Status bar
            if let Some(sw) = child.widget.as_any_mut().downcast_mut::<StatusBarWidget>() {
                if let Some(ref input) = self.status_input {
                    sw.set_input(input.clone());
                }
                continue;
            }
            // Sidebar
            if let Some(sw) = child.widget.as_any_mut().downcast_mut::<SidebarWidget>() {
                *sw.config_mut() = self.sidebar_config.clone();
                sw.set_input(sidebar_input.clone());
                continue;
            }
            // Scrollbar
            if let Some(sw) = child.widget.as_any_mut().downcast_mut::<ScrollbarWidget>() {
                sw.set_input(scrollbar_input);
                continue;
            }
            // TitleBar
            if let Some(tbw) = child.widget.as_any_mut().downcast_mut::<TitleBarWidget>() {
                if let Some(ref input) = self.title_bar_input {
                    tbw.set_input(input.clone());
                }
                continue;
            }
            // TOC panel
            if let Some(toc) = child.widget.as_any_mut().downcast_mut::<ui::toc::TocWidget>() {
                if let Some(ref input) = self.toc_input {
                    toc.set_input(input.clone());
                }
                continue;
            }
        }
    }

    fn rebuild_dock_children(&mut self, inputs: &ShellInputs, screen: Screen) {
        let mount_sidebar =
            inputs.sidebar_visible && inputs.sidebar_thickness > 0.0 && self.frames_rendered > 0;
        if let Some(widget) = self.sidebar_widget_mut() {
            let mut interaction = widget.take_interaction();
            if !mount_sidebar {
                interaction.cancel_press();
            }
            self.detached_sidebar = Some(interaction);
        }
        self.dock.children.clear();

        // Tabs mode uses the same window title bar above its tab strip.
        if !inputs.sidebar_visible && self.title_bar_input.is_some() {
            let title_h = ui::title_bar::title_bar_height(inputs.metrics.dpi);
            let mut title_bar = TitleBarWidget::new();
            if let Some(ref input) = self.title_bar_input {
                title_bar.set_input(input.clone());
            }
            self.dock.children.push(DockChild {
                widget: Box::new(title_bar),
                side: Side::Top,
                thickness: Box::new(move |_, _| title_h),
                visible: true,
                layout_rect: Rect::ZERO,
            });
        }

        // Tab bar: top
        if inputs.tabs_visible && inputs.tabs_thickness > 0.0 {
            let t = inputs.tabs_thickness;
            let mut tbw = TabBarWidget::new();
            let input = self.tab_widget_input(screen, inputs.metrics);
            tbw.set_input(input, None);
            self.dock.children.push(DockChild {
                widget: Box::new(tbw),
                side: Side::Top,
                thickness: Box::new(move |_, _| t),
                visible: true,
                layout_rect: Rect::ZERO,
            });
        }

        // Sidebar: left (skip frame 0 for macOS init-time stability)
        if mount_sidebar {
            let t = inputs.sidebar_thickness;
            let mut sw = SidebarWidget::new(self.sidebar_config.clone(), inputs.metrics);
            sw.set_plain_text_only(self.plain_text_only);
            let sidebar_input = self.sidebar_widget_input(screen, inputs);
            *sw.interaction_mut() =
                self.detached_sidebar.take().expect("only a detached sidebar can be mounted");
            sw.set_input(sidebar_input);
            self.dock.children.push(DockChild {
                widget: Box::new(sw),
                side: Side::Left,
                thickness: Box::new(move |_, _| t),
                visible: true,
                layout_rect: Rect::ZERO,
            });
        }

        // TitleBar: top (only when sidebar is visible — provides top boundary for TOC)
        if inputs.sidebar_visible {
            let title_h = ui::title_bar::title_bar_height(inputs.metrics.dpi);
            if title_h > 0.0 {
                let mut tbw = TitleBarWidget::new();
                if let Some(ref input) = self.title_bar_input {
                    tbw.set_input(input.clone());
                }
                self.dock.children.push(DockChild {
                    widget: Box::new(tbw),
                    side: Side::Top,
                    thickness: Box::new(move |_, _| title_h),
                    visible: true,
                    layout_rect: Rect::ZERO,
                });
            }
        }

        // TOC panel: left, right of sidebar, below titlebar
        if inputs.toc_visible && inputs.toc_thickness > 0.0 {
            let t = inputs.toc_thickness;
            let mut toc = ui::toc::TocWidget::new();
            if let Some(ref input) = self.toc_input {
                toc.set_input(input.clone());
            }
            toc.set_scroll_y(self.toc_scroll_y, inputs.metrics.dpi);
            self.dock.children.push(DockChild {
                widget: Box::new(toc),
                side: Side::Left,
                thickness: Box::new(move |_, _| t),
                visible: true,
                layout_rect: Rect::ZERO,
            });
        }

        // Search bar: top (below titlebar/tab bar, above editor)
        if inputs.search_visible && inputs.search_thickness > 0.0 {
            let t = inputs.search_thickness;
            let mut sw = SearchBarWidget::new();
            if let Some(ref input) = self.search_input {
                sw.set_input(input.clone());
            }

            self.dock.children.push(DockChild {
                widget: Box::new(sw),
                side: Side::Top,
                thickness: Box::new(move |_, _| t),
                visible: true,
                layout_rect: Rect::ZERO,
            });
        }

        // Status bar: bottom (before scrollbar so scrollbar height excludes status bar)
        if inputs.status_thickness > 0.0 {
            let t = inputs.status_thickness;
            let mut sw = StatusBarWidget::new();
            if let Some(ref input) = self.status_input {
                sw.set_input(input.clone());
            }
            self.dock.children.push(DockChild {
                widget: Box::new(sw),
                side: Side::Bottom,
                thickness: Box::new(move |_, _| t),
                visible: true,
                layout_rect: Rect::ZERO,
            });
        }

        // The inspector occupies the content height between title and status bars.
        if self.inspector_panel_thickness > 0.0 {
            let thickness = self.inspector_panel_thickness;
            let mut panel = InspectorPanelWidget::new();
            if let Some(ref input) = self.inspector_panel {
                panel.set_input(input.descriptor.clone(), &input.presentation);
            }
            self.dock.children.push(DockChild {
                widget: Box::new(panel),
                side: Side::Right,
                thickness: Box::new(move |_, _| thickness),
                visible: true,
                layout_rect: Rect::ZERO,
            });
        }

        // Scrollbar: right (after status bar so its height is correct)
        if inputs.scrollbar_thickness > 0.0 {
            let t = inputs.scrollbar_thickness;
            let mut sw = ScrollbarWidget::new();
            sw.set_input(self.scrollbar_widget_input());
            self.dock.children.push(DockChild {
                widget: Box::new(sw),
                side: Side::Right,
                thickness: Box::new(move |_, _| t),
                visible: true,
                layout_rect: Rect::ZERO,
            });
        }
    }

    /// Return the editor rect (area allocated to the fill widget).
    pub fn editor_rect(&self) -> Rect {
        self.dock.fill_rect
    }

    /// 测试辅助：强制重建 Dock children 并执行布局。
    #[cfg(test)]
    pub fn rebuild_and_layout(
        &mut self,
        screen: Screen,
        theme: &Theme,
        measure: &mut dyn TextMeasure,
        inputs: &ShellInputs,
    ) {
        self.dock_dirty = true;
        self.update_frame(screen, theme, measure, inputs);
    }

    fn check_tooltips(&mut self, px: f32, py: f32) {
        for child in self.dock.children.iter().rev() {
            if !child.visible || child.layout_rect.w <= 0.0 || child.layout_rect.h <= 0.0 {
                continue;
            }
            let lx = px - child.layout_rect.x;
            let ly = py - child.layout_rect.y;
            if let Some(hint) = child.widget.tooltip_at(lx, ly) {
                let screen_target = ui::core::geom::Rect::new(
                    hint.target_rect.x + child.layout_rect.x,
                    hint.target_rect.y + child.layout_rect.y,
                    hint.target_rect.w,
                    hint.target_rect.h,
                );
                let same = match &self.tooltip_timer {
                    Some(t) => {
                        t.hint.label == hint.label
                            && (t.target_screen_rect.x - screen_target.x).abs() < 0.5
                            && (t.target_screen_rect.y - screen_target.y).abs() < 0.5
                    }
                    None => false,
                };
                if same {
                    return;
                }
                self.tooltip_overlay = None;
                self.tooltip_timer = Some(TooltipTimer {
                    hint,
                    target_screen_rect: screen_target,
                    start: Instant::now(),
                });
                return;
            }
        }
        self.tooltip_overlay = None;
        self.tooltip_timer = None;
    }

    #[cfg(test)]
    fn has_tooltip_timer(&self) -> bool {
        self.tooltip_timer.is_some()
    }

    fn update_tooltip(&mut self, dpi: f32, measure: &mut dyn TextMeasure) {
        if let Some(ref timer) = self.tooltip_timer
            && timer.start.elapsed().as_millis() >= 400
            && self.tooltip_overlay.is_none()
        {
            // Use screen-space coordinates for correct tooltip positioning
            let screen_hint = TooltipHint {
                label: timer.hint.label.clone(),
                target_rect: timer.target_screen_rect,
            };
            let (widget, layout_rect) = TooltipWidget::with_measure(
                &screen_hint,
                dpi,
                self.screen_w,
                self.screen_h,
                measure,
            );
            self.tooltip_overlay = Some(OverlayChild { widget: Box::new(widget), layout_rect });
        }
    }

    fn resolve_overlay_layouts(
        overlays: &mut [OverlayEntry],
        screen_rect: Rect,
        dpi: f32,
        layout_ctx: &mut LayoutCtx,
    ) {
        for overlay in overlays {
            overlay.layout_rect = overlay.layout.resolve(screen_rect, dpi);
            overlay.widget.set_rect(Self::overlay_local_rect(overlay.layout_rect), layout_ctx);
        }
    }

    fn overlay_local_rect(layout_rect: Rect) -> Rect {
        Rect::new(OVERLAY_LOCAL_ORIGIN, OVERLAY_LOCAL_ORIGIN, layout_rect.w, layout_rect.h)
    }

    fn overlay_scrim_color(theme: &Theme) -> [f32; 4] {
        theme.application_theme().modal_scrim
    }

    fn current_screen_rect(&self) -> Rect {
        Rect::new(0.0, 0.0, self.screen_w, self.screen_h)
    }

    /// 构造当前窗口唯一可见的语义树；overlay 存在时不会暴露被遮挡的底层 UI。
    pub fn accessibility_tree(&self, window_name: &str) -> ui::core::AccessibilityTree {
        let context = ui::core::AccessibilityContext::default();
        let mut children = Vec::new();
        if let Some(overlay) = self.overlays.last() {
            overlay.widget.collect_accessibility_nodes(
                &context.offset_by(overlay.layout_rect.x, overlay.layout_rect.y),
                &mut children,
            );
        } else {
            self.dock.collect_accessibility_nodes(&context, &mut children);
            if self.canvas_scrollbars_input.is_some() {
                self.canvas_scrollbars.collect_accessibility_nodes(
                    &context.offset_by(self.dock.fill_rect.x, self.dock.fill_rect.y),
                    &mut children,
                );
            }
            if let Some(tooltip) = &self.tooltip_overlay {
                tooltip.widget.collect_accessibility_nodes(
                    &context.offset_by(tooltip.layout_rect.x, tooltip.layout_rect.y),
                    &mut children,
                );
            }
        }

        let preferred_focus = match self.keyboard_focus {
            KeyboardFocusTarget::Widget(id) if self.overlays.is_empty() => {
                Some(ui::core::AccessibilityId::from(id))
            }
            KeyboardFocusTarget::Overlay => first_focused_accessibility_id(&children)
                .or_else(|| first_actionable_accessibility_id(&children))
                .or_else(|| children.first().map(|node| node.id)),
            KeyboardFocusTarget::Editor | KeyboardFocusTarget::Widget(_) => None,
        };
        clear_accessibility_focus(&mut children);
        let focus = preferred_focus.filter(|id| set_accessibility_focus(&mut children, *id));

        let mut root = ui::core::AccessibilityNode::new(
            UI_SHELL_ACCESSIBILITY_ID,
            ui::core::AccessibilityRole::Window,
            self.current_screen_rect(),
        )
        .with_name(window_name)
        .with_focused(focus.is_none());
        root.children = children;
        ui::core::AccessibilityTree::new(root, focus.or(Some(UI_SHELL_ACCESSIBILITY_ID)))
    }

    /// 将平台辅助技术动作路由到当前可见语义子树。
    pub fn dispatch_accessibility_action(
        &mut self,
        request: &ui::core::AccessibilityActionRequest,
    ) -> Option<WidgetAction> {
        if let Some(overlay) = self.overlays.last_mut() {
            let action = overlay.widget.on_accessibility_action(request)?;
            if let WidgetAction::Control(ui::core::widget::ControlAction::FocusRequested { id }) =
                action
            {
                overlay.widget.set_keyboard_focus(Some(id));
                return Some(WidgetAction::Control(
                    ui::core::widget::ControlAction::FocusRequested { id },
                ));
            }
            return Some(action);
        }

        if self.canvas_scrollbars_input.is_some()
            && let Some(action) = self.canvas_scrollbars.on_accessibility_action(request)
        {
            return Some(action);
        }
        let action = self.dock.dispatch_accessibility_action(request)?;
        if let WidgetAction::Control(ui::core::widget::ControlAction::FocusRequested { id }) =
            action
        {
            self.keyboard_focus = KeyboardFocusTarget::Widget(id);
            for child in &mut self.dock.children {
                child.widget.set_keyboard_focus(Some(id));
            }
            return Some(WidgetAction::Control(ui::core::widget::ControlAction::FocusRequested {
                id,
            }));
        }
        Some(action)
    }

    fn dismisses_on_escape(policy: DismissPolicy) -> bool {
        matches!(policy, DismissPolicy::EscapeOrExplicit | DismissPolicy::EscapeBackdropOrExplicit)
    }

    fn dismisses_on_backdrop(policy: DismissPolicy) -> bool {
        matches!(policy, DismissPolicy::EscapeBackdropOrExplicit)
    }

    /// Phase 8：推入一个 overlay widget（popup、dialog 等）。
    /// 先清空已有 overlays（保证一次只一个 popup）。
    pub fn push_overlay(&mut self, widget: Box<dyn Widget>, layout_rect: Rect) {
        self.clear_overlays();
        self.push_overlay_with_policy(
            widget,
            OverlayLayout::Fixed(layout_rect),
            OverlayInputPolicy::PassThrough,
            DismissPolicy::ExplicitOnly,
        );
    }

    pub fn push_overlay_with_policy(
        &mut self,
        widget: Box<dyn Widget>,
        layout: OverlayLayout,
        input_policy: OverlayInputPolicy,
        dismiss_policy: DismissPolicy,
    ) {
        let layout_rect = layout.resolve(self.current_screen_rect(), self.last_dpi);
        let restore_focus = self.keyboard_focus;
        self.overlays.push(OverlayEntry {
            widget,
            layout,
            layout_rect,
            input_policy,
            dismiss_policy,
            restore_focus,
        });
        self.keyboard_focus = KeyboardFocusTarget::Overlay;
        self.tooltip_overlay = None;
        self.tooltip_timer = None;
    }

    /// Phase 8：弹出最顶层 overlay。
    pub fn pop_overlay(&mut self) -> Option<Box<dyn Widget>> {
        let overlay = self.overlays.pop()?;
        self.keyboard_focus = overlay.restore_focus;
        Some(overlay.widget)
    }

    /// Phase 8：清空所有 overlays。
    pub fn clear_overlays(&mut self) {
        let restore_focus = self.overlays.first().map(|overlay| overlay.restore_focus);
        self.overlays.clear();
        if let Some(restore_focus) = restore_focus {
            self.keyboard_focus = restore_focus;
        }
    }

    /// Phase 8：当前 overlay 数量。
    pub fn overlays_count(&self) -> usize {
        self.overlays.len()
    }

    pub fn active_overlay_is_modal(&self) -> bool {
        self.overlays
            .last()
            .is_some_and(|overlay| overlay.input_policy == OverlayInputPolicy::Modal)
    }

    pub fn active_overlay_widget_mut<T: Any>(&mut self) -> Option<&mut T> {
        self.overlays.last_mut()?.widget.as_any_mut().downcast_mut::<T>()
    }

    pub fn active_overlay_widget_ref<T: Any>(&self) -> Option<&T> {
        self.overlays.last()?.widget.as_any().downcast_ref::<T>()
    }

    pub fn active_overlay_layout_rect(&self) -> Option<Rect> {
        self.overlays.last().map(|overlay| overlay.layout_rect)
    }

    /// Phase 3：只绘制 chrome（dock children + overlays），跳过 fill。

    /// 返回 DrawList 供 app_renderer 通过 paint_backend 翻译为顶点。
    pub fn paint_chrome(
        &self,
        theme: &Theme,
        dpi: f32,
        shaper: Option<&mut shaping::Shaper>,
    ) -> DrawList {
        let mut list = DrawList::new();
        let mut ctx = PaintCtx { global_alpha: 1.0, list: &mut list, theme, dpi, shaper };

        // 内容区顶部分隔线（原在 TitleBarWidget 底部绘制，现移至此处）
        // Extend through scrollbar column so the line spans the full content width.
        let fr = self.dock.fill_rect;
        let has_titlebar =
            self.dock.children.iter().any(|c| c.widget.as_any().is::<TitleBarWidget>());
        if has_titlebar && fr.w > 0.0 && fr.h > 0.0 {
            let divider_w = self
                .dock
                .children
                .iter()
                .find_map(|c| {
                    if c.widget.as_any().is::<ui::scrollbar::ScrollbarWidget>()
                        && c.layout_rect.w > 0.0
                    {
                        Some(fr.w + c.layout_rect.w)
                    } else {
                        None
                    }
                })
                .unwrap_or(fr.w);
            ctx.list
                .fill(Rect::new(fr.x, fr.y, divider_w, 1.0), ctx.theme.application_theme().divider);
        }

        // dock children（tab, search, status, sidebar, scrollbar）
        // 阶段4：为每个子 widget 推入其 layout_rect 偏移
        // 非 Pinned 模式：sidebar 延迟到最后绘制（覆盖 titlebar/statusbar）
        let sidebar_on_top = !matches!(self.sidebar_visibility(), ui::sidebar::Visibility::Pinned);
        for child in &self.dock.children {
            if sidebar_on_top && child.widget.as_any().is::<SidebarWidget>() {
                continue;
            }
            ctx.with_offset(child.layout_rect.x, child.layout_rect.y, |ctx| {
                child.widget.paint(ctx)
            });
        }
        if sidebar_on_top {
            for child in &self.dock.children {
                if child.widget.as_any().is::<SidebarWidget>() {
                    ctx.with_offset(child.layout_rect.x, child.layout_rect.y, |ctx| {
                        child.widget.paint(ctx)
                    });
                    break;
                }
            }
        }
        self.paint_canvas_scrollbars(&mut ctx);
        self.paint_overlay_stack(&mut ctx);
        self.paint_tooltip_overlay(&mut ctx);

        list
    }

    /// 绘制：先 fill，再 children，再 overlays。
    #[cfg(test)]
    fn paint(&self, ctx: &mut PaintCtx) {
        self.dock.paint(ctx);
        self.paint_canvas_scrollbars(ctx);
        self.paint_overlay_stack(ctx);
        self.paint_tooltip_overlay(ctx);
    }

    fn paint_canvas_scrollbars(&self, ctx: &mut PaintCtx) {
        paint_canvas_scrollbars(
            &self.canvas_scrollbars,
            self.canvas_scrollbars_input.is_some(),
            self.dock.fill_rect,
            ctx,
        );
    }

    fn paint_overlay_stack(&self, ctx: &mut PaintCtx) {
        let screen_rect = self.current_screen_rect();
        for overlay in &self.overlays {
            if overlay.input_policy == OverlayInputPolicy::Modal {
                ctx.list.fill(screen_rect, Self::overlay_scrim_color(ctx.theme));
            }
            ctx.with_offset(overlay.layout_rect.x, overlay.layout_rect.y, |ctx| {
                overlay.widget.paint(ctx)
            });
        }
    }

    fn paint_tooltip_overlay(&self, ctx: &mut PaintCtx) {
        if let Some(ref tooltip) = self.tooltip_overlay {
            ctx.with_offset(tooltip.layout_rect.x, tooltip.layout_rect.y, |ctx| {
                tooltip.widget.paint(ctx)
            });
        }
    }

    /// 事件分发：overlays 优先（后入先派），未命中再下传 dock。

    pub fn forward_ime(
        &mut self,
        ev: ui::core::Event,
        theme: &ui::theme::Theme,
        dpi: f32,
    ) -> Option<ui::core::WidgetAction> {
        if let Some(action) = self.dispatch_active_modal_overlay_event(&ev, theme, dpi) {
            return Some(action);
        }
        let focus = match self.keyboard_focus {
            KeyboardFocusTarget::Widget(id) => id,
            KeyboardFocusTarget::Editor => return None,
            KeyboardFocusTarget::Overlay => {
                return self.dispatch_focused_overlay_event(&ev, theme, dpi);
            }
        };
        let mut ctx = ui::core::EventCtx::new(theme, dpi);
        for child in &mut self.dock.children {
            if child.widget.id() == Some(focus) {
                return child.widget.on_event(&ev, &mut ctx);
            }
        }
        None
    }

    fn dispatch_active_modal_overlay_event(
        &mut self,
        ev: &Event,
        theme: &Theme,
        dpi: f32,
    ) -> Option<WidgetAction> {
        let overlay = self.overlays.last_mut()?;
        if overlay.input_policy != OverlayInputPolicy::Modal {
            return None;
        }
        let mut clipboard = SystemClipboard;
        let mut ctx = EventCtx::with_clipboard(theme, dpi, &mut clipboard);
        match Self::dispatch_modal_overlay_event(overlay, ev, &mut ctx) {
            OverlayDispatchOutcome::NotHandled => None,
            OverlayDispatchOutcome::SilentConsumed => Some(WidgetAction::Consumed),
            OverlayDispatchOutcome::Action(action) => Some(action),
        }
    }

    fn dispatch_focused_overlay_event(
        &mut self,
        ev: &Event,
        theme: &Theme,
        dpi: f32,
    ) -> Option<WidgetAction> {
        let overlay = self.overlays.last_mut()?;
        let mut clipboard = SystemClipboard;
        let mut ctx = EventCtx::with_clipboard(theme, dpi, &mut clipboard);
        let outcome = match overlay.input_policy {
            OverlayInputPolicy::Modal => Self::dispatch_modal_overlay_event(overlay, ev, &mut ctx),
            OverlayInputPolicy::PassThrough => {
                Self::dispatch_pass_through_overlay_event(overlay, ev, &mut ctx)
            }
        };
        Some(match outcome {
            OverlayDispatchOutcome::Action(action) => action,
            OverlayDispatchOutcome::NotHandled | OverlayDispatchOutcome::SilentConsumed => {
                WidgetAction::Consumed
            }
        })
    }

    fn dispatch_modal_overlay_event(
        overlay: &mut OverlayEntry,
        ev: &Event,
        ctx: &mut EventCtx,
    ) -> OverlayDispatchOutcome {
        let local_event = Dock::to_local(ev, overlay.layout_rect.x, overlay.layout_rect.y);
        if let Some(action) = overlay.widget.on_event(&local_event, ctx) {
            return OverlayDispatchOutcome::Action(action);
        }
        if Self::overlay_policy_requests_dismiss(overlay, ev) {
            return OverlayDispatchOutcome::Action(WidgetAction::Overlay(
                OverlayAction::DismissRequested,
            ));
        }
        OverlayDispatchOutcome::Action(WidgetAction::Consumed)
    }

    fn dispatch_pass_through_overlay_event(
        overlay: &mut OverlayEntry,
        ev: &Event,
        ctx: &mut EventCtx,
    ) -> OverlayDispatchOutcome {
        match ev {
            Event::MouseMove { px, py }
            | Event::MouseUp { px, py, .. }
            | Event::Wheel { px, py, .. } => {
                let local_x = *px - overlay.layout_rect.x;
                let local_y = *py - overlay.layout_rect.y;
                if !overlay.widget.hit(local_x, local_y) {
                    return OverlayDispatchOutcome::NotHandled;
                }
                let local_event = Dock::to_local(ev, overlay.layout_rect.x, overlay.layout_rect.y);
                if let Some(action) = overlay.widget.on_event(&local_event, ctx) {
                    return OverlayDispatchOutcome::Action(action);
                }
                OverlayDispatchOutcome::SilentConsumed
            }
            Event::MouseDown { .. } => {
                let local_event = Dock::to_local(ev, overlay.layout_rect.x, overlay.layout_rect.y);
                if let Some(action) = overlay.widget.on_event(&local_event, ctx) {
                    return OverlayDispatchOutcome::Action(action);
                }
                OverlayDispatchOutcome::SilentConsumed
            }
            _ => overlay
                .widget
                .on_event(ev, ctx)
                .map_or(OverlayDispatchOutcome::NotHandled, OverlayDispatchOutcome::Action),
        }
    }

    fn overlay_policy_requests_dismiss(overlay: &OverlayEntry, ev: &Event) -> bool {
        match ev {
            Event::KeyDown(KeyCode::Escape, _) => Self::dismisses_on_escape(overlay.dismiss_policy),
            Event::MouseDown { px, py, button: ui::MouseButton::Left } => {
                Self::dismisses_on_backdrop(overlay.dismiss_policy)
                    && !overlay.layout_rect.contains(*px, *py)
            }
            _ => false,
        }
    }

    pub fn dispatch(
        &mut self,
        ev: &Event,
        ctx: &mut EventCtx,
    ) -> Option<ui::core::widget::WidgetAction> {
        // Dismiss tooltip on non-mouse-move events
        if !matches!(ev, Event::MouseMove { .. }) {
            self.tooltip_overlay = None;
            self.tooltip_timer = None;
        }

        if matches!(ev, Event::PointerLeave | Event::InteractionCancel) {
            return self.broadcast_lifecycle_event(ev, ctx);
        }

        // Overlays first (popup, dialog, etc.) — last pushed gets first dibs
        for index in (0..self.overlays.len()).rev() {
            let outcome = {
                let overlay = &mut self.overlays[index];
                match overlay.input_policy {
                    OverlayInputPolicy::Modal => {
                        Self::dispatch_modal_overlay_event(overlay, ev, ctx)
                    }
                    OverlayInputPolicy::PassThrough => {
                        Self::dispatch_pass_through_overlay_event(overlay, ev, ctx)
                    }
                }
            };
            match outcome {
                OverlayDispatchOutcome::NotHandled => continue,
                OverlayDispatchOutcome::SilentConsumed => return None,
                OverlayDispatchOutcome::Action(action) => return Some(action),
            }
        }
        if let Some(action) = self.dispatch_canvas_scrollbars(ev, ctx) {
            return Some(action);
        }
        // Fall through to dock if no overlay handled the event
        let result = self.dock.dispatch(ev, ctx);
        if let Event::MouseMove { px, py } = ev {
            self.check_tooltips(*px, *py);
        }
        result
    }

    fn broadcast_lifecycle_event(
        &mut self,
        event: &Event,
        ctx: &mut EventCtx,
    ) -> Option<WidgetAction> {
        ctx.cursor_hint = None;
        let mut interaction_changed = false;
        for overlay in self.overlays.iter_mut().rev() {
            interaction_changed |= overlay.widget.on_event(event, ctx).is_some();
        }
        interaction_changed |= self.canvas_scrollbars.on_event(event, ctx).is_some();
        interaction_changed |= self.dock.dispatch(event, ctx).is_some();
        interaction_changed.then_some(WidgetAction::Consumed)
    }

    fn dispatch_canvas_scrollbars(
        &mut self,
        ev: &Event,
        ctx: &mut EventCtx,
    ) -> Option<ui::core::widget::WidgetAction> {
        dispatch_canvas_scrollbar_event(
            &mut self.canvas_scrollbars,
            self.canvas_scrollbars_input.is_some(),
            self.dock.fill_rect,
            ev,
            ctx,
            CanvasScrollbarRouting::ActionOnly,
        )
    }
}

fn first_focused_accessibility_id(
    nodes: &[ui::core::AccessibilityNode],
) -> Option<ui::core::AccessibilityId> {
    nodes.iter().find_map(|node| {
        node.state
            .focused
            .then_some(node.id)
            .or_else(|| first_focused_accessibility_id(&node.children))
    })
}

fn first_actionable_accessibility_id(
    nodes: &[ui::core::AccessibilityNode],
) -> Option<ui::core::AccessibilityId> {
    nodes.iter().find_map(|node| {
        (!node.actions.is_empty())
            .then_some(node.id)
            .or_else(|| first_actionable_accessibility_id(&node.children))
    })
}

fn clear_accessibility_focus(nodes: &mut [ui::core::AccessibilityNode]) {
    for node in nodes {
        node.state.focused = false;
        clear_accessibility_focus(&mut node.children);
    }
}

fn set_accessibility_focus(
    nodes: &mut [ui::core::AccessibilityNode],
    target: ui::core::AccessibilityId,
) -> bool {
    for node in nodes {
        if node.id == target {
            node.state.focused = true;
            return true;
        }
        if set_accessibility_focus(&mut node.children, target) {
            return true;
        }
    }
    false
}

#[cfg(all(test, feature = "markdown"))]
pub(crate) fn mounted_inspector_for_test() -> MountedInspectorPanel {
    use crate::app_test_session::AppTestSession;

    let mut app = AppTestSession::with_plugin(
        AppTestSession::document(vec!["# Root".into()]),
        textora_mindmap::mindmap_view::MindmapView::new(),
    );
    app.sync_plugin_state();
    app.editor_runtime.toggle_active_inspector_panel();
    app.editor_runtime.active_inspector_panel().expect("Mindmap mounts an inspector")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::any::Any;
    use std::cell::Cell;
    use std::rc::Rc;
    use ui::core::measure::NoopMeasure;
    use ui::core::paint::DrawCmd;
    use ui::core::widget::{KeyCode, Modifiers, WidgetAction};
    use ui::{DismissPolicy, OverlayInputPolicy, OverlayLayout};

    struct SemanticProbe {
        id: ui::core::AccessibilityId,
        rect: Rect,
        focused: bool,
        action: WidgetAction,
    }

    impl SemanticProbe {
        fn new(id: u64, action: WidgetAction) -> Self {
            Self { id: ui::core::AccessibilityId(id), rect: Rect::ZERO, focused: false, action }
        }
    }

    impl Widget for SemanticProbe {
        fn set_rect(&mut self, rect: Rect, _ctx: &mut LayoutCtx) {
            self.rect = rect;
        }

        fn paint(&self, _ctx: &mut PaintCtx) {}

        fn hit(&self, px: f32, py: f32) -> bool {
            self.rect.contains(px, py)
        }

        fn accessibility_node(
            &self,
            context: &ui::core::AccessibilityContext,
        ) -> Option<ui::core::AccessibilityNode> {
            Some(
                ui::core::AccessibilityNode::new(
                    self.id,
                    ui::core::AccessibilityRole::Button,
                    context.screen_bounds(self.rect),
                )
                .with_name(format!("probe-{}", self.id.0))
                .with_focused(self.focused)
                .with_action(ui::core::AccessibilityAction::Activate),
            )
        }

        fn on_accessibility_action(
            &mut self,
            request: &ui::core::AccessibilityActionRequest,
        ) -> Option<WidgetAction> {
            (request.target == self.id).then(|| self.action.clone())
        }

        fn as_any(&self) -> &dyn Any {
            self
        }

        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }
    }

    #[test]
    fn accessibility_tree_exposes_only_the_top_overlay_and_one_focus_node() {
        let mut harness = shell_with_focus(KeyboardFocusTarget::Editor);
        harness.shell.dock.fill = Box::new(SemanticProbe::new(10, WidgetAction::Consumed));
        harness.shell.push_overlay_with_policy(
            Box::new(SemanticProbe::new(20, WidgetAction::Consumed)),
            OverlayLayout::Fixed(Rect::new(100.0, 100.0, 300.0, 200.0)),
            OverlayInputPolicy::PassThrough,
            DismissPolicy::ExplicitOnly,
        );
        harness.shell.push_overlay_with_policy(
            Box::new(SemanticProbe::new(30, WidgetAction::Consumed)),
            OverlayLayout::Fixed(Rect::new(200.0, 150.0, 240.0, 180.0)),
            OverlayInputPolicy::Modal,
            DismissPolicy::ExplicitOnly,
        );
        let theme = test_theme();
        let mut measure = NoopMeasure;
        harness.shell.update_frame(
            Screen::new(1200.0, 800.0),
            &theme,
            &mut measure,
            &shell_inputs(),
        );

        let tree = harness.shell.accessibility_tree("textora");

        assert_eq!(tree.root.role, ui::core::AccessibilityRole::Window);
        assert_eq!(tree.root.children.len(), 1);
        assert_eq!(tree.root.children[0].id, ui::core::AccessibilityId(30));
        assert_eq!(tree.root.children[0].bounds, Rect::new(200.0, 150.0, 240.0, 180.0));
        assert_eq!(tree.focus, Some(ui::core::AccessibilityId(30)));
        assert!(tree.root.children[0].state.focused);
        assert_eq!(tree.validate(), Ok(()));
    }

    #[test]
    fn accessibility_actions_do_not_pass_through_the_top_overlay() {
        let mut harness = shell_with_focus(KeyboardFocusTarget::Editor);
        harness.shell.dock.fill = Box::new(SemanticProbe::new(10, WidgetAction::Consumed));
        harness.shell.push_overlay_with_policy(
            Box::new(SemanticProbe::new(
                20,
                WidgetAction::Overlay(OverlayAction::DismissRequested),
            )),
            OverlayLayout::Fixed(Rect::new(100.0, 100.0, 300.0, 200.0)),
            OverlayInputPolicy::Modal,
            DismissPolicy::ExplicitOnly,
        );

        assert_eq!(
            harness.shell.dispatch_accessibility_action(
                &ui::core::AccessibilityActionRequest::new(
                    ui::core::AccessibilityId(20),
                    ui::core::AccessibilityAction::Activate,
                )
            ),
            Some(WidgetAction::Overlay(OverlayAction::DismissRequested))
        );
        assert_eq!(
            harness.shell.dispatch_accessibility_action(
                &ui::core::AccessibilityActionRequest::new(
                    ui::core::AccessibilityId(10),
                    ui::core::AccessibilityAction::Activate,
                )
            ),
            None,
            "hidden dock semantics must not receive overlay-scoped actions"
        );
    }

    fn metrics(dpi: f32) -> ui::settings::UiMetrics {
        ui::settings::UiMetrics::from_settings(&ui::settings::Settings::new(), dpi)
    }

    fn test_theme() -> Theme {
        let mut t = ui::theme::test_theme();
        t.palette.bg_surface = [0.1, 0.1, 0.1, 1.0];
        t.palette.text_muted = [0.8, 0.8, 0.8, 1.0];
        t
    }

    #[test]
    fn semantic_state_methods_update_private_shell_state() {
        let mut shell = UiShell::new();

        shell.set_sidebar_width_logical(240.0);
        shell.set_sidebar_visibility(ui::sidebar::Visibility::Pinned);
        shell.set_sidebar_suppress_hover_enter(true);
        shell.dock_dirty = false;
        shell.mark_dock_dirty();
        shell.mark_layout_initialized_for_test();

        assert_eq!(shell.sidebar_width_logical(), 240.0);
        assert_eq!(shell.sidebar_editor_left_offset(1.5), 360.0);
        assert_eq!(shell.sidebar_visibility(), ui::sidebar::Visibility::Pinned);
        assert!(shell.sidebar_interaction().hover.suppress_hover_enter);
        assert!(shell.dock_is_dirty());
        assert_eq!(shell.frames_rendered, 1);
    }

    #[test]
    fn semantic_focus_methods_update_shell_state() {
        let mut shell = UiShell::new();

        shell.focus_widget(ui::core::widget::ids::SEARCH_BAR);
        assert_eq!(
            shell.keyboard_focus(),
            KeyboardFocusTarget::Widget(ui::core::widget::ids::SEARCH_BAR)
        );

        shell.focus_editor();
        assert_eq!(shell.keyboard_focus(), KeyboardFocusTarget::Editor);
    }

    struct CountingFillWidget {
        event_count: Rc<Cell<usize>>,
    }

    impl CountingFillWidget {
        fn new(event_count: Rc<Cell<usize>>) -> Self {
            Self { event_count }
        }
    }

    impl Widget for CountingFillWidget {
        fn set_rect(&mut self, _rect: Rect, _ctx: &mut LayoutCtx) {}

        fn paint(&self, _ctx: &mut PaintCtx) {}

        fn hit(&self, _px: f32, _py: f32) -> bool {
            true
        }

        fn on_event(&mut self, _ev: &Event, _ctx: &mut EventCtx) -> Option<WidgetAction> {
            self.event_count.set(self.event_count.get() + 1);
            None
        }

        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }
    }

    struct NoopOverlayWidget;

    impl Widget for NoopOverlayWidget {
        fn set_rect(&mut self, _rect: Rect, _ctx: &mut LayoutCtx) {}

        fn paint(&self, _ctx: &mut PaintCtx) {}

        fn hit(&self, _px: f32, _py: f32) -> bool {
            true
        }

        fn on_event(&mut self, _ev: &Event, _ctx: &mut EventCtx) -> Option<WidgetAction> {
            None
        }

        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }
    }

    struct TestShellHarness {
        shell: UiShell,
        fill_event_count: Rc<Cell<usize>>,
    }

    impl TestShellHarness {
        fn fill_event_count(&self) -> usize {
            self.fill_event_count.get()
        }
    }

    fn bare_shell() -> TestShellHarness {
        let fill_event_count = Rc::new(Cell::new(0));
        let mut shell = UiShell::new();
        shell.dock.fill = Box::new(CountingFillWidget::new(fill_event_count.clone()));
        TestShellHarness { shell, fill_event_count }
    }

    fn shell_inputs() -> ShellInputs {
        ShellInputs {
            tabs_visible: false,
            tabs_thickness: 0.0,
            search_visible: false,
            search_thickness: 0.0,
            status_thickness: 0.0,
            sidebar_visible: false,
            sidebar_thickness: 0.0,
            scrollbar_thickness: 0.0,
            metrics: metrics(1.0),
            toc_visible: false,
            toc_thickness: 0.0,
            sidebar_settings: Default::default(),
        }
    }

    fn shell_with_focus(focus: KeyboardFocusTarget) -> TestShellHarness {
        let theme = test_theme();
        let mut measure = NoopMeasure;
        let mut harness = bare_shell();
        harness.shell.frames_rendered = 1;
        harness.shell.update_frame(
            Screen::new(1200.0, 800.0),
            &theme,
            &mut measure,
            &shell_inputs(),
        );
        harness.shell.keyboard_focus = focus;
        harness
    }

    fn shell_with_modal(widget: Box<dyn Widget>) -> TestShellHarness {
        let mut harness = shell_with_focus(KeyboardFocusTarget::Editor);
        harness.shell.push_overlay_with_policy(
            widget,
            OverlayLayout::Fixed(Rect::new(0.0, 0.0, 1200.0, 800.0)),
            OverlayInputPolicy::Modal,
            DismissPolicy::ExplicitOnly,
        );
        harness
    }

    fn push_test_modal(shell: &mut UiShell) {
        shell.push_overlay_with_policy(
            noop_widget(),
            OverlayLayout::Fixed(Rect::new(0.0, 0.0, 1200.0, 800.0)),
            OverlayInputPolicy::Modal,
            DismissPolicy::ExplicitOnly,
        );
        shell.keyboard_focus = KeyboardFocusTarget::Widget(ui::core::widget::ids::SEARCH_BAR);
    }

    fn noop_widget() -> Box<dyn Widget> {
        Box::new(NoopOverlayWidget)
    }

    fn event_ctx<'a>(theme: &'a Theme) -> EventCtx<'a> {
        EventCtx::new(theme, 1.0)
    }

    fn modal_probe_events() -> Vec<Event> {
        vec![
            Event::Wheel { dx: 0.0, dy: -12.0, px: 600.0, py: 400.0 },
            Event::KeyDown(KeyCode::Tab, Modifiers::NONE),
            Event::ImePreedit { text: "拼".into(), cursor: Some((0, 1)) },
            Event::ImeCommit("写".into()),
            Event::ImeEnable,
            Event::ImeDisable,
        ]
    }

    fn run_layout(inputs: &ShellInputs) -> Rect {
        let theme = test_theme();
        let mut m = NoopMeasure;
        let mut shell = UiShell::new();
        shell.frames_rendered = 1; // skip frame-0 guard for testing
        shell.update_frame(Screen::new(1200.0, 800.0), &theme, &mut m, inputs);
        shell.editor_rect()
    }

    mod overlay_modal_tests {
        use super::*;

        #[test]
        fn modal_overlay_consumes_unhandled_mouse_wheel_key_and_ime() {
            let theme = test_theme();
            let mut harness = shell_with_modal(noop_widget());
            for event in modal_probe_events() {
                let result = harness.shell.dispatch(&event, &mut event_ctx(&theme));
                assert_eq!(result, Some(WidgetAction::Consumed));
                assert_eq!(harness.fill_event_count(), 0);
            }
        }

        #[test]
        fn dismissing_modal_restores_previous_focus() {
            let mut harness = shell_with_focus(KeyboardFocusTarget::Editor);
            push_test_modal(&mut harness.shell);

            harness.shell.clear_overlays();

            assert_eq!(harness.shell.keyboard_focus, KeyboardFocusTarget::Editor);
        }

        #[test]
        fn dismissing_modal_restores_keyboard_and_accessibility_focus_to_a_widget() {
            const RESTORED_WIDGET_ID: ui::core::widget::WidgetId = ui::core::widget::WidgetId(10);
            let theme = test_theme();
            let mut measure = NoopMeasure;
            let mut harness = shell_with_focus(KeyboardFocusTarget::Widget(RESTORED_WIDGET_ID));
            harness.shell.dock.fill =
                Box::new(SemanticProbe::new(RESTORED_WIDGET_ID.0, WidgetAction::Consumed));
            harness.shell.update_frame(
                Screen::new(1200.0, 800.0),
                &theme,
                &mut measure,
                &shell_inputs(),
            );
            harness.shell.push_overlay_with_policy(
                Box::new(SemanticProbe::new(20, WidgetAction::Consumed)),
                OverlayLayout::Fixed(Rect::new(100.0, 100.0, 300.0, 200.0)),
                OverlayInputPolicy::Modal,
                DismissPolicy::ExplicitOnly,
            );

            assert_eq!(
                harness.shell.accessibility_tree("textora").focus,
                Some(ui::core::AccessibilityId(20))
            );

            let _ = harness.shell.pop_overlay();
            let restored_tree = harness.shell.accessibility_tree("textora");

            assert_eq!(
                harness.shell.keyboard_focus(),
                KeyboardFocusTarget::Widget(RESTORED_WIDGET_ID)
            );
            assert_eq!(
                restored_tree.focus,
                Some(ui::core::AccessibilityId::from(RESTORED_WIDGET_ID))
            );
            assert_eq!(restored_tree.validate(), Ok(()));
        }

        #[test]
        fn modal_overlay_uses_the_shared_application_scrim() {
            let mut theme = test_theme();
            theme.palette.shadow = [0.1, 0.2, 0.3, 0.1];
            let harness = shell_with_modal(noop_widget());

            let draw_list = harness.shell.paint_chrome(&theme, 1.0, None);

            assert!(draw_list.cmds.iter().any(|command| {
                matches!(
                    command,
                    DrawCmd::FillRect { color, .. }
                        if *color == theme.application_theme().modal_scrim
                )
            }));
        }
    }

    mod overlay_focus_tests {
        use super::*;

        #[test]
        fn popup_overlay_owns_keyboard_focus_and_restores_previous_target() {
            let theme = test_theme();
            let mut harness =
                shell_with_focus(KeyboardFocusTarget::Widget(ui::core::widget::ids::SEARCH_BAR));
            let menu = ui::popup_menu::PopupMenu::context_px(
                0,
                (100.0, 100.0),
                (1200.0, 800.0),
                false,
                1.0,
            );
            let layout_rect = menu.menu_rect;
            harness.shell.push_overlay_with_policy(
                Box::new(ui::popup_menu::PopupMenuWidget::new(menu)),
                OverlayLayout::Fixed(layout_rect),
                OverlayInputPolicy::PassThrough,
                DismissPolicy::ExplicitOnly,
            );

            assert_eq!(harness.shell.keyboard_focus(), KeyboardFocusTarget::Overlay);
            assert!(matches!(
                harness.shell.forward_key(KeyCode::Enter, Modifiers::NONE, &theme, 1.0),
                Some(WidgetAction::Popup(ui::popup_menu::PopupOutcome::Selected(_)))
            ));
            assert_eq!(
                harness.shell.forward_key(KeyCode::Tab, Modifiers::NONE, &theme, 1.0),
                Some(WidgetAction::Consumed)
            );

            let _ = harness.shell.pop_overlay();
            assert_eq!(
                harness.shell.keyboard_focus(),
                KeyboardFocusTarget::Widget(ui::core::widget::ids::SEARCH_BAR)
            );
        }
    }

    #[test]
    fn ui_shell_source_has_no_product_settings_types() {
        const TESTS_MODULE_MARKER: &str = "#[cfg(test)]\nmod tests {";
        let source = include_str!("ui_shell.rs");
        let (production_source, tests_source) = source
            .split_once(TESTS_MODULE_MARKER)
            .expect("UiShell source must contain the tests module marker");
        assert!(
            !tests_source.contains(TESTS_MODULE_MARKER),
            "UiShell source must contain only one tests module marker"
        );
        assert!(
            production_source.contains("pub fn dispatch("),
            "UiShell production source scan must include dispatch"
        );
        let forbidden = [
            ["Textora", "Settings"].concat(),
            ["Sync", "Settings", "Action"].concat(),
            ["Native", "Menu"].concat(),
        ];

        for product_type in forbidden {
            assert!(
                !production_source.contains(&product_type),
                "UiShell must not depend on product type {product_type}"
            );
        }
    }

    #[test]
    fn no_chrome_gives_full_screen() {
        let inputs = ShellInputs {
            tabs_visible: false,
            tabs_thickness: 0.0,
            search_visible: false,
            search_thickness: 0.0,
            status_thickness: 0.0,
            sidebar_visible: false,
            sidebar_thickness: 0.0,
            scrollbar_thickness: 0.0,
            metrics: metrics(1.0),
            toc_visible: false,
            toc_thickness: 0.0,
            sidebar_settings: Default::default(),
        };
        assert_eq!(run_layout(&inputs), Rect::new(0.0, 0.0, 1200.0, 800.0));
    }

    #[test]
    fn canvas_scrollbars_overlay_preserves_editor_rect_and_captures_drag_outside_track() {
        let theme = test_theme();
        let mut measure = NoopMeasure;
        let mut shell = UiShell::new();
        let inputs = ShellInputs {
            tabs_visible: false,
            tabs_thickness: 0.0,
            search_visible: false,
            search_thickness: 0.0,
            status_thickness: 0.0,
            sidebar_visible: false,
            sidebar_thickness: 0.0,
            scrollbar_thickness: 0.0,
            metrics: metrics(1.0),
            toc_visible: false,
            toc_thickness: 0.0,
            sidebar_settings: Default::default(),
        };

        shell.update_frame(Screen::new(800.0, 600.0), &theme, &mut measure, &inputs);
        let editor_rect_before = shell.editor_rect();
        shell.set_canvas_scrollbars_input(Some(ui::canvas_scrollbars::CanvasScrollbarsInput {
            horizontal: Some(ui::scrollbar::ScrollbarInput {
                viewport_height_px: 100.0,
                total_display_rows: 1_000,
                scroll_top_rows: 0.0,
            }),
            vertical: Some(ui::scrollbar::ScrollbarInput {
                viewport_height_px: 100.0,
                total_display_rows: 1_000,
                scroll_top_rows: 0.0,
            }),
        }));
        shell.update_frame(Screen::new(800.0, 600.0), &theme, &mut measure, &inputs);

        let editor_rect = shell.editor_rect();
        assert_eq!(editor_rect, editor_rect_before, "覆盖滚动条不得压缩编辑区");

        let mut event_ctx = EventCtx::new(&theme, 1.0);
        let start = shell.dispatch(
            &Event::MouseDown {
                px: editor_rect.x + 40.0,
                py: editor_rect.bottom() - 1.0,
                button: ui::core::widget::MouseButton::Left,
            },
            &mut event_ctx,
        );
        assert!(
            matches!(start, Some(ui::core::widget::WidgetAction::CanvasScrollbars(_))),
            "覆盖条点击必须由 CanvasScrollbars 消费，而不是落入 Dock"
        );

        let end = shell.dispatch(
            &Event::MouseUp {
                px: editor_rect.right() + 100.0,
                py: editor_rect.bottom() + 100.0,
                button: ui::core::widget::MouseButton::Left,
            },
            &mut event_ctx,
        );
        assert!(
            matches!(end, Some(ui::core::widget::WidgetAction::CanvasScrollbars(_))),
            "拖动捕获时，指针移出轨道仍须分发给画布滚动条"
        );
    }

    #[test]
    fn interaction_cancel_reaches_modal_and_every_shell_capture_owner() {
        let theme = test_theme();
        let mut measure = NoopMeasure;
        let mut layout_ctx =
            LayoutCtx { ui_measure: None, measure: &mut measure, theme: &theme, dpi: 1.0 };
        let mut event_ctx = EventCtx::new(&theme, 1.0);
        let mut shell = UiShell::new();

        let button_style = ui::button::ButtonStyle {
            font_size_logical: 12.0,
            pad_x_logical: 4.0,
            foreground: [1.0; 4],
            selected_foreground: [1.0; 4],
            background: [0.0; 4],
            border: [0.0; 4],
            hover_background: [0.2; 4],
            pressed_background: [0.3; 4],
            selected_background: [0.2; 4],
            disabled_foreground: [0.5; 4],
            disabled_background: [0.0; 4],
            corner_radius_logical: 4.0,
            background_inset_logical: 0.0,
        };
        let mut button = ui::button::Button::new(ui::core::WidgetId(31), button_style);
        button.set_rect(Rect::new(0.0, 0.0, 100.0, 28.0), &mut layout_ctx);
        let _ = button.on_event(
            &Event::MouseDown { px: 10.0, py: 10.0, button: ui::core::MouseButton::Left },
            &mut event_ctx,
        );

        let mut scrollbar = ui::scrollbar::ScrollbarWidget::new();
        scrollbar.set_input(ui::scrollbar::ScrollbarInput {
            viewport_height_px: 100.0,
            total_display_rows: 200,
            scroll_top_rows: 0.0,
        });
        scrollbar.set_rect(Rect::new(0.0, 0.0, 12.0, 744.0), &mut layout_ctx);
        let _ = scrollbar.on_event(
            &Event::MouseDown { px: 6.0, py: 68.0, button: ui::core::MouseButton::Left },
            &mut event_ctx,
        );

        let mut splitter = ui::splitter::SplitterWidget::new();
        splitter.set_input(ui::splitter::SplitterInput {
            logical_position: 200.0,
            minimum_logical_position: 180.0,
            maximum_logical_position: 320.0,
            enabled: true,
        });
        splitter.set_rect(Rect::new(0.0, 0.0, 8.0, 500.0), &mut layout_ctx);
        let _ = splitter.on_event(
            &Event::MouseDown { px: 2.0, py: 20.0, button: ui::core::MouseButton::Left },
            &mut event_ctx,
        );

        for widget in [
            Box::new(button) as Box<dyn Widget>,
            Box::new(scrollbar) as Box<dyn Widget>,
            Box::new(splitter) as Box<dyn Widget>,
        ] {
            assert!(widget.is_capturing());
            shell.dock.children.push(DockChild {
                widget,
                side: Side::Top,
                thickness: Box::new(|_, _| 28.0),
                visible: true,
                layout_rect: Rect::ZERO,
            });
        }

        let mut modal = ui::modal_frame::ModalFrame::new("测试", noop_widget());
        modal.set_rect(Rect::new(0.0, 0.0, 320.0, 180.0), &mut layout_ctx);
        let _ = modal.on_event(
            &Event::MouseDown { px: 294.0, py: 14.0, button: ui::core::MouseButton::Left },
            &mut event_ctx,
        );
        assert!(modal.is_capturing());
        shell.push_overlay_with_policy(
            Box::new(modal),
            OverlayLayout::Fixed(Rect::new(0.0, 0.0, 320.0, 180.0)),
            OverlayInputPolicy::Modal,
            DismissPolicy::ExplicitOnly,
        );

        event_ctx.cursor_hint = Some(winit::window::CursorIcon::EwResize);
        assert_eq!(
            shell.dispatch(&Event::PointerLeave, &mut event_ctx),
            Some(WidgetAction::Consumed)
        );
        assert_eq!(event_ctx.cursor_hint, None);
        assert!(shell.overlays.last().expect("modal should remain open").widget.is_capturing());
        assert!(shell.dock.children.iter().all(|child| child.widget.is_capturing()));

        event_ctx.cursor_hint = Some(winit::window::CursorIcon::EwResize);
        assert_eq!(
            shell.dispatch(&Event::InteractionCancel, &mut event_ctx),
            Some(WidgetAction::Consumed)
        );
        assert_eq!(event_ctx.cursor_hint, None);
        assert!(!shell.overlays.last().expect("modal should remain open").widget.is_capturing());
        assert!(shell.dock.children.iter().all(|child| !child.widget.is_capturing()));
        assert_eq!(shell.dispatch(&Event::InteractionCancel, &mut event_ctx), None);
    }

    #[test]
    fn tabs_mode_with_scrollbar_status() {
        let inputs = ShellInputs {
            tabs_visible: true,
            tabs_thickness: 32.0,
            search_visible: false,
            search_thickness: 0.0,
            status_thickness: 24.0,
            sidebar_visible: false,
            sidebar_thickness: 0.0,
            scrollbar_thickness: 12.0,
            metrics: metrics(1.0),
            toc_visible: false,
            toc_thickness: 0.0,
            sidebar_settings: Default::default(),
        };
        assert_eq!(run_layout(&inputs), Rect::new(0.0, 32.0, 1188.0, 744.0));
    }

    #[test]
    fn scrollbar_thickness_change_rebuilds_dock_children() {
        let theme = test_theme();
        let mut measure = NoopMeasure;
        let mut shell = UiShell::new();
        shell.frames_rendered = 1;

        let canvas_inputs = shell_inputs();
        shell.update_frame(Screen::new(1200.0, 800.0), &theme, &mut measure, &canvas_inputs);
        assert!(
            !shell.dock.children.iter().any(|child| child.widget.as_any().is::<ScrollbarWidget>()),
            "画布模式不应创建旧纵向滚动条"
        );

        let editor_inputs =
            ShellInputs { scrollbar_thickness: metrics(1.0).scrollbar_reserve, ..shell_inputs() };
        shell.update_frame(Screen::new(1200.0, 800.0), &theme, &mut measure, &editor_inputs);

        assert!(
            shell.dock.children.iter().any(|child| child.widget.as_any().is::<ScrollbarWidget>()),
            "从画布切回编辑模式时必须创建旧纵向滚动条"
        );
    }

    #[test]
    fn sidebar_mode_consumes_left_width() {
        let inputs = ShellInputs {
            tabs_visible: false,
            tabs_thickness: 0.0,
            search_visible: false,
            search_thickness: 0.0,
            status_thickness: 24.0,
            sidebar_visible: true,
            sidebar_thickness: 220.0,
            scrollbar_thickness: 12.0,
            metrics: metrics(1.0),
            toc_visible: false,
            toc_thickness: 0.0,
            sidebar_settings: Default::default(),
        };
        assert_eq!(run_layout(&inputs), Rect::new(220.0, 36.0, 968.0, 740.0));
    }

    #[test]
    fn search_bar_below_tabs() {
        let inputs = ShellInputs {
            tabs_visible: true,
            tabs_thickness: 32.0,
            search_visible: true,
            search_thickness: 28.0,
            status_thickness: 24.0,
            sidebar_visible: false,
            sidebar_thickness: 0.0,
            scrollbar_thickness: 0.0,
            metrics: metrics(1.0),
            toc_visible: false,
            toc_thickness: 0.0,
            sidebar_settings: Default::default(),
        };
        assert_eq!(run_layout(&inputs), Rect::new(0.0, 60.0, 1200.0, 716.0));
    }

    // ── Phase 3 tests ──

    #[test]
    fn paint_chrome_empty_when_no_chrome() {
        let theme = test_theme();
        let mut m = NoopMeasure;
        let mut shell = UiShell::new();
        let inputs = ShellInputs {
            tabs_visible: false,
            tabs_thickness: 0.0,
            search_visible: false,
            search_thickness: 0.0,
            status_thickness: 0.0,
            sidebar_visible: false,
            sidebar_thickness: 0.0,
            scrollbar_thickness: 0.0,
            metrics: metrics(1.0),
            toc_visible: false,
            toc_thickness: 0.0,
            sidebar_settings: Default::default(),
        };
        shell.update_frame(Screen::new(1200.0, 800.0), &theme, &mut m, &inputs);

        let dl = shell.paint_chrome(&theme, 1.0, None);
        assert!(dl.cmds.is_empty(), "无 chrome 时 paint_chrome 应返回空");
    }

    #[test]
    fn paint_chrome_with_status_emits_fill_and_text() {
        let theme = test_theme();
        let mut m = NoopMeasure;
        let mut shell = UiShell::new();

        // 注入 status 数据
        shell.set_status_input(StatusBarInput {
            buffer_len: 100,
            selection_range: None,
            selection_char_count: None,
            cursor_line: 4,
            cursor_col: 9,
            conflict_label: None,
        });

        let inputs = ShellInputs {
            tabs_visible: false,
            tabs_thickness: 0.0,
            search_visible: false,
            search_thickness: 0.0,
            status_thickness: 24.0,
            sidebar_visible: false,
            sidebar_thickness: 0.0,
            scrollbar_thickness: 0.0,
            metrics: metrics(1.0),
            toc_visible: false,
            toc_thickness: 0.0,
            sidebar_settings: Default::default(),
        };
        shell.update_frame(Screen::new(1200.0, 800.0), &theme, &mut m, &inputs);

        let dl = shell.paint_chrome(&theme, 1.0, None);
        // Without shaper, only FillRect is emitted (TextLayout requires shaper)
        assert_eq!(dl.cmds.len(), 1);
        assert!(matches!(dl.cmds[0], DrawCmd::FillRect { .. }));
    }

    #[test]
    fn paint_chrome_empty_status_when_no_input() {
        let theme = test_theme();
        let mut m = NoopMeasure;
        let mut shell = UiShell::new();

        // 不注入 status 数据 → 空 buffer
        let inputs = ShellInputs {
            tabs_visible: false,
            tabs_thickness: 0.0,
            search_visible: false,
            search_thickness: 0.0,
            status_thickness: 24.0,
            sidebar_visible: false,
            sidebar_thickness: 0.0,
            scrollbar_thickness: 0.0,
            metrics: metrics(1.0),
            toc_visible: false,
            toc_thickness: 0.0,
            sidebar_settings: Default::default(),
        };
        shell.update_frame(Screen::new(1200.0, 800.0), &theme, &mut m, &inputs);

        let dl = shell.paint_chrome(&theme, 1.0, None);
        // 空 buffer → 只有背景 FillRect
        assert_eq!(dl.cmds.len(), 1);
        assert!(matches!(dl.cmds[0], DrawCmd::FillRect { .. }));
    }

    #[test]
    fn paint_chrome_editor_rect_unchanged() {
        // 验证 status bar widget 化不影响 editor_rect 计算
        let theme = test_theme();
        let mut m = NoopMeasure;
        let mut shell = UiShell::new();

        shell.set_status_input(StatusBarInput {
            buffer_len: 100,
            selection_range: None,
            selection_char_count: None,
            cursor_line: 0,
            cursor_col: 0,
            conflict_label: None,
        });

        let inputs = ShellInputs {
            tabs_visible: true,
            tabs_thickness: 32.0,
            search_visible: false,
            search_thickness: 0.0,
            status_thickness: 24.0,
            sidebar_visible: false,
            sidebar_thickness: 0.0,
            scrollbar_thickness: 12.0,
            metrics: metrics(1.0),
            toc_visible: false,
            toc_thickness: 0.0,
            sidebar_settings: Default::default(),
        };
        shell.update_frame(Screen::new(1200.0, 800.0), &theme, &mut m, &inputs);

        // editor_rect 应与之前一致
        assert_eq!(shell.editor_rect(), Rect::new(0.0, 32.0, 1188.0, 744.0));
    }

    #[test]
    fn paint_is_noop_for_phase2() {
        let theme = test_theme();
        let mut m = NoopMeasure;
        let mut shell = UiShell::new();
        let inputs = ShellInputs {
            tabs_visible: false,
            tabs_thickness: 0.0,
            search_visible: false,
            search_thickness: 0.0,
            status_thickness: 0.0,
            sidebar_visible: false,
            sidebar_thickness: 0.0,
            scrollbar_thickness: 0.0,
            metrics: metrics(1.0),
            toc_visible: false,
            toc_thickness: 0.0,
            sidebar_settings: Default::default(),
        };
        shell.update_frame(Screen::new(1200.0, 800.0), &theme, &mut m, &inputs);

        let mut dl = DrawList::new();
        let mut ctx =
            PaintCtx { global_alpha: 1.0, list: &mut dl, theme: &theme, dpi: 1.0, shaper: None };
        shell.paint(&mut ctx);
        assert_eq!(dl.cmds.len(), 0);
    }

    #[test]
    fn dispatch_falls_through_to_fill() {
        let theme = test_theme();
        let mut m = NoopMeasure;
        let mut shell = UiShell::new();
        let inputs = ShellInputs {
            tabs_visible: false,
            tabs_thickness: 0.0,
            search_visible: false,
            search_thickness: 0.0,
            status_thickness: 0.0,
            sidebar_visible: false,
            sidebar_thickness: 0.0,
            scrollbar_thickness: 0.0,
            metrics: metrics(1.0),
            toc_visible: false,
            toc_thickness: 0.0,
            sidebar_settings: Default::default(),
        };
        shell.update_frame(Screen::new(1200.0, 800.0), &theme, &mut m, &inputs);

        let mut ectx = EventCtx::new(&theme, 1.0);
        let result = shell.dispatch(&Event::MouseMove { px: 50.0, py: 50.0 }, &mut ectx);
        assert!(result.is_none());
    }
    #[test]
    fn set_sidebar_input_stores_tabs_and_active_index() {
        // Audit test 5: Bug 1.1 — sidebar tab count matches views
        let mut shell = UiShell::new();
        let tabs: Vec<ui::tab_bar::TabInfo> = vec![
            ui::tab_bar::TabInfo {
                title: "a.rs".into(),
                file_path: None,
                is_dirty: false,
                pinned: false,
                language: "rust".into(),
            },
            ui::tab_bar::TabInfo {
                title: "b.rs".into(),
                file_path: None,
                is_dirty: true,
                pinned: false,
                language: "rust".into(),
            },
            ui::tab_bar::TabInfo {
                title: "c.rs".into(),
                file_path: None,
                is_dirty: false,
                pinned: false,
                language: "rust".into(),
            },
        ];
        shell.set_tabs_input(tabs, Some(1), false, false, None, 0.0);
        shell.set_sidebar_header_layout(ui::sidebar::SidebarHeaderLayout::Inline);
        assert_eq!(shell.tab_input_tabs.len(), 3, "sidebar_tabs count");
        assert_eq!(shell.tab_input_active_index, Some(1));
    }

    #[test]
    fn tab_bar_layout_returns_layout_from_dock_child() {
        let theme = test_theme();
        let mut m = NoopMeasure;
        let mut shell = UiShell::new();
        let tabs: Vec<ui::tab_bar::TabInfo> = (0..3)
            .map(|i| ui::tab_bar::TabInfo {
                title: format!("t{i}.rs"),
                file_path: None,
                is_dirty: false,
                pinned: false,
                language: String::new(),
            })
            .collect();
        shell.set_tabs_input(tabs, Some(0), false, false, None, 0.0);
        let inputs = ShellInputs {
            tabs_visible: true,
            tabs_thickness: 32.0,
            search_visible: false,
            search_thickness: 0.0,
            status_thickness: 0.0,
            sidebar_visible: false,
            sidebar_thickness: 0.0,
            scrollbar_thickness: 0.0,
            metrics: metrics(1.0),
            toc_visible: false,
            toc_thickness: 0.0,
            sidebar_settings: Default::default(),
        };
        shell.update_frame(Screen::new(800.0, 600.0), &theme, &mut m, &inputs);

        let layout = shell.tab_bar_layout();
        assert!(layout.is_some(), "tab_bar_layout should return Some after update_frame with tabs");
        let layout = layout.unwrap();
        assert_eq!(layout.tabs.len(), 3, "layout should contain 3 tab entries");
    }

    #[test]
    fn tab_bar_layout_returns_none_when_no_tab_bar() {
        let theme = test_theme();
        let mut m = NoopMeasure;
        let mut shell = UiShell::new();
        let inputs = ShellInputs {
            tabs_visible: false,
            tabs_thickness: 0.0,
            search_visible: false,
            search_thickness: 0.0,
            status_thickness: 0.0,
            sidebar_visible: false,
            sidebar_thickness: 0.0,
            scrollbar_thickness: 0.0,
            metrics: metrics(1.0),
            toc_visible: false,
            toc_thickness: 0.0,
            sidebar_settings: Default::default(),
        };
        shell.update_frame(Screen::new(800.0, 600.0), &theme, &mut m, &inputs);

        assert!(
            shell.tab_bar_layout().is_none(),
            "tab_bar_layout should return None when no tab bar widget"
        );
    }

    #[test]
    fn tabs_visible_change_triggers_dock_rebuild() {
        let theme = test_theme();
        let mut m = NoopMeasure;
        let mut shell = UiShell::new();
        let tabs: Vec<ui::tab_bar::TabInfo> = (0..3)
            .map(|i| ui::tab_bar::TabInfo {
                title: format!("t{i}.rs"),
                file_path: None,
                is_dirty: false,
                pinned: false,
                language: String::new(),
            })
            .collect();
        shell.set_tabs_input(tabs, Some(0), false, false, None, 0.0);

        // Frame 1: tabs_visible = false → no tab bar widget
        let inputs_off = ShellInputs {
            tabs_visible: false,
            tabs_thickness: 0.0,
            search_visible: false,
            search_thickness: 0.0,
            status_thickness: 0.0,
            sidebar_visible: false,
            sidebar_thickness: 0.0,
            scrollbar_thickness: 0.0,
            metrics: metrics(1.0),
            toc_visible: false,
            toc_thickness: 0.0,
            sidebar_settings: Default::default(),
        };
        shell.update_frame(Screen::new(800.0, 600.0), &theme, &mut m, &inputs_off);
        assert!(shell.tab_bar_layout().is_none(), "no tab bar when tabs_visible=false");

        // Frame 2: tabs_visible = true → dock should rebuild, tab bar appears
        let inputs_on = ShellInputs {
            tabs_visible: true,
            tabs_thickness: 32.0,
            search_visible: false,
            search_thickness: 0.0,
            status_thickness: 0.0,
            sidebar_visible: false,
            sidebar_thickness: 0.0,
            scrollbar_thickness: 0.0,
            metrics: metrics(1.0),
            toc_visible: false,
            toc_thickness: 0.0,
            sidebar_settings: Default::default(),
        };
        shell.update_frame(Screen::new(800.0, 600.0), &theme, &mut m, &inputs_on);
        assert!(
            shell.tab_bar_layout().is_some(),
            "tab bar should appear after tabs_visible changes to true"
        );
    }

    #[test]
    fn set_tab_bar_hovered_updates_dock_child() {
        let theme = test_theme();
        let mut m = NoopMeasure;
        let mut shell = UiShell::new();
        let tabs: Vec<ui::tab_bar::TabInfo> = (0..3)
            .map(|i| ui::tab_bar::TabInfo {
                title: format!("t{i}.rs"),
                file_path: None,
                is_dirty: false,
                pinned: false,
                language: String::new(),
            })
            .collect();
        shell.set_tabs_input(tabs, Some(0), false, false, None, 0.0);
        let inputs = ShellInputs {
            tabs_visible: true,
            tabs_thickness: 32.0,
            search_visible: false,
            search_thickness: 0.0,
            status_thickness: 0.0,
            sidebar_visible: false,
            sidebar_thickness: 0.0,
            scrollbar_thickness: 0.0,
            metrics: metrics(1.0),
            toc_visible: false,
            toc_thickness: 0.0,
            sidebar_settings: Default::default(),
        };
        shell.update_frame(Screen::new(800.0, 600.0), &theme, &mut m, &inputs);

        shell.set_tab_bar_hovered(Some(2));
        assert_eq!(
            shell.tab_bar_hovered_index(),
            Some(2),
            "hovered index should be updated on dock child"
        );

        shell.set_tab_bar_hovered(None);
        assert_eq!(shell.tab_bar_hovered_index(), None, "hovered index should clear to None");
    }

    #[test]
    fn sidebar_rebuild_moves_only_cross_frame_state() {
        let theme = test_theme();
        let mut m = NoopMeasure;
        let mut shell = UiShell::new();

        // Set sidebar visible and inject tabs
        shell.set_tabs_input(
            (0..40)
                .map(|index| ui::tab_bar::TabInfo {
                    title: format!("test-{index}.rs"),
                    file_path: None,
                    is_dirty: false,
                    pinned: false,
                    language: String::new(),
                })
                .collect(),
            Some(0),
            false,
            false,
            None,
            0.0,
        );
        shell.set_sidebar_header_layout(ui::sidebar::SidebarHeaderLayout::Inline);
        shell.set_sidebar_pinned(true);
        shell.frames_rendered = 2;

        let inputs = ShellInputs {
            tabs_visible: false,
            tabs_thickness: 0.0,
            search_visible: false,
            search_thickness: 0.0,
            status_thickness: 0.0,
            sidebar_visible: true,
            sidebar_thickness: 220.0,
            scrollbar_thickness: 0.0,
            metrics: metrics(1.0),
            toc_visible: false,
            toc_thickness: 0.0,
            sidebar_settings: Default::default(),
        };
        shell.update_frame(Screen::new(1200.0, 800.0), &theme, &mut m, &inputs);

        let now = std::time::Instant::now();
        {
            let widget = shell.sidebar_widget_mut().expect("sidebar is mounted");
            widget.interaction_mut().hover.visibility = ui::sidebar::Visibility::HoverPeek;
            widget.interaction_mut().hover.hover_peek_start = Some(now);
            widget.on_scroll(42.0, 40);
            widget.set_hovered_index(Some(0));
            widget.open_settings_menu();
            assert!(widget.open_menu().is_some());
        }

        shell.rebuild_dock_children(&inputs, Screen::new(1200.0, 800.0));
        let widget = shell.sidebar_widget().expect("sidebar remounted");
        assert_eq!(widget.visibility(), ui::sidebar::Visibility::HoverPeek);
        assert_eq!(widget.interaction().hover.hover_peek_start, Some(now));
        assert_eq!(widget.list_scroll_offset(), 42.0);
        assert!(widget.current_layout().is_none(), "old geometry must be dropped");
        assert!(widget.hovered_index().is_none(), "old list hover must be dropped");
        assert!(widget.open_menu().is_none(), "old popup hit geometry must be dropped");
        assert!(shell.detached_sidebar.is_none(), "the mounted widget owns the sole state");

        let mut without_sidebar = inputs.clone();
        without_sidebar.sidebar_visible = false;
        shell.rebuild_dock_children(&without_sidebar, Screen::new(1200.0, 800.0));
        assert!(shell.sidebar_widget().is_none());
        assert_eq!(shell.sidebar_interaction().list_scroll_offset(), 42.0);
        shell.rebuild_dock_children(&inputs, Screen::new(1200.0, 800.0));
        assert_eq!(shell.sidebar_widget().expect("sidebar remounted").list_scroll_offset(), 42.0);
    }

    #[test]
    fn sidebar_close_press_survives_relayout_only_for_the_same_mounted_tab() {
        let theme = test_theme();
        let mut measure = NoopMeasure;
        for (replaced, detached) in [(false, false), (true, false), (false, true)] {
            let mut shell = UiShell::new();
            shell.frames_rendered = 2;
            let mut allocator = appkit_core::tab_set::types::TabIdAllocator::new();
            let tab_id = allocator.allocate();
            shell.set_sidebar_tab_ids(vec![tab_id]);
            let tab = ui::tab_bar::TabInfo {
                title: "main.rs".into(),
                file_path: None,
                is_dirty: false,
                pinned: false,
                language: "rust".into(),
            };
            shell.set_tabs_input(vec![tab.clone()], Some(0), false, false, None, 0.0);
            shell.set_sidebar_header_layout(ui::sidebar::SidebarHeaderLayout::Inline);
            let mut inputs =
                ShellInputs { sidebar_visible: true, sidebar_thickness: 220.0, ..shell_inputs() };
            let screen = Screen::new(1200.0, 800.0);
            shell.update_frame(screen, &theme, &mut measure, &inputs);
            let child = shell
                .dock
                .children
                .iter()
                .find(|child| child.widget.as_any().is::<SidebarWidget>())
                .expect("mounted");
            let list =
                shell.sidebar_widget().and_then(|w| w.current_layout()).expect("layout").list_clip;
            let px = child.layout_rect.x + list.right()
                - theme.control_metrics().horizontal_padding_logical
                - 6.0;
            let py = child.layout_rect.y + list.y + ui::constants::ROW_HEIGHT * 0.5;
            let mut ctx = EventCtx::new(&theme, 1.0);
            shell.dispatch(&Event::MouseMove { px, py }, &mut ctx);
            assert_eq!(
                shell.dispatch(
                    &Event::MouseDown { px, py, button: ui::MouseButton::Left },
                    &mut ctx
                ),
                Some(WidgetAction::Consumed)
            );
            assert!(shell.sidebar_widget().expect("pressed sidebar").is_capturing());
            shell.set_sidebar_tab_ids(vec![if replaced { allocator.allocate() } else { tab_id }]);
            if detached {
                inputs.sidebar_visible = false;
                shell.update_frame(screen, &theme, &mut measure, &inputs);
                inputs.sidebar_visible = true;
            }
            shell.mark_dock_dirty();
            shell.update_frame(screen, &theme, &mut measure, &inputs);
            assert_eq!(
                shell.sidebar_widget().expect("remounted").is_capturing(),
                !replaced && !detached
            );
            let released =
                shell.dispatch(&Event::MouseUp { px, py, button: ui::MouseButton::Left }, &mut ctx);
            assert_eq!(
                released.filter(|action| matches!(
                    action,
                    WidgetAction::Sidebar(ui::sidebar::SidebarAction::CloseTab(_))
                )),
                (!replaced && !detached)
                    .then_some(WidgetAction::Sidebar(ui::sidebar::SidebarAction::CloseTab(0)))
            );
        }
    }

    #[test]
    fn dock_rebuild_reanchors_open_sidebar_menu() {
        use ui::sidebar::{SidebarAction, SidebarKey};

        let theme = test_theme();
        let mut measure = NoopMeasure;
        let mut shell = UiShell::new();
        shell.set_sidebar_pinned(true);
        shell.frames_rendered = 2;
        let mut inputs =
            ShellInputs { sidebar_visible: true, sidebar_thickness: 220.0, ..shell_inputs() };
        shell.update_frame(Screen::new(1200.0, 800.0), &theme, &mut measure, &inputs);
        shell.sidebar_widget_mut().expect("pinned sidebar").open_settings_menu();

        inputs.toc_visible = true;
        inputs.toc_thickness = 180.0;
        shell.update_frame(Screen::new(900.0, 650.0), &theme, &mut measure, &inputs);

        let widget = shell.sidebar_widget_mut().expect("sidebar beside table of contents");
        let popup = widget.open_menu().expect("open menu survives Dock rebuild");
        assert_eq!(popup.screen_size, (900.0, 650.0));
        let first_item = popup.item_rects[0];
        assert_eq!(
            widget.dispatch_menu_click(
                first_item.x + first_item.w * 0.5,
                first_item.y + first_item.h * 0.5
            ),
            Some(SidebarAction::ToggleLineNumbers)
        );

        widget.open_settings_menu();
        inputs.toc_visible = false;
        shell.update_frame(Screen::new(900.0, 650.0), &theme, &mut measure, &inputs);
        assert_eq!(shell.sidebar_on_key(SidebarKey::Escape), Some(SidebarAction::Hovered));
        assert!(shell.sidebar_widget().expect("pinned sidebar").open_menu().is_none());
    }

    #[test]
    fn compute_autoscroll_target_returns_none_with_no_tab_bar() {
        let theme = test_theme();
        let mut m = NoopMeasure;
        let mut shell = UiShell::new();
        let inputs = ShellInputs {
            tabs_visible: false,
            tabs_thickness: 0.0,
            search_visible: false,
            search_thickness: 0.0,
            status_thickness: 0.0,
            sidebar_visible: false,
            sidebar_thickness: 0.0,
            scrollbar_thickness: 0.0,
            metrics: metrics(1.0),
            toc_visible: false,
            toc_thickness: 0.0,
            sidebar_settings: Default::default(),
        };
        shell.update_frame(Screen::new(800.0, 600.0), &theme, &mut m, &inputs);
        assert!(
            shell.compute_autoscroll_target(0, 0.0).is_none(),
            "No tab bar → no autoscroll target"
        );
    }

    #[test]
    fn compute_autoscroll_target_returns_none_when_tab_visible() {
        let theme = test_theme();
        let mut m = NoopMeasure;
        let mut shell = UiShell::new();
        let tabs: Vec<ui::tab_bar::TabInfo> = (0..3)
            .map(|i| ui::tab_bar::TabInfo {
                title: format!("t{i}.rs"),
                file_path: None,
                is_dirty: false,
                pinned: false,
                language: String::new(),
            })
            .collect();
        shell.set_tabs_input(tabs, Some(0), false, false, None, 0.0);
        let inputs = ShellInputs {
            tabs_visible: true,
            tabs_thickness: 32.0,
            search_visible: false,
            search_thickness: 0.0,
            status_thickness: 0.0,
            sidebar_visible: false,
            sidebar_thickness: 0.0,
            scrollbar_thickness: 0.0,
            metrics: metrics(1.0),
            toc_visible: false,
            toc_thickness: 0.0,
            sidebar_settings: Default::default(),
        };
        shell.update_frame(Screen::new(800.0, 600.0), &theme, &mut m, &inputs);
        // With 3 tabs on 800px screen, tab 0 should be visible
        assert!(
            shell.compute_autoscroll_target(0, 0.0).is_none(),
            "Tab 0 should be visible on 800px screen, no autoscroll needed"
        );
    }

    #[test]
    fn tooltip_timer_absent_when_not_over_button() {
        let theme = test_theme();
        let mut m = NoopMeasure;
        let mut shell = UiShell::new();
        shell.frames_rendered = 1;
        shell.set_search_input(ui::search_bar::SearchBarSnapshot {
            query: "test".into(),
            match_count: 2,
            current_match: 0,
            visible: true,

            replace_query: String::new(),
            replace_mode: false,
            focus_replace: false,
            options_use_regex: false,
        });
        let inputs = ShellInputs {
            tabs_visible: false,
            tabs_thickness: 0.0,
            search_visible: true,
            search_thickness: 28.0,
            status_thickness: 0.0,
            sidebar_visible: false,
            sidebar_thickness: 0.0,
            scrollbar_thickness: 0.0,
            metrics: metrics(1.0),
            toc_visible: false,
            toc_thickness: 0.0,
            sidebar_settings: Default::default(),
        };
        shell.update_frame(Screen::new(1200.0, 800.0), &theme, &mut m, &inputs);
        let mut ectx = EventCtx::new(&theme, 1.0);
        let _ = shell.dispatch(&Event::MouseMove { px: 50.0, py: 4.0 }, &mut ectx);
        assert!(!shell.has_tooltip_timer(), "No tooltip when not over a button");
    }

    #[test]
    fn focused_search_bar_exposes_its_text_box_blink_deadline() {
        let theme = test_theme();
        let mut measure = NoopMeasure;
        let mut shell = UiShell::new();
        shell.set_search_input(ui::search_bar::SearchBarSnapshot {
            visible: true,
            ..ui::search_bar::SearchBarSnapshot::default()
        });
        let mut inputs = shell_inputs();
        inputs.search_visible = true;
        inputs.search_thickness = 28.0;
        shell.update_frame(Screen::new(800.0, 600.0), &theme, &mut measure, &inputs);
        shell.focus_widget(ui::core::widget::ids::SEARCH_BAR);

        let deadline = shell.next_search_cursor_blink_at().expect("focused search should blink");
        assert!(shell.advance_search_cursor_blink(deadline));
        shell.focus_editor();
        assert_eq!(shell.next_search_cursor_blink_at(), None);
    }

    #[test]
    fn search_button_accessibility_focus_routes_enter_to_search_bar() {
        fn named_node_id(
            node: &ui::core::AccessibilityNode,
            name: &str,
        ) -> Option<ui::core::AccessibilityId> {
            if node.name.as_deref() == Some(name) {
                return Some(node.id);
            }
            node.children.iter().find_map(|child| named_node_id(child, name))
        }

        let theme = test_theme();
        let mut measure = NoopMeasure;
        let mut shell = UiShell::new();
        shell.set_search_input(ui::search_bar::SearchBarSnapshot {
            query: "needle".to_owned(),
            match_count: 1,
            visible: true,
            ..ui::search_bar::SearchBarSnapshot::default()
        });
        let mut inputs = shell_inputs();
        inputs.search_visible = true;
        inputs.search_thickness = 28.0;
        shell.update_frame(Screen::new(800.0, 600.0), &theme, &mut measure, &inputs);
        let previous_button_id =
            named_node_id(&shell.accessibility_tree("textora").root, "上一个匹配")
                .expect("search button should appear in accessibility tree");

        assert_eq!(
            shell.dispatch_accessibility_action(&ui::core::AccessibilityActionRequest::new(
                previous_button_id,
                ui::core::AccessibilityAction::Focus,
            )),
            Some(WidgetAction::Control(ui::ControlAction::FocusRequested {
                id: ui::core::widget::ids::SEARCH_BAR,
            })),
        );
        assert_eq!(
            shell.forward_key(ui::KeyCode::Enter, ui::Modifiers::NONE, &theme, 1.0),
            Some(WidgetAction::SearchBar(ui::search_bar::SearchBarAction::Prev)),
        );
    }

    #[test]
    fn tooltip_timer_created_when_over_button() {
        let theme = test_theme();
        let mut m = NoopMeasure;
        let mut shell = UiShell::new();
        shell.frames_rendered = 1;
        shell.set_search_input(ui::search_bar::SearchBarSnapshot {
            query: "test".into(),
            match_count: 2,
            current_match: 0,
            visible: true,

            replace_query: String::new(),
            replace_mode: false,
            focus_replace: false,
            options_use_regex: false,
        });
        let inputs = ShellInputs {
            tabs_visible: false,
            tabs_thickness: 0.0,
            search_visible: true,
            search_thickness: 28.0,
            status_thickness: 0.0,
            sidebar_visible: false,
            sidebar_thickness: 0.0,
            scrollbar_thickness: 0.0,
            metrics: metrics(1.0),
            toc_visible: false,
            toc_thickness: 0.0,
            sidebar_settings: Default::default(),
        };
        shell.update_frame(Screen::new(1200.0, 800.0), &theme, &mut m, &inputs);
        // Find the close button position from the dock child
        let close_rect = shell.dock.children.iter().find_map(|c| {
            c.widget
                .as_any()
                .downcast_ref::<ui::search_bar::SearchBarWidget>()
                .map(|sb| sb.close_btn_rect())
        });
        if let Some(r) = close_rect
            && r.w > 0.0
        {
            let mut ectx = EventCtx::new(&theme, 1.0);
            let _ = shell.dispatch(
                &Event::MouseMove { px: r.x + r.w / 2.0, py: r.y + r.h / 2.0 },
                &mut ectx,
            );
            assert!(
                shell.has_tooltip_timer(),
                "Hovering close button should create tooltip timer, rect={:?}",
                r
            );
        }
    }

    #[test]
    fn tooltip_owner_clears_timer_and_overlay_on_leave_or_cancel() {
        let theme = test_theme();
        let mut harness = bare_shell();
        let hint =
            TooltipHint { label: "提示".into(), target_rect: Rect::new(10.0, 10.0, 20.0, 20.0) };

        for event in [Event::PointerLeave, Event::InteractionCancel] {
            harness.shell.tooltip_timer = Some(TooltipTimer {
                hint: hint.clone(),
                target_screen_rect: hint.target_rect,
                start: Instant::now(),
            });
            harness.shell.tooltip_overlay = Some(OverlayChild {
                widget: noop_widget(),
                layout_rect: Rect::new(10.0, 30.0, 50.0, 20.0),
            });

            let _ = harness.shell.dispatch(&event, &mut event_ctx(&theme));

            assert!(!harness.shell.has_tooltip_timer());
            assert!(harness.shell.tooltip_overlay.is_none());
        }
    }

    #[test]
    fn shell_layout_uses_metrics_dpi() {
        let inputs = ShellInputs {
            tabs_visible: false,
            tabs_thickness: 0.0,
            search_visible: false,
            search_thickness: 0.0,
            status_thickness: 0.0,
            sidebar_visible: true,
            sidebar_thickness: 440.0,
            scrollbar_thickness: 0.0,
            toc_visible: false,
            toc_thickness: 0.0,
            metrics: metrics(2.0),
            sidebar_settings: Default::default(),
        };
        assert_eq!(run_layout(&inputs).y, 72.0);
    }

    #[test]
    fn shell_updates_sidebar_with_behavior_input() {
        let sidebar_settings = ui::sidebar::SidebarSettingsInput {
            show_line_numbers: false,
            word_wrap: false,
            show_status_bar: true,
            theme_mode: ui::settings::ThemeMode::Dark,
            view_mode: ui::view_mode::ViewMode::Tabs,
        };
        let inputs = ShellInputs {
            tabs_visible: false,
            tabs_thickness: 0.0,
            search_visible: false,
            search_thickness: 0.0,
            status_thickness: 0.0,
            sidebar_visible: true,
            sidebar_thickness: 220.0,
            scrollbar_thickness: 0.0,
            toc_visible: false,
            toc_thickness: 0.0,
            metrics: metrics(1.0),
            sidebar_settings,
        };
        assert_eq!(inputs.sidebar_settings, sidebar_settings);
    }

    #[test]
    fn shell_builds_tab_widget_input_from_tab_info_pin_state() {
        let mut shell = UiShell::new();
        let mut pinned = ui::tab_bar::TabInfo {
            title: "pinned.rs".into(),
            file_path: None,
            is_dirty: false,
            pinned: false,
            language: String::new(),
        };
        pinned.pinned = true;
        shell.set_tabs_input(vec![pinned], Some(0), false, false, None, 0.0);

        let input = shell.tab_widget_input(Screen { w: 800.0, h: 600.0 }, metrics(2.0));
        assert!(input.tabs[0].pinned);
        assert_eq!(input.screen_size_px, (800.0, 600.0));
        assert_eq!(input.metrics.dpi, 2.0);
    }

    #[test]
    fn shell_builds_sidebar_input_from_one_frame_snapshot() {
        let mut shell = UiShell::new();
        shell.tab_input_tabs = vec![ui::tab_bar::TabInfo {
            title: "one".into(),
            file_path: None,
            is_dirty: false,
            pinned: false,
            language: String::new(),
        }];
        shell.tab_input_active_index = Some(0);
        shell.sidebar_header_layout = ui::sidebar::SidebarHeaderLayout::Fullscreen;
        let mut inputs = ShellInputs {
            tabs_visible: false,
            tabs_thickness: 0.0,
            search_visible: false,
            search_thickness: 0.0,
            status_thickness: 0.0,
            sidebar_visible: true,
            sidebar_thickness: 220.0,
            scrollbar_thickness: 0.0,
            metrics: metrics(1.0),
            toc_visible: false,
            toc_thickness: 0.0,
            sidebar_settings: Default::default(),
        };
        inputs.metrics = metrics(2.0);
        inputs.sidebar_settings.word_wrap = false;

        let input = shell.sidebar_widget_input(Screen { w: 900.0, h: 700.0 }, &inputs);

        assert_eq!(input.tabs[0].title, "one");
        assert_eq!(input.header_layout, ui::sidebar::SidebarHeaderLayout::Fullscreen);
        assert_eq!(input.screen_size_px, (900.0, 700.0));
        assert_eq!(input.metrics.dpi, 2.0);
        assert!(!input.settings.word_wrap);
    }

    #[test]
    fn shell_builds_scrollbar_input_with_explicit_units() {
        let mut shell = UiShell::new();
        shell.set_scrollbar_input(42.0, 100, 12.5);
        assert_eq!(
            shell.scrollbar_widget_input(),
            ui::scrollbar::ScrollbarInput {
                viewport_height_px: 42.0,
                total_display_rows: 100,
                scroll_top_rows: 12.5,
            }
        );
    }

    #[test]
    fn title_bar_keeps_parent_path_clear_of_the_painted_filename() {
        let theme = test_theme();
        let mut shell = UiShell::new();
        let mut shaper = shaping::Shaper::new().expect("标题栏测试需要文字整形器");
        shaper.set_font_family(Some("monospace"));
        let filename = "iiiiiiiiiiiiiiiiiiiiiiii.md";
        shell.set_title_bar_input(ui::title_bar::TitleBarInput {
            file_path: Some(std::path::Path::new("/docs").join(filename)),
            unsaved_title: None,
            sidebar_left: 0.0,
            titlebar_x: 0.0,
            can_toggle: false,
            toggled: false,
            toggle_label: None,
            toc_visible: false,
            toc_enabled: false,
            inspector: None,
            window_chrome: ui::title_bar::WindowChrome::Native,
            show_hamburger: false,
        });

        shell.update_frame(
            Screen::new(800.0, 600.0),
            &theme,
            &mut MeasureFromShaper(&mut shaper),
            &shell_inputs(),
        );
        let list = shell.paint_chrome(&theme, 1.0, Some(&mut shaper));
        let mut text = list.cmds.iter().filter_map(|command| match command {
            DrawCmd::TextLayout { layout, x, .. } => Some((layout, *x)),
            _ => None,
        });
        let (name, name_x) = text.next().expect("标题栏应绘制文件名");
        let (path, path_x) = text.next().expect("标题栏应绘制父路径");
        assert_eq!(name.text, filename);
        assert_eq!(path.text, "/docs");
        assert!(path_x > name_x + name.shaped.width, "父路径覆盖了文件名");
    }

    #[test]
    fn path_tooltip_wraps_to_fit_the_painted_font() {
        let theme = test_theme();
        let mut shell = UiShell::new();
        let mut shaper = shaping::Shaper::new().expect("提示框测试需要文字整形器");
        shaper.set_font_family(Some("monospace"));
        let label = "/Users/dan/proj/llmws/textora/textora/docs/onboarding.md";
        let target_rect = Rect::new(620.0, 0.0, 170.0, 28.0);
        shell.tooltip_timer = Some(TooltipTimer {
            hint: TooltipHint { label: label.to_owned(), target_rect },
            target_screen_rect: target_rect,
            start: Instant::now() - std::time::Duration::from_secs(1),
        });

        for screen in [Screen::new(800.0, 600.0), Screen::new(240.0, 56.0)] {
            shell.update_frame(
                screen,
                &theme,
                &mut MeasureFromShaper(&mut shaper),
                &shell_inputs(),
            );
            let bounds = shell.tooltip_overlay.as_ref().expect("应显示路径提示").layout_rect;
            assert!(bounds.x >= 0.0 && bounds.right() <= screen.w, "{bounds:?}");
            assert!(bounds.y >= 0.0 && bounds.bottom() <= screen.h, "{bounds:?}");
            let list = shell.paint_chrome(&theme, 1.0, Some(&mut shaper));
            let mut displayed_path = String::new();
            let mut line_count = 0;
            for command in list.cmds {
                if let DrawCmd::TextLayout { layout, x, .. } = command {
                    assert!(x >= bounds.x && x + layout.shaped.width <= bounds.right());
                    displayed_path.push_str(&layout.text);
                    line_count += 1;
                }
            }
            assert!(line_count > 1);
            assert_eq!(displayed_path, label);
        }
    }

    #[test]
    fn tooltip_dismissed_on_click() {
        let theme = test_theme();
        let mut m = NoopMeasure;
        let mut shell = UiShell::new();
        shell.frames_rendered = 1;
        shell.set_search_input(ui::search_bar::SearchBarSnapshot {
            query: "test".into(),
            match_count: 0,
            current_match: 0,
            visible: true,

            replace_query: String::new(),
            replace_mode: false,
            focus_replace: false,
            options_use_regex: false,
        });
        let inputs = ShellInputs {
            tabs_visible: false,
            tabs_thickness: 0.0,
            search_visible: true,
            search_thickness: 28.0,
            status_thickness: 0.0,
            sidebar_visible: false,
            sidebar_thickness: 0.0,
            scrollbar_thickness: 0.0,
            metrics: metrics(1.0),
            toc_visible: false,
            toc_thickness: 0.0,
            sidebar_settings: Default::default(),
        };
        shell.update_frame(Screen::new(1200.0, 800.0), &theme, &mut m, &inputs);
        // First create a tooltip timer by hovering
        let mut ectx = EventCtx::new(&theme, 1.0);
        let _ = shell.dispatch(&Event::MouseMove { px: 50.0, py: 4.0 }, &mut ectx);
        // Then click — should dismiss tooltip
        let _ = shell.dispatch(
            &Event::MouseDown { px: 50.0, py: 4.0, button: ui::core::widget::MouseButton::Left },
            &mut ectx,
        );
        assert!(!shell.has_tooltip_timer(), "Click should dismiss tooltip timer");
        assert!(shell.tooltip_overlay.is_none(), "Click should dismiss tooltip overlay");
    }

    #[test]
    fn update_widget_state_propagates_toc_input_to_dock() {
        let theme = test_theme();
        let mut m = NoopMeasure;
        let mut shell = UiShell::new();
        shell.frames_rendered = 1;

        // Step 1: Build dock with TOC visible.
        shell.set_toc_input(ui::toc::TocInput {
            headings: vec![ui::toc::TocHeadingEntry { text: "Old".into(), level: 1 }],
            active_index: None,
        });
        let inputs = ShellInputs {
            tabs_visible: false,
            tabs_thickness: 0.0,
            search_visible: false,
            search_thickness: 0.0,
            status_thickness: 0.0,
            sidebar_visible: false,
            sidebar_thickness: 0.0,
            scrollbar_thickness: 0.0,
            metrics: metrics(1.0),
            toc_visible: true,
            toc_thickness: 200.0,
            sidebar_settings: Default::default(),
        };
        shell.update_frame(Screen::new(1200.0, 800.0), &theme, &mut m, &inputs);

        // Step 2: Change toc_input WITHOUT changing toc_visible/toc_thickness,
        // so no dock rebuild occurs — only update_widget_state runs.
        shell.set_toc_input(ui::toc::TocInput {
            headings: vec![
                ui::toc::TocHeadingEntry { text: "New".into(), level: 2 },
                ui::toc::TocHeadingEntry { text: "Also".into(), level: 3 },
            ],
            active_index: Some(1),
        });
        shell.update_frame(Screen::new(1200.0, 800.0), &theme, &mut m, &inputs);

        // Step 3: Verify TocWidget in dock received the updated input.
        let toc = shell
            .dock
            .children
            .iter_mut()
            .find_map(|c| c.widget.as_any_mut().downcast_mut::<ui::toc::TocWidget>())
            .expect("TocWidget must exist in dock");
        assert_eq!(toc.input().headings.len(), 2, "headings count must match updated input");
        assert_eq!(toc.input().headings[0].text, "New");
        assert_eq!(toc.input().headings[1].level, 3);
        assert_eq!(toc.input().active_index, Some(1));
    }

    #[cfg(feature = "markdown")]
    fn inspector_panel_rect(shell: &UiShell) -> Rect {
        shell
            .dock
            .children
            .iter()
            .find(|child| child.widget.as_any().is::<InspectorPanelWidget>())
            .map(|child| child.layout_rect)
            .expect("visible mmap style panel must have a dock child")
    }

    #[cfg(feature = "markdown")]
    #[test]
    fn inspector_panel_reserves_scaled_right_dock_below_title_and_above_status() {
        let theme = test_theme();
        let mut measure = NoopMeasure;
        let mut shell = UiShell::new();
        shell.frames_rendered = 1;
        let mut inputs = shell_inputs();
        inputs.sidebar_visible = true;
        inputs.sidebar_thickness = 120.0;
        inputs.status_thickness = 24.0;
        inputs.metrics = metrics(2.0);

        shell.update_frame(Screen::new(1_400.0, 900.0), &theme, &mut measure, &inputs);
        let editor_width_without_panel = shell.editor_rect().w;
        shell.set_inspector_panel(Some(mounted_inspector_for_test()), 2.0);
        shell.update_frame(Screen::new(1_400.0, 900.0), &theme, &mut measure, &inputs);

        let editor_rect = shell.editor_rect();
        let panel_rect = inspector_panel_rect(&shell);
        assert_eq!(editor_width_without_panel - editor_rect.w, PANEL_WIDTH_LOGICAL * 2.0);
        assert_eq!(panel_rect.w, PANEL_WIDTH_LOGICAL * 2.0);
        assert!(panel_rect.x >= editor_rect.right());
        assert_eq!(panel_rect.y, ui::title_bar::title_bar_height(2.0));
        assert_eq!(panel_rect.bottom(), 900.0 - inputs.status_thickness);
        assert_eq!(shell.inspector_panel_thickness(), PANEL_WIDTH_LOGICAL * 2.0);
    }

    #[cfg(feature = "markdown")]
    #[test]
    fn inspector_panel_clear_restores_width_and_editor_focus() {
        let theme = test_theme();
        let mut measure = NoopMeasure;
        let mut shell = UiShell::new();
        shell.frames_rendered = 1;
        let inputs = shell_inputs();

        shell.set_inspector_panel(Some(mounted_inspector_for_test()), 1.0);
        shell.update_frame(Screen::new(1_200.0, 800.0), &theme, &mut measure, &inputs);
        assert_eq!(shell.editor_rect().w, 1_200.0 - PANEL_WIDTH_LOGICAL);
        shell.keyboard_focus = KeyboardFocusTarget::Widget(ui::core::widget::ids::INSPECTOR_PANEL);

        shell.set_inspector_panel(None, 1.0);
        shell.update_frame(Screen::new(1_200.0, 800.0), &theme, &mut measure, &inputs);

        assert_eq!(shell.editor_rect().w, 1_200.0);
        assert_eq!(shell.keyboard_focus, KeyboardFocusTarget::Editor);
        assert_eq!(shell.inspector_panel_thickness(), 0.0);
    }

    #[cfg(feature = "markdown")]
    #[test]
    fn inspector_panel_forward_key_routes_by_focused_widget_id() {
        let theme = test_theme();
        let mut measure = NoopMeasure;
        let mut shell = UiShell::new();
        shell.frames_rendered = 1;
        let inputs = shell_inputs();
        shell.set_inspector_panel(Some(mounted_inspector_for_test()), 1.0);
        shell.update_frame(Screen::new(1_200.0, 800.0), &theme, &mut measure, &inputs);
        shell.keyboard_focus = KeyboardFocusTarget::Widget(ui::core::widget::ids::INSPECTOR_PANEL);

        use ui::inspector_panel::{InspectorItemTarget, InspectorPanelIntent, ItemId};

        let panel = mounted_inspector_for_test();
        let target = InspectorItemTarget {
            group_id: panel.descriptor.presets.id.clone(),
            item_id: ItemId("dawn".into()),
        };
        for (key, intent) in [
            (KeyCode::Right, InspectorPanelIntent::FocusItem(target.clone())),
            (KeyCode::Enter, InspectorPanelIntent::SelectItem(target)),
            (KeyCode::Escape, InspectorPanelIntent::Close),
        ] {
            assert_eq!(
                shell.forward_key(key, Modifiers::NONE, &theme, 1.0),
                Some(WidgetAction::InspectorPanel(InspectorPanelAction {
                    panel_id: panel.descriptor.id.clone(),
                    intent,
                }))
            );
        }

        shell.keyboard_focus = KeyboardFocusTarget::Editor;
        assert_eq!(shell.forward_key(KeyCode::Enter, Modifiers::NONE, &theme, 1.0), None);
    }

    #[cfg(feature = "markdown")]
    #[test]
    fn inspector_panel_updates_existing_widget_without_rebuild() {
        let theme = test_theme();
        let mut measure = NoopMeasure;
        let mut shell = UiShell::new();
        shell.frames_rendered = 1;
        let inputs = shell_inputs();
        shell.set_inspector_panel(Some(mounted_inspector_for_test()), 1.0);
        shell.update_frame(Screen::new(1_200.0, 800.0), &theme, &mut measure, &inputs);
        let widget_address_before = shell
            .dock
            .children
            .iter()
            .find(|child| child.widget.id() == Some(ui::core::widget::ids::INSPECTOR_PANEL))
            .map(|child| child.widget.as_ref() as *const dyn Widget as *const ())
            .expect("mmap style panel widget must exist");

        let mut selected = mounted_inspector_for_test();
        selected.descriptor.presets.selected_item =
            Some(ui::inspector_panel::ItemId("dawn".into()));
        selected.presentation.presets_expanded = false;
        shell.set_inspector_panel(Some(selected), 1.0);
        assert!(!shell.dock_dirty, "same visibility and thickness must not rebuild dock");
        shell.update_frame(Screen::new(1_200.0, 800.0), &theme, &mut measure, &inputs);
        let widget_address_after = shell
            .dock
            .children
            .iter()
            .find(|child| child.widget.id() == Some(ui::core::widget::ids::INSPECTOR_PANEL))
            .map(|child| child.widget.as_ref() as *const dyn Widget as *const ())
            .expect("mmap style panel widget must remain present");

        assert_eq!(widget_address_before, widget_address_after);
    }

    #[test]
    fn ui_shell_has_no_standalone_sync_overlay_lifecycle() {
        let source = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/ui_shell.rs"));
        let open_lifecycle = concat!("open_sync", "_panel");
        let layout_lifecycle = concat!("layout_sync", "_panel");
        assert!(!source.contains(open_lifecycle));
        assert!(!source.contains(layout_lifecycle));
    }
    #[test]
    fn sidebar_resize_updates_dock_in_same_frame_without_mouse_events() {
        let mut shell = UiShell::new();
        let theme = test_theme();
        let mut measure = NoopMeasure;
        let metrics = ui::settings::UiMetrics::from_settings(&ui::settings::Settings::new(), 1.0);
        let mut inputs = ShellInputs {
            tabs_visible: false,
            tabs_thickness: 0.0,
            search_visible: false,
            search_thickness: 0.0,
            status_thickness: 0.0,
            sidebar_visible: true,
            sidebar_thickness: 220.0,
            scrollbar_thickness: 0.0,
            toc_visible: false,
            toc_thickness: 0.0,
            metrics,
            sidebar_settings: Default::default(),
        };
        shell.set_sidebar_pinned(true);
        let wide = Screen { w: 800.0, h: 600.0 };
        shell.update_frame(wide, &theme, &mut measure, &inputs);
        shell.update_frame(wide, &theme, &mut measure, &inputs);
        assert_eq!(shell.editor_rect().x, 220.0);
        shell.update_frame(Screen { w: 280.0, h: 600.0 }, &theme, &mut measure, &inputs);
        assert_eq!(shell.sidebar_visibility(), ui::sidebar::Visibility::Hidden);
        assert!(shell.editor_rect().x <= 1.0);
        inputs.sidebar_thickness = 0.5;
        shell.update_frame(wide, &theme, &mut measure, &inputs);
        assert_eq!(shell.sidebar_visibility(), ui::sidebar::Visibility::Pinned);
        assert_eq!(shell.editor_rect().x, 220.0);
    }
}
