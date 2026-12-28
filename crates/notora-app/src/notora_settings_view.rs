//! Notora 独立设置界面。
//!
//! 本模块只复用 `ui` 的基础表单控件，不复用 Textora 的 `SettingsView` 业务页面。

mod notebook_menu;
mod sync;

use std::collections::HashMap;

use ui::button::ButtonCollection;
use ui::core::widget::{ControlAction, TextPayload, WidgetId};
use ui::core::{
    AccessibilityContext, AccessibilityId, AccessibilityNode, Dock, Event, EventCtx,
    FocusDirection, KeyCode, LayoutCtx, PaintCtx, Rect, Widget, WidgetAction, next_focus_target,
};
use ui::form::{FormView, FormViewStyle};
use ui::label::LabelStyle;
use ui::modal_frame::SettingsPanelColumns;
use ui::settings_schema::{
    self as fields, BoundSetting, SettingsCategorySpec, SettingsFormLayout, SettingsSchema,
    TextSetting, ValidationError, parse_font_family,
};
use ui::theme::SettingsTheme;

use crate::settings::{
    AUTO_SAVE_DELAY_RANGE_MILLIS, CATALOG_BACKUP_RETENTION_RANGE, ProductSettings,
    RUNTIME_TAB_LIMIT_RANGE,
};
use crate::settings_overlay::{
    NotoraSettingsPersistenceView, PANEL_CORNER_RADIUS_LOGICAL, PANEL_HEADER_HEIGHT_LOGICAL,
    ProductSettingsUpdate, SettingsOverlayAction, SettingsOverlayInput,
};

const CONTROL_HEIGHT_LOGICAL: f32 = 32.0;
const ISSUE_ROW_HEIGHT_LOGICAL: f32 = 44.0;
const SETTINGS_FORM_LAYOUT: SettingsFormLayout = SettingsFormLayout::new(240.0);
const TEXT_BOX_WIDTH_LOGICAL: f32 = 200.0;
#[cfg(test)]
const SEGMENT_WIDTH_LOGICAL: f32 = ui::button::ButtonMetrics::text_width(4);
#[cfg(test)]
const ROW_HEIGHT_LOGICAL: f32 = 64.0;
#[cfg(test)]
const ROW_COLUMN_GAP_LOGICAL: f32 = 12.0;
#[cfg(test)]
const ROW_HORIZONTAL_INSET_LOGICAL: f32 = 16.0;
const MESSAGE_HEIGHT_LOGICAL: f32 = 40.0;
const MESSAGE_GAP_LOGICAL: f32 = 10.0;
const MESSAGE_BASELINE_OFFSET_LOGICAL: f32 = 4.0;
const MESSAGE_LINE_HEIGHT_LOGICAL: f32 = 16.0;
const MESSAGE_MAXIMUM_LINES: usize = 2;
const RETRY_BUTTON_WIDTH_LOGICAL: f32 = ui::button::ButtonMetrics::text_width(2);

const GENERAL_CATEGORY_ID: WidgetId = WidgetId(0x6e6f_746f_6170_7065);
const EDITOR_CATEGORY_ID: WidgetId = WidgetId(0x6e6f_746f_6564_6974);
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
const RETRY: fields::SettingsActionButton =
    fields::SettingsActionButton::new(RETRY_PERSISTENCE_ID, "重试", true);
const RETRY_PERSISTENCE_ID: WidgetId = WidgetId(0x6e6f_746f_7265_7472);

type Update = ProductSettingsUpdate;
type ProductField = dyn BoundSetting<ProductSettings, Update>;

const FONT_FAMILY: TextSetting<String> = TextSetting::new(
    "正文字体",
    "输入字体名称；代码块仍使用等宽字体。",
    "字体名称",
    "字体名称不能为空",
    parse_font_family,
);
const UI_FONT_FAMILY: TextSetting<String> = TextSetting::new(
    "界面字体",
    "控制侧栏、标题与按钮文字；不影响正文。",
    "字体名称",
    "界面字体名称不能为空",
    parse_font_family,
);
const RUNTIME_TAB_LIMIT: TextSetting<usize> = TextSetting::new(
    "驻留标签页上限",
    "允许范围：1–128。",
    "1–128",
    "驻留标签页上限：请输入 1–128 的整数",
    |text| parse_number(text, RUNTIME_TAB_LIMIT_RANGE),
);
const AUTO_SAVE_DELAY: TextSetting<u64> = TextSetting::new(
    "自动保存延迟",
    "100–60000 毫秒。",
    "100–60000",
    "自动保存延迟：请输入 100–60000 毫秒的整数",
    |text| parse_number(text, AUTO_SAVE_DELAY_RANGE_MILLIS),
);
const CATALOG_RETENTION: TextSetting<usize> = TextSetting::new(
    "目录索引备份数",
    "允许范围：1–100。",
    "1–100",
    "目录索引备份数：请输入 1–100 的整数",
    |text| parse_number(text, CATALOG_BACKUP_RETENTION_RANGE),
);

const THEME_IDS: [WidgetId; 3] = [THEME_SYSTEM_ID, THEME_DARK_ID, THEME_LIGHT_ID];
struct ProductCategory {
    navigation: SettingsCategorySpec,
    description: &'static str,
    fields: &'static [&'static ProductField],
}

// Bind each field's snapshot value and product update together in display order.
macro_rules! product_fields {
    ($($id:ident: $rule:path, $group:ident.$field:ident $(.$format:ident())? => $update:ident);+ $(;)?) => {
        &[$(&$rule.bind($id, |settings: &ProductSettings| settings.$group.$field $(.$format())?, Update::$update)),+]
    };
}

const SYNC_CATEGORY: ProductCategory = ProductCategory {
    navigation: SettingsCategorySpec::new(sync::CATEGORY_ID, "同步"),
    description: "",
    fields: &[],
};

const CATEGORIES: [ProductCategory; 4] = [
    ProductCategory {
        navigation: SettingsCategorySpec::new(GENERAL_CATEGORY_ID, "通用"),
        description: "主题和状态栏即时生效，字体按 Enter 应用。",
        fields: &[
            &fields::ThemeSetting::new(
                THEME_IDS,
                |s: &ProductSettings| s.appearance.theme_mode,
                Update::ThemeMode,
            ),
            &UI_FONT_FAMILY.bind(
                UI_FONT_FAMILY_ID,
                |s: &ProductSettings| s.interface.ui_font_family.clone(),
                Update::UiFontFamily,
            ),
            &fields::STATUS_BAR.bind(
                STATUS_BAR_ID,
                |s: &ProductSettings| s.interface.show_status_bar,
                Update::ShowStatusBar,
            ),
        ],
    },
    ProductCategory {
        navigation: SettingsCategorySpec::new(EDITOR_CATEGORY_ID, "编辑器"),
        description: "文本输入按 Enter 应用。",
        fields: product_fields![
            FONT_FAMILY_ID: FONT_FAMILY, editor.font_family.clone() => FontFamily;
            FONT_SIZE_ID: fields::FONT_SIZE, editor.font_size.to_string() => FontSize;
            LINE_HEIGHT_RATIO_ID: fields::LINE_HEIGHT, editor.line_height_ratio.to_string() => LineHeightRatio;
            WORD_WRAP_ID: fields::WORD_WRAP, editor.word_wrap => WordWrap;
            MARKDOWN_FIRST_LINE_INDENT_ID: fields::MARKDOWN_INDENT, editor.markdown_first_line_indent => MarkdownFirstLineIndent;
            LINE_NUMBERS_ID: fields::LINE_NUMBERS, editor.show_line_numbers => ShowLineNumbers;
            TAB_WIDTH_ID: fields::TAB_WIDTH, editor.tab_width.to_string() => TabWidth;
        ],
    },
    ProductCategory {
        navigation: SettingsCategorySpec::new(WORKSPACE_CATEGORY_ID, "工作区"),
        description: "数值输入按 Enter 应用。",
        fields: product_fields![
            AUTO_SAVE_DELAY_ID: AUTO_SAVE_DELAY, workspace.auto_save_delay_millis.to_string() => AutoSaveDelayMillis;
            RUNTIME_TAB_LIMIT_ID: RUNTIME_TAB_LIMIT, interface.runtime_tab_limit.to_string() => RuntimeTabLimit;
            CATALOG_BACKUP_RETENTION_ID: CATALOG_RETENTION, workspace.catalog_backup_retention.to_string() => CatalogBackupRetention;
        ],
    },
    SYNC_CATEGORY,
];

fn field_for_id(id: WidgetId) -> Option<&'static ProductField> {
    CATEGORIES
        .iter()
        .flat_map(|category| category.fields.iter().copied())
        .find(|field| field.contains(id))
}

fn parse_number<T: std::str::FromStr + PartialOrd>(
    value: &str,
    range: std::ops::RangeInclusive<T>,
) -> Result<T, ValidationError> {
    let number = value.trim().parse().map_err(|_| ValidationError::InvalidNumber)?;
    range.contains(&number).then_some(number).ok_or(ValidationError::OutOfRange)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FieldValidation {
    id: WidgetId,
    message: &'static str,
}

pub(super) struct NotoraSettingsView {
    rect: Rect,
    dpi: f32,
    input: SettingsOverlayInput,
    active_category: &'static ProductCategory,
    panel_buttons: ButtonCollection,
    form: FormView,
    form_rect: Rect,
    form_needs_layout: bool,
    text_drafts: HashMap<WidgetId, String>,
    sync_draft: sync::SyncDraft,
    center: Option<sync::center::CenterNavigation>,
    notebook_menu: Option<notebook_menu::NotebookMenu>,
    validation: Option<FieldValidation>,
    message_rect: Rect,
    settings_theme: SettingsTheme,
}

impl NotoraSettingsView {
    pub(super) fn new(input: SettingsOverlayInput) -> Self {
        let settings_theme = ui::theme::test_theme().settings_theme();
        let active_category = &CATEGORIES[0];
        let retry = matches!(input.persistence, NotoraSettingsPersistenceView::SaveFailed { .. })
            .then_some(&RETRY);
        Self {
            rect: Rect::ZERO,
            dpi: 1.0,
            input,
            active_category,
            panel_buttons: SettingsCategorySpec::buttons(
                CATEGORIES.iter().map(|category| category.navigation),
                active_category.navigation.id,
                settings_theme.application,
                retry,
            ),
            form: FormView::new(FormViewStyle::default()),
            form_rect: Rect::ZERO,
            form_needs_layout: true,
            text_drafts: HashMap::new(),
            sync_draft: sync::SyncDraft::default(),
            center: None,
            notebook_menu: None,
            validation: None,
            message_rect: Rect::ZERO,
            settings_theme,
        }
    }

    pub(super) fn set_input(&mut self, input: SettingsOverlayInput) {
        if self.input == input {
            return;
        }
        let previous = &self.input.sync;
        if previous != &input.sync {
            self.notebook_menu = None;
        }
        if previous.workspace_key != input.sync.workspace_key
            || input.sync.source_changed_from(previous)
        {
            self.clear_sync_workspace_drafts();
            self.reset_center_page();
        }
        if input.sync.connected && !input.sync.busy {
            self.clear_submitted_remember_login();
        }
        if self.input.sync.local_changes != input.sync.local_changes {
            self.clear_local_selection();
        }
        if self.active_category.navigation.id == sync::CATEGORY_ID
            && (self.input.sync.workspace_key != input.sync.workspace_key
                || (!self.input.sync.connected && input.sync.connected))
            || self.input.sync.conflict_review.is_some() != input.sync.conflict_review.is_some()
            || self.input.sync.move_preview.is_some() != input.sync.move_preview.is_some()
            || self.input.sync.detach_preview.is_some() != input.sync.detach_preview.is_some()
            || self.input.sync.local_changes.is_some() != input.sync.local_changes.is_some()
            || self.input.sync.recycle_preview.is_some() != input.sync.recycle_preview.is_some()
        {
            self.form.reset_scroll();
        }
        self.form_needs_layout |= self.input.product_settings != input.product_settings
            || self.active_category.navigation.id == sync::CATEGORY_ID
                && (self.input.sync != input.sync
                    || self.input.current_sync_note != input.current_sync_note);
        let previously_failed = self.retry_is_visible();
        self.input = input;
        match (previously_failed, self.retry_is_visible()) {
            (true, false) => {
                self.panel_buttons.pop();
            }
            (false, true) => self.panel_buttons.push(RETRY.build(self.settings_theme.application)),
            _ => {}
        }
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
        if self.shows_sync_issues() && (self.rect.w != rect.w || self.dpi != context.dpi) {
            self.form_needs_layout = true;
        }
        self.rect = Rect::new(0.0, 0.0, rect.w.max(0.0), rect.h.max(0.0));
        self.dpi = context.dpi;
        let next_theme = context.theme.settings_theme();
        if self.settings_theme != next_theme {
            self.settings_theme = next_theme;
            self.form_needs_layout = true;
        }
        let columns = SettingsPanelColumns::new(self.rect.w, context.dpi);
        self.layout_form_and_message(columns, context);
    }

    pub(super) fn paint(&self, context: &mut PaintCtx<'_>) {
        if self.center.is_some() {
            context.list.fill_rounded(
                self.rect,
                self.settings_theme.modal_surface,
                PANEL_CORNER_RADIUS_LOGICAL * context.dpi,
            );
            paint_widget_at(&self.form, self.form_rect, context);
            return;
        }
        SettingsPanelColumns::paint_panel(
            self.rect,
            context,
            PANEL_CORNER_RADIUS_LOGICAL * context.dpi,
        );

        paint_widget_at(&self.form, self.form_rect, context);
        self.paint_message(context);
        self.panel_buttons.paint(context);
        if let Some(menu) = &self.notebook_menu {
            menu.paint(context);
        }
    }

    pub(super) fn route_event(
        &mut self,
        event: &Event,
        context: &mut EventCtx<'_>,
    ) -> Option<SettingsOverlayAction> {
        if let Some(menu) = &mut self.notebook_menu {
            let outcome = menu.route_event(event, context);
            match outcome {
                notebook_menu::NotebookMenuEvent::Continue => {}
                notebook_menu::NotebookMenuEvent::Cancel => self.notebook_menu = None,
                notebook_menu::NotebookMenuEvent::Select(index) => {
                    let action = menu.take_action(index);
                    self.notebook_menu = None;
                    if let Some(action) = action {
                        return Some(SettingsOverlayAction::NoteStation(action));
                    }
                }
            }
            if !matches!(event, Event::KeyDown(KeyCode::Tab, _)) {
                return Some(SettingsOverlayAction::ViewChanged);
            }
        }
        if let Event::KeyDown(KeyCode::Tab, modifiers) = event {
            let direction =
                if modifiers.shift { FocusDirection::Backward } else { FocusDirection::Forward };
            return self.cycle_focus(direction);
        }
        if matches!(event, Event::KeyDown(KeyCode::Down | KeyCode::Up, ui::Modifiers::NONE))
            && self.form.focused_id() == Some(sync::NOTEBOOK_PICKER_ID)
        {
            return self.open_notebook_menu();
        }
        if self.center.is_some() {
            return self.dispatch_form_event(event, context);
        }
        let route = fields::SettingsNavigationEvent::route(
            &mut self.panel_buttons,
            self.form.is_capturing(),
            event,
            context,
        );
        let panel = route.category_action.and_then(|action| self.panel_button_action(action));
        if !route.send_to_page {
            return panel;
        }
        self.dispatch_form_event(event, context).or(panel).or_else(|| {
            matches!(event, Event::InteractionCancel).then_some(SettingsOverlayAction::ViewChanged)
        })
    }

    pub(super) fn notebook_menu_is_open(&self) -> bool {
        self.notebook_menu.is_some()
    }

    fn notebook_menu_anchor(&self) -> Option<Rect> {
        let mut nodes = Vec::new();
        let origin = AccessibilityContext::new(self.form_rect.x, self.form_rect.y);
        self.form.collect_accessibility_nodes(&origin, &mut nodes);
        let anchor_id = AccessibilityId::from(sync::NOTEBOOK_PICKER_ID);
        fn find_bounds(nodes: &[AccessibilityNode], id: AccessibilityId) -> Option<Rect> {
            nodes.iter().find_map(|node| {
                if node.id == id { Some(node.bounds) } else { find_bounds(&node.children, id) }
            })
        }
        find_bounds(&nodes, anchor_id)
    }

    fn layout_form_and_message(
        &mut self,
        columns: SettingsPanelColumns,
        context: &mut LayoutCtx<'_>,
    ) {
        let footer_height =
            if self.center.is_none() && (self.validation.is_some() || self.retry_is_visible()) {
                MESSAGE_HEIGHT_LOGICAL * context.dpi
            } else {
                0.0
            };
        [self.form_rect, self.message_rect] = columns.form_and_footer(
            self.rect,
            self.center.is_none(),
            PANEL_HEADER_HEIGHT_LOGICAL * context.dpi,
            footer_height,
            MESSAGE_GAP_LOGICAL * context.dpi,
        );
        if self.form_needs_layout {
            self.rebuild_form(context);
        }
        self.form.set_row_height_logical(self.row_height_logical());
        self.form.set_rect(Rect::new(0.0, 0.0, self.form_rect.w, self.form_rect.h), context);
        if self.notebook_menu.is_some() {
            if let Some(anchor) = self.notebook_menu_anchor()
                && let Some(menu) = &mut self.notebook_menu
            {
                menu.layout(anchor, self.form_rect, context);
            } else {
                self.notebook_menu = None;
            }
        }
        if self.center.is_some() {
            return;
        }
        let retry_rect = self.retry_is_visible().then(|| self.retry_button_rect());
        SettingsCategorySpec::layout_with_footer(
            &mut self.panel_buttons,
            columns.sidebar_width,
            PANEL_HEADER_HEIGHT_LOGICAL,
            retry_rect,
            context,
        );
    }

    fn rebuild_form(&mut self, context: &mut LayoutCtx<'_>) {
        let sections = if self.active_category.navigation.id == sync::CATEGORY_ID {
            self.sync_sections()
        } else {
            let category = self.active_category;
            let schema = self.schema();
            let rows = category
                .fields
                .iter()
                .map(|field| {
                    field.row(
                        &schema,
                        &self.input.product_settings,
                        self.text_drafts.get(&field.id()).map(String::as_str),
                    )
                })
                .collect();
            let section = schema.section(category.navigation.title, category.description, rows);
            vec![section]
        };
        self.form.replace_sections_preserving_state(sections, context);
        self.form_needs_layout = false;
    }

    fn schema(&self) -> SettingsSchema {
        SettingsSchema::new(
            SETTINGS_FORM_LAYOUT,
            self.row_height_logical(),
            self.settings_theme.application,
        )
        .with_description_style(LabelStyle::form_description())
    }

    fn cycle_focus(&mut self, direction: FocusDirection) -> Option<SettingsOverlayAction> {
        let mut ids = Vec::new();
        if self.center.is_none() {
            self.panel_buttons.collect_focusable_ids(&mut ids);
        }
        let retry = ids.last() == Some(&RETRY_PERSISTENCE_ID);
        if retry {
            ids.pop();
        }
        if !self.form_needs_layout {
            self.form.collect_focusable_ids(&mut ids);
        }
        if retry {
            ids.push(RETRY_PERSISTENCE_ID);
        }
        let focused = self.panel_buttons.focused_id().or(self.form.focused_id());
        let next = next_focus_target(focused, &ids, direction)?;
        self.set_control_focus(Some(next));
        self.form.reveal_focused_control();
        Some(SettingsOverlayAction::ViewChanged)
    }

    fn set_control_focus(&mut self, id: Option<WidgetId>) {
        let panel = id.filter(|id| {
            self.panel_buttons.buttons().iter().any(|button| button.id() == Some(*id))
        });
        self.panel_buttons.set_keyboard_focus(panel);
        self.form.set_keyboard_focus(id.filter(|_| panel.is_none()));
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

    fn sync_category_selection(&mut self) {
        for button in self.panel_buttons.buttons_mut() {
            button.set_selected(button.id() == Some(self.active_category.navigation.id));
        }
    }

    fn panel_button_action(&mut self, action: WidgetAction) -> Option<SettingsOverlayAction> {
        match action {
            WidgetAction::Control(ControlAction::Activated { id: RETRY_PERSISTENCE_ID }) => {
                return Some(SettingsOverlayAction::RetryPersistence);
            }
            WidgetAction::Control(ControlAction::Activated { id }) => {
                let category = CATEGORIES.iter().find(|category| category.navigation.id == id)?;
                if self.active_category.navigation.id != id {
                    if self.active_category.navigation.id == sync::CATEGORY_ID {
                        self.leave_sync_page();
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

    fn map_widget_action(&mut self, action: WidgetAction) -> Option<SettingsOverlayAction> {
        let WidgetAction::Control(control_action) = action else {
            return None;
        };
        if self.active_category.navigation.id == sync::CATEGORY_ID
            && !matches!(control_action, ControlAction::FocusRequested { .. })
        {
            return self.sync_control(control_action);
        }
        match control_action {
            ControlAction::Activated { id } => {
                field_for_id(id)?.activate(id).map(SettingsOverlayAction::Update)
            }
            ControlAction::Toggled { id, checked } => {
                field_for_id(id)?.toggle(checked).map(SettingsOverlayAction::Update)
            }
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

    fn map_text_commit(&mut self, id: WidgetId, value: &str) -> Option<SettingsOverlayAction> {
        let update = field_for_id(id)?
            .commit(value)?
            .map_err(|error| {
                self.validation = Some(FieldValidation { id, message: error.message });
            })
            .ok()?;
        self.text_drafts.remove(&id);
        self.clear_field_validation(id);
        Some(SettingsOverlayAction::Update(update))
    }

    fn clear_field_validation(&mut self, id: WidgetId) {
        if self.validation.is_some_and(|validation| validation.id == id) {
            self.validation = None;
        }
    }

    fn row_height_logical(&self) -> f32 {
        if self.shows_sync_issues() {
            return ISSUE_ROW_HEIGHT_LOGICAL;
        }
        SETTINGS_FORM_LAYOUT.row_height(self.form_rect.w / self.dpi)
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

    fn message_text(&self) -> Option<std::borrow::Cow<'_, str>> {
        if let Some(validation) = self.validation {
            return Some(validation.message.into());
        }
        match &self.input.persistence {
            NotoraSettingsPersistenceView::Saved => None,
            NotoraSettingsPersistenceView::SaveFailed { message } => {
                Some(format!("设置未保存：{message}").into())
            }
        }
    }

    fn paint_message(&self, context: &mut PaintCtx<'_>) {
        let Some(message) = self.message_text() else { return };
        let rect = self.message_rect;
        let width = if self.retry_is_visible() {
            (self.retry_button_rect().x - rect.x - MESSAGE_GAP_LOGICAL * self.dpi).max(0.0)
        } else {
            rect.w
        };
        let font_size = LabelStyle::form_description().font_size_logical * self.dpi;
        let lines = ui::core::text_layout::wrap_text_to_lines(
            &message,
            width,
            MESSAGE_MAXIMUM_LINES,
            |text| ui::core::text_util::estimate_text_width_px(text, font_size),
        );
        let line_height = MESSAGE_LINE_HEIGHT_LOGICAL * self.dpi;
        let first_baseline = rect.y
            + (rect.h - line_height * lines.len() as f32) * 0.5
            + line_height * 0.5
            + MESSAGE_BASELINE_OFFSET_LOGICAL * self.dpi;
        context.list.clip(Rect { w: width, ..rect }, |list| {
            if let Some(shaper) = context.shaper.as_deref_mut() {
                for (index, line) in lines.iter().enumerate() {
                    list.text_shaped(
                        rect.x,
                        first_baseline + index as f32 * line_height,
                        font_size,
                        self.settings_theme.application.text_secondary,
                        line,
                        shaper,
                    );
                }
            }
        });
    }
}

fn paint_widget_at(widget: &impl Widget, rect: Rect, context: &mut PaintCtx<'_>) {
    context.with_offset(rect.x, rect.y, |context| widget.paint(context));
}

#[cfg(test)]
#[path = "notora_settings_view_tests.rs"]
mod regression_tests;

#[cfg(test)]
mod tests {
    use super::regression_tests::{editor_view, layout};
    use super::*;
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
        let mut view = NotoraSettingsView::new(input);
        layout(&mut view, 720.0, 560.0, 1.0);
        view
    }

    #[test]
    fn settings_text_fields_receive_clipboard_shortcuts_after_form_rebuild() {
        let theme = ui::theme::test_theme();
        let mut view = editor_view(720.0, 560.0);
        view.form_needs_layout = true;
        layout(&mut view, 720.0, 560.0, 1.0);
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
        let mut view = editor_view(720.0, 560.0);
        let deadline = view.next_cursor_blink_at().expect("focused settings input should blink");
        assert!(view.focused_ime_cursor_rect().is_some());
        assert!(view.advance_cursor_blink(deadline));
    }

    #[test]
    fn notora_owns_product_categories_including_sync() {
        let view = laid_out_view();
        assert_eq!(view.panel_buttons.buttons().len(), 4);
        assert_eq!(view.panel_buttons.buttons()[3].id(), Some(sync::CATEGORY_ID));
        assert_eq!(view.active_category.navigation.id, GENERAL_CATEGORY_ID);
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

        assert!(visible_text.contains(&"通用"));
        assert!(visible_text.contains(&"界面字体"));
        assert!(!visible_text.contains(&"驻留标签页上限"));
        assert!(visible_text.contains(&"工作区"));
        assert!(!visible_text.contains(&"视图模式"));
        assert!(!visible_text.contains(&"侧边栏"));
    }

    #[test]
    fn notora_settings_view_does_not_import_the_textora_settings_page() {
        let production_source = include_str!("notora_settings_view.rs")
            .split("#[path = \"notora_settings_view_tests.rs\"]")
            .next()
            .expect("production source should precede tests");

        assert!(!production_source.contains("ui::settings_view"));
        assert!(!production_source.contains("SettingsViewInput"));
    }

    #[test]
    fn category_switch_is_local_and_requests_a_redraw() {
        let mut view = editor_view(720.0, 560.0);
        assert_eq!(view.form.focused_id(), Some(FONT_FAMILY_ID));
        let category_rect = view.panel_buttons.rects()[2];
        let action = click(&mut view, category_rect);
        assert_eq!(view.active_category.navigation.id, WORKSPACE_CATEGORY_ID);
        assert_eq!(action, Some(SettingsOverlayAction::ViewChanged));
        layout(&mut view, 720.0, 560.0, 1.0);
        assert!(view.form.focused_id().is_none());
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

        let retry = view.retry_button_rect();
        assert_eq!(click(&mut view, retry), Some(SettingsOverlayAction::RetryPersistence));
    }

    #[test]
    fn saved_snapshot_disables_retry_before_the_next_layout() {
        let mut view = laid_out_view_with_input(SettingsOverlayInput {
            persistence: NotoraSettingsPersistenceView::SaveFailed {
                message: "access denied".into(),
            },
            ..Default::default()
        });
        let old_retry = view.retry_button_rect();
        view.set_input(SettingsOverlayInput::default());
        assert_ne!(click(&mut view, old_retry), Some(SettingsOverlayAction::RetryPersistence));
    }

    fn click(view: &mut NotoraSettingsView, rect: Rect) -> Option<SettingsOverlayAction> {
        let theme = ui::theme::test_theme();
        let mut context = EventCtx::new(&theme, 1.0);
        let (px, py) = (rect.x + rect.w * 0.5, rect.y + rect.h * 0.5);
        view.route_event(&Event::MouseDown { px, py, button: MouseButton::Left }, &mut context);
        view.route_event(&Event::MouseUp { px, py, button: MouseButton::Left }, &mut context)
    }
}
