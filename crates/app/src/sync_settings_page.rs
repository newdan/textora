use std::collections::HashMap;

use ui::core::widget::{ControlAction, SensitiveText, TextPayload, WidgetId};
use ui::core::{
    AccessibilityActionRequest, AccessibilityId, LayoutCtx, Rect, Widget, WidgetAction,
};
use ui::form::{FormRow, FormRowStyle, FormSection, FormView};
use ui::label::{Label, LabelStyle};
use ui::settings_schema::{
    SettingsActionButton as ActionButton, SettingsFormLayout, SettingsSchema,
    SettingsTextField as TextField, settings_action_group, settings_form_row,
};
use ui::theme::ApplicationTheme;

use crate::sync_settings_types::{
    LibrarySyncState, LibraryView, PendingFolderView, SyncConnectionView, SyncNoticeSeverity,
    SyncSettingsAction, SyncSettingsInput,
};

const FORM_LAYOUT: SettingsFormLayout = SettingsFormLayout::new(176.0);
const ROW_HORIZONTAL_INSET: f32 = 16.0;
const TEXT_BOX_WIDTH: f32 = 320.0;
const CONNECTION_STACK_THRESHOLD: f32 = 400.0;
const FIELD_STACK_THRESHOLD: f32 = 240.0;
const ACTION_STACK_THRESHOLD: f32 = 204.0;
const COMPACT_ROW_HEIGHT: f32 = 96.0;
const CONNECTION_MAX_BYTES: usize = 512;
const DEVICE_MAX_BYTES: usize = 256;
const ADDRESSES_MAX_BYTES: usize = 1024;

const ENDPOINT_ID: WidgetId = WidgetId(0x7379_6e63_656e_6470);
const API_KEY_ID: WidgetId = WidgetId(0x7379_6e63_6170_696b);
const REMOTE_DEVICE_ID: WidgetId = WidgetId(0x7379_6e63_7264_6576);
const REMOTE_NAME_ID: WidgetId = WidgetId(0x7379_6e63_726e_616d);
const REMOTE_ADDRESSES_ID: WidgetId = WidgetId(0x7379_6e63_7261_6464);
const TEST_CONNECTION_ID: WidgetId = WidgetId(0x7379_6e63_7465_7374);
const CONFIGURE_CONNECTION_ID: WidgetId = WidgetId(0x7379_6e63_636f_6e66);
const PUBLISH_LIBRARY_ID: WidgetId = WidgetId(0x7379_6e63_7075_626c);
const PENDING_ACCEPT_NAMESPACE: WidgetId = WidgetId(0x7379_6e63_7065_6e00);

const DEVICE_ID_LABEL: &str = "远端 Device ID";
const PUBLISH_FIELDS: [TextField<'static>; 3] = [
    TextField::new(REMOTE_DEVICE_ID, DEVICE_ID_LABEL, None, DEVICE_ID_LABEL, DEVICE_MAX_BYTES),
    TextField::new(REMOTE_NAME_ID, "远端名称", None, "远端设备名称", DEVICE_MAX_BYTES),
    TextField::new(
        REMOTE_ADDRESSES_ID,
        "远端地址",
        Some("多个地址以逗号分隔。"),
        "tcp://host:22000, dynamic",
        ADDRESSES_MAX_BYTES,
    ),
];

#[derive(Default)]
struct SyncSettingsDraft {
    endpoint: Option<String>,
    api_key: Option<SensitiveText>,
    publish_fields: HashMap<WidgetId, String>,
}

impl SyncSettingsDraft {
    fn publish_value(&self, id: WidgetId) -> &str {
        self.publish_fields.get(&id).map_or("", String::as_str)
    }
}

#[derive(Clone, Copy)]
#[repr(u64)]
enum LibraryCommand {
    Scan = 0x7379_6e63_7363_6e00,
    Pause = 0x7379_6e63_7061_7500,
    Repair = 0x7379_6e63_7265_7000,
    RemoveMapping = 0x7379_6e63_726d_7600,
    Unregister = 0x7379_6e63_756e_7200,
}

impl LibraryCommand {
    const ALL: [Self; 5] =
        [Self::Scan, Self::Pause, Self::Repair, Self::RemoveMapping, Self::Unregister];

    fn button(self, library: &LibraryView) -> (&str, &'static str, bool) {
        match self {
            Self::Scan => (&library.name, "扫描", true),
            Self::Pause => (
                "同步状态",
                if library.state == LibrarySyncState::Paused { "继续" } else { "暂停" },
                true,
            ),
            Self::Repair => ("修复索引", "修复", library.can_repair),
            Self::RemoveMapping => ("同步映射", "移除映射", library.can_remove_mapping),
            Self::Unregister => ("资料库注册", "注销", library.can_unregister),
        }
    }

    fn id(self, library: &LibraryView) -> WidgetId {
        WidgetId(AccessibilityId(self as u64).named_child(&library.library_id).0)
    }

    fn activate(self, library: &LibraryView) -> SyncSettingsAction {
        use SyncSettingsAction::*;
        let library_id = library.library_id.clone();
        match self {
            Self::Scan => ScanLibrary { library_id },
            Self::Pause => {
                SetLibraryPaused { library_id, paused: library.state != LibrarySyncState::Paused }
            }
            Self::Repair => RepairLibrary { library_id },
            Self::RemoveMapping => RemoveLibraryMapping { library_id },
            Self::Unregister => UnregisterLibrary { library_id },
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConnectionLayout {
    Wide,
    Compact,
    StackedActions,
}

impl ConnectionLayout {
    fn for_width(content_width: f32, dpi: f32) -> Self {
        if content_width < ACTION_STACK_THRESHOLD * dpi {
            Self::StackedActions
        } else if content_width < CONNECTION_STACK_THRESHOLD * dpi {
            Self::Compact
        } else {
            Self::Wide
        }
    }
}

pub(super) struct SyncSettingsPage {
    input: SyncSettingsInput,
    draft: SyncSettingsDraft,
    pending_action: Option<SyncSettingsAction>,
    form: FormView,
    form_needs_rebuild: bool,
    layout: ConnectionLayout,
    application_theme: ApplicationTheme,
}

impl SyncSettingsPage {
    pub fn new(input: SyncSettingsInput) -> Self {
        Self {
            draft: SyncSettingsDraft::default(),
            input,
            pending_action: None,
            form: FormView::new(Default::default()),
            form_needs_rebuild: true,
            layout: ConnectionLayout::Wide,
            application_theme: ui::theme::test_theme().application_theme(),
        }
    }

    pub fn set_input(&mut self, mut input: SyncSettingsInput) {
        let mut notices = std::mem::take(&mut self.input.notices);
        let previous_count = notices.len();
        for notice in input.notices.drain(..) {
            if !notices.contains(&notice) {
                notices.push(notice);
            }
        }
        self.form_needs_rebuild |= notices.len() != previous_count;
        self.form_needs_rebuild |= self.input != input;
        if self.draft.endpoint.as_deref() == Some(input.endpoint.as_str()) {
            self.draft.endpoint = None;
        }
        input.notices = notices;
        self.input = input;
    }

    fn endpoint(&self) -> &str {
        self.draft.endpoint.as_deref().unwrap_or(&self.input.endpoint)
    }

    pub fn take_pending_action(&mut self) -> Option<SyncSettingsAction> {
        self.pending_action.take()
    }

    pub(super) fn reset_scroll_and_focus_endpoint(&mut self) {
        self.form.reset_scroll();
        self.form.set_keyboard_focus(Some(ENDPOINT_ID));
    }

    fn handle_control_action(&mut self, action: ControlAction) -> Option<WidgetAction> {
        match action {
            ControlAction::FocusRequested { id } => self.form.set_keyboard_focus(Some(id)),
            ControlAction::TextEdited { id, value }
            | ControlAction::TextCommitted { id, value } => match (id, value) {
                (API_KEY_ID, TextPayload::Sensitive(value)) => self.draft.api_key = Some(value),
                (ENDPOINT_ID, TextPayload::Plain(value)) => {
                    self.draft.endpoint = (value != self.input.endpoint).then_some(value);
                }
                (id, TextPayload::Plain(value))
                    if PUBLISH_FIELDS.iter().any(|field| field.id() == id) =>
                {
                    self.draft.publish_fields.insert(id, value);
                }
                _ => {}
            },
            ControlAction::Activated { id } => {
                if let Some(action) = self.activation(id) {
                    self.pending_action = Some(action);
                }
            }
            ControlAction::Toggled { .. } => {}
        }
        Some(WidgetAction::Consumed)
    }

    fn activation(&mut self, id: WidgetId) -> Option<SyncSettingsAction> {
        use SyncSettingsAction::*;
        match id {
            TEST_CONNECTION_ID | CONFIGURE_CONNECTION_ID => {
                let endpoint = self.endpoint().to_owned();
                let api_key =
                    self.draft.api_key.take().unwrap_or_else(|| SensitiveText::new(String::new()));
                let empty = TextPayload::Sensitive(SensitiveText::new(String::new()));
                self.form.on_accessibility_action(&AccessibilityActionRequest::set_value(
                    API_KEY_ID.into(),
                    empty,
                ));
                Some(if id == TEST_CONNECTION_ID {
                    TestConnection { endpoint, api_key }
                } else {
                    ConfigureConnection { endpoint, api_key }
                })
            }
            PUBLISH_LIBRARY_ID => Some(PublishLibrary {
                remote_device_id: self.draft.publish_value(REMOTE_DEVICE_ID).to_owned(),
                remote_name: self.draft.publish_value(REMOTE_NAME_ID).to_owned(),
                remote_addresses: parse_remote_addresses(
                    self.draft.publish_value(REMOTE_ADDRESSES_ID),
                ),
            }),
            _ => self.dynamic_action(id),
        }
    }

    fn dynamic_action(&self, id: WidgetId) -> Option<SyncSettingsAction> {
        if let Some(folder) =
            self.input.pending_folders.iter().find(|folder| pending_button_id(folder) == id)
        {
            return Some(SyncSettingsAction::AcceptRemoteLibrary {
                folder_id: folder.folder_id.clone(),
                offered_by: folder.offered_by.clone(),
            });
        }
        self.input.libraries.iter().find_map(|library| {
            let command =
                LibraryCommand::ALL.into_iter().find(|command| command.id(library) == id)?;
            let (_, _, enabled) = command.button(library);
            enabled.then(|| command.activate(library))
        })
    }

    fn rebuild_form(&mut self, ctx: &mut LayoutCtx) {
        let schema = self.schema(SettingsFormLayout::ROW_HEIGHT_LOGICAL);
        let sections = vec![
            self.connection_section(),
            schema.section(
                "发布资料库",
                "选择本地目录后，将其共享给指定远端设备。",
                self.publish_rows(),
            ),
            schema.section("待接收资料库", "接受前请选择一个空目录。", self.pending_folder_rows()),
            schema.section("已注册资料库", "管理同步、映射和修复操作。", self.library_rows()),
            schema.section("同步通知", "连接和资料库操作的最新结果。", self.notice_rows()),
        ];
        self.form.replace_sections_preserving_state(sections, ctx);
        if let Some(focused) = self.form.focused_id() {
            let mut focusable = Vec::new();
            self.form.collect_focusable_ids(&mut focusable);
            if !focusable.contains(&focused) {
                self.form.set_keyboard_focus(None);
            }
        }
        self.form_needs_rebuild = false;
    }

    fn connection_section(&self) -> FormSection {
        let field_style = row_style(FIELD_STACK_THRESHOLD);
        let endpoint = TextField::new(
            ENDPOINT_ID,
            "Syncthing 地址",
            Some("仅支持本机 Syncthing 服务。"),
            "http://127.0.0.1:8384",
            CONNECTION_MAX_BYTES,
        );
        let placeholder = if self.input.has_api_key {
            "已保存 API Key（输入以替换）"
        } else {
            "API Key"
        };
        let api_key = TextField::new(
            API_KEY_ID,
            "API Key",
            Some("密钥仅保留在本次操作中。"),
            placeholder,
            CONNECTION_MAX_BYTES,
        );
        let action_style = if self.layout == ConnectionLayout::StackedActions {
            FormRowStyle { label_width_logical: 0.0, column_gap_logical: 0.0, ..row_style(0.0) }
        } else {
            row_style(CONNECTION_STACK_THRESHOLD)
        };
        let rows = vec![
            endpoint.build(self.endpoint(), TEXT_BOX_WIDTH, field_style.clone()),
            api_key.build_sensitive(self.draft.api_key.as_ref(), TEXT_BOX_WIDTH, field_style),
            settings_form_row("连接操作", None, self.connection_actions(), action_style),
        ];
        let height = if self.layout == ConnectionLayout::Wide {
            SettingsFormLayout::ROW_HEIGHT_LOGICAL
        } else {
            COMPACT_ROW_HEIGHT
        };
        self.schema(height).section("连接", &connection_description(&self.input.connection), rows)
    }

    fn connection_actions(&self) -> Box<dyn Widget> {
        settings_action_group(
            &[
                ActionButton::new(TEST_CONNECTION_ID, "测试连接", true),
                ActionButton::new(CONFIGURE_CONNECTION_ID, "保存连接", true),
            ],
            self.layout == ConnectionLayout::StackedActions,
            self.application_theme,
        )
    }

    fn publish_rows(&self) -> Vec<FormRow> {
        let mut rows = Vec::new();
        for field in PUBLISH_FIELDS {
            let value = self.draft.publish_value(field.id());
            rows.push(field.build(value, TEXT_BOX_WIDTH, row_style(0.0)));
        }
        let publish = ActionButton::new(PUBLISH_LIBRARY_ID, "选择目录并发布资料库", true);
        rows.push(self.action_row("发布", None, publish));
        rows
    }

    fn pending_folder_rows(&self) -> Vec<FormRow> {
        let mut rows = Vec::new();
        for folder in &self.input.pending_folders {
            let offered_by = format!("来自设备 {}", folder.offered_by);
            let id = pending_button_id(folder);
            rows.push(self.action_row(
                &folder.folder_id,
                Some(&offered_by),
                ActionButton::new(id, "选择空目录", true),
            ));
        }
        rows
    }

    fn library_rows(&self) -> Vec<FormRow> {
        let mut rows = Vec::new();
        for library in &self.input.libraries {
            let summary =
                format!("{} · {}", library.root_display, library_state_label(&library.state));
            for command in LibraryCommand::ALL {
                let (label, caption, enabled) = command.button(library);
                let description =
                    matches!(command, LibraryCommand::Scan).then_some(summary.as_str());
                let id = command.id(library);
                rows.push(self.action_row(
                    label,
                    description,
                    ActionButton::new(id, caption, enabled),
                ));
            }
        }
        rows
    }

    fn notice_rows(&self) -> Vec<FormRow> {
        let mut rows = Vec::new();
        for notice in &self.input.notices {
            let message = Label::new(&notice.message, LabelStyle::form_description());
            let label = notice_severity_label(&notice.severity);
            rows.push(settings_form_row(label, None, Box::new(message), row_style(0.0)));
        }
        rows
    }

    fn action_row(
        &self,
        label: &str,
        description: Option<&str>,
        button: ActionButton<'_>,
    ) -> FormRow {
        let group = settings_action_group(&[button], false, self.application_theme);
        settings_form_row(label, description, group, row_style(0.0))
    }

    pub(super) fn dispatch_form_action(
        &mut self,
        dispatch: impl FnOnce(&mut dyn Widget) -> Option<WidgetAction>,
    ) -> Option<WidgetAction> {
        match dispatch(&mut self.form)? {
            WidgetAction::Control(control) => self.handle_control_action(control),
            other => Some(other),
        }
    }

    fn schema(&self, row_height: f32) -> SettingsSchema {
        SettingsSchema::new(FORM_LAYOUT, row_height, self.application_theme)
    }

    pub(super) fn form(&self) -> &FormView {
        &self.form
    }

    pub(super) fn advance_cursor_blink(&mut self, now: std::time::Instant) -> bool {
        self.form.advance_cursor_blink(now)
    }

    pub(super) fn set_rect(&mut self, rect: Rect, ctx: &mut LayoutCtx) {
        let layout = ConnectionLayout::for_width(
            (rect.w - 2.0 * ROW_HORIZONTAL_INSET * ctx.dpi).max(0.0),
            ctx.dpi,
        );
        let theme = ctx.theme.application_theme();
        self.form_needs_rebuild |= self.layout != layout || self.application_theme != theme;
        self.layout = layout;
        self.application_theme = theme;
        self.form.set_rect(rect, ctx);
        if self.form_needs_rebuild {
            self.rebuild_form(ctx);
        }
    }

    pub(super) fn set_keyboard_focus(&mut self, focused_id: Option<WidgetId>) {
        self.form.set_keyboard_focus(focused_id);
    }
}

fn parse_remote_addresses(raw_addresses: &str) -> Vec<String> {
    raw_addresses
        .split(',')
        .map(str::trim)
        .filter(|address| !address.is_empty())
        .map(str::to_owned)
        .collect()
}

fn pending_button_id(folder: &PendingFolderView) -> WidgetId {
    let folder_id = AccessibilityId::from(PENDING_ACCEPT_NAMESPACE).named_child(&folder.folder_id);
    WidgetId(folder_id.named_child(&folder.offered_by).0)
}

fn connection_description(connection: &SyncConnectionView) -> String {
    match connection {
        SyncConnectionView::NotConfigured => "尚未配置 Syncthing。".to_owned(),
        SyncConnectionView::Connecting => "正在连接 Syncthing…".to_owned(),
        SyncConnectionView::Connected { device_id, version } => {
            format!("已连接 {version} · Device {}", device_id.chars().take(8).collect::<String>())
        }
        SyncConnectionView::AuthenticationRequired => "需要有效的 API Key。".to_owned(),
        SyncConnectionView::Incompatible { found } => format!("版本不兼容：{found}"),
        SyncConnectionView::Unavailable { message } => format!("连接不可用：{message}"),
    }
}

fn library_state_label(state: &LibrarySyncState) -> &str {
    match state {
        LibrarySyncState::Pending => "等待处理",
        LibrarySyncState::Scanning => "正在扫描",
        LibrarySyncState::Syncing => "正在同步",
        LibrarySyncState::UpToDate => "已是最新",
        LibrarySyncState::Paused => "已暂停",
        LibrarySyncState::AwaitingRemoteAcceptance => "等待远端接受",
        LibrarySyncState::ConfigurationMismatch => "配置不一致",
        LibrarySyncState::Error { .. } => "发生错误",
    }
}

fn notice_severity_label(severity: &SyncNoticeSeverity) -> &'static str {
    match severity {
        SyncNoticeSeverity::Info => "提示",
        SyncNoticeSeverity::Warning => "警告",
        SyncNoticeSeverity::Error => "错误",
    }
}

fn row_style(responsive_threshold_logical: f32) -> FormRowStyle {
    FormRowStyle {
        responsive_threshold_logical,
        stack_gap_logical: FormRowStyle::default().stack_gap_logical,
        ..FORM_LAYOUT.row_style()
    }
}

#[cfg(test)]
impl SyncSettingsPage {
    pub fn input(&self) -> &SyncSettingsInput {
        &self.input
    }

    fn scroll_for_test(&mut self, delta: f32) {
        let theme = ui::theme::test_theme();
        let mut ctx = ui::core::EventCtx::new(&theme, 1.0);
        let _ = self
            .form
            .on_event(&ui::core::Event::Wheel { dx: 0.0, dy: -delta, px: 0.0, py: 0.0 }, &mut ctx);
    }

    fn rebuild_for_test(&mut self) {
        let theme = ui::theme::test_theme();
        let mut measure = ui::core::measure::NoopMeasure;
        let mut layout =
            LayoutCtx { measure: &mut measure, ui_measure: None, theme: &theme, dpi: 1.0 };
        self.rebuild_form(&mut layout);
    }

    pub(super) fn focused_id(&self) -> Option<WidgetId> {
        self.form.focused_id()
    }

    pub(super) fn scroll_offset(&self) -> f32 {
        self.form.scroll_offset()
    }

    pub(super) fn api_key_draft_for_test(&self) -> Option<&str> {
        self.draft.api_key.as_ref().map(SensitiveText::expose)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync_settings_types::{PendingFolderView, SyncNoticeView};
    use SyncSettingsAction::{ConfigureConnection, TestConnection};
    use ui::button::ButtonStyle;
    use ui::core::paint::{DrawCmd, DrawList};
    use ui::core::{
        AccessibilityActionRequest, AccessibilityContext, AccessibilityNode, AccessibilityRole,
        Event, EventCtx, MouseButton, PaintCtx,
    };

    const ORIGINAL_ENDPOINT: &str = "http://127.0.0.1:8384";
    const DRAFT_ENDPOINT: &str = "http://127.0.0.1:8385";
    const LATER_ENDPOINT: &str = "http://127.0.0.1:8386";

    fn connected(endpoint: &str) -> SyncSettingsInput {
        let libraries = ["Notes", "Archive"].map(|name| LibraryView {
            library_id: format!("id-{name}"),
            name: name.into(),
            root_display: format!("/tmp/{}", name.to_lowercase()),
            state: LibrarySyncState::UpToDate,
            can_repair: false,
            can_remove_mapping: true,
            can_unregister: true,
        });
        SyncSettingsInput {
            endpoint: endpoint.into(),
            has_api_key: true,
            connection: SyncConnectionView::Connected {
                device_id: "LOCAL-DEVICE".into(),
                version: "2.1.1".into(),
            },
            libraries: libraries.into(),
            ..Default::default()
        }
    }

    fn with_dynamic_rows() -> SyncSettingsInput {
        let pending_folders = ["a", "b"].map(|suffix| PendingFolderView {
            folder_id: format!("incoming-{suffix}"),
            offered_by: format!("REMOTE-{suffix}"),
        });
        let notices =
            [(SyncNoticeSeverity::Info, "同步完成"), (SyncNoticeSeverity::Warning, "需要刷新")]
                .map(|(severity, message)| SyncNoticeView { severity, message: message.into() });
        SyncSettingsInput {
            pending_folders: pending_folders.into(),
            notices: notices.into(),
            ..connected(ORIGINAL_ENDPOINT)
        }
    }

    fn with_layout(width: f32, height: f32, set_rect: impl FnOnce(Rect, &mut LayoutCtx)) {
        let theme = ui::theme::test_theme();
        let mut ctx =
            LayoutCtx { measure: &mut ui::NoopMeasure, ui_measure: None, theme: &theme, dpi: 1.0 };
        set_rect(Rect::new(0.0, 0.0, width, height), &mut ctx);
    }

    fn page_at_size(input: SyncSettingsInput, width: f32, height: f32) -> SyncSettingsPage {
        let mut page = SyncSettingsPage::new(input);
        with_layout(width, height, |rect, ctx| page.set_rect(rect, ctx));
        page
    }

    fn edit(page: &mut SyncSettingsPage, id: WidgetId, text: &str) {
        let value = match id {
            API_KEY_ID => TextPayload::Sensitive(SensitiveText::new(text.into())),
            ENDPOINT_ID => TextPayload::Plain(text.into()),
            _ => panic!("测试输入应为密钥或连接地址"),
        };
        page.handle_control_action(ControlAction::TextEdited { id, value });
    }

    fn with_edited_endpoint() -> SyncSettingsPage {
        let mut page = page_at_size(connected(ORIGINAL_ENDPOINT), 520.0, 260.0);
        edit(&mut page, ENDPOINT_ID, DRAFT_ENDPOINT);
        page
    }

    fn activate(page: &mut SyncSettingsPage, id: WidgetId) -> SyncSettingsAction {
        let outcome = page.handle_control_action(ControlAction::Activated { id });
        assert_eq!(outcome, Some(WidgetAction::Consumed));
        page.take_pending_action().expect("按钮激活应产生同步设置操作")
    }

    fn configure_with_key(page: &mut SyncSettingsPage, key: &str) -> SyncSettingsAction {
        edit(page, ENDPOINT_ID, ORIGINAL_ENDPOINT);
        edit(page, API_KEY_ID, key);
        let action = activate(page, CONFIGURE_CONNECTION_ID);
        assert!(matches!(action, ConfigureConnection { .. }));
        action
    }

    #[test]
    fn page_starts_with_pure_not_configured_input() {
        let page = SyncSettingsPage::new(SyncSettingsInput::default());
        assert_eq!(page.input().connection, SyncConnectionView::NotConfigured);
        assert!(!page.input().has_api_key);
    }

    fn node_for(widget: &dyn Widget, id: WidgetId) -> AccessibilityNode {
        let mut nodes = Vec::new();
        widget.collect_accessibility_nodes(&AccessibilityContext::new(0.0, 0.0), &mut nodes);
        while let Some(node) = nodes.pop() {
            if node.id == id.into() {
                return node;
            }
            nodes.extend(node.children);
        }
        panic!("缺少控件 {id:?} 的无障碍节点")
    }

    #[test]
    fn sync_page_exposes_sensitive_field_without_value_and_routes_set_value() {
        let mut page = page_at_size(Default::default(), 520.0, 260.0);
        let key = node_for(page.form(), API_KEY_ID);
        assert_eq!(key.role, AccessibilityRole::TextField);
        assert!(key.state.sensitive);
        assert_eq!(key.value, None);
        let value = TextPayload::Sensitive(SensitiveText::new("voiceover-secret".into()));
        let request = AccessibilityActionRequest::set_value(key.id, value);
        assert_eq!(dispatch_accessibility(&mut page, &request), Some(WidgetAction::Consumed));
        assert_eq!(page.api_key_draft_for_test(), Some("voiceover-secret"));
    }

    #[test]
    fn configure_activation_is_consumed_and_can_be_taken_as_a_product_action() {
        let mut page = SyncSettingsPage::new(Default::default());
        configure_with_key(&mut page, "secret");
        assert_eq!(page.take_pending_action(), None);
    }

    #[test]
    fn configure_button_emits_redacted_sync_settings_action() {
        let mut page = SyncSettingsPage::new(Default::default());
        let action = configure_with_key(&mut page, "never-print-me");
        assert!(!format!("{action:?}").contains("never-print-me"));
    }

    #[test]
    fn snapshot_refresh_preserves_drafts_focus_and_scroll() {
        let mut page = page_at_size(with_dynamic_rows(), 520.0, 260.0);
        edit(&mut page, API_KEY_ID, "draft-key");
        page.set_keyboard_focus(Some(API_KEY_ID));
        page.scroll_for_test(96.0);
        let previous_scroll = page.scroll_offset();
        page.set_input(connected(ORIGINAL_ENDPOINT));
        page.rebuild_for_test();
        assert_eq!(page.focused_id(), Some(API_KEY_ID));
        assert_eq!(page.scroll_offset(), previous_scroll);
        assert_eq!(page.api_key_draft_for_test(), Some("draft-key"));
    }

    #[test]
    fn snapshot_refresh_preserves_dirty_endpoint_after_focus_moves_to_api_key() {
        let mut page = with_edited_endpoint();
        page.set_keyboard_focus(Some(API_KEY_ID));
        page.set_input(SyncSettingsInput {
            connection: SyncConnectionView::Connecting,
            ..connected(ORIGINAL_ENDPOINT)
        });
        assert_eq!(page.input.endpoint, ORIGINAL_ENDPOINT);
        assert_eq!(page.endpoint(), DRAFT_ENDPOINT);
    }

    fn assert_refresh(page: &mut SyncSettingsPage, snapshot: &str, shown: &str) {
        page.set_input(connected(snapshot));
        assert_eq!(page.input.endpoint, snapshot);
        assert_eq!(page.endpoint(), shown);
    }

    fn assert_confirmation_releases_draft(page: &mut SyncSettingsPage) {
        assert_refresh(page, DRAFT_ENDPOINT, DRAFT_ENDPOINT);
        assert_refresh(page, LATER_ENDPOINT, LATER_ENDPOINT);
    }

    #[test]
    fn matching_snapshot_clears_endpoint_dirty_state() {
        assert_confirmation_releases_draft(&mut with_edited_endpoint());
    }

    #[test]
    fn testing_connection_preserves_endpoint_draft_across_stale_snapshot_refresh() {
        let mut page = with_edited_endpoint();
        let action = activate(&mut page, TEST_CONNECTION_ID);
        assert!(matches!(action, TestConnection { endpoint, .. } if endpoint == DRAFT_ENDPOINT));
        assert_refresh(&mut page, ORIGINAL_ENDPOINT, DRAFT_ENDPOINT);
    }

    #[test]
    fn configuring_connection_preserves_endpoint_until_snapshot_confirms_it() {
        let mut page = with_edited_endpoint();
        let action = activate(&mut page, CONFIGURE_CONNECTION_ID);
        assert!(
            matches!(action, ConfigureConnection { endpoint, .. } if endpoint == DRAFT_ENDPOINT)
        );
        assert_refresh(&mut page, ORIGINAL_ENDPOINT, DRAFT_ENDPOINT);
        assert_confirmation_releases_draft(&mut page);
    }

    #[test]
    fn empty_snapshot_refresh_keeps_notices_without_rebuilding_the_form() {
        let notice = SyncNoticeView {
            severity: SyncNoticeSeverity::Error,
            message: "同步操作失败".into(),
        };
        let input = SyncSettingsInput { notices: vec![notice.clone()], ..Default::default() };
        let mut page = page_at_size(input, 520.0, 260.0);
        assert!(!page.form_needs_rebuild);
        page.set_input(Default::default());
        assert_eq!(page.input().notices, [notice]);
        assert!(!page.form_needs_rebuild);
    }

    #[derive(Default)]
    struct PaintedControls {
        backgrounds: Vec<(Rect, [f32; 4])>,
        labels: std::collections::HashMap<String, f32>,
    }

    fn paint(widget: &dyn Widget) -> PaintedControls {
        let theme = ui::theme::test_theme();
        let mut list = DrawList::new();
        let mut shaper = shaping::Shaper::new().expect("测试绘制需要文本排版器");
        let mut ctx = PaintCtx::new(&mut list, &theme, 1.0);
        ctx.shaper = Some(&mut shaper);
        widget.paint(&mut ctx);
        let mut controls = PaintedControls::default();
        let corner = ui::theme::ControlMetrics::default().corner_radius_logical;
        for cmd in list.cmds {
            match cmd {
                DrawCmd::FillRect { rect, color, radius } if radius == corner => {
                    controls.backgrounds.push((rect, color))
                }
                DrawCmd::TextLayout { layout, y_baseline, .. } => {
                    controls.labels.insert(layout.text.clone(), y_baseline);
                }
                _ => {}
            }
        }
        controls
    }

    #[test]
    fn testing_connection_immediately_clears_the_api_key_field() {
        let mut page = page_at_size(Default::default(), 520.0, 260.0);
        let key = TextPayload::Sensitive(SensitiveText::new("test-only-key".into()));
        dispatch_accessibility(
            &mut page,
            &AccessibilityActionRequest::set_value(API_KEY_ID.into(), key),
        );
        assert!(paint(page.form()).labels.keys().any(|label| label.contains('•')));
        assert!(matches!(activate(&mut page, TEST_CONNECTION_ID), TestConnection { .. }));
        assert_eq!(page.api_key_draft_for_test(), None);
        assert!(!paint(page.form()).labels.keys().any(|label| label.contains('•')));
    }

    fn stacked_actions() -> (Box<dyn Widget>, [Rect; 2]) {
        let page = page_at_size(Default::default(), 160.0, 260.0);
        let mut actions = page.connection_actions();
        with_layout(160.0, 80.0, |rect, ctx| actions.set_rect(rect, ctx));
        let buttons = [TEST_CONNECTION_ID, CONFIGURE_CONNECTION_ID]
            .map(|id| node_for(actions.as_ref(), id).bounds);
        (actions, buttons)
    }

    #[test]
    fn stacked_connection_actions_clear_previous_hover_target() {
        let theme = ui::theme::test_theme();
        let colors = theme.application_theme();
        let base = colors.button_surface;
        let hover = colors.button_hover_surface;
        let (mut actions, [first, second]) = stacked_actions();
        let mut ctx = EventCtx::new(&theme, 1.0);
        for (px, py, expected) in [
            (first.x + 1.0, first.y + 1.0, [hover, base]),
            (second.x + 1.0, second.y + 1.0, [base, hover]),
            (second.right() + 1.0, second.bottom() + 1.0, [base, base]),
        ] {
            actions.on_event(&Event::MouseMove { px, py }, &mut ctx);
            let backgrounds = paint(actions.as_ref()).backgrounds;
            for (button, color) in [first, second].into_iter().zip(expected) {
                assert!(backgrounds.contains(&(button, color)));
            }
        }
    }

    #[test]
    fn stacked_connection_actions_cancel_pressed_button_without_activation() {
        let theme = ui::theme::test_theme();
        let mut ctx = EventCtx::new(&theme, 1.0);
        let (mut actions, [first, _]) = stacked_actions();
        let (px, py, button) = (first.x + 1.0, first.y + 1.0, MouseButton::Left);
        assert!(actions.on_event(&Event::MouseDown { px, py, button }, &mut ctx).is_some());
        assert!(actions.is_capturing());
        actions.on_event(&Event::PointerLeave, &mut ctx);
        assert!(actions.is_capturing());
        assert_eq!(
            actions.on_event(&Event::InteractionCancel, &mut ctx),
            Some(WidgetAction::Consumed)
        );
        assert!(!actions.is_capturing());
        assert_eq!(actions.on_event(&Event::InteractionCancel, &mut ctx), None);
        assert_eq!(actions.on_event(&Event::MouseUp { px, py, button }, &mut ctx), None);
    }

    #[test]
    fn narrow_library_rows_paint_all_five_action_buttons_at_full_width() {
        let page = page_at_size(connected(ORIGINAL_ENDPOINT), 380.0, 1_200.0);
        let style = ButtonStyle::from_theme(&ui::theme::test_theme());
        let surfaces = [style.background, style.disabled_background];
        let controls = paint(page.form());
        let library_top = controls.labels["已注册资料库"];
        const BUTTON_HEIGHT: f32 = 32.0;
        let mut buttons = controls.backgrounds.iter().filter(|(rect, color)| {
            surfaces.contains(color) && rect.h == BUTTON_HEIGHT && rect.y > library_top
        });
        assert_eq!(buttons.clone().count(), 10, "两个资料库应各有五个可见操作按钮");
        assert!(buttons.all(|(rect, _)| rect.w >= ui::button::ButtonMetrics::text_width(2)));
    }

    #[test]
    fn dynamic_rows_and_notices_have_distinct_vertical_positions() {
        let page = page_at_size(with_dynamic_rows(), 520.0, 2_500.0);
        let labels = paint(page.form()).labels;
        let baselines = ["incoming-a", "incoming-b", "Notes", "Archive", "同步完成", "需要刷新"]
            .map(|label| labels[label]);
        assert!(baselines.windows(2).all(|pair| pair[0] < pair[1]));
    }

    fn dispatch_accessibility(
        page: &mut SyncSettingsPage,
        request: &AccessibilityActionRequest,
    ) -> Option<WidgetAction> {
        page.dispatch_form_action(|form| form.on_accessibility_action(request))
    }

    fn press(page: &mut SyncSettingsPage, id: WidgetId) -> Option<SyncSettingsAction> {
        let request =
            AccessibilityActionRequest::new(id.into(), ui::core::AccessibilityAction::Activate);
        assert_eq!(dispatch_accessibility(page, &request), Some(WidgetAction::Consumed));
        page.take_pending_action()
    }

    #[test]
    fn publish_keeps_device_name_and_split_addresses_in_their_own_fields() {
        let mut page = page_at_size(Default::default(), 520.0, 1_200.0);
        for (id, text) in [
            (REMOTE_DEVICE_ID, "remote-id"),
            (REMOTE_NAME_ID, "Desk"),
            (REMOTE_ADDRESSES_ID, "tcp://desk, , dynamic "),
        ] {
            let request =
                AccessibilityActionRequest::set_value(id.into(), TextPayload::Plain(text.into()));
            assert_eq!(dispatch_accessibility(&mut page, &request), Some(WidgetAction::Consumed));
        }
        assert_eq!(
            press(&mut page, PUBLISH_LIBRARY_ID),
            Some(SyncSettingsAction::PublishLibrary {
                remote_device_id: "remote-id".into(),
                remote_name: "Desk".into(),
                remote_addresses: vec!["tcp://desk".into(), "dynamic".into()],
            })
        );
    }

    fn buttons_named(page: &SyncSettingsPage, caption: &str) -> Vec<WidgetId> {
        let mut nodes = Vec::new();
        page.form().collect_accessibility_nodes(&AccessibilityContext::new(0.0, 0.0), &mut nodes);
        let mut buttons = Vec::new();
        while let Some(node) = nodes.pop() {
            if node.role == AccessibilityRole::Button && node.name.as_deref() == Some(caption) {
                buttons.push((node.bounds.y, WidgetId(node.id.0)));
            }
            nodes.extend(node.children);
        }
        buttons.sort_by(|a, b| a.0.total_cmp(&b.0));
        buttons.into_iter().map(|(_, id)| id).collect()
    }

    #[test]
    fn dynamic_buttons_emit_stable_folder_and_library_keys() {
        use SyncSettingsAction::*;
        let mut input = with_dynamic_rows();
        let library_id = input.libraries[1].library_id.clone();
        input.libraries[1].state = LibrarySyncState::Paused;
        input.libraries[1].can_repair = true;
        let mut page = page_at_size(input, 520.0, 2_500.0);
        let actions = [
            (
                "选择空目录",
                AcceptRemoteLibrary {
                    folder_id: "incoming-b".into(),
                    offered_by: "REMOTE-b".into(),
                },
            ),
            ("扫描", ScanLibrary { library_id: library_id.clone() }),
            ("继续", SetLibraryPaused { library_id: library_id.clone(), paused: false }),
            ("修复", RepairLibrary { library_id: library_id.clone() }),
            ("移除映射", RemoveLibraryMapping { library_id: library_id.clone() }),
            ("注销", UnregisterLibrary { library_id }),
        ];
        let mut ids = Vec::new();
        for (caption, action) in actions {
            let id = buttons_named(&page, caption).pop().expect("最后一个资料库应有对应按钮");
            assert_eq!(press(&mut page, id), Some(action));
            ids.push(id);
        }
        page.set_input(SyncSettingsInput::default());
        for id in ids {
            assert_eq!(press(&mut page, id), None);
        }
    }

    #[test]
    fn revoked_permission_cancels_old_requests_and_clears_keyboard_focus() {
        let mut input = connected(ORIGINAL_ENDPOINT);
        let mut page = page_at_size(input.clone(), 520.0, 2_500.0);
        let second = buttons_named(&page, "注销")[1];
        page.set_keyboard_focus(Some(second));
        input.libraries.swap(0, 1);
        input.libraries[0].can_unregister = false;
        page.set_input(input);
        assert_eq!(press(&mut page, second), None);
        with_layout(520.0, 2_500.0, |rect, ctx| page.set_rect(rect, ctx));
        assert_eq!(page.form().focused_id(), None);
        let request =
            AccessibilityActionRequest::new(second.into(), ui::core::AccessibilityAction::Activate);
        assert_eq!(dispatch_accessibility(&mut page, &request), None);
        assert_eq!(page.take_pending_action(), None);
    }

    #[test]
    fn reordered_rows_keep_accessibility_requests_and_keyboard_focus_on_the_same_library() {
        let mut input = connected(ORIGINAL_ENDPOINT);
        let expected = SyncSettingsAction::UnregisterLibrary {
            library_id: input.libraries[0].library_id.clone(),
        };
        input.libraries[1].name = input.libraries[0].name.clone();
        let mut page = page_at_size(input.clone(), 520.0, 2_500.0);
        let first = buttons_named(&page, "注销")[0];
        let request =
            AccessibilityActionRequest::new(first.into(), ui::core::AccessibilityAction::Activate);
        page.set_keyboard_focus(Some(first));
        input.libraries.swap(0, 1);
        input.libraries[1].name = "renamed".into();
        page.set_input(input);
        with_layout(520.0, 2_500.0, |rect, ctx| page.set_rect(rect, ctx));
        dispatch_accessibility(&mut page, &request);
        assert_eq!(page.take_pending_action().as_ref(), Some(&expected));
        let theme = ui::theme::test_theme();
        let mut ctx = EventCtx::new(&theme, 1.0);
        let event = Event::KeyDown(ui::core::KeyCode::Enter, Default::default());
        page.dispatch_form_action(|form| form.on_event(&event, &mut ctx));
        assert_eq!(page.take_pending_action(), Some(expected));
    }

    #[test]
    fn pending_requests_distinguish_devices_offering_the_same_folder() {
        let mut input = with_dynamic_rows();
        input.pending_folders[1].folder_id = "incoming-a".into();
        let mut page = page_at_size(input.clone(), 520.0, 2_500.0);
        let ids = buttons_named(&page, "选择空目录");
        input.pending_folders.swap(0, 1);
        input.pending_folders[1].offered_by = "OTHER".into();
        page.set_input(input);
        with_layout(520.0, 2_500.0, |rect, ctx| page.set_rect(rect, ctx));
        let request =
            AccessibilityActionRequest::new(ids[0].into(), ui::core::AccessibilityAction::Activate);
        assert_eq!(dispatch_accessibility(&mut page, &request), None);
        assert_eq!(page.take_pending_action(), None);
        assert_eq!(
            press(&mut page, ids[1]),
            Some(SyncSettingsAction::AcceptRemoteLibrary {
                folder_id: "incoming-a".into(),
                offered_by: "REMOTE-b".into()
            })
        );
    }

    #[test]
    fn focused_password_cannot_recommit_a_consumed_key_before_layout() {
        let mut page = page_at_size(Default::default(), 520.0, 500.0);
        let focus = AccessibilityActionRequest::new(
            API_KEY_ID.into(),
            ui::core::AccessibilityAction::Focus,
        );
        dispatch_accessibility(&mut page, &focus);
        let value = TextPayload::Sensitive(SensitiveText::new("transient".into()));
        dispatch_accessibility(
            &mut page,
            &AccessibilityActionRequest::set_value(API_KEY_ID.into(), value),
        );
        assert!(
            matches!(press(&mut page, TEST_CONNECTION_ID), Some(TestConnection { api_key, .. }) if api_key.expose() == "transient")
        );
        assert_eq!(page.form().focused_id(), Some(API_KEY_ID));
        let theme = ui::theme::test_theme();
        let mut ctx = EventCtx::new(&theme, 1.0);
        let event = Event::KeyDown(ui::core::KeyCode::Enter, Default::default());
        page.dispatch_form_action(|form| form.on_event(&event, &mut ctx));
        assert!(
            matches!(press(&mut page, CONFIGURE_CONNECTION_ID), Some(ConfigureConnection { api_key, .. }) if api_key.expose().is_empty())
        );
    }
}
