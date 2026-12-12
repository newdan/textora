//! Notora 独立设置界面。
//!
//! 本模块只复用 `ui` 的基础表单控件，不复用 Textora 的 `SettingsView` 业务页面。

mod sync;

use std::collections::HashMap;

use ui::ThemeMode;
use ui::button::{Button, ButtonCollection, ButtonStyle};
use ui::core::widget::{ControlAction, TextPayload, WidgetId};
use ui::core::{
    Dock, Event, EventCtx, FocusDirection, KeyCode, LayoutCtx, PaintCtx, Rect, Widget,
    WidgetAction, next_focus_target,
};
use ui::form::{FormRow, FormRowStyle, FormSection, FormSectionStyle, FormView, FormViewStyle};
use ui::inline_group::{CrossAlignment, InlineChild, InlineGroup, MainAlignment};
use ui::label::{Label, LabelStyle};
use ui::switch::Switch;
use ui::text_box::TextBox;
use ui::theme::SettingsTheme;

use crate::settings_overlay::{
    NotoraSettingsPersistenceView, PANEL_CORNER_RADIUS_LOGICAL, PANEL_HEADER_HEIGHT_LOGICAL,
    ProductSettingsUpdate, SettingsOverlayAction, SettingsOverlayInput,
};

const SIDEBAR_WIDTH_LOGICAL: f32 = 152.0;
const COMPACT_SIDEBAR_WIDTH_LOGICAL: f32 = 104.0;
const COMPACT_LAYOUT_THRESHOLD_LOGICAL: f32 = 520.0;
const SIDEBAR_TOP_INSET_LOGICAL: f32 = 12.0;
const CATEGORY_HORIZONTAL_INSET_LOGICAL: f32 = 10.0;
const CATEGORY_HEIGHT_LOGICAL: f32 = 34.0;
const CATEGORY_GAP_LOGICAL: f32 = 4.0;
const FORM_INSET_LOGICAL: f32 = 20.0;
const COMPACT_FORM_INSET_LOGICAL: f32 = 12.0;
const FORM_GAP_LOGICAL: f32 = 12.0;
const TEXT_BOX_WIDTH_LOGICAL: f32 = 200.0;
const CONTROL_HEIGHT_LOGICAL: f32 = 32.0;
const SEGMENT_WIDTH_LOGICAL: f32 = ui::button::ButtonMetrics::text_width(4);
const ROW_HEIGHT_LOGICAL: f32 = 64.0;
const STACKED_ROW_HEIGHT_LOGICAL: f32 = 120.0;
const ROW_STACK_GAP_LOGICAL: f32 = 8.0;
const ROW_LABEL_WIDTH_LOGICAL: f32 = 240.0;
const ROW_COLUMN_GAP_LOGICAL: f32 = 12.0;
const ROW_VERTICAL_INSET_LOGICAL: f32 = 10.0;
const ROW_HORIZONTAL_INSET_LOGICAL: f32 = 16.0;
const SECTION_TITLE_GAP_LOGICAL: f32 = 6.0;
const SECTION_DESCRIPTION_GAP_LOGICAL: f32 = 14.0;
const SECTION_CORNER_RADIUS_LOGICAL: f32 = 10.0;
const SIDEBAR_SEPARATOR_WIDTH_LOGICAL: f32 = 1.0;
const MESSAGE_HEIGHT_LOGICAL: f32 = 40.0;
const MESSAGE_GAP_LOGICAL: f32 = 10.0;
const MESSAGE_BASELINE_OFFSET_LOGICAL: f32 = 4.0;
const MESSAGE_LINE_HEIGHT_LOGICAL: f32 = 16.0;
const MESSAGE_MAXIMUM_LINES: usize = 2;
const RETRY_BUTTON_WIDTH_LOGICAL: f32 = ui::button::ButtonMetrics::text_width(2);

const APPEARANCE_CATEGORY_ID: WidgetId = WidgetId(0x6e6f_746f_6170_7065);
const EDITOR_CATEGORY_ID: WidgetId = WidgetId(0x6e6f_746f_6564_6974);
const INTERFACE_CATEGORY_ID: WidgetId = WidgetId(0x6e6f_746f_696e_7466);
const WORKSPACE_CATEGORY_ID: WidgetId = WidgetId(0x6e6f_746f_776f_726b);
const THEME_SYSTEM_ID: WidgetId = WidgetId(0x6e6f_746f_7468_7379);
const THEME_DARK_ID: WidgetId = WidgetId(0x6e6f_746f_7468_6461);
const THEME_LIGHT_ID: WidgetId = WidgetId(0x6e6f_746f_7468_6c69);
const FONT_FAMILY_ID: WidgetId = WidgetId(0x6e6f_746f_666f_6e74);
const UI_FONT_FAMILY_ID: WidgetId = WidgetId(0x6e6f_746f_7569_666e);
const FONT_SIZE_ID: WidgetId = WidgetId(0x6e6f_746f_7369_7a65);
const LINE_HEIGHT_RATIO_ID: WidgetId = WidgetId(0x6e6f_746f_6c69_6e65);
const WORD_WRAP_ID: WidgetId = WidgetId(0x6e6f_746f_7772_6170);
const MARKDOWN_FIRST_LINE_INDENT_ID: WidgetId = WidgetId(0x6e6f_746f_6d64_696e);
const LINE_NUMBERS_ID: WidgetId = WidgetId(0x6e6f_746f_6e75_6d62);
const TAB_WIDTH_ID: WidgetId = WidgetId(0x6e6f_746f_7461_6273);
const STATUS_BAR_ID: WidgetId = WidgetId(0x6e6f_746f_7374_6174);
const RUNTIME_TAB_LIMIT_ID: WidgetId = WidgetId(0x6e6f_746f_7274_6c69);
const AUTO_SAVE_DELAY_ID: WidgetId = WidgetId(0x6e6f_746f_6175_746f);
const CATALOG_BACKUP_RETENTION_ID: WidgetId = WidgetId(0x6e6f_746f_6261_636b);
const RETRY_PERSISTENCE_ID: WidgetId = WidgetId(0x6e6f_746f_7265_7472);

const MINIMUM_FONT_SIZE: f32 = 6.0;
const MAXIMUM_FONT_SIZE: f32 = 72.0;
const MINIMUM_LINE_HEIGHT_RATIO: f32 = 1.0;
const MAXIMUM_LINE_HEIGHT_RATIO: f32 = 3.0;
const MINIMUM_TAB_WIDTH: usize = 1;
const MAXIMUM_TAB_WIDTH: usize = 16;
const MINIMUM_RUNTIME_TAB_LIMIT: usize = 1;
const MAXIMUM_RUNTIME_TAB_LIMIT: usize = 128;
const MINIMUM_AUTO_SAVE_DELAY_MILLIS: u64 = 100;
const MAXIMUM_AUTO_SAVE_DELAY_MILLIS: u64 = 60_000;
const MINIMUM_CATALOG_BACKUP_RETENTION: usize = 1;
const MAXIMUM_CATALOG_BACKUP_RETENTION: usize = 100;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum NotoraSettingsCategory {
    #[default]
    Appearance,
    Editor,
    Interface,
    Workspace,
    Sync,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FieldValidation {
    id: WidgetId,
    message: &'static str,
}

pub(super) struct NotoraSettingsView {
    rect: Rect,
    dpi: f32,
    sidebar_width: f32,
    input: SettingsOverlayInput,
    active_category: NotoraSettingsCategory,
    category_buttons: ButtonCollection,
    category_rects: Vec<Rect>,
    retry_pointer_active: bool,
    form: FormView,
    form_rect: Rect,
    form_needs_layout: bool,
    focused_id: Option<WidgetId>,
    text_drafts: HashMap<WidgetId, String>,
    sync_draft: sync::SyncDraft,
    validation: Option<FieldValidation>,
    message_rect: Rect,
    retry_button: Button,
    settings_theme: SettingsTheme,
}

impl NotoraSettingsView {
    pub(super) fn new(input: SettingsOverlayInput) -> Self {
        let settings_theme = fallback_settings_theme();
        let active_category = NotoraSettingsCategory::default();
        let mut view = Self {
            rect: Rect::ZERO,
            dpi: 1.0,
            sidebar_width: 0.0,
            input,
            active_category,
            category_buttons: ButtonCollection::new(Vec::new()),
            category_rects: Vec::new(),
            retry_pointer_active: false,
            form: FormView::new(FormViewStyle::default()),
            form_rect: Rect::ZERO,
            form_needs_layout: true,
            focused_id: None,
            text_drafts: HashMap::new(),
            sync_draft: sync::SyncDraft::default(),
            validation: None,
            message_rect: Rect::ZERO,
            retry_button: Button::new(RETRY_PERSISTENCE_ID, action_button_style(settings_theme)),
            settings_theme,
        };
        view.retry_button.set_text(Some("重试".to_owned()));
        view.category_buttons = view.build_category_buttons();
        view
    }

    pub(super) fn set_input(&mut self, input: SettingsOverlayInput) {
        if self.input == input {
            return;
        }
        let previous = &self.input.sync;
        if previous.workspace_key != input.sync.workspace_key
            || input.sync.source_changed_from(previous)
        {
            self.clear_sync_workspace_drafts();
        }
        if input.sync.connected && !input.sync.busy {
            self.clear_submitted_remember_login();
        }
        if self.input.sync.local_changes != input.sync.local_changes {
            self.clear_local_selection();
        }
        if self.input.sync.conflict_review.is_some() != input.sync.conflict_review.is_some()
            || self.input.sync.detach_preview.is_some() != input.sync.detach_preview.is_some()
            || self.input.sync.local_changes.is_some() != input.sync.local_changes.is_some()
            || self.input.sync.recycle_preview.is_some() != input.sync.recycle_preview.is_some()
        {
            self.form.reset_scroll();
        }
        self.form_needs_layout |= self.input.product_settings != input.product_settings
            || self.active_category == NotoraSettingsCategory::Sync
                && (self.input.sync != input.sync
                    || self.input.current_sync_note != input.current_sync_note);
        self.input = input;
    }

    pub(super) fn next_cursor_blink_at(&self) -> Option<std::time::Instant> {
        self.form.next_cursor_blink_at()
    }

    pub(super) fn focused_ime_cursor_rect(&self) -> Option<Rect> {
        let local = self.form.focused_ime_cursor_rect()?;
        Some(Rect::new(self.form_rect.x + local.x, self.form_rect.y + local.y, local.w, local.h))
    }

    pub(super) fn advance_cursor_blink(&mut self, now: std::time::Instant) -> bool {
        self.form.advance_cursor_blink(now)
    }

    pub(super) fn set_rect(&mut self, rect: Rect, context: &mut LayoutCtx<'_>) {
        self.rect = Rect::new(0.0, 0.0, rect.w.max(0.0), rect.h.max(0.0));
        self.dpi = context.dpi;
        let next_theme = context.theme.settings_theme();
        if self.settings_theme != next_theme {
            self.settings_theme = next_theme;
            self.category_buttons = self.build_category_buttons();
            self.set_control_focus(self.focused_id);
            self.retry_button.set_style(action_button_style(next_theme));
            self.form_needs_layout = true;
        }
        self.layout_categories(context);
        self.layout_form_and_message(context);
    }

    pub(super) fn paint(&self, context: &mut PaintCtx<'_>) {
        self.paint_panel_background(context);
        let separator_width = SIDEBAR_SEPARATOR_WIDTH_LOGICAL * context.dpi;
        context.list.fill(
            Rect::new(
                (self.sidebar_width - separator_width).max(0.0),
                0.0,
                separator_width,
                self.rect.h,
            ),
            self.settings_theme.separator,
        );
        self.category_buttons.paint(context);
        paint_widget_at(&self.form, self.form_rect, context);
        self.paint_message(context);
    }

    fn paint_panel_background(&self, context: &mut PaintCtx<'_>) {
        let sidebar_rect = Rect::new(0.0, 0.0, self.sidebar_width, self.rect.h);
        let content_rect =
            Rect::new(self.sidebar_width, 0.0, self.rect.w - self.sidebar_width, self.rect.h);
        for (clip_rect, surface) in [
            (sidebar_rect, self.settings_theme.sidebar_surface),
            (content_rect, self.settings_theme.modal_surface),
        ] {
            context.list.clip(clip_rect, |list| {
                list.fill_rounded(self.rect, surface, PANEL_CORNER_RADIUS_LOGICAL * context.dpi);
            });
        }
    }

    pub(super) fn route_event(
        &mut self,
        event: &Event,
        context: &mut EventCtx<'_>,
    ) -> Option<SettingsOverlayAction> {
        if matches!(event, Event::PointerLeave) {
            let category_action = self.dispatch_category_event(event, context);
            let form_action = self.dispatch_form_event(event, context);
            return form_action.or(category_action);
        }
        if matches!(event, Event::InteractionCancel) {
            self.retry_pointer_active = false;
            let _ = self.dispatch_category_event(event, context);
            let _ = self.retry_button.on_event(event, context);
            let _ = self.dispatch_form_event(event, context);
            return Some(SettingsOverlayAction::ViewChanged);
        }
        if self.form.is_capturing()
            && matches!(event, Event::MouseMove { .. } | Event::MouseUp { .. })
        {
            return self.dispatch_form_event(event, context);
        }
        if self.retry_pointer_active
            && matches!(event, Event::MouseMove { .. } | Event::MouseUp { .. })
        {
            let action = self.dispatch_retry_event(event, context);
            if matches!(event, Event::MouseUp { .. }) {
                self.retry_pointer_active = false;
            }
            return action;
        }
        if self.category_buttons.is_capturing()
            && matches!(event, Event::MouseMove { .. } | Event::MouseUp { .. })
        {
            return self.dispatch_category_event(event, context);
        }

        match event {
            Event::MouseDown { px, py, .. } => {
                if self.retry_is_visible() && self.retry_button_rect().contains(*px, *py) {
                    self.retry_pointer_active = true;
                    return self.dispatch_retry_event(event, context);
                }
                if self.category_index_at(*px, *py).is_some() {
                    return self.dispatch_category_event(event, context);
                }
                self.dispatch_form_event(event, context)
            }
            Event::MouseMove { .. } => {
                let category_action = self.dispatch_category_event(event, context);
                if self.retry_is_visible() {
                    let _ = self.dispatch_retry_event(event, context);
                }
                self.dispatch_form_event(event, context).or(category_action)
            }
            Event::KeyDown(KeyCode::Tab, modifiers) => {
                let direction = if modifiers.shift {
                    FocusDirection::Backward
                } else {
                    FocusDirection::Forward
                };
                self.cycle_focus(direction)
            }
            Event::KeyDown(..)
                if self.focused_id == Some(RETRY_PERSISTENCE_ID) && self.retry_is_visible() =>
            {
                self.dispatch_retry_event(event, context)
            }
            Event::KeyDown(..) => self
                .dispatch_category_event(event, context)
                .or_else(|| self.dispatch_form_event(event, context)),
            _ => self.dispatch_form_event(event, context),
        }
    }

    #[cfg(test)]
    pub(super) fn active_category_name(&self) -> &'static str {
        match self.active_category {
            NotoraSettingsCategory::Appearance => "appearance",
            NotoraSettingsCategory::Editor => "editor",
            NotoraSettingsCategory::Interface => "interface",
            NotoraSettingsCategory::Workspace => "workspace",
            NotoraSettingsCategory::Sync => "sync",
        }
    }

    fn build_category_buttons(&self) -> ButtonCollection {
        ButtonCollection::new(
            [
                (NotoraSettingsCategory::Appearance, "外观", APPEARANCE_CATEGORY_ID),
                (NotoraSettingsCategory::Editor, "编辑器", EDITOR_CATEGORY_ID),
                (NotoraSettingsCategory::Interface, "界面", INTERFACE_CATEGORY_ID),
                (NotoraSettingsCategory::Workspace, "工作区", WORKSPACE_CATEGORY_ID),
                (NotoraSettingsCategory::Sync, "同步", sync::CATEGORY_ID),
            ]
            .into_iter()
            .map(|(category, title, id)| {
                let mut button = Button::new(id, category_button_style(self.settings_theme));
                button.set_text(Some(title.to_owned()));
                button.set_selected(category == self.active_category);
                button
            })
            .collect(),
        )
    }

    fn category_for_id(id: WidgetId) -> Option<NotoraSettingsCategory> {
        match id {
            APPEARANCE_CATEGORY_ID => Some(NotoraSettingsCategory::Appearance),
            EDITOR_CATEGORY_ID => Some(NotoraSettingsCategory::Editor),
            INTERFACE_CATEGORY_ID => Some(NotoraSettingsCategory::Interface),
            WORKSPACE_CATEGORY_ID => Some(NotoraSettingsCategory::Workspace),
            sync::CATEGORY_ID => Some(NotoraSettingsCategory::Sync),
            _ => None,
        }
    }

    fn sync_category_selection(&mut self) {
        for button in self.category_buttons.buttons_mut() {
            button.set_selected(
                button.id().and_then(Self::category_for_id) == Some(self.active_category),
            );
        }
    }

    fn layout_categories(&mut self, context: &mut LayoutCtx<'_>) {
        let compact = self.rect.w < COMPACT_LAYOUT_THRESHOLD_LOGICAL * context.dpi;
        let sidebar_width_logical =
            if compact { COMPACT_SIDEBAR_WIDTH_LOGICAL } else { SIDEBAR_WIDTH_LOGICAL };
        self.sidebar_width = (sidebar_width_logical * context.dpi).min(self.rect.w);
        let mut category_rects = Vec::with_capacity(self.category_buttons.buttons().len());
        let mut category_y =
            (PANEL_HEADER_HEIGHT_LOGICAL + SIDEBAR_TOP_INSET_LOGICAL) * context.dpi;
        for button in self.category_buttons.buttons_mut() {
            button.set_style(category_button_style(self.settings_theme));
            let rect = Rect::new(
                CATEGORY_HORIZONTAL_INSET_LOGICAL * context.dpi,
                category_y,
                (self.sidebar_width - CATEGORY_HORIZONTAL_INSET_LOGICAL * 2.0 * context.dpi)
                    .max(0.0),
                CATEGORY_HEIGHT_LOGICAL * context.dpi,
            );
            category_rects.push(rect);
            category_y += rect.h + CATEGORY_GAP_LOGICAL * context.dpi;
        }
        self.category_buttons.set_rects(category_rects.clone(), context);
        self.category_rects = category_rects;
    }

    fn layout_form_and_message(&mut self, context: &mut LayoutCtx<'_>) {
        let compact = self.rect.w < COMPACT_LAYOUT_THRESHOLD_LOGICAL * context.dpi;
        let form_inset_logical =
            if compact { COMPACT_FORM_INSET_LOGICAL } else { FORM_INSET_LOGICAL };
        let form_inset = form_inset_logical * context.dpi;
        let form_gap = FORM_GAP_LOGICAL * context.dpi;
        let header_height = PANEL_HEADER_HEIGHT_LOGICAL * context.dpi;
        let message_height =
            if self.message_text().is_some() { MESSAGE_HEIGHT_LOGICAL * context.dpi } else { 0.0 };
        let message_gap =
            if message_height > 0.0 { MESSAGE_GAP_LOGICAL * context.dpi } else { 0.0 };
        self.form_rect = Rect::new(
            self.sidebar_width + form_gap + form_inset,
            header_height + form_inset,
            (self.rect.w - self.sidebar_width - form_gap - form_inset * 2.0).max(0.0),
            (self.rect.h - header_height - form_inset * 2.0 - message_height - message_gap)
                .max(0.0),
        );
        self.message_rect = Rect::new(
            self.form_rect.x,
            self.form_rect.bottom() + message_gap,
            self.form_rect.w,
            message_height,
        );
        if self.form_needs_layout {
            self.rebuild_form(context);
        }
        self.form.set_row_height_logical(self.row_height_logical());
        self.form.set_rect(Rect::new(0.0, 0.0, self.form_rect.w, self.form_rect.h), context);
        let retry_rect = self.retry_button_rect();
        self.retry_button.set_rect(Rect::new(0.0, 0.0, retry_rect.w, retry_rect.h), context);
    }

    fn rebuild_form(&mut self, context: &mut LayoutCtx<'_>) {
        let sections = match self.active_category {
            NotoraSettingsCategory::Appearance => self.appearance_sections(),
            NotoraSettingsCategory::Editor => self.editor_sections(),
            NotoraSettingsCategory::Interface => self.interface_sections(),
            NotoraSettingsCategory::Workspace => self.workspace_sections(),
            NotoraSettingsCategory::Sync => self.sync_sections(),
        };
        self.form.replace_sections_preserving_state(sections, context);
        self.set_control_focus(self.focused_id);
        self.form_needs_layout = false;
    }

    fn appearance_sections(&self) -> Vec<FormSection> {
        vec![self.settings_section("外观", "选择外观，即时生效。", vec![self.theme_mode_row()])]
    }

    fn editor_sections(&self) -> Vec<FormSection> {
        let editor = &self.input.product_settings.editor;
        vec![self.settings_section(
            "编辑器",
            "文本输入按 Enter 应用。",
            vec![
                self.text_row(
                    FONT_FAMILY_ID,
                    "正文字体",
                    "输入字体名称；代码块仍使用等宽字体。",
                    &editor.font_family,
                    "字体名称",
                ),
                self.text_row(
                    FONT_SIZE_ID,
                    "字号",
                    "允许范围：6–72。",
                    &format_float(editor.font_size),
                    "6–72",
                ),
                self.text_row(
                    LINE_HEIGHT_RATIO_ID,
                    "行高比例",
                    "允许范围：1–3。",
                    &format_float(editor.line_height_ratio),
                    "1–3",
                ),
                self.switch_row(
                    WORD_WRAP_ID,
                    "自动换行",
                    "根据编辑区域宽度折行。",
                    editor.word_wrap,
                ),
                self.switch_row(
                    MARKDOWN_FIRST_LINE_INDENT_ID,
                    "Markdown 首行缩进",
                    "缩进两字符，仅影响排版。",
                    editor.markdown_first_line_indent,
                ),
                self.switch_row(
                    LINE_NUMBERS_ID,
                    "显示行号",
                    "在左侧显示行号。",
                    editor.show_line_numbers,
                ),
                self.text_row(
                    TAB_WIDTH_ID,
                    "制表符宽度",
                    "允许范围：1–16 个空格。",
                    &editor.tab_width.to_string(),
                    "1–16",
                ),
            ],
        )]
    }

    fn interface_sections(&self) -> Vec<FormSection> {
        let interface = &self.input.product_settings.interface;
        vec![self.settings_section(
            "界面",
            "数值输入按 Enter 应用。",
            vec![
                self.text_row(
                    UI_FONT_FAMILY_ID,
                    "界面字体",
                    "控制侧栏、标题与按钮文字；不影响正文。",
                    &interface.ui_font_family,
                    "字体名称",
                ),
                self.switch_row(
                    STATUS_BAR_ID,
                    "显示状态栏",
                    "在底部显示文档状态。",
                    interface.show_status_bar,
                ),
                self.text_row(
                    RUNTIME_TAB_LIMIT_ID,
                    "驻留标签页上限",
                    "允许范围：1–128。",
                    &interface.runtime_tab_limit.to_string(),
                    "1–128",
                ),
            ],
        )]
    }

    fn workspace_sections(&self) -> Vec<FormSection> {
        let workspace = &self.input.product_settings.workspace;
        vec![self.settings_section(
            "工作区",
            "数值输入按 Enter 应用。",
            vec![
                self.text_row(
                    AUTO_SAVE_DELAY_ID,
                    "自动保存延迟",
                    "100–60000 毫秒。",
                    &workspace.auto_save_delay_millis.to_string(),
                    "100–60000",
                ),
                self.text_row(
                    CATALOG_BACKUP_RETENTION_ID,
                    "目录索引备份数",
                    "允许范围：1–100。",
                    &workspace.catalog_backup_retention.to_string(),
                    "1–100",
                ),
            ],
        )]
    }

    fn theme_mode_row(&self) -> FormRow {
        let mode = self.input.product_settings.appearance.theme_mode;
        let buttons = [
            (THEME_SYSTEM_ID, "跟随系统", mode == ThemeMode::System),
            (THEME_DARK_ID, "深色", mode == ThemeMode::Dark),
            (THEME_LIGHT_ID, "浅色", mode == ThemeMode::Light),
        ]
        .into_iter()
        .map(|(id, title, selected)| {
            let mut button = Button::new(id, segmented_button_style(self.settings_theme));
            button.set_text(Some(title.to_owned()));
            button.set_selected(selected);
            InlineChild::fixed(Box::new(button), SEGMENT_WIDTH_LOGICAL)
                .with_cross_size(CONTROL_HEIGHT_LOGICAL)
        })
        .collect();
        let group = InlineGroup::new(buttons)
            .with_gap(0.0)
            .with_main_alignment(MainAlignment::End)
            .with_alignment(CrossAlignment::Center);
        FormRow::new(row_label("主题"), None, Box::new(group), self.settings_row_style())
    }

    fn cycle_focus(&mut self, direction: FocusDirection) -> Option<SettingsOverlayAction> {
        let mut ids = Vec::new();
        self.category_buttons.collect_focusable_ids(&mut ids);
        if !self.form_needs_layout {
            self.form.collect_focusable_ids(&mut ids);
        }
        if self.retry_is_visible() {
            self.retry_button.collect_focusable_ids(&mut ids);
        }
        let next = next_focus_target(self.focused_id, &ids, direction)?;
        self.set_control_focus(Some(next));
        self.form.reveal_focused_control();
        Some(SettingsOverlayAction::ViewChanged)
    }

    fn set_control_focus(&mut self, id: Option<WidgetId>) {
        self.focused_id = id;
        let category = id.filter(|id| Self::category_for_id(*id).is_some());
        let retry = id.filter(|id| *id == RETRY_PERSISTENCE_ID);
        self.category_buttons.set_keyboard_focus(category);
        self.retry_button.set_keyboard_focus(retry);
        self.form.set_keyboard_focus(id.filter(|_| category.is_none() && retry.is_none()));
    }

    fn dispatch_form_event(
        &mut self,
        event: &Event,
        context: &mut EventCtx<'_>,
    ) -> Option<SettingsOverlayAction> {
        let local_event = Dock::to_local(event, self.form_rect.x, self.form_rect.y);
        let action = self.form.on_event(local_event.as_ref(), context)?;
        self.map_widget_action(action).or(Some(SettingsOverlayAction::ViewChanged))
    }

    fn dispatch_category_event(
        &mut self,
        event: &Event,
        context: &mut EventCtx<'_>,
    ) -> Option<SettingsOverlayAction> {
        let action = self.category_buttons.on_event(event, context)?;
        match action {
            WidgetAction::Control(ControlAction::Activated { id }) => {
                let category = Self::category_for_id(id)?;
                if self.active_category != category {
                    if self.active_category == NotoraSettingsCategory::Sync {
                        self.clear_sync_credentials();
                    }
                    self.active_category = category;
                    self.validation = None;
                    self.form_needs_layout = true;
                    self.form.reset_scroll();
                    self.sync_category_selection();
                }
                self.set_control_focus(Some(id));
            }
            WidgetAction::Control(ControlAction::FocusRequested { id }) => {
                self.set_control_focus(Some(id));
            }
            _ => {}
        }
        Some(SettingsOverlayAction::ViewChanged)
    }

    fn dispatch_retry_event(
        &mut self,
        event: &Event,
        context: &mut EventCtx<'_>,
    ) -> Option<SettingsOverlayAction> {
        let retry_rect = self.retry_button_rect();
        let local_event = Dock::to_local(event, retry_rect.x, retry_rect.y);
        match self.retry_button.on_event(local_event.as_ref(), context) {
            Some(WidgetAction::Control(ControlAction::Activated { .. })) => {
                Some(SettingsOverlayAction::RetryPersistence)
            }
            Some(WidgetAction::Control(ControlAction::FocusRequested { id })) => {
                self.set_control_focus(Some(id));
                Some(SettingsOverlayAction::ViewChanged)
            }
            Some(_) => Some(SettingsOverlayAction::ViewChanged),
            None => None,
        }
    }

    fn map_widget_action(&mut self, action: WidgetAction) -> Option<SettingsOverlayAction> {
        let WidgetAction::Control(control_action) = action else {
            return None;
        };
        if self.active_category == NotoraSettingsCategory::Sync
            && !matches!(control_action, ControlAction::FocusRequested { .. })
        {
            return self.sync_control(control_action);
        }
        match control_action {
            ControlAction::Activated { id } => self.map_activated_control(id),
            ControlAction::Toggled { id, checked } => self.map_toggle(id, checked),
            ControlAction::TextCommitted { id, value: TextPayload::Plain(value) } => {
                self.map_text_commit(id, &value)
            }
            ControlAction::TextCommitted { id, .. } => {
                self.validation = Some(FieldValidation { id, message: "请输入有效值" });
                None
            }
            ControlAction::FocusRequested { id } => {
                self.set_control_focus(Some(id));
                Some(SettingsOverlayAction::ViewChanged)
            }
            ControlAction::TextEdited { id, value: TextPayload::Plain(value) } => {
                self.text_drafts.insert(id, value);
                self.clear_field_validation(id);
                Some(SettingsOverlayAction::ViewChanged)
            }
            ControlAction::TextEdited { .. } => Some(SettingsOverlayAction::ViewChanged),
        }
    }

    fn map_activated_control(&mut self, id: WidgetId) -> Option<SettingsOverlayAction> {
        let theme_mode = match id {
            THEME_SYSTEM_ID => ThemeMode::System,
            THEME_DARK_ID => ThemeMode::Dark,
            THEME_LIGHT_ID => ThemeMode::Light,
            _ => return None,
        };
        Some(SettingsOverlayAction::Update(ProductSettingsUpdate::ThemeMode(theme_mode)))
    }

    fn map_toggle(&mut self, id: WidgetId, checked: bool) -> Option<SettingsOverlayAction> {
        let update = match id {
            WORD_WRAP_ID => ProductSettingsUpdate::WordWrap(checked),
            MARKDOWN_FIRST_LINE_INDENT_ID => {
                ProductSettingsUpdate::MarkdownFirstLineIndent(checked)
            }
            LINE_NUMBERS_ID => ProductSettingsUpdate::ShowLineNumbers(checked),
            STATUS_BAR_ID => ProductSettingsUpdate::ShowStatusBar(checked),
            _ => return None,
        };
        Some(SettingsOverlayAction::Update(update))
    }

    fn map_text_commit(&mut self, id: WidgetId, value: &str) -> Option<SettingsOverlayAction> {
        let update = parse_text_update(id, value);
        let Some(update) = update else {
            self.validation = field_validation(id);
            return None;
        };
        self.text_drafts.remove(&id);
        self.clear_field_validation(id);
        Some(SettingsOverlayAction::Update(update))
    }

    fn clear_field_validation(&mut self, id: WidgetId) {
        if self.validation.is_some_and(|validation| validation.id == id) {
            self.validation = None;
        }
    }

    fn uses_stacked_rows(&self) -> bool {
        let content_width = self.form_rect.w / self.dpi - ROW_HORIZONTAL_INSET_LOGICAL * 2.0;
        content_width
            < ROW_LABEL_WIDTH_LOGICAL + ROW_COLUMN_GAP_LOGICAL + SEGMENT_WIDTH_LOGICAL * 3.0
    }

    fn row_height_logical(&self) -> f32 {
        if self.uses_stacked_rows() { STACKED_ROW_HEIGHT_LOGICAL } else { ROW_HEIGHT_LOGICAL }
    }

    fn category_index_at(&self, px: f32, py: f32) -> Option<usize> {
        self.category_buttons.index_at(px, py)
    }

    fn retry_is_visible(&self) -> bool {
        matches!(self.input.persistence, NotoraSettingsPersistenceView::SaveFailed { .. })
    }

    fn retry_button_rect(&self) -> Rect {
        let width = (RETRY_BUTTON_WIDTH_LOGICAL * self.dpi).min(self.message_rect.w);
        Rect::new(
            self.message_rect.right() - width,
            self.message_rect.y + (self.message_rect.h - CONTROL_HEIGHT_LOGICAL * self.dpi) * 0.5,
            width,
            (CONTROL_HEIGHT_LOGICAL * self.dpi).min(self.message_rect.h),
        )
    }

    fn message_text(&self) -> Option<&str> {
        if let Some(validation) = self.validation {
            return Some(validation.message);
        }
        match &self.input.persistence {
            NotoraSettingsPersistenceView::Saved => None,
            NotoraSettingsPersistenceView::SaveFailed { message } => Some(message),
        }
    }

    fn paint_message(&self, context: &mut PaintCtx<'_>) {
        let Some(message) = self.message_text() else {
            return;
        };
        let text_width = if self.retry_is_visible() {
            (self.retry_button_rect().x - self.message_rect.x - MESSAGE_GAP_LOGICAL * self.dpi)
                .max(0.0)
        } else {
            self.message_rect.w
        };
        let (offset_x, offset_y) = context.list.offset;
        context.list.cmds.push(ui::core::paint::DrawCmd::PushClip(Rect::new(
            self.message_rect.x + offset_x,
            self.message_rect.y + offset_y,
            text_width,
            self.message_rect.h,
        )));
        self.paint_message_lines(message, text_width, context);
        context.list.cmds.push(ui::core::paint::DrawCmd::PopClip);
        if self.retry_is_visible() {
            paint_widget_at(&self.retry_button, self.retry_button_rect(), context);
        }
    }

    fn paint_message_lines(&self, message: &str, width: f32, context: &mut PaintCtx<'_>) {
        let message = if self.validation.is_none() && self.retry_is_visible() {
            std::borrow::Cow::Owned(format!("设置未保存：{message}"))
        } else {
            std::borrow::Cow::Borrowed(message)
        };
        let font_size = LabelStyle::form_description().font_size_logical * context.dpi;
        let lines = ui::core::text_layout::wrap_text_to_lines(
            &message,
            width,
            MESSAGE_MAXIMUM_LINES,
            |text| ui::core::text_util::estimate_text_width_px(text, font_size),
        );
        let line_height = MESSAGE_LINE_HEIGHT_LOGICAL * context.dpi;
        let text_top =
            self.message_rect.y + (self.message_rect.h - line_height * lines.len() as f32) * 0.5;
        for (index, line) in lines.iter().enumerate() {
            context.text(
                self.message_rect.x,
                text_top
                    + line_height * (index as f32 + 0.5)
                    + MESSAGE_BASELINE_OFFSET_LOGICAL * context.dpi,
                font_size,
                self.settings_theme.application.text_secondary,
                line,
            );
        }
    }
}

impl NotoraSettingsView {
    fn settings_section(&self, title: &str, description: &str, rows: Vec<FormRow>) -> FormSection {
        FormSection::new(
            section_title_label(title),
            Some(description_label(description)),
            rows,
            self.settings_section_style(),
        )
    }

    fn text_row(
        &self,
        id: WidgetId,
        title: &str,
        description: &str,
        value: &str,
        placeholder: &str,
    ) -> FormRow {
        let mut text_box = settings_text_box(id);
        text_box.set_text(self.text_drafts.get(&id).map(String::as_str).unwrap_or(value));
        text_box.set_placeholder(placeholder);
        FormRow::new(
            row_label(title),
            Some(description_label(description)),
            Box::new(text_box),
            self.settings_row_style(),
        )
        .with_column_control_width_logical(TEXT_BOX_WIDTH_LOGICAL)
    }

    fn switch_row(&self, id: WidgetId, title: &str, description: &str, checked: bool) -> FormRow {
        FormRow::new(
            row_label(title),
            Some(description_label(description)),
            Box::new(Switch::new(id, checked)),
            self.settings_row_style(),
        )
    }

    fn settings_row_style(&self) -> FormRowStyle {
        FormRowStyle {
            min_height_logical: ROW_HEIGHT_LOGICAL,
            label_width_logical: ROW_LABEL_WIDTH_LOGICAL,
            column_gap_logical: ROW_COLUMN_GAP_LOGICAL,
            responsive_threshold_logical: ROW_LABEL_WIDTH_LOGICAL
                + ROW_COLUMN_GAP_LOGICAL
                + SEGMENT_WIDTH_LOGICAL * 3.0,
            stack_gap_logical: ROW_STACK_GAP_LOGICAL,
            padding_logical: [
                ROW_VERTICAL_INSET_LOGICAL,
                ROW_HORIZONTAL_INSET_LOGICAL,
                ROW_VERTICAL_INSET_LOGICAL,
                ROW_HORIZONTAL_INSET_LOGICAL,
            ],
        }
    }

    fn settings_section_style(&self) -> FormSectionStyle {
        FormSectionStyle {
            title_gap_logical: SECTION_TITLE_GAP_LOGICAL,
            description_gap_logical: SECTION_DESCRIPTION_GAP_LOGICAL,
            row_height_logical: self.row_height_logical(),
            corner_radius_logical: SECTION_CORNER_RADIUS_LOGICAL,
            ..FormSectionStyle::default()
        }
    }
}

fn settings_text_box(id: WidgetId) -> TextBox {
    let mut text_box = TextBox::with_id(id);
    text_box.set_fixed_size_logical(TEXT_BOX_WIDTH_LOGICAL, CONTROL_HEIGHT_LOGICAL);
    text_box
}

fn section_title_label(text: &str) -> Label {
    Label::new(text, LabelStyle::form_section_title())
}

fn row_label(text: &str) -> Label {
    Label::new(text, LabelStyle::form_row_title())
}

fn description_label(text: &str) -> Label {
    Label::new(text, LabelStyle::form_description())
}

fn category_button_style(settings: SettingsTheme) -> ButtonStyle {
    ButtonStyle::category(settings.application)
}

fn segmented_button_style(settings: SettingsTheme) -> ButtonStyle {
    ButtonStyle::segmented(settings.application)
}

fn action_button_style(settings: SettingsTheme) -> ButtonStyle {
    ButtonStyle::action(settings.application)
}

fn paint_widget_at(widget: &impl Widget, rect: Rect, context: &mut PaintCtx<'_>) {
    let saved_offset = context.list.offset;
    context.list.offset = (saved_offset.0 + rect.x, saved_offset.1 + rect.y);
    widget.paint(context);
    context.list.offset = saved_offset;
}

fn parse_non_empty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn parse_number<T: std::str::FromStr + PartialOrd>(
    value: &str,
    minimum: T,
    maximum: T,
) -> Option<T> {
    value.trim().parse().ok().filter(|number| (minimum..=maximum).contains(number))
}

fn parse_text_update(id: WidgetId, value: &str) -> Option<ProductSettingsUpdate> {
    Some(match id {
        FONT_FAMILY_ID => ProductSettingsUpdate::FontFamily(parse_non_empty(value)?),
        UI_FONT_FAMILY_ID => ProductSettingsUpdate::UiFontFamily(parse_non_empty(value)?),
        FONT_SIZE_ID => ProductSettingsUpdate::FontSize(parse_number(
            value,
            MINIMUM_FONT_SIZE,
            MAXIMUM_FONT_SIZE,
        )?),
        LINE_HEIGHT_RATIO_ID => ProductSettingsUpdate::LineHeightRatio(parse_number(
            value,
            MINIMUM_LINE_HEIGHT_RATIO,
            MAXIMUM_LINE_HEIGHT_RATIO,
        )?),
        TAB_WIDTH_ID => ProductSettingsUpdate::TabWidth(parse_number(
            value,
            MINIMUM_TAB_WIDTH,
            MAXIMUM_TAB_WIDTH,
        )?),
        RUNTIME_TAB_LIMIT_ID => ProductSettingsUpdate::RuntimeTabLimit(parse_number(
            value,
            MINIMUM_RUNTIME_TAB_LIMIT,
            MAXIMUM_RUNTIME_TAB_LIMIT,
        )?),
        AUTO_SAVE_DELAY_ID => ProductSettingsUpdate::AutoSaveDelayMillis(parse_number(
            value,
            MINIMUM_AUTO_SAVE_DELAY_MILLIS,
            MAXIMUM_AUTO_SAVE_DELAY_MILLIS,
        )?),
        CATALOG_BACKUP_RETENTION_ID => ProductSettingsUpdate::CatalogBackupRetention(parse_number(
            value,
            MINIMUM_CATALOG_BACKUP_RETENTION,
            MAXIMUM_CATALOG_BACKUP_RETENTION,
        )?),
        _ => return None,
    })
}

fn field_validation(id: WidgetId) -> Option<FieldValidation> {
    let message = match id {
        FONT_FAMILY_ID => "字体名称不能为空",
        UI_FONT_FAMILY_ID => "界面字体名称不能为空",
        FONT_SIZE_ID => "字号：请输入 6–72 的数值",
        LINE_HEIGHT_RATIO_ID => "行高比例：请输入 1–3 的数值",
        TAB_WIDTH_ID => "制表符宽度：请输入 1–16 的整数",
        RUNTIME_TAB_LIMIT_ID => "驻留标签页上限：请输入 1–128 的整数",
        AUTO_SAVE_DELAY_ID => "自动保存延迟：请输入 100–60000 毫秒的整数",
        CATALOG_BACKUP_RETENTION_ID => "目录索引备份数：请输入 1–100 的整数",
        _ => return None,
    };
    Some(FieldValidation { id, message })
}

fn format_float(value: f32) -> String {
    value.to_string()
}

fn fallback_settings_theme() -> SettingsTheme {
    ui::theme::test_theme().settings_theme()
}

#[cfg(test)]
#[path = "notora_settings_view_tests.rs"]
mod regression_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use ui::core::measure::NoopMeasure;
    use ui::core::paint::{DrawCmd, DrawList};
    use ui::core::widget::MouseButton;

    struct TestClipboard(String);

    impl ui::core::Clipboard for TestClipboard {
        fn read_text(&mut self) -> Option<String> {
            Some(self.0.clone())
        }

        fn write_text(&mut self, text: &str) -> bool {
            self.0 = text.to_owned();
            true
        }
    }

    fn laid_out_view() -> NotoraSettingsView {
        laid_out_view_with_input(SettingsOverlayInput::default())
    }

    fn laid_out_view_with_input(input: SettingsOverlayInput) -> NotoraSettingsView {
        let theme = ui::theme::test_theme();
        let mut measure = NoopMeasure;
        let mut context =
            LayoutCtx { ui_measure: None, measure: &mut measure, theme: &theme, dpi: 1.0 };
        let mut view = NotoraSettingsView::new(input);
        view.set_rect(Rect::new(0.0, 0.0, 720.0, 560.0), &mut context);
        view
    }

    #[test]
    fn settings_text_fields_receive_clipboard_shortcuts_after_form_rebuild() {
        let theme = ui::theme::test_theme();
        let mut measure = NoopMeasure;
        let mut layout_context =
            LayoutCtx { ui_measure: None, measure: &mut measure, theme: &theme, dpi: 1.0 };
        let mut view = NotoraSettingsView::new(SettingsOverlayInput::default());
        view.active_category = NotoraSettingsCategory::Editor;
        view.form_needs_layout = true;
        view.set_rect(Rect::new(0.0, 0.0, 720.0, 560.0), &mut layout_context);
        view.focused_id = Some(FONT_FAMILY_ID);
        view.form.set_keyboard_focus(Some(FONT_FAMILY_ID));
        let mut clipboard = TestClipboard("JetBrains Mono".to_owned());
        let mut event_context = EventCtx::with_clipboard(&theme, 1.0, &mut clipboard);
        let command = ui::core::Modifiers { cmd: true, ..ui::core::Modifiers::NONE };

        let _ =
            view.route_event(&Event::KeyDown(ui::KeyCode::Char('a'), command), &mut event_context);
        let _ =
            view.route_event(&Event::KeyDown(ui::KeyCode::Char('v'), command), &mut event_context);
        let commit = view.route_event(
            &Event::KeyDown(ui::KeyCode::Enter, ui::core::Modifiers::NONE),
            &mut event_context,
        );

        assert_eq!(
            commit,
            Some(SettingsOverlayAction::Update(ProductSettingsUpdate::FontFamily(
                "JetBrains Mono".to_owned(),
            )))
        );
    }

    #[test]
    fn focused_settings_input_exposes_blink_deadline_and_ime_position() {
        let theme = ui::theme::test_theme();
        let mut measure = NoopMeasure;
        let mut layout_context =
            LayoutCtx { ui_measure: None, measure: &mut measure, theme: &theme, dpi: 1.0 };
        let mut view = NotoraSettingsView::new(SettingsOverlayInput::default());
        view.active_category = NotoraSettingsCategory::Editor;
        view.form_needs_layout = true;
        view.set_rect(Rect::new(0.0, 0.0, 720.0, 560.0), &mut layout_context);
        view.form.set_keyboard_focus(Some(FONT_FAMILY_ID));

        let deadline = view.next_cursor_blink_at().expect("focused settings input should blink");
        assert!(view.focused_ime_cursor_rect().is_some());
        assert!(view.advance_cursor_blink(deadline));
    }

    #[test]
    fn notora_owns_product_categories_including_sync() {
        let view = laid_out_view();
        assert_eq!(view.category_buttons.buttons().len(), 5);
        assert_eq!(view.category_buttons.buttons()[4].id(), Some(sync::CATEGORY_ID));
        assert_eq!(view.active_category_name(), "appearance");
    }

    #[test]
    fn notora_paints_its_own_categories_without_textora_view_mode_controls() {
        let view = laid_out_view();
        let theme = ui::theme::test_theme();
        let mut draw_list = DrawList::new();
        let mut shaper = shaping::Shaper::new().expect("settings paint test shaper should exist");
        view.paint(&mut PaintCtx {
            list: &mut draw_list,
            theme: &theme,
            dpi: 1.0,
            global_alpha: 1.0,
            shaper: Some(&mut shaper),
        });
        let visible_text: Vec<_> = draw_list
            .cmds
            .iter()
            .filter_map(|command| match command {
                DrawCmd::TextLayout { layout, .. } => Some(layout.text.as_str()),
                _ => None,
            })
            .collect();

        assert!(visible_text.contains(&"外观"));
        assert!(visible_text.contains(&"工作区"));
        assert!(!visible_text.contains(&"视图模式"));
        assert!(!visible_text.contains(&"侧边栏"));
    }

    #[test]
    fn notora_settings_view_does_not_import_the_textora_settings_page() {
        let production_source = include_str!("notora_settings_view.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production source should precede tests");

        assert!(!production_source.contains("ui::settings_view"));
        assert!(!production_source.contains("SettingsViewInput"));
    }

    #[test]
    fn category_switch_is_local_and_requests_a_redraw() {
        let theme = ui::theme::test_theme();
        let mut view = laid_out_view();
        let category_rect = view.category_rects[3];
        let click_x = category_rect.x + category_rect.w * 0.5;
        let click_y = category_rect.y + category_rect.h * 0.5;
        let mut context = EventCtx::new(&theme, 1.0);

        let _ = view.route_event(
            &Event::MouseDown { px: click_x, py: click_y, button: MouseButton::Left },
            &mut context,
        );
        let action = view.route_event(
            &Event::MouseUp { px: click_x, py: click_y, button: MouseButton::Left },
            &mut context,
        );

        assert_eq!(view.active_category_name(), "workspace");
        assert_eq!(action, Some(SettingsOverlayAction::ViewChanged));
    }

    #[test]
    fn notora_numeric_fields_use_product_ranges() {
        let mut view = laid_out_view();
        assert_eq!(
            view.map_text_commit(RUNTIME_TAB_LIMIT_ID, "24"),
            Some(SettingsOverlayAction::Update(ProductSettingsUpdate::RuntimeTabLimit(24)))
        );
        assert_eq!(view.map_text_commit(RUNTIME_TAB_LIMIT_ID, "0"), None);
        assert!(view.validation.is_some());
    }

    #[test]
    fn text_editing_and_persistence_retry_emit_notora_view_actions() {
        let input = SettingsOverlayInput {
            persistence: NotoraSettingsPersistenceView::SaveFailed {
                message: "permission denied".to_owned(),
            },
            ..SettingsOverlayInput::default()
        };
        let mut view = laid_out_view_with_input(input);
        assert_eq!(
            view.map_widget_action(WidgetAction::Control(ControlAction::TextEdited {
                id: FONT_FAMILY_ID,
                value: TextPayload::Plain("Mono".to_owned()),
            })),
            Some(SettingsOverlayAction::ViewChanged),
        );

        let theme = ui::theme::test_theme();
        let retry_rect = view.retry_button_rect();
        let click_x = retry_rect.x + retry_rect.w * 0.5;
        let click_y = retry_rect.y + retry_rect.h * 0.5;
        let mut context = EventCtx::new(&theme, 1.0);
        let _ = view.route_event(
            &Event::MouseDown { px: click_x, py: click_y, button: MouseButton::Left },
            &mut context,
        );
        assert_eq!(
            view.route_event(
                &Event::MouseUp { px: click_x, py: click_y, button: MouseButton::Left },
                &mut context,
            ),
            Some(SettingsOverlayAction::RetryPersistence),
        );
    }
}
