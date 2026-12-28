//! Notora 设置与独立同步中心共用的模态面板。
//!
//! 负责布局、关闭和事件转发，页面导航由视图管理。

use ui::ThemeMode;
use ui::button::{Button, ButtonStyle};
use ui::core::widget::ControlAction;
use ui::core::{Dock, Event, EventCtx, LayoutCtx, PaintCtx, Rect, Widget, WidgetAction, WidgetId};
use ui::modal_frame::SETTINGS_PANEL_LAYOUT;

use crate::notora_settings_view::NotoraSettingsView;
use crate::settings::ProductSettings;

pub(super) const PANEL_CORNER_RADIUS_LOGICAL: f32 = 12.0;
pub(super) const PANEL_HEADER_HEIGHT_LOGICAL: f32 = 48.0;
const ISSUE_LAYOUT: ui::core::OverlayLayout = ui::core::OverlayLayout::CenteredWithinBounds {
    preferred_size: (700.0, 640.0),
    min_margin: 18.0,
    max_width_ratio: 0.94,
    max_height_ratio: 0.92,
};
const CENTER_LAYOUT: ui::core::OverlayLayout = ui::core::OverlayLayout::CenteredWithinBounds {
    preferred_size: (580.0, 440.0),
    min_margin: 18.0,
    max_width_ratio: 0.94,
    max_height_ratio: 0.92,
};
const BACK_BUTTON_ID: WidgetId = WidgetId(0x6e73_796e_0001_0004);
const CLOSE_BUTTON_ID: WidgetId = WidgetId(0x6e6f_746f_636c_6f73);
const CLOSE_BUTTON_SIZE_LOGICAL: f32 = 32.0;
const CLOSE_BUTTON_INSET_LOGICAL: f32 = 12.0;
const CLOSE_ICON_SIZE_LOGICAL: f32 = 16.0;
const HEADER_TITLE_INSET_LOGICAL: f32 = 20.0;
const HEADER_TITLE_BASELINE_LOGICAL: f32 = 30.0;
const HEADER_TITLE_FONT_SIZE_LOGICAL: f32 = 16.0;
const TRANSPARENT: [f32; 4] = [0.0; 4];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum NotoraSettingsPersistenceView {
    #[default]
    Saved,
    SaveFailed {
        message: String,
    },
}

/// Notora 设置界面的完整纯输入。
#[derive(Clone, Debug, PartialEq)]
pub struct SettingsOverlayInput {
    pub product_settings: ProductSettings,
    pub persistence: NotoraSettingsPersistenceView,
    pub sync: crate::note_station::SyncView,
    pub current_sync_note: Option<CurrentSyncNote>,
}

/// 从已保存的工作区笔记和同步基线投影的当前选择。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CurrentSyncNote {
    pub note_id: notora_core::NoteId,
    pub saved_locally_modified: bool,
}

impl SettingsOverlayInput {
    pub fn from_product_settings(product_settings: &ProductSettings) -> Self {
        Self {
            product_settings: product_settings.clone(),
            persistence: NotoraSettingsPersistenceView::Saved,
            sync: crate::note_station::SyncView::default(),
            current_sync_note: None,
        }
    }
}

impl Default for SettingsOverlayInput {
    fn default() -> Self {
        Self::from_product_settings(&ProductSettings::default())
    }
}

/// Notora 设置控件产生的产品级变更。
#[derive(Clone, Debug, PartialEq)]
pub enum ProductSettingsUpdate {
    ThemeMode(ThemeMode),
    UiFontFamily(String),
    FontFamily(String),
    FontSize(f32),
    LineHeightRatio(f32),
    WordWrap(bool),
    MarkdownFirstLineIndent(bool),
    ShowLineNumbers(bool),
    TabWidth(usize),
    ShowStatusBar(bool),
    RuntimeTabLimit(usize),
    AutoSaveDelayMillis(u64),
    CatalogBackupRetention(usize),
}

impl ProductSettingsUpdate {
    pub fn apply_to(&self, settings: &mut ProductSettings) {
        match self {
            Self::ThemeMode(theme_mode) => settings.appearance.theme_mode = *theme_mode,
            Self::UiFontFamily(ui_font_family) => {
                settings.interface.ui_font_family = ui_font_family.clone()
            }
            Self::FontFamily(font_family) => settings.editor.font_family = font_family.clone(),
            Self::FontSize(font_size) => settings.editor.font_size = *font_size,
            Self::LineHeightRatio(line_height_ratio) => {
                settings.editor.line_height_ratio = *line_height_ratio
            }
            Self::WordWrap(word_wrap) => settings.editor.word_wrap = *word_wrap,
            Self::MarkdownFirstLineIndent(enabled) => {
                settings.editor.markdown_first_line_indent = *enabled
            }
            Self::ShowLineNumbers(show_line_numbers) => {
                settings.editor.show_line_numbers = *show_line_numbers
            }
            Self::TabWidth(tab_width) => settings.editor.tab_width = *tab_width,
            Self::ShowStatusBar(show_status_bar) => {
                settings.interface.show_status_bar = *show_status_bar
            }
            Self::RuntimeTabLimit(runtime_tab_limit) => {
                settings.interface.runtime_tab_limit = *runtime_tab_limit
            }
            Self::AutoSaveDelayMillis(auto_save_delay_millis) => {
                settings.workspace.auto_save_delay_millis = *auto_save_delay_millis
            }
            Self::CatalogBackupRetention(catalog_backup_retention) => {
                settings.workspace.catalog_backup_retention = *catalog_backup_retention
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum SettingsOverlayAction {
    Update(ProductSettingsUpdate),
    RetryPersistence,
    OpenSyncSettings,
    NoteStation(crate::note_station::SyncAction),
    ViewChanged,
    Dismiss,
}

pub struct SettingsOverlay {
    view: NotoraSettingsView,
    panel_rect: Rect,
    close_button: Button,
    back_button: Button,
}

impl Default for SettingsOverlay {
    fn default() -> Self {
        Self::new()
    }
}

impl SettingsOverlay {
    pub fn new() -> Self {
        let mut close_button =
            Button::new(CLOSE_BUTTON_ID, close_button_style(&ui::theme::test_theme()));
        close_button.set_icon(Some("x".to_owned()));
        close_button.set_icon_size(CLOSE_ICON_SIZE_LOGICAL);
        close_button.set_accessibility_label(Some("关闭设置".to_owned()));
        let mut back_button =
            Button::new(BACK_BUTTON_ID, close_button_style(&ui::theme::test_theme()));
        back_button.set_icon(Some("chevron-left".to_owned()));
        back_button.set_icon_size(CLOSE_ICON_SIZE_LOGICAL);
        back_button.set_accessibility_label(Some("返回上一级".to_owned()));
        Self {
            back_button,
            view: NotoraSettingsView::new(SettingsOverlayInput::default()),
            panel_rect: Rect::ZERO,
            close_button,
        }
    }

    pub(crate) fn set_center_target(&mut self, target: Option<crate::state::SyncCenterTarget>) {
        if self.view.set_center_target(target) {
            let label = if target.is_some() { "关闭同步中心" } else { "关闭设置" };
            self.close_button.set_accessibility_label(Some(label.to_owned()));
        }
    }

    pub(crate) fn focus_note_station(&mut self) {
        self.set_center_target(None);
        self.view.focus_sync_category();
    }

    pub fn panel_rect(&self) -> Rect {
        self.panel_rect
    }

    pub fn set_input(&mut self, input: SettingsOverlayInput) {
        self.view.set_input(input);
    }

    pub fn next_cursor_blink_at(&self) -> Option<std::time::Instant> {
        self.view.next_cursor_blink_at()
    }

    pub fn ime_cursor_rect(&self) -> Option<Rect> {
        let local = self.view.focused_ime_cursor_rect()?;
        Some(Rect::new(self.panel_rect.x + local.x, self.panel_rect.y + local.y, local.w, local.h))
    }

    pub fn advance_cursor_blink(&mut self, now: std::time::Instant) -> bool {
        self.view.advance_cursor_blink(now)
    }

    pub fn set_rect(&mut self, overlay_rect: Rect, context: &mut LayoutCtx<'_>) {
        let layout = if self.view.shows_sync_issues() {
            ISSUE_LAYOUT
        } else if self.view.center_is_open() {
            CENTER_LAYOUT
        } else {
            SETTINGS_PANEL_LAYOUT
        };
        self.panel_rect = layout.resolve(overlay_rect, context.dpi);
        self.view.set_rect(Rect::new(0.0, 0.0, self.panel_rect.w, self.panel_rect.h), context);
        self.close_button.set_style(close_button_style(context.theme));
        let close = resolve_close_button_rect(self.panel_rect, context.dpi);
        self.close_button.set_rect(close, context);
        self.back_button.set_style(close_button_style(context.theme));
        let left = self.panel_rect.x + self.panel_rect.right() - close.right();
        self.back_button.set_rect(Rect::new(left, close.y, close.w, close.h), context);
    }

    pub fn paint(&self, context: &mut PaintCtx<'_>) {
        let saved_offset = context.list.offset;
        context.list.offset =
            (saved_offset.0 + self.panel_rect.x, saved_offset.1 + self.panel_rect.y);
        self.view.paint(context);
        context.list.offset = saved_offset;
        let title_x = if self.view.center_shows_detail() {
            self.back_button.paint(context);
            self.back_button.rect().right()
        } else {
            self.panel_rect.x + HEADER_TITLE_INSET_LOGICAL * context.dpi
        };
        context.text(
            title_x,
            self.panel_rect.y + HEADER_TITLE_BASELINE_LOGICAL * context.dpi,
            HEADER_TITLE_FONT_SIZE_LOGICAL * context.dpi,
            context.theme.application_theme().text_primary,
            if self.view.center_is_open() { "同步中心" } else { "设置" },
        );
        self.close_button.paint(context);
    }

    pub fn route_event(
        &mut self,
        event: &Event,
        context: &mut EventCtx<'_>,
    ) -> Option<SettingsOverlayAction> {
        if self.view.notebook_menu_is_open() {
            let local_event = Dock::to_local(event, self.panel_rect.x, self.panel_rect.y);
            return self.view.route_event(local_event.as_ref(), context);
        }
        if matches!(event, Event::KeyDown(ui::KeyCode::Escape, _)) {
            return self.view.navigate_back().or_else(|| self.dismiss(context));
        }
        if self.view.center_shows_detail()
            && (self.back_button.is_capturing()
                || matches!(event, Event::MouseDown {px, py, ..} if self.back_button.rect().contains(*px,*py)))
        {
            return self.route_back_event(event, context);
        }
        if self.close_button.is_capturing()
            && matches!(event, Event::MouseMove { .. } | Event::MouseUp { .. })
        {
            return self.route_close_event(event, context);
        }
        if is_backdrop_click(event, self.panel_rect) {
            return self.dismiss(context);
        }
        if let Event::MouseDown { px, py, .. } = event
            && self.close_button.rect().contains(*px, *py)
        {
            return self.route_close_event(event, context);
        }
        let close_action = if matches!(
            event,
            Event::MouseMove { .. } | Event::PointerLeave | Event::InteractionCancel
        ) {
            let back = self
                .view
                .center_shows_detail()
                .then(|| self.route_back_event(event, context))
                .flatten();
            self.route_close_event(event, context).or(back)
        } else {
            None
        };
        let local_event = Dock::to_local(event, self.panel_rect.x, self.panel_rect.y);
        self.view.route_event(local_event.as_ref(), context).or(close_action)
    }

    fn route_back_event(
        &mut self,
        event: &Event,
        context: &mut EventCtx<'_>,
    ) -> Option<SettingsOverlayAction> {
        match self.back_button.on_event(event, context)? {
            WidgetAction::Control(ControlAction::Activated { id: BACK_BUTTON_ID }) => {
                self.view.navigate_back()
            }
            _ => Some(SettingsOverlayAction::ViewChanged),
        }
    }

    fn route_close_event(
        &mut self,
        event: &Event,
        context: &mut EventCtx<'_>,
    ) -> Option<SettingsOverlayAction> {
        match self.close_button.on_event(event, context)? {
            WidgetAction::Control(ControlAction::Activated { id: CLOSE_BUTTON_ID }) => {
                self.dismiss(context)
            }
            _ => Some(SettingsOverlayAction::ViewChanged),
        }
    }

    fn dismiss(&mut self, context: &mut EventCtx<'_>) -> Option<SettingsOverlayAction> {
        let _ = self.back_button.on_event(&Event::InteractionCancel, context);
        let _ = self.close_button.on_event(&Event::InteractionCancel, context);
        let _ = self.view.route_event(&Event::InteractionCancel, context);
        self.view.leave_sync_page();
        Some(SettingsOverlayAction::Dismiss)
    }
}

fn close_button_style(theme: &ui::Theme) -> ButtonStyle {
    ButtonStyle {
        background: TRANSPARENT,
        border: TRANSPARENT,
        pad_x_logical: (CLOSE_BUTTON_SIZE_LOGICAL - CLOSE_ICON_SIZE_LOGICAL) * 0.5,
        ..ButtonStyle::from_theme(theme)
    }
}

fn resolve_close_button_rect(panel: Rect, dpi: f32) -> Rect {
    let size = (CLOSE_BUTTON_SIZE_LOGICAL * dpi).min(panel.w).min(panel.h);
    let inset_x = (CLOSE_BUTTON_INSET_LOGICAL * dpi).min((panel.w - size) * 0.5);
    let inset_y = (CLOSE_BUTTON_INSET_LOGICAL * dpi).min((panel.h - size) * 0.5);
    Rect::new(panel.right() - inset_x - size, panel.y + inset_y, size, size)
}

fn is_backdrop_click(event: &Event, panel_rect: Rect) -> bool {
    let Event::MouseDown { px, py, button: ui::MouseButton::Left } = event else {
        return false;
    };
    !panel_rect.contains(*px, *py)
}

#[cfg(test)]
#[path = "settings_overlay_tests.rs"]
mod regression_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_input_is_notora_owned() {
        let mut settings = ProductSettings::default();
        settings.editor.font_size = 18.0;
        settings.workspace.auto_save_delay_millis = 1_200;

        let input = SettingsOverlayInput::from_product_settings(&settings);

        assert_eq!(input.product_settings.editor.font_size, 18.0);
        assert_eq!(input.product_settings.workspace.auto_save_delay_millis, 1_200);
        assert_eq!(input.persistence, NotoraSettingsPersistenceView::Saved);
    }

    #[test]
    fn typed_updates_only_change_their_matching_product_fields() {
        let mut settings = ProductSettings::default();
        ProductSettingsUpdate::TabWidth(6).apply_to(&mut settings);
        ProductSettingsUpdate::MarkdownFirstLineIndent(true).apply_to(&mut settings);
        ProductSettingsUpdate::RuntimeTabLimit(6).apply_to(&mut settings);
        ProductSettingsUpdate::AutoSaveDelayMillis(1_200).apply_to(&mut settings);
        ProductSettingsUpdate::CatalogBackupRetention(4).apply_to(&mut settings);

        assert_eq!(settings.editor.tab_width, 6);
        assert!(settings.editor.markdown_first_line_indent);
        assert_eq!(settings.interface.runtime_tab_limit, 6);
        assert_eq!(settings.workspace.auto_save_delay_millis, 1_200);
        assert_eq!(settings.workspace.catalog_backup_retention, 4);
    }

    #[test]
    fn panel_uses_notora_preferred_size_and_respects_window_margins() {
        assert_eq!(
            SETTINGS_PANEL_LAYOUT.resolve(Rect::new(0.0, 0.0, 1_200.0, 800.0), 1.0),
            Rect::new(240.0, 120.0, 720.0, 560.0),
        );
        let compact = SETTINGS_PANEL_LAYOUT.resolve(Rect::new(0.0, 0.0, 500.0, 400.0), 1.0);
        assert!(compact.w <= 452.0);
        assert!(compact.h <= 352.0);
    }
}
#[test]
fn escape_closes_the_notebook_menu_before_dismissing_settings() {
    use notora_sync::synology::{Notebook, NotebookAccess, NotebookKind};
    use ui::{KeyCode, Modifiers, NoopMeasure};

    let mut overlay = SettingsOverlay::new();
    let mut input = SettingsOverlayInput::default();
    input.sync.workspace_open = true;
    input.sync.connected = true;
    input.sync.notebooks = std::sync::Arc::new(vec![Notebook {
        object_id: "notebook-1".into(),
        title: "项目".into(),
        kind: NotebookKind::Standard,
        access: NotebookAccess::ReadOnly,
    }]);
    overlay.set_input(input);
    overlay.focus_note_station();
    let theme = ui::theme::test_theme();
    let mut measure = NoopMeasure;
    overlay.set_rect(
        Rect::new(0.0, 0.0, 1200.0, 800.0),
        &mut LayoutCtx { measure: &mut measure, ui_measure: None, theme: &theme, dpi: 1.0 },
    );
    let mut context = EventCtx::new(&theme, 1.0);
    let mut send_key =
        |key| overlay.route_event(&Event::KeyDown(key, Modifiers::NONE), &mut context);
    assert_eq!(send_key(KeyCode::Tab), Some(SettingsOverlayAction::ViewChanged));
    assert_eq!(send_key(KeyCode::Enter), Some(SettingsOverlayAction::ViewChanged));
    assert_eq!(send_key(KeyCode::Escape), Some(SettingsOverlayAction::ViewChanged));
    assert_eq!(send_key(KeyCode::Escape), Some(SettingsOverlayAction::Dismiss));
}
