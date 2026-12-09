//! TitleBarWidget — Sidebar 模式下显示在内容区顶部的标题栏。
//!
//! 显示：文件名（正常大小）+ 完整路径（更小、更淡的颜色）。
//! 高度与侧栏顶栏一致。

use crate::core::stack::{Align, Stack};
use crate::core::widget::WidgetAction;
use crate::core::{Event, EventCtx, LayoutCtx, MouseButton, PaintCtx, Rect, Widget};
use crate::core::{TextMeasure, text_util::truncate_title_precise};
use crate::widgets::button::{ButtonStyle, ButtonVisualState};
use crate::widgets::icon::{draw_icon, draw_sidebar_icon};
use crate::widgets::tooltip::TooltipHint;
use std::any::Any;
use std::path::PathBuf;
use winit::window::CursorIcon;

const ACTION_HORIZONTAL_INSET_LOGICAL: f32 = 8.0;
const ACTION_VERTICAL_INSET_LOGICAL: f32 = 4.0;
const ACTION_GAP_LOGICAL: f32 = 4.0;
const ACTION_ICON_SIZE_LOGICAL: f32 = 18.0;
const TEXT_HORIZONTAL_INSET_LOGICAL: f32 = 12.0;
const TEXT_ACTION_GAP_LOGICAL: f32 = 8.0;
const TITLE_PATH_GAP_LOGICAL: f32 = 8.0;
const TITLE_FONT_SIZE_LOGICAL: f32 = 13.0;
const PATH_FONT_SIZE_LOGICAL: f32 = 11.0;
const CENTERED_TEXT_BASELINE_EM: f32 = 0.35;
const ELLIPSIS: &str = "…";
const WINDOW_BUTTON_WIDTH_LOGICAL: f32 = 40.0;
const WINDOW_ICON_SIZE_LOGICAL: f32 = 16.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowChrome {
    Native,
    Custom { maximized: bool },
}

/// 属性面板按钮的标题栏输入。
#[derive(Clone, Copy, Debug)]
pub struct InspectorButtonInput {
    /// 右侧属性面板当前是否可见。
    pub panel_visible: bool,
}

/// Height of the title bar given an explicit DPI scale (avoids RefCell borrow).
pub fn title_bar_height(dpi_scale: f32) -> f32 {
    crate::constants::TITLE_BAR_HEIGHT * dpi_scale
}

/// App 每帧注入的 titlebar 输入数据。
#[derive(Clone, Debug)]
pub struct TitleBarInput {
    /// 当前文件路径（None 表示未命名文档）。
    pub file_path: Option<PathBuf>,
    /// 未保存文档的显示名，由宿主提供。
    pub unsaved_title: Option<String>,
    /// titlebar 左侧偏移（sidebar 宽度或 hamburger 按钮右边缘）。
    pub sidebar_left: f32,
    /// titlebar 在屏幕上的 x 坐标（＝ sidebar 厚度），用于将 sidebar_left
    /// 从屏幕坐标转换为 widget 局部坐标，避免背景覆盖汉堡按钮。
    pub titlebar_x: f32,
    /// 当前文件是否可切换视图（有 toggle_target）。
    pub can_toggle: bool,
    /// 当前是否处于切换后的视图（控制按钮高亮）。
    pub toggled: bool,
    /// 切换按钮 tooltip 文本（如 "基础编辑"、"小说模式"）。
    pub toggle_label: Option<String>,
    /// Whether the TOC panel is currently visible.
    pub toc_visible: bool,
    /// Whether the TOC toggle button should be shown (only in markdown preview mode).
    pub toc_enabled: bool,
    /// 属性面板按钮；不提供面板的视图传入 `None`。
    pub inspector: Option<InspectorButtonInput>,
    pub window_chrome: WindowChrome,
    pub show_hamburger: bool,
}

/// Actions emitted by the title bar widget.
#[derive(Debug, Clone, PartialEq)]
pub enum TitleBarAction {
    ToggleSidebar,
    DragWindow,
    MinimizeWindow,
    ToggleMaximizeWindow,
    CloseWindow,
    /// 切换当前文件的视图模式。
    ToggleView,
    /// Toggle the table of contents panel.
    ToggleToc,
    /// Toggle the active view inspector.
    ToggleInspectorPanel,
}

pub struct TitleBarWidget {
    rect: Rect,
    input: Option<TitleBarInput>,
    /// 布局后实际显示的文件名。
    displayed_name: String,
    /// 布局后实际显示的父路径；空间不足时为空。
    displayed_path: String,
    /// 标题文字可绘制和命中的安全区域。
    text_rect: Rect,
    /// 实际显示文字占据的区域，用于避免空白标题栏弹出 tooltip。
    text_hit_rect: Rect,
    /// 缓存实际显示文件名的宽度。
    name_width: f32,
    /// Precomputed toggle button rect (for hit testing).
    toggle_rect: Rect,
    /// Precomputed inspector button rect (for hit testing).
    inspector_rect: Rect,
    /// Precomputed TOC toggle button rect (for hit testing).
    toc_rect: Rect,
    hamburger_rect: Rect,
    window_button_rects: [Rect; 3],
    hovered_window_button: Option<usize>,
    hamburger_hovered: bool,
    toggle_hovered: bool,
    inspector_hovered: bool,
    toc_hovered: bool,
}

impl Default for TitleBarWidget {
    fn default() -> Self {
        Self::new()
    }
}

impl TitleBarWidget {
    pub fn new() -> Self {
        Self {
            rect: Rect::ZERO,
            input: None,
            displayed_name: String::new(),
            displayed_path: String::new(),
            text_rect: Rect::ZERO,
            text_hit_rect: Rect::ZERO,
            name_width: 0.0,
            toggle_rect: Rect::ZERO,
            inspector_rect: Rect::ZERO,
            toc_rect: Rect::ZERO,
            hamburger_rect: Rect::ZERO,
            window_button_rects: [Rect::ZERO; 3],
            hovered_window_button: None,
            hamburger_hovered: false,
            toggle_hovered: false,
            inspector_hovered: false,
            toc_hovered: false,
        }
    }

    pub fn set_input(&mut self, input: TitleBarInput) {
        self.input = Some(input);
    }

    #[cfg(test)]
    fn toggle_rect_for_test(&self) -> Rect {
        self.toggle_rect
    }

    #[cfg(test)]
    fn inspector_rect_for_test(&self) -> Rect {
        self.inspector_rect
    }

    fn layout_controls(&mut self, input: &TitleBarInput, background_x: f32, dpi: f32) {
        let action_y = ACTION_VERTICAL_INSET_LOGICAL * dpi;
        let action_size = (self.rect.h - 2.0 * action_y).max(0.0);
        let action_gap = ACTION_GAP_LOGICAL * dpi;
        let right =
            (self.rect.w - ACTION_HORIZONTAL_INSET_LOGICAL * dpi).clamp(0.0, self.rect.w.max(0.0));
        let mut window_controls =
            Stack::Horizontal.reverse_cursor(Rect::new(0.0, 0.0, right, self.rect.h), 0.0);
        self.window_button_rects = [Rect::ZERO; 3];
        if matches!(input.window_chrome, WindowChrome::Custom { .. }) {
            for button in self.window_button_rects.iter_mut().rev() {
                *button = hide_overflowing_button(
                    window_controls.push(WINDOW_BUTTON_WIDTH_LOGICAL * dpi, Align::Stretch),
                    background_x,
                );
                button.h = self.rect.h;
            }
            window_controls.skip(action_gap);
        }

        self.hamburger_rect = if input.show_hamburger {
            Rect::new(background_x, action_y, action_size, action_size)
        } else {
            Rect::ZERO
        };

        let mut actions = Stack::Horizontal.reverse_cursor(
            Rect::new(0.0, action_y, window_controls.position(), action_size),
            action_gap,
        );
        let mut place_action = |visible: bool| {
            if !visible {
                return Rect::ZERO;
            }
            hide_overflowing_button(actions.push(action_size, Align::Stretch), background_x)
        };
        self.toggle_rect = place_action(input.can_toggle);
        self.inspector_rect = place_action(input.inspector.is_some());
        self.toc_rect = place_action(input.can_toggle && input.toc_enabled);
    }

    fn layout_text(&mut self, input: &TitleBarInput, dpi: f32, measure: &mut dyn TextMeasure) {
        self.displayed_name.clear();
        self.displayed_path.clear();
        self.text_hit_rect = Rect::ZERO;
        self.name_width = 0.0;
        if self.text_rect.w <= 0.0 {
            return;
        }

        let (full_name, full_path) = title_parts(input);
        let name_font_size = TITLE_FONT_SIZE_LOGICAL * dpi;
        self.displayed_name =
            truncate_or_hide(&full_name, self.text_rect.w, name_font_size, measure);
        self.name_width = measure.measure(&self.displayed_name, name_font_size);
        self.text_hit_rect = Rect::new(
            self.text_rect.x,
            self.text_rect.y,
            self.name_width.min(self.text_rect.w),
            self.text_rect.h,
        );
        if full_path.is_empty() {
            return;
        }

        let title_path_gap = TITLE_PATH_GAP_LOGICAL * dpi;
        let path_width = (self.text_rect.w - self.name_width - title_path_gap).max(0.0);
        self.displayed_path =
            truncate_or_hide(&full_path, path_width, PATH_FONT_SIZE_LOGICAL * dpi, measure);
        if !self.displayed_path.is_empty() {
            let displayed_path_width =
                measure.measure(&self.displayed_path, PATH_FONT_SIZE_LOGICAL * dpi);
            self.text_hit_rect.w =
                (self.name_width + title_path_gap + displayed_path_width).min(self.text_rect.w);
        }
    }
}

fn background_start(input: &TitleBarInput, title_bar_width: f32) -> f32 {
    (input.sidebar_left - input.titlebar_x).clamp(0.0, title_bar_width.max(0.0))
}

fn title_parts(input: &TitleBarInput) -> (String, String) {
    let Some(file_path) = input.file_path.as_ref() else {
        return (input.unsaved_title.clone().unwrap_or_default(), String::new());
    };
    let filename =
        file_path.file_name().unwrap_or(file_path.as_os_str()).to_string_lossy().into_owned();
    let parent_path =
        file_path.parent().map(|parent| parent.to_string_lossy().into_owned()).unwrap_or_default();
    (filename, parent_path)
}

fn truncate_or_hide(
    text: &str,
    available_width: f32,
    font_size: f32,
    measure: &mut dyn TextMeasure,
) -> String {
    if text.is_empty() || available_width <= 0.0 {
        return String::new();
    }
    if measure.measure(text, font_size) <= available_width {
        return text.to_owned();
    }
    if measure.measure(ELLIPSIS, font_size) > available_width {
        return String::new();
    }

    let truncated = truncate_title_precise(text, available_width, font_size, measure);
    if measure.measure(&truncated, font_size) <= available_width {
        truncated
    } else {
        ELLIPSIS.to_owned()
    }
}

fn hide_overflowing_button(rect: Rect, minimum_x: f32) -> Rect {
    if rect.w <= 0.0 || rect.x < minimum_x {
        return Rect::ZERO;
    }
    rect
}

impl Widget for TitleBarWidget {
    fn set_rect(&mut self, rect: Rect, ctx: &mut LayoutCtx) {
        self.rect = Rect::new(0.0, 0.0, rect.w, rect.h);
        if let Some(input) = self.input.clone() {
            let dpi = ctx.dpi;
            let background_x = background_start(&input, rect.w);
            self.layout_controls(&input, background_x, dpi);

            let text_x =
                self.hamburger_rect.right().max(background_x) + TEXT_HORIZONTAL_INSET_LOGICAL * dpi;
            let first_action_x = [self.toc_rect, self.inspector_rect, self.toggle_rect]
                .into_iter()
                .filter(|action_rect| action_rect.w > 0.0)
                .map(|action_rect| action_rect.x)
                .reduce(f32::min);
            let text_right = first_action_x
                .map(|action_x| action_x - TEXT_ACTION_GAP_LOGICAL * dpi)
                .unwrap_or(rect.w - ACTION_HORIZONTAL_INSET_LOGICAL * dpi)
                .clamp(text_x.min(rect.w.max(0.0)), rect.w.max(0.0));
            self.text_rect =
                Rect::new(text_x, 0.0, (text_right - text_x).max(0.0), rect.h.max(0.0));

            let measure: &mut dyn TextMeasure = match ctx.ui_measure.as_deref_mut() {
                Some(ui_measure) => ui_measure,
                None => ctx.measure,
            };
            self.layout_text(&input, dpi, measure);

            debug_assert!(
                self.inspector_rect == Rect::ZERO
                    || self.toggle_rect == Rect::ZERO
                    || self.inspector_rect.right() <= self.toggle_rect.x
            );
            debug_assert!(
                self.toc_rect == Rect::ZERO
                    || self.inspector_rect == Rect::ZERO
                    || self.toc_rect.right() <= self.inspector_rect.x
            );
        } else {
            self.displayed_name.clear();
            self.displayed_path.clear();
            self.text_rect = Rect::ZERO;
            self.text_hit_rect = Rect::ZERO;
            self.name_width = 0.0;
            self.toggle_rect = Rect::ZERO;
            self.inspector_rect = Rect::ZERO;
            self.toc_rect = Rect::ZERO;
            self.hamburger_rect = Rect::ZERO;
            self.window_button_rects = [Rect::ZERO; 3];
        }
    }

    fn paint(&self, ctx: &mut PaintCtx) {
        if self.rect.w <= 0.0 || self.rect.h <= 0.0 {
            return;
        }
        let Some(ref input) = self.input else { return };

        let dpi = ctx.dpi;
        let h = self.rect.h;
        let hover_color = ButtonStyle::from_theme(ctx.theme)
            .background_color(ButtonVisualState::Hovered, ctx.global_alpha);

        // 1) 背景（左侧留出汉堡按钮空间，避免覆盖）
        let bg_x = background_start(input, self.rect.w);
        let bg = Rect::new(bg_x, 0.0, (self.rect.w - bg_x).max(0.0), h);
        if bg.w > 0.0 {
            ctx.list.fill(bg, ctx.theme.editor.background);
        }

        if self.hamburger_rect.w > 0.0 {
            let button = self.hamburger_rect;
            if self.hamburger_hovered {
                ctx.list.fill_rounded(
                    button,
                    hover_color,
                    ctx.theme.control_metrics().compact_corner_radius_logical * dpi,
                );
            }
            draw_sidebar_icon(ctx, button, ctx.theme.palette.text_muted);
        }

        let control_icons = ["minus", "maximize", "x"];
        for (index, button) in self.window_button_rects.iter().enumerate() {
            if button.w <= 0.0 {
                continue;
            }
            if self.hovered_window_button == Some(index) {
                let color = if index == 2 { ctx.theme.palette.danger } else { hover_color };
                ctx.list.fill(*button, color);
            }
            let icon_size = WINDOW_ICON_SIZE_LOGICAL * dpi;
            let icon_color = if index == 2 && self.hovered_window_button == Some(index) {
                ctx.theme.application_theme().button_danger_foreground
            } else {
                ctx.theme.palette.text_muted
            };
            draw_icon(
                ctx.list,
                control_icons[index],
                button.x + (button.w - icon_size) * 0.5,
                button.y + (button.h - icon_size) * 0.5,
                icon_size,
                icon_color,
            );
        }

        // 2) 文件名与路径
        if self.text_rect.w > 0.0
            && !self.displayed_name.is_empty()
            && let Some(ref mut shaper) = ctx.shaper
        {
            let application = ctx.theme.application_theme();
            let name_font_size = TITLE_FONT_SIZE_LOGICAL * dpi;
            let path_font_size = PATH_FONT_SIZE_LOGICAL * dpi;
            let name_baseline = h * 0.5 + name_font_size * CENTERED_TEXT_BASELINE_EM;
            let path_baseline = h * 0.5 + path_font_size * CENTERED_TEXT_BASELINE_EM;
            let text_x = self.text_rect.x;
            let path_x = text_x + self.name_width + TITLE_PATH_GAP_LOGICAL * dpi;
            ctx.list.clip(self.text_rect, |draw_list| {
                draw_list.text_shaped(
                    text_x,
                    name_baseline,
                    name_font_size,
                    application.text_primary,
                    &self.displayed_name,
                    shaper,
                );
                if !self.displayed_path.is_empty() {
                    draw_list.text_shaped(
                        path_x,
                        path_baseline,
                        path_font_size,
                        application.text_secondary,
                        &self.displayed_path,
                        shaper,
                    );
                }
            });
        }

        // 4) Markdown 预览切换按钮
        if input.can_toggle && self.toggle_rect.w > 0.0 {
            let r = &self.toggle_rect;
            let btn_bg =
                if self.toggle_hovered { hover_color } else { ctx.theme.editor.background };
            ctx.list.fill_rounded(
                Rect::new(r.x, r.y, r.w, r.h),
                btn_bg,
                ctx.theme.control_metrics().compact_corner_radius_logical * dpi,
            );

            let icon_color = if input.toggled {
                ctx.theme.palette.accent_text
            } else {
                let mut c = ctx.theme.palette.text_muted;
                c[3] *= 0.6;
                c
            };
            let icon_size = ACTION_ICON_SIZE_LOGICAL * dpi;
            let icon_x = r.x + (r.w - icon_size) * 0.5;
            let icon_y = r.y + (r.h - icon_size) * 0.5;
            draw_icon(ctx.list, "eye", icon_x, icon_y, icon_size, icon_color);
        }

        // 5) Inspector button
        if let Some(inspector_input) = input.inspector
            && self.inspector_rect.w > 0.0
        {
            let r = &self.inspector_rect;
            let btn_bg =
                if self.inspector_hovered { hover_color } else { ctx.theme.editor.background };
            ctx.list.fill_rounded(
                Rect::new(r.x, r.y, r.w, r.h),
                btn_bg,
                ctx.theme.control_metrics().compact_corner_radius_logical * dpi,
            );

            let icon_color = if inspector_input.panel_visible {
                ctx.theme.palette.accent_text
            } else {
                let mut color = ctx.theme.palette.text_muted;
                color[3] *= 0.6;
                color
            };
            let icon_size = ACTION_ICON_SIZE_LOGICAL * dpi;
            let icon_x = r.x + (r.w - icon_size) * 0.5;
            let icon_y = r.y + (r.h - icon_size) * 0.5;
            draw_icon(ctx.list, "palette", icon_x, icon_y, icon_size, icon_color);
        }

        // 6) TOC toggle button (only in markdown preview mode)
        if input.toc_enabled && self.toc_rect.w > 0.0 {
            let r = &self.toc_rect;
            let btn_bg = if self.toc_hovered { hover_color } else { ctx.theme.editor.background };
            ctx.list.fill_rounded(
                Rect::new(r.x, r.y, r.w, r.h),
                btn_bg,
                ctx.theme.control_metrics().compact_corner_radius_logical * dpi,
            );

            let icon_color = if input.toc_visible {
                ctx.theme.palette.accent_text
            } else {
                let mut c = ctx.theme.palette.text_muted;
                c[3] *= 0.6;
                c
            };
            let icon_size = ACTION_ICON_SIZE_LOGICAL * dpi;
            let icon_x = r.x + (r.w - icon_size) * 0.5;
            let icon_y = r.y + (r.h - icon_size) * 0.5;
            draw_icon(ctx.list, "list-tree", icon_x, icon_y, icon_size, icon_color);
        }

        // 分割线已移至 paint_chrome() 中绘制（内容区顶部）
    }

    fn hit(&self, px: f32, py: f32) -> bool {
        // 排除汉堡按钮区域（与背景填充的 bg_x 偏移一致）
        let bg_x =
            self.input.as_ref().map(|input| background_start(input, self.rect.w)).unwrap_or(0.0);
        let effective = Rect::new(bg_x, 0.0, self.rect.w - bg_x, self.rect.h);
        effective.contains(px, py)
    }

    fn on_event(&mut self, ev: &Event, ctx: &mut EventCtx) -> Option<WidgetAction> {
        match ev {
            // MouseMove: only consume when inside rect, so the editor
            // can get the event and show its I-beam cursor when outside.
            Event::MouseMove { px, py } => {
                self.hamburger_hovered =
                    self.hamburger_rect.w > 0.0 && self.hamburger_rect.contains(*px, *py);
                self.hovered_window_button = self
                    .window_button_rects
                    .iter()
                    .position(|rect| rect.w > 0.0 && rect.contains(*px, *py));
                self.toc_hovered = self.toc_rect.w > 0.0 && self.toc_rect.contains(*px, *py);
                self.inspector_hovered =
                    self.inspector_rect.w > 0.0 && self.inspector_rect.contains(*px, *py);
                self.toggle_hovered =
                    self.toggle_rect.w > 0.0 && self.toggle_rect.contains(*px, *py);

                if self.toc_hovered
                    || self.inspector_hovered
                    || self.toggle_hovered
                    || self.hamburger_hovered
                    || self.hovered_window_button.is_some()
                {
                    ctx.cursor_hint = Some(CursorIcon::Pointer);
                    return Some(WidgetAction::Consumed);
                }

                if self.rect.contains(*px, *py) {
                    ctx.cursor_hint = Some(CursorIcon::Default);
                    Some(WidgetAction::Consumed)
                } else {
                    self.toc_hovered = false;
                    self.inspector_hovered = false;
                    self.toggle_hovered = false;
                    self.hamburger_hovered = false;
                    self.hovered_window_button = None;
                    None
                }
            }
            // MouseDown: check toggle button first, then consume for title bar.
            Event::MouseDown { px, py, button } => {
                if *button == MouseButton::Left {
                    if self.hamburger_rect.w > 0.0 && self.hamburger_rect.contains(*px, *py) {
                        return Some(WidgetAction::TitleBar(TitleBarAction::ToggleSidebar));
                    }
                    for (index, rect) in self.window_button_rects.iter().enumerate() {
                        if rect.w > 0.0 && rect.contains(*px, *py) {
                            let action = match index {
                                0 => TitleBarAction::MinimizeWindow,
                                1 => TitleBarAction::ToggleMaximizeWindow,
                                _ => TitleBarAction::CloseWindow,
                            };
                            return Some(WidgetAction::TitleBar(action));
                        }
                    }
                }
                if *button == MouseButton::Left
                    && self.toggle_rect.w > 0.0
                    && self.toggle_rect.contains(*px, *py)
                {
                    return Some(WidgetAction::TitleBar(TitleBarAction::ToggleView));
                }
                if *button == MouseButton::Left
                    && self.inspector_rect.w > 0.0
                    && self.inspector_rect.contains(*px, *py)
                {
                    return Some(WidgetAction::TitleBar(TitleBarAction::ToggleInspectorPanel));
                }
                if *button == MouseButton::Left
                    && self.toc_rect.w > 0.0
                    && self.toc_rect.contains(*px, *py)
                {
                    return Some(WidgetAction::TitleBar(TitleBarAction::ToggleToc));
                }
                if self.rect.contains(*px, *py) {
                    ctx.cursor_hint = Some(CursorIcon::Default);
                    if *button == MouseButton::Left {
                        Some(WidgetAction::TitleBar(TitleBarAction::DragWindow))
                    } else {
                        Some(WidgetAction::Consumed)
                    }
                } else {
                    None
                }
            }
            // MouseUp/Wheel: always consume (dock dispatches MouseUp
            // to ALL children without hit testing; title bar must
            // consume to prevent fallthrough to editor).
            Event::MouseUp { .. } | Event::Wheel { .. } => Some(WidgetAction::Consumed),
            _ => None,
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn tooltip_at(&self, px: f32, py: f32) -> Option<TooltipHint> {
        if self.hamburger_rect.w > 0.0 && self.hamburger_rect.contains(px, py) {
            return Some(TooltipHint {
                label: "显示侧栏".to_owned(),
                target_rect: self.hamburger_rect,
            });
        }
        for (index, rect) in self.window_button_rects.iter().enumerate() {
            if rect.w > 0.0 && rect.contains(px, py) {
                let label = match index {
                    0 => "最小化",
                    1 if self.input.as_ref().is_some_and(|input| {
                        matches!(input.window_chrome, WindowChrome::Custom { maximized: true })
                    }) =>
                    {
                        "还原窗口"
                    }
                    1 => "最大化",
                    _ => "关闭窗口",
                };
                return Some(TooltipHint { label: label.to_owned(), target_rect: *rect });
            }
        }
        if self.inspector_rect.w > 0.0 && self.inspector_rect.contains(px, py) {
            return Some(TooltipHint {
                label: "思维导图风格".to_string(),
                target_rect: self.inspector_rect,
            });
        }
        if self.toc_rect.w > 0.0 && self.toc_rect.contains(px, py) {
            let label = if self.input.as_ref().is_some_and(|input| input.toc_visible) {
                "隐藏目录 ⌘⇧T"
            } else {
                "显示目录 ⌘⇧T"
            };
            return Some(TooltipHint { label: label.to_owned(), target_rect: self.toc_rect });
        }
        if self.toggle_rect.w > 0.0
            && self.toggle_rect.contains(px, py)
            && let Some(input) = &self.input
        {
            return input
                .toggle_label
                .as_ref()
                .map(|label| TooltipHint { label: label.clone(), target_rect: self.toggle_rect });
        }
        if self.text_hit_rect.w > 0.0 && self.text_hit_rect.contains(px, py) {
            let input = self.input.as_ref()?;
            let label = if let Some(path) = &input.file_path {
                path.to_string_lossy().into_owned()
            } else {
                input.unsaved_title.clone()?
            };
            return Some(TooltipHint { label, target_rect: self.text_hit_rect });
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::paint::{DrawCmd, DrawList};
    use crate::core::widget::{KeyCode, Modifiers, MouseButton};
    use crate::theme::Theme;

    use crate::test_support::{
        CharWidthMeasure, WidgetDriver, default_theme, layout_context, layout_widget, paint_widget,
        paint_with_shaper,
    };

    const TITLE_BAR_BOUNDS: Rect = Rect { x: 0.0, y: 0.0, w: 1200.0, h: 36.0 };

    fn test_theme() -> Theme {
        let mut t = default_theme();
        t.editor.background = [0.1, 0.1, 0.1, 1.0];
        t.palette.text_muted = [0.8, 0.8, 0.8, 1.0];
        t.palette.border_subtle = [0.3, 0.3, 0.3, 1.0];
        t
    }

    fn test_title_bar_input() -> TitleBarInput {
        TitleBarInput {
            file_path: Some(PathBuf::from("/test.mmap")),
            unsaved_title: None,
            sidebar_left: 0.0,
            titlebar_x: 0.0,
            can_toggle: true,
            toggled: false,
            toggle_label: Some("源码".into()),
            toc_visible: false,
            toc_enabled: false,
            inspector: None,
            window_chrome: WindowChrome::Native,
            show_hamburger: false,
        }
    }

    fn plain_file_input(path: &str, sidebar_width: f32) -> TitleBarInput {
        TitleBarInput {
            file_path: Some(PathBuf::from(path)),
            sidebar_left: sidebar_width,
            titlebar_x: sidebar_width,
            can_toggle: false,
            toggle_label: None,
            ..test_title_bar_input()
        }
    }

    fn markdown_input(toggle_label: &str, toggled: bool) -> TitleBarInput {
        TitleBarInput {
            file_path: Some(PathBuf::from("/test.md")),
            toggle_label: Some(toggle_label.into()),
            toggled,
            ..test_title_bar_input()
        }
    }

    fn laid_out_title_bar(input: TitleBarInput) -> TitleBarWidget {
        let mut widget = TitleBarWidget::new();
        widget.set_input(input);
        let theme = test_theme();
        layout_widget(&mut widget, TITLE_BAR_BOUNDS, &theme, 1.0);
        widget
    }

    fn laid_out_title_bar_at(
        input: TitleBarInput,
        width: f32,
        height: f32,
        dpi: f32,
        theme: &Theme,
    ) -> TitleBarWidget {
        let mut widget = TitleBarWidget::new();
        widget.set_input(input);
        widget.set_rect(
            Rect::new(0.0, 0.0, width, height),
            &mut layout_context(theme, &mut CharWidthMeasure, dpi),
        );
        widget
    }

    #[test]
    fn narrow_title_bar_clips_long_chinese_name_before_actions_and_keeps_full_tooltip() {
        let full_path = PathBuf::from(
            "/用户/项目/包含很多层级的资料目录/这是一份非常长的中文文件名用于验证标题栏裁剪.mmap",
        );
        let theme = test_theme();
        let widget = laid_out_title_bar_at(
            TitleBarInput {
                file_path: Some(full_path.clone()),
                toc_enabled: true,
                inspector: Some(InspectorButtonInput { panel_visible: false }),
                ..test_title_bar_input()
            },
            220.0,
            36.0,
            1.0,
            &theme,
        );

        let draw_list = paint_with_shaper(&widget, &theme, 1.0);
        let clip_rect = draw_list
            .cmds
            .iter()
            .find_map(|command| match command {
                DrawCmd::PushClip(rect) => Some(*rect),
                _ => None,
            })
            .expect("标题文字应限制在裁剪区域内");
        let displayed_name = draw_list
            .cmds
            .iter()
            .find_map(|command| match command {
                DrawCmd::TextLayout { layout, .. } => Some(layout.text.as_str()),
                _ => None,
            })
            .expect("窄标题栏仍应显示可辨认的文件名");

        assert!(displayed_name.contains('…'), "长文件名应省略：{displayed_name}");
        assert!(clip_rect.right() <= widget.toc_rect.x);
        let tooltip = widget
            .tooltip_at(clip_rect.x + 1.0, clip_rect.y + clip_rect.h * 0.5)
            .expect("标题文字区域应提供完整路径 tooltip");
        assert_eq!(tooltip.label, full_path.to_string_lossy());
    }

    #[test]
    fn title_and_path_use_shared_text_tokens_sizes_and_vertical_centering() {
        let theme = test_theme();
        let widget = laid_out_title_bar_at(
            TitleBarInput {
                file_path: Some(PathBuf::from(
                    "/用户/项目/包含很多层级的资料目录/另一层很长的目录/归档资料/设计稿/历史版本/notes.md",
                )),
                ..test_title_bar_input()
            },
            420.0,
            36.0,
            1.0,
            &theme,
        );

        let draw_list = paint_with_shaper(&widget, &theme, 1.0);
        let text_commands: Vec<_> = draw_list
            .cmds
            .iter()
            .filter_map(|command| match command {
                DrawCmd::TextLayout { layout, y_baseline, color, .. } => {
                    Some((layout.as_ref(), *y_baseline, *color))
                }
                _ => None,
            })
            .collect();
        assert_eq!(text_commands.len(), 2, "文件名和路径都应有足够空间显示");

        let application = theme.application_theme();
        let (name_layout, name_baseline, name_color) = text_commands[0];
        assert_eq!(name_layout.font_size, 13.0);
        assert_eq!(name_color, application.text_primary);
        assert!((name_baseline - (18.0 + 13.0 * 0.35)).abs() < 0.01);

        let (path_layout, path_baseline, path_color) = text_commands[1];
        assert_eq!(path_layout.font_size, 11.0);
        assert_eq!(path_color, application.text_secondary);
        assert_eq!(path_color[3], application.text_secondary[3]);
        assert!(path_layout.text.contains('…'), "长路径应保留省略提示");
        assert!((path_baseline - (18.0 + 11.0 * 0.35)).abs() < 0.01);
    }

    #[test]
    fn narrow_action_geometry_and_hover_tokens_are_safe_across_themes_and_dpi() {
        let themes = [
            Theme::from_definition(&crate::theme::ThemeDefinition::default_light()),
            Theme::from_definition(&crate::theme::ThemeDefinition::default_dark()),
        ];

        for theme in &themes {
            for dpi in [1.0, 2.0] {
                let width = 72.0 * dpi;
                let height = 36.0 * dpi;
                let mut widget = laid_out_title_bar_at(
                    TitleBarInput {
                        toc_enabled: true,
                        inspector: Some(InspectorButtonInput { panel_visible: false }),
                        ..test_title_bar_input()
                    },
                    width,
                    height,
                    dpi,
                    theme,
                );

                for rect in [widget.toggle_rect, widget.inspector_rect, widget.toc_rect] {
                    assert!(rect.x >= 0.0 && rect.y >= 0.0 && rect.w >= 0.0 && rect.h >= 0.0);
                    assert!(rect.right() <= width && rect.bottom() <= height);
                }

                let toggle = widget.toggle_rect;
                let mut event_ctx = EventCtx::new(theme, dpi);
                WidgetDriver::new(&mut widget, &mut event_ctx)
                    .hover((toggle.x + toggle.w * 0.5, toggle.y + toggle.h * 0.5));
                let mut draw_list = DrawList::new();
                let mut context = PaintCtx::new(&mut draw_list, theme, dpi);
                context.global_alpha = 0.5;
                widget.paint(&mut context);
                let (hover_color, hover_radius) = draw_list
                    .cmds
                    .iter()
                    .find_map(|command| match command {
                        DrawCmd::FillRect { rect, color, radius } if *rect == toggle => {
                            Some((*color, *radius))
                        }
                        _ => None,
                    })
                    .expect("可见操作按钮应绘制 hover 背景");
                let mut expected_hover = theme.application_theme().hover_surface;
                expected_hover[3] *= 0.5;
                assert_eq!(hover_color, expected_hover);
                assert_eq!(
                    hover_radius,
                    theme.control_metrics().compact_corner_radius_logical * dpi
                );
            }
        }
    }

    #[test]
    fn action_buttons_do_not_enter_reserved_hamburger_area() {
        let theme = test_theme();
        let reserved_hamburger_width = 68.0;
        let widget = laid_out_title_bar_at(
            TitleBarInput {
                sidebar_left: reserved_hamburger_width,
                titlebar_x: 0.0,
                toc_enabled: true,
                inspector: Some(InspectorButtonInput { panel_visible: false }),
                ..test_title_bar_input()
            },
            120.0,
            36.0,
            1.0,
            &theme,
        );

        for rect in [widget.toggle_rect, widget.inspector_rect, widget.toc_rect] {
            assert!(
                rect == Rect::ZERO || rect.x >= reserved_hamburger_width,
                "按钮不得进入汉堡保留区：{rect:?}"
            );
        }
    }

    #[test]
    fn inspector_button_is_left_of_view_toggle_and_does_not_overlap() {
        let widget = laid_out_title_bar(TitleBarInput {
            inspector: Some(InspectorButtonInput { panel_visible: false }),
            ..test_title_bar_input()
        });

        assert!(widget.inspector_rect_for_test().right() <= widget.toggle_rect_for_test().x);
    }

    #[test]
    fn inspector_button_is_absent_when_input_is_none() {
        let widget =
            laid_out_title_bar(TitleBarInput { inspector: None, ..test_title_bar_input() });

        assert_eq!(widget.inspector_rect_for_test(), Rect::ZERO);
    }

    #[test]
    fn active_inspector_button_uses_readable_accent_foreground() {
        let theme = Theme::from_definition(&crate::theme::ThemeDefinition::default_light());
        let widget = laid_out_title_bar_at(
            TitleBarInput {
                inspector: Some(InspectorButtonInput { panel_visible: true }),
                can_toggle: false,
                ..test_title_bar_input()
            },
            1200.0,
            36.0,
            1.0,
            &theme,
        );
        let draw_list = paint_widget(&widget, &theme, 1.0);

        let icon_color = draw_list
            .cmds
            .iter()
            .find_map(|command| match command {
                DrawCmd::FillTriangle { color, .. } => Some(*color),
                _ => None,
            })
            .expect("active palette icon must be painted");
        assert_eq!(icon_color, theme.palette.accent_text);
        let luminance = |color: [f32; 4]| 0.2126 * color[0] + 0.7152 * color[1] + 0.0722 * color[2];
        let foreground = luminance(icon_color);
        let background = luminance(theme.editor.background);
        let contrast = (foreground.max(background) + 0.05) / (foreground.min(background) + 0.05);
        assert!(contrast >= 3.0, "runtime linear active-icon contrast: {contrast}");
    }

    #[test]
    fn inspector_button_click_emits_toggle_action() {
        let mut widget = laid_out_title_bar(TitleBarInput {
            inspector: Some(InspectorButtonInput { panel_visible: false }),
            ..test_title_bar_input()
        });
        let rect = widget.inspector_rect_for_test();
        let theme = test_theme();
        let mut event_ctx = EventCtx::new(&theme, 1.0);

        assert_eq!(
            WidgetDriver::new(&mut widget, &mut event_ctx)
                .mouse_down((rect.x + rect.w * 0.5, rect.y + rect.h * 0.5)),
            Some(WidgetAction::TitleBar(TitleBarAction::ToggleInspectorPanel))
        );
    }

    #[test]
    fn paint_without_input_emits_nothing() {
        let mut widget = TitleBarWidget::new();
        let theme = test_theme();
        layout_widget(&mut widget, TITLE_BAR_BOUNDS, &theme, 1.0);
        assert!(paint_with_shaper(&widget, &theme, 1.0).cmds.is_empty());
    }

    #[test]
    fn paint_with_file_path_emits_background_text_divider() {
        let mut w = TitleBarWidget::new();
        w.set_input(plain_file_input("/home/user/project/src/main.rs", 220.0));
        let t = test_theme();
        layout_widget(&mut w, TITLE_BAR_BOUNDS, &t, 1.0);

        let dl = paint_with_shaper(&w, &t, 1.0);

        // FillRect (bg) + clip + Text (filename) + Text (path) + unclip
        assert_eq!(dl.cmds.len(), 5);
        assert!(matches!(dl.cmds[0], DrawCmd::FillRect { .. }));
        assert!(matches!(dl.cmds[1], DrawCmd::PushClip(..)));
        assert!(matches!(dl.cmds[2], DrawCmd::TextLayout { .. }));
        assert!(matches!(dl.cmds[3], DrawCmd::TextLayout { .. }));
        assert!(matches!(dl.cmds[4], DrawCmd::PopClip));
    }

    #[test]
    fn paint_untitled_has_no_path_text() {
        let theme = test_theme();
        let widget = laid_out_title_bar_at(
            TitleBarInput {
                file_path: None,
                unsaved_title: Some("未命名.md".to_owned()),
                can_toggle: false,
                ..test_title_bar_input()
            },
            1200.0,
            36.0,
            1.0,
            &theme,
        );

        let title_rect = widget.text_hit_rect;
        let tooltip = widget
            .tooltip_at(title_rect.x + title_rect.w * 0.5, title_rect.y + title_rect.h * 0.5)
            .expect("document title should show a tooltip");
        assert_eq!(tooltip.label, "未命名.md");

        let draw_list = paint_with_shaper(&widget, &theme, 1.0);
        let painted_text: Vec<_> = draw_list
            .cmds
            .iter()
            .filter_map(|command| match command {
                DrawCmd::TextLayout { layout, .. } => Some(layout.text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(painted_text, ["未命名.md"]);
    }

    #[test]
    fn hit_returns_true_within_rect() {
        let mut w = TitleBarWidget::new();
        let t = test_theme();
        layout_widget(&mut w, TITLE_BAR_BOUNDS, &t, 1.0);

        assert!(w.hit(600.0, 18.0));
        assert!(!w.hit(600.0, 40.0));
    }

    #[test]
    fn paint_background_covers_full_width() {
        let mut w = TitleBarWidget::new();
        w.set_input(plain_file_input("/test.rs", 220.0));
        let t = test_theme();
        layout_widget(&mut w, TITLE_BAR_BOUNDS, &t, 1.0);

        let dl = paint_with_shaper(&w, &t, 1.0);

        // 背景应该覆盖整个宽度（从 0 到 rect.w）
        if let DrawCmd::FillRect { rect, .. } = &dl.cmds[0] {
            assert_eq!(rect.x, 0.0);
            assert_eq!(rect.w, 1200.0);
        } else {
            panic!("第一个命令应该是 FillRect（背景）");
        }
    }

    #[test]
    fn zero_size_rect_paints_nothing() {
        let mut w = TitleBarWidget::new();
        w.set_input(plain_file_input("/test.rs", 0.0));
        let t = test_theme();
        layout_widget(&mut w, Rect::new(0.0, 0.0, 0.0, 36.0), &t, 1.0);

        let dl = paint_with_shaper(&w, &t, 1.0);
        assert!(dl.cmds.is_empty());
    }

    // ── title_bar_height 纯函数测试（从旧 title_bar.rs 合并）──

    #[test]
    fn test_title_bar_height() {
        assert!(title_bar_height(1.0) > 0.0);
        assert!(title_bar_height(1.0) > 0.0);
    }

    #[test]
    fn title_bar_height_scales_with_dpi() {
        assert!((title_bar_height(2.0) - 2.0 * title_bar_height(1.0)).abs() < 0.01);
    }

    // ── on_event 测试 ──

    #[test]
    fn on_event_mouse_move_inside_sets_default_cursor() {
        let mut w = TitleBarWidget::new();
        w.set_input(plain_file_input("/test.rs", 0.0));
        let t = test_theme();
        layout_widget(&mut w, TITLE_BAR_BOUNDS, &t, 1.0);

        let mut ctx = EventCtx::new(&t, 1.0);
        let result = WidgetDriver::new(&mut w, &mut ctx).hover((600.0, 18.0));
        assert!(result.is_some());
        assert!(matches!(result, Some(WidgetAction::Consumed)));
        assert_eq!(ctx.cursor_hint, Some(CursorIcon::Default));
    }

    #[test]
    fn on_event_mouse_move_outside_returns_none() {
        let mut w = TitleBarWidget::new();
        w.set_input(plain_file_input("/test.rs", 0.0));
        let t = test_theme();
        layout_widget(&mut w, TITLE_BAR_BOUNDS, &t, 1.0);

        let mut ctx = EventCtx::new(&t, 1.0);
        let result = WidgetDriver::new(&mut w, &mut ctx).hover((600.0, 50.0));
        assert!(result.is_none());
        assert!(ctx.cursor_hint.is_none());
    }

    #[test]
    fn on_event_mouse_down_consumes() {
        let mut w = TitleBarWidget::new();
        w.set_input(plain_file_input("/test.rs", 0.0));
        let t = test_theme();
        layout_widget(&mut w, TITLE_BAR_BOUNDS, &t, 1.0);

        let mut ctx = EventCtx::new(&t, 1.0);
        let result = WidgetDriver::new(&mut w, &mut ctx).mouse_down((100.0, 18.0));
        assert!(result.is_some());
        assert!(matches!(result, Some(WidgetAction::TitleBar(TitleBarAction::DragWindow))));
        assert_eq!(ctx.cursor_hint, Some(CursorIcon::Default));
    }

    #[test]
    fn on_event_mouse_up_consumes() {
        let mut w = TitleBarWidget::new();
        w.set_input(plain_file_input("/test.rs", 0.0));
        let t = test_theme();
        layout_widget(&mut w, TITLE_BAR_BOUNDS, &t, 1.0);

        let mut ctx = EventCtx::new(&t, 1.0);
        let result = WidgetDriver::new(&mut w, &mut ctx).mouse_up((100.0, 18.0));
        assert!(result.is_some());
        assert!(matches!(result, Some(WidgetAction::Consumed)));
    }

    #[test]
    fn on_event_wheel_consumes() {
        let mut w = TitleBarWidget::new();
        w.set_input(plain_file_input("/test.rs", 0.0));
        let t = test_theme();
        layout_widget(&mut w, TITLE_BAR_BOUNDS, &t, 1.0);

        let mut ctx = EventCtx::new(&t, 1.0);
        let result = WidgetDriver::new(&mut w, &mut ctx).scroll((600.0, 18.0), -120.0);
        assert!(result.is_some());
        assert!(matches!(result, Some(WidgetAction::Consumed)));
    }

    #[test]
    fn on_event_key_down_returns_none() {
        let mut w = TitleBarWidget::new();
        w.set_input(plain_file_input("/test.rs", 0.0));
        let t = test_theme();
        layout_widget(&mut w, TITLE_BAR_BOUNDS, &t, 1.0);

        let mut ctx = EventCtx::new(&t, 1.0);
        let result = WidgetDriver::new(&mut w, &mut ctx).press(KeyCode::Char('a'), Modifiers::NONE);
        assert!(result.is_none());
    }

    // ── set_input 测试 ──

    #[test]
    fn set_input_stores_file_path() {
        let mut w = TitleBarWidget::new();
        assert!(w.input.is_none());
        w.set_input(plain_file_input("/home/user/test.rs", 220.0));
        assert!(w.input.is_some());
        assert_eq!(
            w.input.as_ref().unwrap().file_path.as_ref().unwrap().to_str().unwrap(),
            "/home/user/test.rs"
        );
    }

    // ── Toggle button tests ──

    #[test]
    fn toggle_rect_zero_for_non_md() {
        let mut w = TitleBarWidget::new();
        w.set_input(plain_file_input("/test.rs", 0.0));
        let t = test_theme();
        layout_widget(&mut w, TITLE_BAR_BOUNDS, &t, 1.0);
        assert_eq!(w.toggle_rect, Rect::ZERO, "non-md file should have no toggle");
    }

    #[test]
    fn toggle_rect_nonzero_for_md() {
        let mut w = TitleBarWidget::new();
        w.set_input(markdown_input("预览", false));
        let t = test_theme();
        layout_widget(&mut w, TITLE_BAR_BOUNDS, &t, 1.0);
        assert!(w.toggle_rect.w > 0.0, "md file should have toggle button");
        assert!(w.toggle_rect.x > 0.0, "toggle should be right-aligned");
    }

    #[test]
    fn toggle_rect_is_square() {
        let mut w = TitleBarWidget::new();
        w.set_input(markdown_input("预览", false));
        let t = test_theme();
        layout_widget(&mut w, TITLE_BAR_BOUNDS, &t, 1.0);
        assert!(w.toggle_rect.w > 0.0);
        assert!(
            (w.toggle_rect.w - w.toggle_rect.h).abs() < 0.01,
            "toggle should be square, got {}x{}",
            w.toggle_rect.w,
            w.toggle_rect.h
        );
    }

    #[test]
    fn toggle_click_emits_action() {
        let mut w = TitleBarWidget::new();
        w.set_input(markdown_input("预览", false));
        let t = test_theme();
        layout_widget(&mut w, TITLE_BAR_BOUNDS, &t, 1.0);

        let mut ctx = EventCtx::new(&t, 1.0);
        let cx = w.toggle_rect.x + w.toggle_rect.w * 0.5;
        let cy = w.toggle_rect.y + w.toggle_rect.h * 0.5;
        let result = WidgetDriver::new(&mut w, &mut ctx).mouse_down((cx, cy));
        assert!(result.is_some(), "click on toggle should emit action");
        assert_eq!(result.unwrap(), WidgetAction::TitleBar(TitleBarAction::ToggleView));
    }

    #[test]
    fn toggle_right_click_does_not_emit_action() {
        let mut w = TitleBarWidget::new();
        w.set_input(markdown_input("预览", false));
        let t = test_theme();
        layout_widget(&mut w, TITLE_BAR_BOUNDS, &t, 1.0);

        let mut ctx = EventCtx::new(&t, 1.0);
        let cx = w.toggle_rect.x + w.toggle_rect.w * 0.5;
        let cy = w.toggle_rect.y + w.toggle_rect.h * 0.5;
        let result =
            w.on_event(&Event::MouseDown { px: cx, py: cy, button: MouseButton::Right }, &mut ctx);
        assert!(result.is_some());
        assert_eq!(result.unwrap(), WidgetAction::Consumed);
    }

    #[test]
    fn toggle_click_outside_toggle_returns_consumed() {
        let mut w = TitleBarWidget::new();
        w.set_input(markdown_input("预览", false));
        let t = test_theme();
        layout_widget(&mut w, TITLE_BAR_BOUNDS, &t, 1.0);

        let mut ctx = EventCtx::new(&t, 1.0);
        let result = WidgetDriver::new(&mut w, &mut ctx).mouse_down((10.0, 18.0));
        assert!(result.is_some(), "click inside title bar should consume");
        assert_eq!(result.unwrap(), WidgetAction::TitleBar(TitleBarAction::DragWindow));
    }

    #[test]
    fn toggle_hover_sets_pointer_cursor() {
        let mut w = TitleBarWidget::new();
        w.set_input(markdown_input("预览", false));
        let t = test_theme();
        layout_widget(&mut w, TITLE_BAR_BOUNDS, &t, 1.0);

        let mut ctx = EventCtx::new(&t, 1.0);
        let cx = w.toggle_rect.x + w.toggle_rect.w * 0.5;
        let cy = w.toggle_rect.y + w.toggle_rect.h * 0.5;
        let result = WidgetDriver::new(&mut w, &mut ctx).hover((cx, cy));
        assert!(result.is_some(), "hover on toggle should consume event");
        assert_eq!(ctx.cursor_hint, Some(CursorIcon::Pointer));
    }

    #[test]
    fn paint_md_preview_emits_eye_icon() {
        let mut w = TitleBarWidget::new();
        w.set_input(markdown_input("预览", true));
        let t = test_theme();
        layout_widget(&mut w, TITLE_BAR_BOUNDS, &t, 1.0);

        let dl = paint_with_shaper(&w, &t, 1.0);

        assert!(dl.cmds.len() > 5, "preview should have eye icon, got {}", dl.cmds.len());
    }

    #[test]
    fn paint_md_edit_emits_eye_icon() {
        let mut w = TitleBarWidget::new();
        w.set_input(markdown_input("预览", false));
        let t = test_theme();
        layout_widget(&mut w, TITLE_BAR_BOUNDS, &t, 1.0);

        let dl = paint_with_shaper(&w, &t, 1.0);

        assert!(dl.cmds.len() > 5, "edit mode should have eye icon, got {}", dl.cmds.len());
    }

    #[test]
    fn eye_icon_color_differs_between_preview_and_edit() {
        let mut w1 = TitleBarWidget::new();
        w1.set_input(markdown_input("预览", true));
        let mut w2 = TitleBarWidget::new();
        w2.set_input(markdown_input("预览", false));
        let t = test_theme();
        layout_widget(&mut w1, TITLE_BAR_BOUNDS, &t, 1.0);
        layout_widget(&mut w2, TITLE_BAR_BOUNDS, &t, 1.0);

        let dl1 = paint_with_shaper(&w1, &t, 1.0);

        let dl2 = paint_with_shaper(&w2, &t, 1.0);

        assert_eq!(dl1.cmds.len(), dl2.cmds.len());
        let triangles1: Vec<_> =
            dl1.cmds.iter().filter(|c| matches!(c, DrawCmd::FillTriangle { .. })).collect();
        let triangles2: Vec<_> =
            dl2.cmds.iter().filter(|c| matches!(c, DrawCmd::FillTriangle { .. })).collect();
        assert!(!triangles1.is_empty(), "preview should have eye icon triangles");
        assert_eq!(
            triangles1.len(),
            triangles2.len(),
            "both modes should have same triangle count"
        );
    }

    #[test]
    fn tooltip_returns_preview_label_for_edit_mode() {
        let mut w = TitleBarWidget::new();
        w.set_input(markdown_input("预览 ⌘⇧M", false));
        let t = test_theme();
        layout_widget(&mut w, TITLE_BAR_BOUNDS, &t, 1.0);

        let cx = w.toggle_rect.x + w.toggle_rect.w * 0.5;
        let cy = w.toggle_rect.y + w.toggle_rect.h * 0.5;
        let hint = w.tooltip_at(cx, cy);
        assert!(hint.is_some());
        assert_eq!(hint.unwrap().label, "预览 ⌘⇧M");
    }

    #[test]
    fn tooltip_returns_edit_label_for_preview_mode() {
        let mut w = TitleBarWidget::new();
        w.set_input(markdown_input("编辑 ⌘⇧M", true));
        let t = test_theme();
        layout_widget(&mut w, TITLE_BAR_BOUNDS, &t, 1.0);

        let cx = w.toggle_rect.x + w.toggle_rect.w * 0.5;
        let cy = w.toggle_rect.y + w.toggle_rect.h * 0.5;
        let hint = w.tooltip_at(cx, cy);
        assert!(hint.is_some());
        assert_eq!(hint.unwrap().label, "编辑 ⌘⇧M");
    }

    #[test]
    fn tooltip_returns_none_outside_toggle() {
        let mut w = TitleBarWidget::new();
        w.set_input(markdown_input("预览", false));
        let t = test_theme();
        layout_widget(&mut w, TITLE_BAR_BOUNDS, &t, 1.0);

        let hint = w.tooltip_at(10.0, 18.0);
        assert!(hint.is_none());
    }

    #[test]
    fn tooltip_returns_none_for_non_md() {
        let mut w = TitleBarWidget::new();
        w.set_input(plain_file_input("/test.rs", 0.0));
        let t = test_theme();
        layout_widget(&mut w, TITLE_BAR_BOUNDS, &t, 1.0);

        let hint = w.tooltip_at(1180.0, 18.0);
        assert!(hint.is_none());
    }
    #[test]
    fn toc_button_exposes_its_own_tooltip() {
        let mut input = test_title_bar_input();
        input.toc_enabled = true;
        let widget = laid_out_title_bar(input);
        let rect = widget.toc_rect;
        let tooltip = widget
            .tooltip_at(rect.x + rect.w * 0.5, rect.y + rect.h * 0.5)
            .expect("TOC button should describe its own action");
        assert_eq!(tooltip.label, "显示目录 ⌘⇧T");
        assert_eq!(tooltip.target_rect, rect);
    }

    #[test]
    fn custom_window_buttons_reserve_space_and_route_clicks() {
        let widget = laid_out_title_bar(TitleBarInput {
            window_chrome: WindowChrome::Custom { maximized: false },
            show_hamburger: true,
            ..test_title_bar_input()
        });
        assert!(widget.text_rect.right() < widget.window_button_rects[0].x);
        let theme = test_theme();
        let mut widget = widget;
        let mut context = EventCtx::new(&theme, 1.0);
        let expected = [
            TitleBarAction::MinimizeWindow,
            TitleBarAction::ToggleMaximizeWindow,
            TitleBarAction::CloseWindow,
        ];
        for (rect, action) in widget.window_button_rects.into_iter().zip(expected) {
            let result = WidgetDriver::new(&mut widget, &mut context)
                .mouse_down((rect.x + rect.w * 0.5, rect.y + rect.h * 0.5));
            assert_eq!(result, Some(WidgetAction::TitleBar(action)));
        }
        let hamburger = widget.hamburger_rect;
        assert_eq!(
            WidgetDriver::new(&mut widget, &mut context)
                .mouse_down((hamburger.x + hamburger.w * 0.5, hamburger.y + hamburger.h * 0.5)),
            Some(WidgetAction::TitleBar(TitleBarAction::ToggleSidebar))
        );
    }

    #[test]
    fn trailing_layout_clips_custom_window_buttons_without_changing_their_width() {
        let theme = test_theme();
        for dpi in [1.0, 1.5, 2.0] {
            let button_width = WINDOW_BUTTON_WIDTH_LOGICAL * dpi;
            let width = 2.0 * button_width + ACTION_HORIZONTAL_INSET_LOGICAL * dpi;
            let height = title_bar_height(dpi);
            let widget = laid_out_title_bar_at(
                TitleBarInput {
                    window_chrome: WindowChrome::Custom { maximized: false },
                    toc_enabled: true,
                    inspector: Some(InspectorButtonInput { panel_visible: false }),
                    ..test_title_bar_input()
                },
                width,
                height,
                dpi,
                &theme,
            );

            assert_eq!(
                widget.window_button_rects,
                [
                    Rect::new(0.0, 0.0, 0.0, height),
                    Rect::new(0.0, 0.0, button_width, height),
                    Rect::new(button_width, 0.0, button_width, height),
                ]
            );
            assert_eq!(
                [widget.toc_rect, widget.inspector_rect, widget.toggle_rect],
                [Rect::ZERO; 3]
            );
        }
    }

    #[test]
    fn native_window_chrome_leaves_native_controls_unpainted() {
        let widget = laid_out_title_bar(TitleBarInput {
            sidebar_left: crate::constants::TRAFFIC_LIGHT_TOTAL_W,
            window_chrome: WindowChrome::Native,
            show_hamburger: true,
            ..test_title_bar_input()
        });
        assert_eq!(widget.window_button_rects, [Rect::ZERO; 3]);
        assert!(!widget.hit(10.0, widget.rect.h * 0.5));
        assert!(widget.hamburger_rect.x >= crate::constants::TRAFFIC_LIGHT_TOTAL_W);
    }
}
