use std::collections::{BTreeSet, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use notora_core::{Catalog, Workspace};
use notora_sync::engine::{Baseline, ItemState};
use notora_sync::store::{Error as StoreError, Mapping, Source, Store};
use notora_sync::synology::Client;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::*;
use crate::note_station::{ReplayCredentialVault, SyncRuntime};
use crate::product::NotoraProduct;
use crate::runtime::NotoraRuntime;
use crate::settings_overlay::SettingsOverlayInput;
use crate::state::SyncCenterTarget;
use crate::synology_replay::{MockDsm, Request, Response};
use crate::workspace_controller::ActiveWorkspace;

const AUTH: &str = "SYNO.API.Auth";
const QUERY: &str = "SYNO.API.Info";
const COMPOUND: &str = "SYNO.Entry.Request";
const APP_INFO: &str = "SYNO.NoteStation.Info";
const NOTEBOOK: &str = "SYNO.NoteStation.Notebook";
const NOTE: &str = "SYNO.NoteStation.Note";
const ACCOUNT: &str = "fixture-reader";
const OTHER_ACCOUNT: &str = "fixture-other-reader";
const PASSWORD: &str = "fixture-password";
const OTP: &str = "135790";
const FIRST_NOTE: &str = "first-note";
const SECOND_NOTE: &str = "second-note";
const THIRD_NOTE: &str = "other-note";
const FIRST_NOTEBOOK: &str = "b-first";
const THIRD_NOTEBOOK: &str = "b-other";
const RECYCLE_PARENT: &str = "fixture-dsm-recycle";
const DSM_PERMISSION_DENIED: u64 = 105;
const PDF: &[u8] = b"%PDF-1.7\nread-only attachment fixture\n%%EOF";
const OTHER_PDF: &[u8] = b"%PDF-1.7\nread-only attachment another\n%%EOF";
const PDF_SHA256: &str = "da9ab31b01570f21de28f41ef39c0f4b9910761b56840e09d2a2193cc7518b4f";
const OTHER_PDF_SHA256: &str = "02e881392d8d91b387ff93ffb795d2a0dd8a1e29e268df22603c6700f7e6f270";
const PDF_NAME: &str = "会议材料.pdf";
const PDF_FILE_ID: &str = "fixture-pdf";
const OTHER_PDF_FILE_ID: &str = "other-fixture-pdf";
const PNG_FILE_ID: &str = "fixture-png";
const LOCAL_TEXT: &str = "本地纪要补充，原样保留\n";
const ACTION_TIMEOUT: Duration = Duration::from_secs(10);
const NATIVE_CREDENTIAL_ACTION_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Default, PartialEq, Eq)]
enum FirstNotebookListing {
    #[default]
    Visible,
    Encrypted,
    MissingNote,
    Unavailable,
    Recycled {
        listed: bool,
    },
}

enum ChangeAfterPdfRead {
    Rename(&'static str),
    ReplaceAt { version: u64, listed_digest: &'static str },
}

struct BlockedNoteDetail {
    object_id: &'static str,
    requested: mpsc::Sender<()>,
    release: mpsc::Receiver<()>,
}

#[derive(Default)]
struct DsmReplay {
    writable: bool,
    created: Option<Value>,
    request_count: usize,
    login_attempts: usize,
    successful_logins: usize,
    concurrent_session_token: Option<String>,
    requests_for_notes: Vec<String>,
    attachment_reads: usize,
    include_same_named_pdf: bool,
    include_attachment_manifest_in_list: bool,
    replace_pdf_at_same_id: bool,
    listed_pdf_digest: Option<&'static str>,
    first_html: Option<&'static str>,
    inline_png: Option<Vec<u8>>,
    first_revision: Option<u64>,
    first_title: Option<&'static str>,
    changes_after_pdf_reads: VecDeque<ChangeAfterPdfRead>,
    second_revision: Option<u64>,
    second_note_moved: bool,
    third_revision: Option<u64>,
    deny_next_details: HashSet<&'static str>,
    blocked_next_password_login: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
    disconnect_on_next_login: bool,
    disconnect_on_next_note_list: bool,
    disconnect_on_next_detail: Option<&'static str>,
    blocked_note_detail: Option<BlockedNoteDetail>,
    rate_limit_next_detail: Option<&'static str>,
    note_list_pages: usize,
    repeat_next_note_page: bool,
    first_notebook_listing: FirstNotebookListing,
    expire_on_next_detail: Option<&'static str>,
    session_expired: bool,
}

impl DsmReplay {
    fn respond(&mut self, request: &Request) -> Response {
        self.request_count += 1;
        let api = request.field("api");
        let method = request.field("method");
        match (api, method) {
            (QUERY, "query") => Response::success(json!({
                AUTH: {"path": "entry.cgi", "minVersion": 3, "maxVersion": 7},
                COMPOUND: {"path": "entry.cgi", "minVersion": 1, "maxVersion": 1},
                NOTE: {"path": "entry.cgi", "minVersion": 1, "maxVersion": 3}
            })),
            (AUTH, "login") => self.login(request),
            _ => {
                let token = request.header("x-syno-token");
                assert!(
                    token == self.token()
                        || self.concurrent_session_token.as_deref() == Some(token)
                );
                if self.session_expired {
                    return Response::failure(119);
                }
                self.respond_authenticated(request, api, method)
            }
        }
    }

    fn login(&mut self, request: &Request) -> Response {
        self.login_attempts += 1;
        if std::mem::take(&mut self.disconnect_on_next_login) {
            return truncated_json_response();
        }
        assert!(matches!(request.field("account"), ACCOUNT | OTHER_ACCOUNT));
        if request.field("passwd") != PASSWORD {
            return Response::failure(400);
        }
        match request.field("otp_code") {
            "" => {
                let Some((requested, release)) = self.blocked_next_password_login.take() else {
                    return Response::failure(403);
                };
                requested.send(()).expect("测试收到自动登录请求");
                release.recv_timeout(ACTION_TIMEOUT).expect("等待测试允许登录成功");
            }
            OTP => {}
            _ => return Response::failure(404),
        }
        self.successful_logins += 1;
        self.session_expired = false;
        Response::success(json!({
            "sid": format!("fixture-session-{}", self.successful_logins), "synotoken": self.token()
        }))
    }

    fn token(&self) -> String {
        format!("fixture-token-{}", self.successful_logins)
    }

    fn respond_authenticated(&mut self, request: &Request, api: &str, method: &str) -> Response {
        match (api, method) {
            (AUTH, "logout") => Response::success(json!({})),
            (COMPOUND, "request") => {
                let operations = request.operations();
                if self.disconnect_on_next_note_list
                    && operations.iter().any(|call| call["api"] == NOTE)
                {
                    self.disconnect_on_next_note_list = false;
                    return truncated_json_response();
                }
                Response::success(json!({
                    "result": operations.iter().map(|call| self.read_page(call)).collect::<Vec<_>>()
                }))
            }
            (NOTE, "create") if self.writable => {
                assert!(self.created.is_none());
                assert_eq!(request.field("parent_id"), json!(FIRST_NOTEBOOK).to_string());
                self.created = Some(json!({
                    "object_id":"created","parent_id":FIRST_NOTEBOOK,"ver":1,
                    "title":serde_json::from_str::<Value>(request.field("title")).expect("新标题"),
                    "content":serde_json::from_str::<Value>(request.field("content")).expect("新正文"),
                    "attachment":[]
                }));
                Response::success(json!({"object_id":"created","ver":1}))
            }
            (NOTE, "get") => {
                let object_id: String = serde_json::from_str(request.field("object_id"))
                    .expect("DSM 对象 ID 为 JSON 字符串");
                self.requests_for_notes.push(object_id.clone());
                if self.blocked_note_detail.as_ref().is_some_and(|gate| gate.object_id == object_id)
                    && let Some(gate) = self.blocked_note_detail.take()
                    && (gate.requested.send(()).is_err()
                        || gate.release.recv_timeout(ACTION_TIMEOUT).is_err())
                {
                    return truncated_json_response();
                }
                if self.deny_next_details.remove(object_id.as_str()) {
                    return Response::failure(DSM_PERMISSION_DENIED);
                }
                if self.disconnect_on_next_detail == Some(object_id.as_str()) {
                    self.disconnect_on_next_detail = None;
                    return truncated_json_response();
                }
                if self.rate_limit_next_detail == Some(object_id.as_str()) {
                    self.rate_limit_next_detail = None;
                    return Response::status("429 Too Many Requests").header("Retry-After", "20");
                }
                if self.expire_on_next_detail == Some(object_id.as_str()) {
                    self.expire_on_next_detail = None;
                    self.session_expired = true;
                    return Response::failure(119);
                }
                if object_id == "created" {
                    return Response::success(self.created.clone().expect("读取新笔记"));
                }
                let mut detail = self.note_row(&object_id);
                let body_revision = if object_id == SECOND_NOTE && self.second_note_moved {
                    1
                } else {
                    detail["ver"].as_u64().expect("夹具版本为数字")
                };
                detail["content"] = json!(format!("<p>周会正文第 {body_revision} 版</p>"));
                if object_id == FIRST_NOTE {
                    if let Some(html) = self.first_html {
                        detail["content"] = json!(html);
                    }
                    detail["attachment"] = self.pdf_attachments();
                    if let Some(png) = &self.inline_png {
                        detail["content"] = json!("<p>正文</p><p><img ref='picture'></p>");
                        detail["attachment"] = json!([{
                            "file_id": PNG_FILE_ID, "ref": "picture", "name": "截图.png",
                            "size": png.len(), "type": "image/png"
                        }]);
                    }
                }
                Response::success(detail)
            }
            (NOTE, "download") => {
                self.attachment_reads += 1;
                assert_eq!(request.field("object_id"), r#""first-note""#);
                assert_eq!(request.field("ver"), self.first_revision.unwrap_or(1).to_string());
                let file_id: String = serde_json::from_str(request.field("file_id"))
                    .expect("下载使用 JSON 格式的文件 ID");
                if file_id == PNG_FILE_ID {
                    return Response::bytes(
                        "image/png",
                        self.inline_png.clone().expect("只能下载已列出的合成图片"),
                    );
                }
                let bytes = match file_id.as_str() {
                    PDF_FILE_ID if self.replace_pdf_at_same_id => OTHER_PDF,
                    PDF_FILE_ID => PDF,
                    OTHER_PDF_FILE_ID if self.include_same_named_pdf => OTHER_PDF,
                    _ => panic!("意外的文件 ID {file_id}"),
                };
                if file_id == PDF_FILE_ID {
                    match self.changes_after_pdf_reads.pop_front() {
                        Some(ChangeAfterPdfRead::Rename(title)) => self.first_title = Some(title),
                        Some(ChangeAfterPdfRead::ReplaceAt { version, listed_digest }) => {
                            self.first_revision = Some(version);
                            self.replace_pdf_at_same_id = true;
                            self.listed_pdf_digest = Some(listed_digest);
                        }
                        None => {}
                    }
                }
                Response::bytes("application/pdf", bytes.to_vec())
            }
            _ => panic!("只读验收出现未列出的 DSM 操作：{api}.{method}"),
        }
    }

    fn pdf_attachments(&self) -> Value {
        let row = |file_id: &str, size: usize| {
            json!({
                "file_id": file_id, "name": PDF_NAME, "size": size, "type": "application/pdf"
            })
        };
        let mut attachments = vec![row(PDF_FILE_ID, PDF.len())];
        if self.include_same_named_pdf {
            attachments.push(row(OTHER_PDF_FILE_ID, OTHER_PDF.len()));
        }
        json!(attachments)
    }

    fn read_page(&mut self, call: &Value) -> Value {
        let api = call["api"].as_str().expect("复合请求 API");
        let method = call["method"].as_str().expect("复合请求方法");
        if (api, method) == (NOTE, "list") {
            self.note_list_pages += 1;
        }
        let payload = match (api, method) {
            (APP_INFO, "get") => json!({}),
            (NOTEBOOK, "list") => {
                let mut notebooks = Vec::new();
                if self.first_notebook_listing != FirstNotebookListing::Unavailable {
                    notebooks.push(
                        json!({"object_id": FIRST_NOTEBOOK, "title": "同名笔记本", "perm": if self.writable {"rw"} else {"ro"}}),
                    );
                }
                notebooks.extend([
                    json!({"object_id": "b-second", "title": "同名笔记本", "perm": "ro"}),
                    json!({"object_id": THIRD_NOTEBOOK, "title": "未选择", "perm": "ro"}),
                ]);
                json!({"total": notebooks.len(), "notebooks": notebooks})
            }
            (NOTE, "list") if self.repeat_next_note_page => {
                let offset = call["offset"].as_u64().expect("笔记分页带有偏移量");
                if offset > 0 {
                    self.repeat_next_note_page = false;
                }
                json!({"total": 3, "notes": [self.note_row(FIRST_NOTE)]})
            }
            (NOTE, "list") => {
                let mut notes = Vec::new();
                if matches!(
                    self.first_notebook_listing,
                    FirstNotebookListing::Visible
                        | FirstNotebookListing::Encrypted
                        | FirstNotebookListing::Recycled { listed: true }
                ) {
                    let mut first = self.note_row(FIRST_NOTE);
                    if self.include_attachment_manifest_in_list {
                        first["attachment"] = self.pdf_attachments();
                        if let Some(digest) = self.listed_pdf_digest {
                            first["attachment"][0]["sha256"] = json!(digest);
                        }
                    }
                    notes.push(first);
                }
                notes.extend(self.created.clone());
                notes.extend([self.note_row(SECOND_NOTE), self.note_row(THIRD_NOTE)]);
                json!({"total": notes.len(), "notes": notes})
            }
            _ => panic!("只读验收出现未列出的复合操作：{api}.{method}"),
        };
        json!({"api": api, "success": true, "data": payload})
    }

    fn note_row(&self, object_id: &str) -> Value {
        let encrypted = object_id == FIRST_NOTE
            && self.first_notebook_listing == FirstNotebookListing::Encrypted;
        let recycled = object_id == FIRST_NOTE
            && matches!(self.first_notebook_listing, FirstNotebookListing::Recycled { .. });
        let (mut notebook_id, version) = match object_id {
            FIRST_NOTE => (FIRST_NOTEBOOK, self.first_revision.unwrap_or(1)),
            SECOND_NOTE if self.second_note_moved => {
                (THIRD_NOTEBOOK, self.second_revision.unwrap_or(1))
            }
            SECOND_NOTE => ("b-second", self.second_revision.unwrap_or(1)),
            THIRD_NOTE => (THIRD_NOTEBOOK, self.third_revision.unwrap_or(1)),
            _ => panic!("非法笔记 ID：{object_id}"),
        };
        if recycled {
            notebook_id = RECYCLE_PARENT;
        }
        let title = self.first_title.filter(|_| object_id == FIRST_NOTE).unwrap_or("周会");
        json!({"object_id": object_id, "parent_id": notebook_id, "title": title,
             "ver": version, "encrypt": encrypted, "recycle": recycled})
    }
}

struct DesktopSetup {
    runtime: SyncRuntime,
    settings: NotoraSettingsView,
    product: NotoraProduct,
    action_timeout: Duration,
    workspace: Workspace,
}

fn truncated_json_response() -> Response {
    Response::bytes("application/json", Vec::new()).declared_length(1)
}

impl DesktopSetup {
    fn open(workspace: &Workspace, profile: &Path, replay_client: Option<Client>) -> Self {
        Self::open_with_credentials(
            workspace,
            profile,
            replay_client,
            Some(ReplayCredentialVault::default()),
        )
    }

    fn open_with_credentials(
        workspace: &Workspace,
        profile: &Path,
        replay_client: Option<Client>,
        vault: Option<ReplayCredentialVault>,
    ) -> Self {
        let mut settings = NotoraSettingsView::new(SettingsOverlayInput::default());
        settings.focus_sync_category();
        let action_timeout =
            if vault.is_some() { ACTION_TIMEOUT } else { NATIVE_CREDENTIAL_ACTION_TIMEOUT };
        let mut setup = Self {
            runtime: SyncRuntime::default(),
            settings,
            product: NotoraProduct::new(),
            action_timeout,
            workspace: workspace.clone(),
        };
        if let Some(client) = replay_client {
            setup.runtime.set_replay_client(client);
        }
        if let Some(vault) = vault {
            setup.runtime.set_replay_credential_vault(vault);
        }
        setup.switch_workspace(workspace, profile, 1);
        setup
    }

    fn switch_workspace(&mut self, workspace: &Workspace, profile: &Path, generation: u64) {
        self.workspace = workspace.clone();
        self.runtime.set_workspace(
            Some(ActiveWorkspace { descriptor: workspace.descriptor(), generation }),
            self.product.event_sender(),
            profile,
        );
        self.await_snapshot();
    }

    fn control(&mut self, action: ControlAction) {
        match self.settings.sync_control(action).expect("表单接受操作") {
            SettingsOverlayAction::ViewChanged => {}
            SettingsOverlayAction::NoteStation(action) => {
                self.runtime.send(action);
                self.await_snapshot();
            }
            unexpected => panic!("非同步表单动作：{unexpected:?}"),
        }
    }

    fn await_snapshot(&mut self) {
        let deadline = Instant::now() + self.action_timeout;
        loop {
            self.runtime.drain(Instant::now());
            if !self.runtime.view().busy {
                break;
            }
            assert!(Instant::now() < deadline, "后台操作超时：{:?}", self.runtime.view());
            std::thread::sleep(Duration::from_millis(5));
        }
        self.settings.set_input(SettingsOverlayInput {
            sync: self.runtime.view().clone(),
            ..SettingsOverlayInput::default()
        });
    }

    fn input(&mut self, id: WidgetId, value: TextPayload) {
        self.control(ControlAction::TextEdited { id, value });
    }

    fn click(&mut self, id: WidgetId) {
        self.control(ControlAction::Activated { id });
    }

    fn request_review(&mut self, action: SyncAction) {
        self.settings.track_review(&action);
        self.runtime.send(action);
    }

    fn overview_labels(&mut self) -> Vec<String> {
        self.settings.set_center_target(Some(SyncCenterTarget::Workspace));
        self.settings.reset_center_page();
        super::tests::painted_sync_form_labels(&mut self.settings)
    }

    fn records_labels(&mut self) -> Vec<String> {
        self.settings.set_center_target(Some(SyncCenterTarget::Workspace));
        self.click(center::RECORDS_ID);
        super::tests::painted_sync_form_labels(&mut self.settings)
    }

    fn outbox_labels(&mut self) -> Vec<String> {
        self.settings.set_center_target(Some(SyncCenterTarget::Workspace));
        self.click(center::OUTBOX_ID);
        super::tests::painted_sync_form_labels(&mut self.settings)
    }

    fn current_note_labels(&mut self) -> Vec<String> {
        self.settings.set_center_target(Some(SyncCenterTarget::CurrentNote));
        super::tests::painted_sync_form_labels(&mut self.settings)
    }

    fn click_legacy_action(&mut self, matches_action: impl Fn(&SyncAction) -> bool) {
        self.overview_labels();
        let id = self
            .settings
            .sync_draft
            .legacy_actions
            .iter()
            .find_map(|(id, action)| matches_action(action).then_some(*id))
            .expect("当前预览提供所需的旧版接管动作");
        self.click(id);
    }

    fn retry_outbox_note(&mut self, selected: &str) {
        self.settings.sync_draft.result_actions.clear();
        self.settings.outbox_section(self.runtime.view().outbox.clone()).expect("显示待发送队列");
        let retry = self
            .settings
            .sync_draft
            .result_actions
            .iter()
            .find_map(|(id, action)| {
                matches!(action, SyncAction::Retry(object_id) if object_id == selected)
                    .then_some(*id)
            })
            .expect("待确认的提交应提供单项回读入口");
        self.click(retry);
    }

    fn connect_and_preview_mappings(&mut self, server: String) {
        assert!(self.runtime.view().server.is_empty());
        self.connect(&server, ACCOUNT, PASSWORD);
        let challenged = self.runtime.view();
        assert_eq!(challenged.phase, SyncPhase::WaitingOtp, "{}", challenged.message);
        assert!(!self.runtime.view().connected);
        let labels = super::tests::painted_sync_form_labels(&mut self.settings);
        assert!(labels.iter().any(|label| label == "验证码"));

        self.verify_code(OTP);
        self.preview_test_mappings();
    }

    fn connect(&mut self, server: &str, account: &str, password: &str) {
        self.input(SERVER_ID, TextPayload::Plain(server.into()));
        self.input(ACCOUNT_ID, TextPayload::Plain(account.into()));
        self.input(PASSWORD_ID, TextPayload::Sensitive(SensitiveText::new(password.into())));
        self.click(CONNECT_ID);
    }

    fn verify_code(&mut self, code: &str) {
        self.input(OTP_ID, TextPayload::Sensitive(SensitiveText::new(code.into())));
        self.click(CONNECT_ID);
    }

    fn preview_test_mappings(&mut self) {
        let connected = self.runtime.view();
        assert!(connected.connected, "{}", connected.message);
        assert_eq!(connected.notebooks.len(), 3);
        for (notebook_id, directory) in [(FIRST_NOTEBOOK, "本地一"), ("b-second", "本地二")] {
            self.save_legacy_mapping(notebook_id, directory);
        }
        self.control(ControlAction::Toggled { id: AUTOMATIC_ID, checked: false });
        self.click(PREVIEW_ID);
        assert_eq!(self.runtime.view().preview, Some(2));
        assert!(self.runtime.view().baselines.is_empty());
    }

    fn save_legacy_mapping(&mut self, notebook_id: &str, directory: impl AsRef<Path>) {
        save_legacy_mapping(&self.workspace, notebook_id, directory.as_ref());
        self.runtime.send(SyncAction::OpenCenter);
        self.await_snapshot();
    }

    fn baseline(&self, object_id: &str) -> &Baseline {
        self.runtime
            .view()
            .baselines
            .iter()
            .find(|base| base.object_id == object_id)
            .expect("此笔记已建立同步基线")
    }

    fn item_state(&self, object_id: &str) -> &ItemState {
        &self
            .runtime
            .view()
            .items
            .iter()
            .find(|item| item.object_id == object_id)
            .expect("条目有同步结果")
            .state
    }
}

fn save_legacy_mapping(workspace: &Workspace, notebook_id: &str, directory: &Path) {
    assert!(!directory.as_os_str().is_empty(), "旧版映射必须指定子目录");
    let source = confirmed_source(workspace);
    let store = Store::open(workspace).expect("打开工作区的同步库");
    store
        .save_mapping(
            &source,
            &Mapping { notebook_id: notebook_id.into(), directory: directory.to_owned() },
        )
        .expect("模拟旧版留下的目录映射");
}

fn confirmed_source(workspace: &Workspace) -> Source {
    Store::open(workspace)
        .expect("读取同步配置")
        .active_source()
        .expect("读取当前来源")
        .expect("已确认同步来源")
}

#[test]
fn desktop_first_pull_recovers_after_a_disconnect_before_reading_the_note_list() {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let notebook_directory = tempfile::tempdir_in(directory.path()).expect("创建独立笔记目录");
    let device_profile = tempfile::tempdir_in(directory.path()).expect("创建独立设备配置目录");
    let (mut desktop, _fixture, replay) =
        setup_before_first_pull(notebook_directory.path(), device_profile.path());
    desktop.control(ControlAction::Toggled { id: AUTOMATIC_ID, checked: true });
    assert!(!desktop.runtime.view().mappings_reviewed);
    assert!(desktop.runtime.deadline().is_none());
    {
        let mut server = replay.lock().expect("首次拉取的笔记清单断线");
        server.disconnect_on_next_note_list = true;
        server.requests_for_notes.clear();
    }
    desktop.click(PULL_ID);

    let workspace =
        Workspace::open_or_initialize(notebook_directory.path()).expect("重开测试工作区");
    let source = confirmed_source(&workspace);
    let store = Store::open(&workspace).expect("查看已确认映射");
    assert!(store.mappings_reviewed(&source).expect("读取已落盘的映射确认"));
    assert_eq!(desktop.runtime.view().phase, SyncPhase::WaitingNetwork);
    assert!(desktop.runtime.view().mappings_reviewed, "断线时界面也应保留已确认的映射");
    assert!(desktop.runtime.view().write_review_required, "断线时尚未完成设备只读核对");
    assert!(desktop.runtime.view().baselines.is_empty());
    assert!(desktop.runtime.view().last_success.is_none());

    let retry = desktop.runtime.deadline().expect("已确认的首次拉取已安排自动恢复");
    desktop.runtime.tick(retry - Duration::from_millis(1));
    assert!(!desktop.runtime.view().busy);
    assert!(replay.lock().expect("退避期内没有详情请求").requests_for_notes.is_empty());
    desktop.runtime.tick(retry);
    desktop.await_snapshot();

    assert_eq!(desktop.runtime.view().phase, SyncPhase::Idle);
    assert_eq!(desktop.runtime.view().baselines.len(), 2);
    assert_eq!(desktop.baseline(FIRST_NOTE).version, "1");
    assert_eq!(desktop.baseline(SECOND_NOTE).version, "1");
    assert!(!desktop.runtime.view().write_review_required, "首次完整拉取后才完成设备核对");
    assert!(desktop.runtime.view().last_success.is_some());
    let remote = replay.lock().expect("核对首次导入的远端范围");
    assert_eq!(
        remote.requests_for_notes.iter().map(String::as_str).collect::<HashSet<_>>(),
        [FIRST_NOTE, SECOND_NOTE].into()
    );
}

#[test]
fn a_second_window_waits_and_resumes_its_selected_note_after_the_first_pull() {
    check_retry_while_another_window_is_pulling(WaitingRetry::Resume);
}

#[test]
fn pausing_a_second_window_cancels_its_waiting_retry() {
    check_retry_while_another_window_is_pulling(WaitingRetry::Pause);
}

#[test]
fn disconnecting_a_waiting_window_cancels_the_retry_and_clears_the_connection() {
    check_retry_while_another_window_is_pulling(WaitingRetry::Disconnect);
}

enum WaitingRetry {
    Resume,
    Pause,
    Disconnect,
}

fn check_retry_while_another_window_is_pulling(behavior: WaitingRetry) {
    let directory = tempfile::tempdir().expect("创建测试目录");
    let library = tempfile::tempdir_in(directory.path()).expect("创建共享工作区");
    let profile = directory.path().join("profile");
    let (mut first, dsm, replay) = setup_before_first_pull(library.path(), &profile);
    first.click(PULL_ID);
    {
        let mut server = replay.lock().expect("保留首窗口的独立登录会话");
        server.concurrent_session_token = Some(server.token());
    }
    let workspace = Workspace::open_or_initialize(library.path()).expect("打开同一工作区");
    let client = Client::from_loopback_test_root(&dsm.url(), dsm.root_der()).expect("信任回环证书");
    let vault = ReplayCredentialVault::default();
    let mut second = DesktopSetup::open_with_credentials(
        &workspace,
        &profile,
        Some(client),
        Some(vault.clone()),
    );
    second.control(ControlAction::Toggled { id: REMEMBER_ID, checked: true });
    second.connect(&dsm.url(), ACCOUNT, PASSWORD);
    second.verify_code(OTP);
    let source = confirmed_source(&workspace);
    assert!(vault.contains(&source));
    let preserved = workspace.root().join(&second.baseline(SECOND_NOTE).relative_path);
    let original = std::fs::read(&preserved).expect("记录断开前的本地正文");

    let (requested, request_arrived) = mpsc::channel();
    let (release, wait_for_release) = mpsc::channel();
    {
        let mut server = replay.lock().expect("两篇笔记都有新版");
        server.first_revision = Some(2);
        server.second_revision = Some(2);
        server.requests_for_notes.clear();
        server.blocked_note_detail =
            Some(BlockedNoteDetail { object_id: FIRST_NOTE, requested, release: wait_for_release });
    }
    first.runtime.send(SyncAction::Retry(FIRST_NOTE.into()));
    request_arrived.recv_timeout(ACTION_TIMEOUT).expect("第一窗口正在等远端详情");
    second.runtime.send(SyncAction::Retry(SECOND_NOTE.into()));
    await_workspace_lease(&mut second);
    match behavior {
        WaitingRetry::Resume => {}
        WaitingRetry::Pause => {
            second.click(PAUSE_ID);
            assert_eq!(second.runtime.view().phase, SyncPhase::Paused);
        }
        WaitingRetry::Disconnect => {
            second.runtime.send(SyncAction::Disconnect);
            assert!(second.runtime.view().message.contains("正在断开"));
        }
    }

    release.send(()).expect("允许第一窗口完成并释放租约");
    first.await_snapshot();
    second.await_snapshot();
    assert_eq!(first.baseline(FIRST_NOTE).version, "2");
    let requests = &replay.lock().expect("两轮只读取各自所选的对象").requests_for_notes;
    // The first note is read again during verification of its downloaded attachment.
    match behavior {
        WaitingRetry::Resume => {
            assert_eq!(second.baseline(FIRST_NOTE).version, "2");
            assert_eq!(second.baseline(SECOND_NOTE).version, "2");
            assert_eq!(requests, &[FIRST_NOTE, FIRST_NOTE, SECOND_NOTE]);
        }
        WaitingRetry::Pause => {
            assert_eq!(second.baseline(SECOND_NOTE).version, "1");
            assert_eq!(requests, &[FIRST_NOTE, FIRST_NOTE]);
        }
        WaitingRetry::Disconnect => {
            assert!(!second.runtime.view().connected && second.runtime.view().server.is_empty());
            assert_eq!(second.runtime.deadline(), None);
            assert!(!vault.contains(&source), "仅清除已断开的凭据");
            let store = Store::open(&workspace).expect("重开同步库");
            assert_eq!(store.active_source().expect("读取活动连接"), None);
            assert_eq!(std::fs::read(preserved).expect("读取断开后的原笔记"), original);
            assert_eq!(requests, &[FIRST_NOTE, FIRST_NOTE]);
        }
    }
}

fn await_workspace_lease(desktop: &mut DesktopSetup) {
    let deadline = Instant::now() + ACTION_TIMEOUT;
    loop {
        desktop.runtime.drain(Instant::now());
        let view = desktop.runtime.view();
        assert!(view.busy, "等待另一个窗口期间必须保留原重试：{}", view.message);
        if view.short_status().is_some_and(|status| status.contains("等待其他窗口")) {
            break;
        }
        assert!(Instant::now() < deadline, "未显示等待同步状态");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn desktop_recovers_an_acknowledged_create_during_a_new_devices_first_read_only_pull() {
    let replay = Mutex::new(DsmReplay::default());
    let dsm =
        MockDsm::start_https(move |request| replay.lock().expect("读取回环请求").respond(request));
    let client = Client::from_loopback_test_root(&dsm.url(), dsm.root_der()).expect("信任回环证书");
    let root = tempfile::tempdir().expect("创建本地工作区");
    let library = tempfile::tempdir_in(root.path()).expect("创建笔记目录");
    let workspace = Workspace::open_or_initialize(library.path()).expect("打开测试工作区");
    let mut desktop =
        DesktopSetup::open(&workspace, &root.path().join("new-profile"), Some(client));
    desktop.connect_and_preview_mappings(dsm.url());
    assert!(desktop.runtime.view().write_review_required);

    let (note_id, path) = record_create_receipt(&workspace, "本地二", SECOND_NOTE);
    desktop.click(PULL_ID);
    assert_eq!(desktop.baseline(SECOND_NOTE).note_id, note_id);
    assert_eq!(std::fs::read_to_string(path).expect("本机正文仍可读"), "周会正文第 1 版\n");
    let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
        .expect("读取本地目录");
    assert_eq!(catalog.active_notes().expect("读取本机身份").len(), 2);
}

#[test]
fn create_receipt_waits_for_the_original_mapping_directory_before_retry() {
    use crate::settings_overlay::CurrentSyncNote;

    let root = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _dsm, replay) =
        setup_before_first_pull(root.path(), &root.path().join("profile"));
    let workspace = Workspace::open_or_initialize(root.path()).expect("打开测试工作区");
    let original_directory = "本地二";
    let (note_id, path) = record_create_receipt(&workspace, original_directory, SECOND_NOTE);
    let move_mapping = |desktop: &mut DesktopSetup, directory: &str| {
        desktop.save_legacy_mapping("b-second", directory);
        desktop.click(PREVIEW_ID);
    };
    move_mapping(&mut desktop, "新版目录");
    replay.lock().expect("开始跟踪不同目录下的拉取").requests_for_notes.clear();
    desktop.click(PULL_ID);

    assert_eq!(desktop.item_state(SECOND_NOTE), &ItemState::Deferred);
    assert!(desktop.runtime.view().baselines.iter().all(|base| base.object_id != SECOND_NOTE));
    assert!(
        replay.lock().expect("核对拉取范围").requests_for_notes.iter().all(|id| id != SECOND_NOTE)
    );
    let OutboxView::Ready(rows) = &desktop.runtime.view().outbox else {
        panic!("队列应可读取");
    };
    let [row] = rows.as_slice() else { panic!("新建回执应继续显示") };
    assert_eq!(row.note_id, note_id);
    assert!(row.state.readback_object_id().is_none(), "异目录时不可从队列发起回读");
    let labels = desktop.records_labels();
    assert!(labels.iter().any(|label| label.contains("恢复原映射目录后可回读")));
    assert!(
        !desktop.settings.sync_draft.result_actions.values().any(|action| {
            matches!(action, SyncAction::Retry(object_id) if object_id == SECOND_NOTE)
        }),
        "同步结果也不能重试尚未恢复映射的回执"
    );

    let current_note_labels = |desktop: &mut DesktopSetup| {
        desktop.settings.set_input(SettingsOverlayInput {
            sync: desktop.runtime.view().clone(),
            current_sync_note: Some(CurrentSyncNote { note_id, saved_locally_modified: false }),
            ..SettingsOverlayInput::default()
        });
        desktop.current_note_labels()
    };
    let labels = current_note_labels(&mut desktop);
    for expected in ["当前笔记", "目标笔记本", "写回状态", "已收到新建回执，恢复原映射目录后可回读"]
    {
        assert!(labels.iter().any(|label| label == expected), "新建详情缺少「{expected}」");
    }
    assert!(!labels.iter().any(|label| label == "已确认远端版本"));
    let mapped_elsewhere = desktop.runtime.view().clone();
    assert!(
        current_note_readback_control(&mut desktop.settings, &mapped_elsewhere, SECOND_NOTE)
            .is_none()
    );

    move_mapping(&mut desktop, original_directory);
    replay.lock().expect("仅跟踪恢复后的回读").requests_for_notes.clear();
    current_note_labels(&mut desktop);
    let recovered = desktop.runtime.view().clone();
    let unavailable = SyncView { visible_notebooks: Some(Arc::default()), ..recovered.clone() };
    assert!(
        current_note_readback_control(&mut desktop.settings, &unavailable, SECOND_NOTE).is_none()
    );
    let offline = SyncView { connected: false, ..recovered.clone() };
    assert!(current_note_readback_control(&mut desktop.settings, &offline, SECOND_NOTE).is_none());
    let readback = current_note_readback_control(&mut desktop.settings, &recovered, SECOND_NOTE)
        .expect("当前笔记详情可回读可信回执");
    desktop.click(readback);

    assert_eq!(desktop.baseline(SECOND_NOTE).note_id, note_id);
    assert_eq!(std::fs::read_to_string(path).expect("本机原笔记可读"), "周会正文第 1 版\n");
    assert!(matches!(&desktop.runtime.view().outbox, OutboxView::Ready(rows) if rows.is_empty()));
    let labels = current_note_labels(&mut desktop);
    assert!(labels.iter().any(|label| label == "已确认远端版本"));
    assert!(!labels.iter().any(|label| label == "写回状态"));
    let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
        .expect("读取本机目录");
    assert_eq!(catalog.active_notes().expect("没有重复导入").len(), 2);
    let remote = replay.lock().expect("核对回读范围");
    assert!(!remote.requests_for_notes.is_empty());
    assert!(remote.requests_for_notes.iter().all(|id| id == SECOND_NOTE));
}

fn current_note_readback_control(
    settings: &mut NotoraSettingsView,
    snapshot: &SyncView,
    object_id: &str,
) -> Option<WidgetId> {
    settings.sync_draft.result_actions.clear();
    settings.current_sync_note_section(snapshot).expect("当前笔记详情可见");
    settings.sync_draft.result_actions.iter().find_map(|(id, action)| {
        matches!(action, SyncAction::Retry(selected) if selected == object_id).then_some(*id)
    })
}

#[test]
fn desktop_retry_recovers_only_the_selected_create_receipt() {
    let replay = Arc::new(Mutex::new(DsmReplay::default()));
    let observed = Arc::clone(&replay);
    let dsm = MockDsm::start_https(move |request| {
        observed.lock().expect("读取回环请求").respond(request)
    });
    let client = Client::from_loopback_test_root(&dsm.url(), dsm.root_der()).expect("信任回环证书");
    let root = tempfile::tempdir().expect("创建测试目录");
    let library = tempfile::tempdir_in(root.path()).expect("创建笔记目录");
    let workspace = Workspace::open_or_initialize(library.path()).expect("打开测试工作区");
    let mut desktop =
        DesktopSetup::open(&workspace, &root.path().join("new-profile"), Some(client));
    desktop.connect_and_preview_mappings(dsm.url());
    desktop.save_legacy_mapping(THIRD_NOTEBOOK, "本地三");
    desktop.click(PREVIEW_ID);
    record_create_receipt(&workspace, "本地二", SECOND_NOTE);
    let (selected_note, _) = record_create_receipt(&workspace, "本地三", THIRD_NOTE);
    replay.lock().expect("安排首次回读失败").deny_next_details.extend([SECOND_NOTE, THIRD_NOTE]);
    desktop.click(PULL_ID);
    assert_eq!(desktop.item_state(SECOND_NOTE), &ItemState::Deferred);
    assert_eq!(desktop.item_state(THIRD_NOTE), &ItemState::Deferred);
    let previous_full_success = desktop.runtime.view().last_success;
    {
        let mut remote = replay.lock().expect("准备单条回读");
        remote.deny_next_details.clear();
        remote.requests_for_notes.clear();
    }

    desktop.retry_outbox_note(THIRD_NOTE);

    assert_eq!(desktop.baseline(THIRD_NOTE).note_id, selected_note);
    assert_eq!(desktop.item_state(SECOND_NOTE), &ItemState::Deferred);
    assert_eq!(desktop.runtime.view().last_success, previous_full_success);
    let remote = replay.lock().expect("读取单条回读请求");
    assert!(!remote.requests_for_notes.is_empty());
    assert!(remote.requests_for_notes.iter().all(|id| id == THIRD_NOTE));
}

fn record_create_receipt(
    workspace: &Workspace,
    directory: &str,
    remote_object: &str,
) -> (notora_core::NoteId, PathBuf) {
    use notora_core::scan::scan_workspace;
    use notora_sync::outbox::{ExpectedReadBack, Outbox, RemoteDisposition, RemoteRevision};
    use notora_sync::writeback_review::{enqueue_selection, preview};

    let store = Store::open(workspace).expect("读取同步库");
    let source = confirmed_source(workspace);
    let mapping = store
        .mappings(&source)
        .expect("读取映射")
        .into_iter()
        .find(|mapping| mapping.directory == Path::new(directory))
        .expect("选定合成笔记的映射");
    let mapped = workspace.root().join(&mapping.directory);
    std::fs::create_dir_all(&mapped).expect("创建映射目录");
    let relative_path = mapping.directory.join("周会.md");
    let path = workspace.root().join(&relative_path);
    std::fs::write(&path, "周会正文第 1 版\n").expect("写入已审批的本地笔记");
    let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
        .expect("读取本地目录");
    scan_workspace(workspace, &catalog).expect("索引已保存笔记");
    let note_id = catalog
        .active_notes()
        .expect("读取本地身份")
        .into_iter()
        .find(|note| note.relative_path == relative_path)
        .expect("合成笔记已入索引")
        .note_id;
    store.set_writeback_enabled(&source, &mapping, true).expect("登记旧设备的历史批准");
    let review = preview(&store, &catalog, &source, &mapping.notebook_id).expect("核对已保存内容");
    enqueue_selection(&store, &catalog, &source, &review, &[note_id])
        .expect("记录旧设备批准的笔记");
    let queue = Outbox::open(&store).expect("打开队列");
    let operation = queue.claim(&source).expect("读取旧提交").expect("新建操作已排队");
    queue
        .begin_acknowledged_create(
            &source,
            operation.id,
            ExpectedReadBack {
                notebook_id: mapping.notebook_id.clone(),
                title: "周会".into(),
                body_digest: store
                    .put_object("<p>周会正文第 1 版</p>".as_bytes())
                    .expect("计算原提交正文摘要"),
                attachments: Vec::new(),
                disposition: RemoteDisposition::Active,
            },
        )
        .expect("持久化已发送意图");
    queue
        .submission_response(
            &source,
            operation.id,
            RemoteRevision {
                notebook_id: mapping.notebook_id.clone(),
                object_id: remote_object.into(),
                version: "1".into(),
            },
        )
        .expect("持久化旧设备收到的可信回执");

    (note_id, path)
}

#[test]
fn desktop_explains_when_a_queued_edit_cannot_be_written_by_this_deployment() {
    use crate::settings_overlay::CurrentSyncNote;
    use notora_sync::write_dispatch::LocalPendingReason;
    use notora_sync::writeback_review::{enqueue_selection, preview};

    let replay = Mutex::new(DsmReplay::default());
    let dsm =
        MockDsm::start_https(move |request| replay.lock().expect("读取回环请求").respond(request));
    let client = Client::from_loopback_test_root(&dsm.url(), dsm.root_der()).expect("信任回环证书");
    let root = tempfile::tempdir().expect("创建测试目录");
    let library = tempfile::tempdir_in(root.path()).expect("创建笔记目录");
    let workspace = Workspace::open_or_initialize(library.path()).expect("打开测试工作区");
    let mut desktop = DesktopSetup::open(&workspace, &root.path().join("profile"), Some(client));
    desktop.connect_and_preview_mappings(dsm.url());
    desktop.click(PULL_ID);
    let baseline = desktop.baseline(SECOND_NOTE).clone();
    let store = Store::open(&workspace).expect("打开同步库");
    let source = confirmed_source(&workspace);
    let mapping = store
        .mappings(&source)
        .expect("读取映射")
        .into_iter()
        .find(|mapping| mapping.notebook_id == baseline.notebook_id)
        .expect("查找原映射");
    store.set_writeback_enabled(&source, &mapping, true).expect("模拟旧设备保存的写入偏好");
    std::fs::write(workspace.root().join(&baseline.relative_path), LOCAL_TEXT)
        .expect("保存原笔记的新正文");
    let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
        .expect("读取本机笔记目录");
    let review = preview(&store, &catalog, &source, &mapping.notebook_id).expect("预览本地编辑");
    let queued = enqueue_selection(&store, &catalog, &source, &review, &[baseline.note_id])
        .expect("将旧偏好允许的编辑入队");
    assert!(queued[0].operation.is_ok());

    desktop.click(PULL_ID);
    assert_eq!(desktop.item_state(SECOND_NOTE), &ItemState::LocalOnly);
    let labels = desktop.outbox_labels();
    let reason = LocalPendingReason::EditCapability.to_string();
    assert!(labels.iter().any(|label| label.contains(&reason)), "编辑记录必须显示自身的写入限制");
    desktop.settings.set_input(SettingsOverlayInput {
        sync: desktop.runtime.view().clone(),
        current_sync_note: Some(CurrentSyncNote {
            note_id: baseline.note_id,
            saved_locally_modified: true,
        }),
        ..SettingsOverlayInput::default()
    });
    let labels = desktop.current_note_labels();
    assert!(labels.iter().any(|label| label == "写回状态"));
    assert!(labels.iter().any(|label| label == &reason), "当前笔记详情也应显示实际的写入限制");

    desktop.request_review(SyncAction::PreviewLocalChanges(mapping.notebook_id.clone()));
    desktop.await_snapshot();
    assert_reviewed_copy_permission(&mut desktop, &mapping, &source, baseline.note_id);
}

#[test]
fn a_first_copy_with_an_archived_attachment_requires_multipart_creation_in_the_preview() {
    let root = tempfile::tempdir().expect("创建测试目录");
    let (mut desktop, _dsm, _) = setup_for_reauthentication(root.path());
    let baseline = desktop.baseline(FIRST_NOTE).clone();
    assert!(!baseline.resources.is_empty(), "原笔记含独立 PDF");
    let path = root.path().join(&baseline.relative_path);
    std::fs::write(&path, LOCAL_TEXT).expect("保存不包含附件链接的正文修改");
    desktop.request_review(SyncAction::PreviewLocalChanges(baseline.notebook_id.clone()));
    desktop.await_snapshot();

    let workspace = Workspace::open_or_initialize(root.path()).expect("打开笔记工作区");
    let source = confirmed_source(&workspace);
    let review = desktop.runtime.view().local_changes.as_ref().expect("读取本地变更预览");
    let mapping = review.mapping().clone();
    let mut qualified = preview_with_create_permission(desktop.runtime.view(), &mapping, &source);
    let copy_is_offered = |desktop: &mut DesktopSetup, sync: SyncView| {
        desktop
            .settings
            .set_input(SettingsOverlayInput { sync, ..SettingsOverlayInput::default() });
        super::tests::painted_sync_form_labels(&mut desktop.settings)
    };
    let enabled = |desktop: &DesktopSetup| {
        desktop.settings.sync_draft.result_actions.values().any(|action| {
            matches!(action, SyncAction::QueueReviewedCopy { note_id, .. } if *note_id == baseline.note_id)
        })
    };
    let labels = copy_is_offered(&mut desktop, qualified.clone());
    assert!(!enabled(&desktop), "只有纯正文资格时不可提交会携带独立 PDF 的副本");
    assert!(labels.iter().any(|label| label.contains("尚未通过带附件的新建验证")));

    Arc::make_mut(&mut qualified.mapping_writeback)[0].can_create_with_attachments = true;
    copy_is_offered(&mut desktop, qualified);
    assert!(enabled(&desktop), "带附件资格恢复后可以批准同一副本");
    assert_eq!(std::fs::read_to_string(path).expect("读取原笔记"), LOCAL_TEXT);
}

#[test]
fn the_sync_center_lists_an_expired_copy_approval_under_its_own_note() {
    use notora_sync::send_engine::AttachmentCapability;
    use notora_sync::writeback_review::{enqueue_reviewed_copy, preview};

    let directory = tempfile::tempdir().expect("创建本机验收目录");
    let library = tempfile::tempdir_in(directory.path()).expect("创建笔记工作区");
    let profile = tempfile::tempdir_in(directory.path()).expect("创建设备配置");
    let (mut desktop, _dsm, _) = setup_before_first_pull(library.path(), profile.path());
    desktop.click(PULL_ID);
    let baseline = desktop.baseline(SECOND_NOTE).clone();
    let workspace = Workspace::open_or_initialize(library.path()).expect("打开测试工作区");
    let store = Store::open(&workspace).expect("打开同步存储");
    let source = confirmed_source(&workspace);
    let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
        .expect("打开笔记目录");
    let path = workspace.root().join(&baseline.relative_path);
    std::fs::write(path.with_file_name("报告.pdf"), PDF).expect("保存合成原件");
    std::fs::write(&path, format!("{LOCAL_TEXT}\n\n[报告](报告.pdf)\n"))
        .expect("保存要另存副本的原笔记");
    let review = preview(&store, &catalog, &source, &baseline.notebook_id).expect("预览所选笔记");
    let mapping = review.mapping().clone();
    store.set_writeback_enabled(&source, review.mapping(), true).expect("设定原设备审批场景");
    let copy = enqueue_reviewed_copy(
        &store,
        &catalog,
        &source,
        &review,
        baseline.note_id,
        AttachmentCapability::Atomic,
    )
    .expect("保存待发送副本");
    let lease = store.acquire_writer().expect("锁定设备恢复");
    store.hold_writeback_locked(&source, &lease).expect("旧的新建审批失效");
    drop(lease);
    std::fs::write(&path, "原笔记后续编辑").expect("原笔记继续编辑");

    desktop.request_review(SyncAction::PreviewLocalChanges(baseline.notebook_id));
    desktop.await_snapshot();
    let review = desktop.runtime.view().local_changes.as_ref().expect("读取恢复后的预览");
    assert!(
        review
            .entries()
            .iter()
            .any(|entry| entry.note_id == copy.note_id && entry.is_copy_reapproval())
    );
    let labels = super::tests::painted_sync_form_labels(&mut desktop.settings);
    assert!(labels.iter().any(|label| label.contains("副本待重新审批")
        && label.contains(&copy.relative_path.display().to_string())));

    let qualified = preview_with_create_permission(desktop.runtime.view(), &mapping, &source);
    assert_copy_reapproval_capability(&mut desktop, qualified, copy.note_id);
}

fn assert_copy_reapproval_capability(
    desktop: &mut DesktopSetup,
    mut qualified: SyncView,
    note_id: NoteId,
) {
    desktop.settings.set_input(SettingsOverlayInput {
        sync: qualified.clone(),
        ..SettingsOverlayInput::default()
    });
    desktop.settings.sync_draft.selected_local_notes.insert(note_id);
    let labels = super::tests::painted_sync_form_labels(&mut desktop.settings);
    assert!(
        !desktop.settings.sync_draft.local_selection_controls.values().any(|id| *id == note_id),
        "纯正文资格不能重新批准带附件的副本"
    );
    assert!(labels.iter().any(|label| label.contains("带附件的新建尚未通过验证")));
    assert!(!desktop.settings.sync_draft.result_actions.values().any(|action| {
        matches!(action, SyncAction::QueueLocalChanges { selected, .. } if selected.contains(&note_id))
    }));

    Arc::make_mut(&mut qualified.mapping_writeback)[0].can_create_with_attachments = true;
    desktop
        .settings
        .set_input(SettingsOverlayInput { sync: qualified, ..SettingsOverlayInput::default() });
    super::tests::painted_sync_form_labels(&mut desktop.settings);
    assert!(
        desktop.settings.sync_draft.local_selection_controls.values().any(|id| *id == note_id),
        "带附件新建资格恢复后，可选择并重新审批同一副本"
    );
}

fn assert_reviewed_copy_permission(
    desktop: &mut DesktopSetup,
    mapping: &Mapping,
    source: &Source,
    note_id: notora_core::NoteId,
) {
    let labels = super::tests::painted_sync_form_labels(&mut desktop.settings);
    assert!(!labels.iter().any(|label| label == "另存为 NAS 新笔记"));
    let qualified = preview_with_create_permission(desktop.runtime.view(), mapping, source);
    assert!(qualified.can_queue_copy(mapping));
    desktop
        .settings
        .set_input(SettingsOverlayInput { sync: qualified, ..SettingsOverlayInput::default() });
    let control = local_review_control(
        desktop,
        |action| matches!(action, SyncAction::QueueReviewedCopy { note_id: selected, .. } if *selected == note_id),
    );
    desktop.click(control);
    assert!(
        desktop.runtime.view().message.contains("当前映射无法另存"),
        "实际未验证的部署应拒绝此动作"
    );
}

fn preview_with_create_permission(view: &SyncView, mapping: &Mapping, source: &Source) -> SyncView {
    use crate::note_station::MappingWriteSetting;

    let mut qualified = view.clone();
    qualified.mappings_reviewed = true;
    qualified.write_review_required = false;
    let book = Arc::make_mut(&mut qualified.notebooks)
        .iter_mut()
        .find(|book| book.object_id == mapping.notebook_id)
        .expect("预览使用原绑定笔记本");
    book.access = notora_sync::synology::NotebookAccess::ReadWrite;
    qualified.mapping_writeback = Arc::new(vec![MappingWriteSetting {
        source_id: source.id,
        mapping: mapping.clone(),
        preference: WritebackPreference::Enabled,
        can_enable: true,
        can_create: true,
        can_create_with_attachments: false,
    }]);
    qualified
}

#[test]
fn desktop_blocks_an_unsent_edit_outside_its_current_mapping() {
    use notora_sync::outbox::{Outbox, Phase};
    use notora_sync::writeback_review::{enqueue_selection, preview};

    let root = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _dsm, _) = setup_for_reauthentication(root.path());
    let baseline = desktop.baseline(SECOND_NOTE).clone();
    let workspace = Workspace::open_or_initialize(root.path()).expect("打开测试工作区");
    let store = Store::open(&workspace).expect("打开同步库");
    let source = confirmed_source(&workspace);
    let original_mapping = store
        .mappings(&source)
        .expect("读取映射")
        .into_iter()
        .find(|mapping| mapping.notebook_id == baseline.notebook_id)
        .expect("笔记本已映射");
    store.set_writeback_enabled(&source, &original_mapping, true).expect("登记旧设备的历史批准");
    let path = workspace.root().join(&baseline.relative_path);
    std::fs::write(&path, LOCAL_TEXT).expect("保存本地编辑");
    let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
        .expect("读取本地目录");
    let review = preview(&store, &catalog, &source, &baseline.notebook_id).expect("预览本地编辑");
    assert!(
        enqueue_selection(&store, &catalog, &source, &review, &[baseline.note_id])
            .expect("登记已批准的修订")[0]
            .operation
            .is_ok()
    );
    let queue = Outbox::open(&store).expect("读取发送队列");
    let original = queue.operations(&source).expect("读取原审批");
    assert!(matches!(original.as_slice(), [operation] if operation.phase == Phase::Queued));

    let set_mapping = |desktop: &mut DesktopSetup, directory: PathBuf| {
        if directory.as_os_str().is_empty() {
            desktop.runtime.send(SyncAction::RemoveNotebook(baseline.notebook_id.clone()));
            desktop.await_snapshot();
        } else {
            desktop.save_legacy_mapping(&baseline.notebook_id, directory);
        }
    };
    let mapping_notice = "请恢复覆盖原笔记所在目录的笔记本映射";
    for directory in [PathBuf::new(), PathBuf::from("重新分配的目录")] {
        set_mapping(&mut desktop, directory);
        let labels = desktop.outbox_labels();
        assert!(labels.iter().any(|label| label.contains(mapping_notice)));
        assert_eq!(queue.operations(&source).expect("读取保留的修订"), original);
    }

    set_mapping(&mut desktop, original_mapping.directory);
    let labels = desktop.outbox_labels();
    assert!(!labels.iter().any(|label| label.contains(mapping_notice)));
    assert_eq!(queue.operations(&source).expect("读取恢复映射后的修订"), original);
    assert_eq!(desktop.baseline(SECOND_NOTE), &baseline);
    assert_eq!(std::fs::read_to_string(path).expect("读取本地编辑"), LOCAL_TEXT);
}

#[test]
fn a_confirmed_edit_remains_visible_until_its_mapping_is_restored() {
    use notora_sync::outbox::{
        Observation, Outbox, Phase, Reconciliation, RemoteRevision, SubmissionExpectation,
    };

    let root = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _dsm, replay) = setup_for_reauthentication(root.path());
    let baseline = desktop.baseline(SECOND_NOTE).clone();
    let workspace = Workspace::open_or_initialize(root.path()).expect("打开测试工作区");
    let store = Store::open(&workspace).expect("打开同步库");
    let source = confirmed_source(&workspace);
    let pending = record_unacknowledged_edit(&workspace, &store, &source, &baseline);
    let Phase::NeedsReconciliation {
        pending: Reconciliation::Submission { expected: SubmissionExpectation::Exact(content), .. },
        ..
    } = pending.phase
    else {
        panic!("夹具已持久化原提交意图");
    };
    let confirmed = Outbox::open(&store)
        .expect("读取发送队列")
        .confirm(
            &source,
            pending.id,
            Observation {
                remote: RemoteRevision {
                    object_id: SECOND_NOTE.into(),
                    notebook_id: baseline.notebook_id.clone(),
                    version: "2".into(),
                },
                content,
                attachment_names: Default::default(),
                located_by_operation: None,
            },
        )
        .expect("模拟远端确认后、本地基线更新前中断");
    assert!(matches!(confirmed.phase, Phase::Confirmed { .. }));
    let original = store
        .mappings(&source)
        .expect("读取原映射")
        .into_iter()
        .find(|mapping| mapping.notebook_id == baseline.notebook_id)
        .expect("笔记本已映射");
    let local_path = workspace.root().join(&baseline.relative_path);
    std::fs::write(&local_path, LOCAL_TEXT).expect("保存确认后的本地修改");
    replay.lock().expect("远端持有同一笔记的已确认版本").second_revision = Some(2);

    desktop.runtime.send(SyncAction::RemoveNotebook(original.notebook_id.clone()));
    desktop.await_snapshot();
    assert!(desktop.runtime.view().message.contains("先回读"));
    assert!(store.mappings(&source).expect("读取待回读映射").contains(&original));

    store.remove_mapping(&source, &original.notebook_id).expect("模拟旧版本移除映射");
    desktop.runtime.send(SyncAction::OpenCenter);
    desktop.await_snapshot();

    let OutboxView::Ready(rows) = &desktop.runtime.view().outbox else {
        panic!("队列应可读取");
    };
    let [row] = rows.as_slice() else { panic!("移除映射后应保留一条已确认的编辑") };
    assert_eq!(row.note_id, baseline.note_id);
    assert!(row.state.readback_object_id().is_none());
    let labels = desktop.outbox_labels();
    assert!(labels.iter().any(|label| label.contains("恢复原笔记本映射后可更新本地基线")));
    assert!(!labels.iter().any(|label| label == "回读此项"));

    desktop.save_legacy_mapping(&original.notebook_id, original.directory);
    desktop.click(PREVIEW_ID);
    replay.lock().expect("仅跟踪恢复后的回读").requests_for_notes.clear();
    desktop.retry_outbox_note(SECOND_NOTE);

    assert_eq!(desktop.baseline(SECOND_NOTE).note_id, baseline.note_id);
    assert_eq!(desktop.baseline(SECOND_NOTE).version, "2");
    assert_eq!(std::fs::read_to_string(local_path).expect("读取本地后继保存"), LOCAL_TEXT);
    assert!(matches!(&desktop.runtime.view().outbox, OutboxView::Ready(rows) if rows.is_empty()));
    desktop.runtime.send(SyncAction::RemoveNotebook(baseline.notebook_id.clone()));
    desktop.await_snapshot();
    assert!(
        !store
            .mappings(&source)
            .expect("读取完成回读后的映射")
            .iter()
            .any(|mapping| { mapping.notebook_id == baseline.notebook_id })
    );
    let remote = replay.lock().expect("核对仅回读所选笔记");
    assert!(!remote.requests_for_notes.is_empty());
    assert!(remote.requests_for_notes.iter().all(|id| id == SECOND_NOTE));
}

#[test]
fn desktop_retry_confirms_only_the_selected_bound_edit() {
    use notora_sync::outbox::{Outbox, Phase};

    let root = tempfile::tempdir().expect("创建测试目录");
    let profile = root.path().join("profile");
    let (mut desktop, dsm, replay) = setup_before_first_pull(root.path(), &profile);
    desktop.save_legacy_mapping(THIRD_NOTEBOOK, "本地三");
    desktop.click(PREVIEW_ID);
    desktop.click(PULL_ID);
    let unselected = desktop.baseline(SECOND_NOTE).clone();
    let selected = desktop.baseline(THIRD_NOTE).clone();
    let full_success = desktop.runtime.view().last_success;
    assert!(full_success.is_some());
    drop(desktop);

    let workspace = Workspace::open_or_initialize(root.path()).expect("打开测试工作区");
    let store = Store::open(&workspace).expect("打开同步库");
    let source = confirmed_source(&workspace);
    record_unacknowledged_edit(&workspace, &store, &source, &unselected);
    record_unacknowledged_edit(&workspace, &store, &source, &selected);
    let untouched_path = workspace.root().join(&unselected.relative_path);
    std::fs::write(&untouched_path, LOCAL_TEXT).expect("保存未选中笔记的后续本地编辑");
    let queue = Outbox::open(&store).expect("读取发送队列");
    let outbox = || queue.operations(&source).expect("读取全部提交结果");
    let untouched_operation = outbox()
        .into_iter()
        .find(|operation| operation.note_id == unselected.note_id)
        .expect("未选中的编辑待回读");
    {
        let mut remote = replay.lock().expect("模拟两个已写入、回执丢失的提交");
        remote.second_revision = Some(2);
        remote.third_revision = Some(2);
    }

    let client = Client::from_loopback_test_root(&dsm.url(), dsm.root_der()).expect("信任回环证书");
    let mut desktop = DesktopSetup::open(&workspace, &profile, Some(client));
    desktop.connect(&dsm.url(), ACCOUNT, PASSWORD);
    desktop.verify_code(OTP);
    assert!(desktop.runtime.view().connected);
    replay.lock().expect("仅核对重试请求").requests_for_notes.clear();
    desktop.retry_outbox_note(THIRD_NOTE);

    assert_eq!(desktop.baseline(THIRD_NOTE).note_id, selected.note_id);
    assert_eq!(desktop.baseline(THIRD_NOTE).version, "2");
    assert_eq!(desktop.baseline(SECOND_NOTE), &unselected);
    assert_eq!(desktop.runtime.view().last_success, full_success);
    assert_eq!(std::fs::read_to_string(untouched_path).expect("本地正文可读"), LOCAL_TEXT);
    let operations = outbox();
    assert!(operations.contains(&untouched_operation));
    assert!(operations.iter().any(|operation| {
        operation.note_id == selected.note_id && matches!(operation.phase, Phase::Confirmed { .. })
    }));
    let remote = replay.lock().expect("核对回读范围");
    assert!(!remote.requests_for_notes.is_empty());
    assert!(remote.requests_for_notes.iter().all(|id| id == THIRD_NOTE));
}

fn record_unacknowledged_edit(
    workspace: &Workspace,
    store: &Store,
    source: &Source,
    baseline: &Baseline,
) -> notora_sync::outbox::Operation {
    use notora_sync::outbox::{ExpectedReadBack, Outbox, RemoteDisposition};
    use notora_sync::writeback_review::{enqueue_selection, preview};

    let mapping = store
        .mappings(source)
        .expect("读取映射")
        .into_iter()
        .find(|mapping| mapping.notebook_id == baseline.notebook_id)
        .expect("笔记存在目录映射");
    store.set_writeback_enabled(source, &mapping, true).expect("登记旧设备的历史批准");
    std::fs::write(workspace.root().join(&baseline.relative_path), "周会正文第 2 版\n")
        .expect("写入已审批的本地修订");
    let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
        .expect("读取本地目录");
    let review = preview(store, &catalog, source, &mapping.notebook_id).expect("预览本地修订");
    let operation = *enqueue_selection(store, &catalog, source, &review, &[baseline.note_id])
        .expect("登记旧设备批准的笔记")[0]
        .operation
        .as_ref()
        .expect("批准的修订已入队");
    let queue = Outbox::open(store).expect("打开发送队列");
    let claimed = queue.claim(source).expect("读取待发送修订").expect("存在选中的修订");
    assert_eq!(claimed.id, operation);
    queue
        .begin_submission(
            source,
            claimed.id,
            claimed.change.base.as_ref(),
            ExpectedReadBack {
                notebook_id: mapping.notebook_id,
                title: baseline.title.clone(),
                body_digest: store
                    .put_object("<p>周会正文第 2 版</p>".as_bytes())
                    .expect("计算原提交正文摘要"),
                attachments: Vec::new(),
                disposition: RemoteDisposition::Active,
            },
        )
        .expect("持久化已发送意图");
    queue.require_reconciliation(source, claimed.id).expect("标记提交回执丢失")
}

#[test]
fn desktop_shows_both_approved_move_directories_while_awaiting_mapping_restoration() {
    let root = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _dsm, replay) =
        setup_before_first_pull(root.path(), &root.path().join("profile"));
    desktop.save_legacy_mapping(THIRD_NOTEBOOK, "本地三");
    desktop.click(PREVIEW_ID);
    desktop.click(PULL_ID);
    let original = desktop.baseline(SECOND_NOTE).clone();
    let workspace = Workspace::open_or_initialize(root.path()).expect("打开测试工作区");
    let moved_path = record_unacknowledged_move(&workspace, &original);
    let local_path = workspace.root().join(&moved_path);
    std::fs::write(&local_path, LOCAL_TEXT).expect("保存移动后继续编辑的正文");
    {
        let mut remote = replay.lock().expect("模拟远端已移动但回执丢失");
        remote.second_note_moved = true;
        remote.second_revision = Some(2);
    }
    let set_mapping = |desktop: &mut DesktopSetup, notebook_id: &str, directory: &str| {
        desktop.save_legacy_mapping(notebook_id, directory);
    };

    for (notebook_id, directory) in
        [(original.notebook_id.as_str(), "本地二"), (THIRD_NOTEBOOK, "本地三")]
    {
        set_mapping(&mut desktop, notebook_id, "其他目录");
        desktop.click(PREVIEW_ID);
        replay.lock().expect("开始跟踪等待期间的读取").requests_for_notes.clear();
        desktop.click(PULL_ID);

        assert_eq!(desktop.item_state(SECOND_NOTE), &ItemState::Deferred);
        for labels in [desktop.records_labels(), desktop.outbox_labels()] {
            assert!(
                labels.iter().any(|label| {
                    label.contains("恢复原映射")
                        && label.contains("本地二")
                        && label.contains("本地三")
                }),
                "队列和笔记条目均需显示两个原目录"
            );
        }
        assert!(!desktop.settings.sync_draft.result_actions.values().any(|action| {
            matches!(action, SyncAction::Retry(object_id) if object_id == SECOND_NOTE)
        }));
        assert!(desktop.settings.sync_draft.result_actions.values().any(|action| {
            matches!(action, SyncAction::OpenNote(note_id) if *note_id == original.note_id)
        }));
        assert!(
            replay
                .lock()
                .expect("核对等待状态")
                .requests_for_notes
                .iter()
                .all(|id| id != SECOND_NOTE)
        );
        set_mapping(&mut desktop, notebook_id, directory);
    }

    desktop.click(PREVIEW_ID);
    replay.lock().expect("开始跟踪恢复后的回读").requests_for_notes.clear();
    desktop.retry_outbox_note(SECOND_NOTE);
    let recovered = desktop.baseline(SECOND_NOTE);
    assert_eq!(
        (recovered.note_id, recovered.relative_path.as_path()),
        (original.note_id, moved_path.as_path())
    );
    assert_eq!(recovered.version, "2");
    assert_eq!(std::fs::read_to_string(local_path).expect("读取原笔记的后续保存"), LOCAL_TEXT);
    let remote = replay.lock().expect("核对回读范围");
    assert!(!remote.requests_for_notes.is_empty());
    assert!(remote.requests_for_notes.iter().all(|id| id == SECOND_NOTE));
}

#[test]
fn desktop_requires_a_new_approval_when_an_unsent_move_mapping_changes() {
    use notora_sync::outbox::{Outbox, Phase};

    let root = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _dsm, _) = setup_before_first_pull(root.path(), &root.path().join("profile"));
    let mut mappings = [
        Mapping { notebook_id: "b-second".into(), directory: "本地二/原目录".into() },
        Mapping { notebook_id: THIRD_NOTEBOOK.into(), directory: "本地三".into() },
    ];
    let set_mapping = |desktop: &mut DesktopSetup, mapping: &Mapping| {
        desktop.save_legacy_mapping(&mapping.notebook_id, &mapping.directory);
    };
    for mapping in &mappings {
        set_mapping(&mut desktop, mapping);
    }
    desktop.click(PREVIEW_ID);
    desktop.click(PULL_ID);

    let baseline = desktop.baseline(SECOND_NOTE).clone();
    let workspace = Workspace::open_or_initialize(root.path()).expect("打开测试工作区");
    let store = Store::open(&workspace).expect("打开同步存储");
    let source = confirmed_source(&workspace);
    let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
        .expect("读取本地目录");
    let moved = move_fixture_note(&workspace, &catalog, baseline.note_id, "本地三/归档".into());
    let unchanged = std::fs::read(workspace.root().join(&moved)).expect("读取已移动的正文");
    let approve = |mappings: &[Mapping; 2]| {
        approve_fixture_move(&store, &source, &catalog, &baseline, [&mappings[0], &mappings[1]])
    };
    let mut operation = approve(&mappings);
    let queue = Outbox::open(&store).expect("读取发送队列");

    for (index, directory) in [(0, "本地二"), (1, "本地三/归档")] {
        mappings[index].directory = directory.into();
        set_mapping(&mut desktop, &mappings[index]);
        let labels = desktop.outbox_labels();
        assert!(labels.iter().any(|label| label.contains("按当前来源和目标映射重新核对移动")));
        assert_eq!(
            queue.operations(&source).expect("读取未提交的原操作").as_slice(),
            std::slice::from_ref(&operation)
        );

        let reapproved = approve(&mappings);
        assert_eq!(reapproved.id, operation.id);
        assert_eq!(reapproved.note_id, baseline.note_id);
        assert_eq!(reapproved.phase, Phase::Queued);
        operation = reapproved;
        desktop.runtime.send(SyncAction::SetAutomatic(false));
        desktop.await_snapshot();
        let labels = desktop.outbox_labels();
        assert!(!labels.iter().any(|label| label.contains("按当前来源和目标映射重新核对移动")));
    }

    assert_eq!(desktop.baseline(SECOND_NOTE), &baseline);
    assert_eq!(std::fs::read(workspace.root().join(moved)).expect("读取本地笔记"), unchanged);
}

#[test]
fn desktop_retry_recovers_a_moved_note_with_read_only_access() {
    let root = tempfile::tempdir().expect("创建测试目录");
    let profile = root.path().join("profile");
    let (mut desktop, dsm, replay) = setup_before_first_pull(root.path(), &profile);
    desktop.save_legacy_mapping(THIRD_NOTEBOOK, "本地三");
    desktop.click(PREVIEW_ID);
    desktop.click(PULL_ID);
    let original = desktop.baseline(SECOND_NOTE).clone();
    let full_success = desktop.runtime.view().last_success;
    drop(desktop);

    let workspace = Workspace::open_or_initialize(root.path()).expect("重开测试工作区");
    let moved_path = record_unacknowledged_move(&workspace, &original);
    std::fs::write(workspace.root().join(&moved_path), LOCAL_TEXT).expect("保存移入后的本地正文");
    {
        let mut remote = replay.lock().expect("模拟远端已移动但回执丢失");
        remote.second_note_moved = true;
        remote.second_revision = Some(2);
        remote.first_revision = Some(2);
    }
    let client = Client::from_loopback_test_root(&dsm.url(), dsm.root_der()).expect("信任回环证书");
    let mut desktop = DesktopSetup::open(&workspace, &profile, Some(client));
    desktop.connect(&dsm.url(), ACCOUNT, PASSWORD);
    desktop.verify_code(OTP);
    assert!(desktop.runtime.view().write_review_required);
    replay.lock().expect("仅跟踪单项回读").requests_for_notes.clear();
    desktop.retry_outbox_note(SECOND_NOTE);

    let binding = desktop.baseline(SECOND_NOTE);
    assert_eq!(binding.note_id, original.note_id);
    assert_eq!(binding.notebook_id, THIRD_NOTEBOOK);
    assert_eq!(binding.relative_path, moved_path);
    assert_eq!(binding.version, "2");
    assert_eq!(desktop.baseline(FIRST_NOTE).version, "1");
    assert_eq!(desktop.runtime.view().last_success, full_success);
    assert_eq!(
        std::fs::read_to_string(workspace.root().join(moved_path)).expect("读取后继本地正文"),
        LOCAL_TEXT
    );
    let remote = replay.lock().expect("核对单条移动的详情范围");
    assert!(!remote.requests_for_notes.is_empty());
    assert!(remote.requests_for_notes.iter().all(|id| id == SECOND_NOTE));
}

fn record_unacknowledged_move(workspace: &Workspace, baseline: &Baseline) -> PathBuf {
    use notora_sync::outbox::{ExpectedReadBack, Outbox, RemoteDisposition};

    let store = Store::open(workspace).expect("打开同步库");
    let source = confirmed_source(workspace);
    let mappings = store.mappings(&source).expect("读取已确认的映射");
    let origin = mappings
        .iter()
        .find(|mapping| mapping.notebook_id == baseline.notebook_id)
        .expect("原笔记本已映射");
    let destination = mappings
        .iter()
        .find(|mapping| mapping.notebook_id == THIRD_NOTEBOOK)
        .expect("目标笔记本已映射");
    let target_directory = destination.directory.join("归档");
    let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
        .expect("读取本地目录");
    let moved = move_fixture_note(workspace, &catalog, baseline.note_id, target_directory);
    let approved = approve_fixture_move(&store, &source, &catalog, baseline, [origin, destination]);
    let queue = Outbox::open(&store).expect("打开发送队列");
    let claimed = queue.claim(&source).expect("读取待发送移动").expect("移动已入队");
    assert_eq!(claimed.id, approved.id);
    queue
        .begin_submission(
            &source,
            claimed.id,
            claimed.change.base.as_ref(),
            ExpectedReadBack {
                notebook_id: destination.notebook_id.clone(),
                title: baseline.title.clone(),
                body_digest: baseline.html.clone(),
                attachments: Vec::new(),
                disposition: RemoteDisposition::Active,
            },
        )
        .expect("持久化原移动意图");
    queue.require_reconciliation(&source, claimed.id).expect("记录移动回执丢失");
    moved
}

fn move_fixture_note(
    workspace: &Workspace,
    catalog: &Catalog,
    note_id: notora_core::NoteId,
    target_directory: PathBuf,
) -> PathBuf {
    use notora_core::note_command::MoveNoteRequest;
    use notora_core::{NoteCommand, execute_note_command};

    std::fs::create_dir_all(workspace.root().join(&target_directory)).expect("创建目标子目录");
    execute_note_command(
        workspace,
        catalog,
        NoteCommand::Move(MoveNoteRequest { note_id, target_directory }),
    )
    .expect("使用本机笔记移动命令")
    .note
    .relative_path
}

fn approve_fixture_move(
    store: &Store,
    source: &Source,
    catalog: &Catalog,
    baseline: &Baseline,
    mappings: [&Mapping; 2],
) -> notora_sync::outbox::Operation {
    use notora_sync::outbox::RemoteRevision;
    use notora_sync::writeback_lifecycle::{
        LifecycleCapabilities, LifecyclePolicy, LifecycleRequest, LocalConfirmation, MappingPolicy,
        MoveCapability, RecyclePolicy, RemoteEvidence, WritebackPolicy, confirm, plan,
    };

    for mapping in mappings {
        store.set_writeback_enabled(source, mapping, true).expect("登记旧设备批准的映射");
    }
    let policy = LifecyclePolicy {
        mappings: mappings
            .into_iter()
            .map(|mapping| {
                (
                    mapping.notebook_id.clone(),
                    MappingPolicy {
                        access: NotebookAccess::ReadWrite,
                        writeback: WritebackPolicy::Enabled,
                        recycle: RecyclePolicy::LocalOnly,
                    },
                )
            })
            .collect(),
        capabilities: LifecycleCapabilities {
            move_note: MoveCapability::Conditional,
            ..LifecycleCapabilities::default()
        },
    };
    let before = RemoteRevision {
        notebook_id: baseline.notebook_id.clone(),
        object_id: baseline.object_id.clone(),
        version: baseline.version.clone(),
    };
    let request = || LifecycleRequest {
        store,
        source,
        catalog,
        baseline,
        policy: &policy,
        remote: RemoteEvidence::Active(&before),
    };
    let reviewed = plan(request()).expect("预览旧设备的移动操作");
    confirm(
        request(),
        &reviewed,
        LocalConfirmation { note_id: baseline.note_id, markdown_digest: &baseline.markdown },
    )
    .expect("记录测试部署旧设备批准的移动")
}

#[test]
fn desktop_reports_the_other_source_for_a_legacy_create_intent() {
    use notora_sync::outbox::{Change, ChangeKind, Outbox, SavedRevision};
    use notora_sync::write_dispatch::LocalPendingReason;

    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, dsm, _) = setup_for_reauthentication(directory.path());
    let original = desktop.baseline(FIRST_NOTE).clone();
    desktop.connect(&dsm.url(), OTHER_ACCOUNT, PASSWORD);
    desktop.verify_code(OTP);
    assert!(desktop.runtime.view().connected);
    desktop.save_legacy_mapping(
        &original.notebook_id,
        original.relative_path.parent().expect("原笔记位于映射目录"),
    );

    let workspace = Workspace::open_or_initialize(directory.path()).expect("打开测试工作区");
    let source = confirmed_source(&workspace);
    assert_eq!(source.account, OTHER_ACCOUNT);
    let store = Store::open(&workspace).expect("打开同步存储");
    let queue = Outbox::open(&store).expect("打开队列");
    let legacy = queue
        .enqueue(
            &source,
            original.note_id,
            Change {
                kind: ChangeKind::Create,
                notebook_id: original.notebook_id,
                base: None,
                revision: SavedRevision {
                    title: original.title,
                    markdown_digest: original.markdown,
                    attachments: Vec::new(),
                },
            },
        )
        .expect("模拟旧版已保存的跨来源新建意图");
    desktop.runtime.send(SyncAction::SetAutomatic(false));
    desktop.await_snapshot();

    let OutboxView::Ready(rows) = &desktop.runtime.view().outbox else {
        panic!("应读到待发送队列")
    };
    let [row] = rows.as_slice() else { panic!("仅有旧版新建意图") };
    assert_eq!(row.note_id, original.note_id);
    assert_eq!(row.state, QueuedNoteState::Blocked(LocalPendingReason::DifferentSourceBinding));
    assert_eq!(queue.operations(&source).expect("读取仍保留的旧记录"), [legacy]);
}

#[test]
fn the_sync_center_requires_a_read_only_check_after_switching_back_to_a_known_account() {
    let directory = tempfile::tempdir().expect("创建测试目录");
    let library = tempfile::tempdir_in(directory.path()).expect("创建独立工作区");
    let profile = tempfile::tempdir_in(directory.path()).expect("创建独立设备配置目录");
    let (mut desktop, dsm, replay) = setup_before_first_pull(library.path(), profile.path());
    desktop.click(PULL_ID);
    assert!(!desktop.runtime.view().write_review_required);
    let original = desktop.baseline(SECOND_NOTE).clone();
    let workspace = Workspace::open_or_initialize(library.path()).expect("打开共享工作区");
    let source = confirmed_source(&workspace);
    let store = Store::open(&workspace).expect("读取同步存储");
    let mapping = store
        .mappings(&source)
        .expect("读取原账号映射")
        .into_iter()
        .find(|mapping| mapping.notebook_id == original.notebook_id)
        .expect("原笔记本仍有映射");
    store.set_writeback_enabled(&source, &mapping, true).expect("记录原账号显式写入偏好");

    desktop.connect(&dsm.url(), OTHER_ACCOUNT, PASSWORD);
    desktop.verify_code(OTP);
    assert_eq!(desktop.runtime.view().account, OTHER_ACCOUNT);
    assert!(desktop.runtime.view().baselines.is_empty());
    desktop.connect(&dsm.url(), ACCOUNT, PASSWORD);
    desktop.verify_code(OTP);
    assert_eq!(confirmed_source(&workspace), source);
    assert_eq!(desktop.baseline(SECOND_NOTE), &original);
    assert!(desktop.runtime.view().write_review_required);
    assert_eq!(
        store.writeback_preference(&source, &mapping).expect("读取原账号偏好"),
        WritebackPreference::Paused
    );

    replay.lock().expect("模拟原账号的一篇笔记有新版").second_revision = Some(2);
    desktop.click(PULL_ID);
    assert!(!desktop.runtime.view().write_review_required);
    assert_eq!(desktop.baseline(SECOND_NOTE).version, "2");
    assert_eq!(desktop.baseline(SECOND_NOTE).note_id, original.note_id);
    assert_eq!(
        store.writeback_preference(&source, &mapping).expect("核对后仍需用户启用"),
        WritebackPreference::Paused
    );
}

#[test]
fn reopening_the_center_reconciles_another_windows_account_change() {
    check_another_windows_account_change(SyncAction::OpenCenter);
}

#[test]
fn automatic_poll_reconciles_another_windows_account_change() {
    check_another_windows_account_change(SyncAction::PullAutomatically);
}

#[test]
fn automatic_poll_drops_an_old_session_after_the_same_account_reconnects() {
    let directory = tempfile::tempdir().expect("创建测试目录");
    let library = tempfile::tempdir_in(directory.path()).expect("创建共享工作区");
    let profile = tempfile::tempdir_in(directory.path()).expect("创建设备配置目录");
    let (mut first, dsm, replay) = setup_before_first_pull(library.path(), profile.path());
    first.click(PULL_ID);
    first.control(ControlAction::Toggled { id: AUTOMATIC_ID, checked: true });
    let original = first.baseline(SECOND_NOTE).clone();
    let workspace = Workspace::open_or_initialize(library.path()).expect("打开共享工作区");
    let source = confirmed_source(&workspace);
    {
        let mut remote = replay.lock().expect("旧会话在 NAS 上独立有效");
        remote.concurrent_session_token = Some(remote.token());
    }

    let client = Client::from_loopback_test_root(&dsm.url(), dsm.root_der()).expect("信任回环证书");
    let mut second = DesktopSetup::open(&workspace, profile.path(), Some(client));
    second.connect(&dsm.url(), ACCOUNT, PASSWORD);
    second.verify_code(OTP);
    first.runtime.send(SyncAction::OpenCenter);
    first.await_snapshot();
    assert!(first.runtime.view().connected, "同一活动账号另开会话应保留当前连接");

    second.runtime.send(SyncAction::Disconnect);
    second.await_snapshot();
    assert!(second.runtime.view().server.is_empty());
    second.connect(&dsm.url(), ACCOUNT, PASSWORD);
    second.verify_code(OTP);
    assert_eq!(confirmed_source(&workspace), source);
    let request_count = replay.lock().expect("记录同账号重连后的请求数").request_count;

    first.runtime.send(SyncAction::PullAutomatically);
    first.await_snapshot();
    let view = first.runtime.view();
    assert!(!view.connected, "断开又重连后旧窗口必须重新登录");
    assert_eq!(view.phase, SyncPhase::WaitingLogin);
    assert_eq!(view.account, ACCOUNT);
    assert!(view.write_review_required);
    assert_eq!(first.runtime.deadline(), None);
    assert_eq!(first.baseline(SECOND_NOTE), &original);
    assert_eq!(replay.lock().expect("复核旧窗口未发出 HTTPS 请求").request_count, request_count);
}

fn check_another_windows_account_change(action: SyncAction) {
    let directory = tempfile::tempdir().expect("创建测试目录");
    let library = tempfile::tempdir_in(directory.path()).expect("创建共享工作区");
    let profile = tempfile::tempdir_in(directory.path()).expect("创建设备配置目录");
    let (mut first, dsm, replay) = setup_before_first_pull(library.path(), profile.path());
    first.click(PULL_ID);
    first.control(ControlAction::Toggled { id: AUTOMATIC_ID, checked: true });
    let workspace = Workspace::open_or_initialize(library.path()).expect("打开共享工作区");
    let original = confirmed_source(&workspace);
    let local = workspace.root().join(&first.baseline(SECOND_NOTE).relative_path);
    let contents = std::fs::read(&local).expect("读取切换前的本地笔记");

    let client = Client::from_loopback_test_root(&dsm.url(), dsm.root_der()).expect("信任回环证书");
    let mut second = DesktopSetup::open(&workspace, profile.path(), Some(client));
    second.connect(&dsm.url(), OTHER_ACCOUNT, PASSWORD);
    second.verify_code(OTP);
    let active_source = confirmed_source(&workspace);
    assert_ne!(active_source, original);
    assert!(first.runtime.view().connected);
    assert!(first.runtime.deadline().is_some());
    let request_count = replay.lock().expect("记录切换后的 HTTPS 请求数").request_count;

    first.runtime.send(action.clone());
    first.await_snapshot();
    let view = first.runtime.view();
    assert!(!view.connected, "{action:?} 执行后不应继续显示旧账号已连接");
    assert_eq!(view.account, OTHER_ACCOUNT);
    assert_eq!(view.phase, SyncPhase::WaitingLogin);
    assert!(view.baselines.is_empty() && view.items.is_empty());
    assert!(view.mappings.is_empty() && view.notebooks.is_empty());
    assert_eq!(first.runtime.deadline(), None);
    assert_eq!(std::fs::read(local).expect("检查原账号本地笔记"), contents);
    assert_eq!(confirmed_source(&workspace), active_source);
    assert_eq!(
        replay.lock().expect("复核切换后的 HTTPS 请求数").request_count,
        request_count,
        "核对活动来源只读取本机数据库"
    );

    first.input(PASSWORD_ID, TextPayload::Sensitive(SensitiveText::new(PASSWORD.into())));
    first.click(CONNECT_ID);
    assert_eq!(first.runtime.view().phase, SyncPhase::WaitingOtp);
    first.verify_code(OTP);
    assert_eq!(first.runtime.view().account, OTHER_ACCOUNT, "设置表单必须使用当前账号");
    assert!(first.runtime.view().connected);
    assert_eq!(confirmed_source(&workspace), active_source);
}

#[test]
fn saved_credentials_require_a_verified_connection_and_stay_scoped_to_the_account() {
    let replay = Mutex::new(DsmReplay::default());
    let dsm =
        MockDsm::start_https(move |request| replay.lock().expect("读取回环请求").respond(request));
    let client = Client::from_loopback_test_root(&dsm.url(), dsm.root_der()).expect("信任回环证书");
    let directory = tempfile::tempdir().expect("创建临时目录");
    let library = tempfile::tempdir_in(directory.path()).expect("创建笔记目录");
    let workspace = Workspace::open_or_initialize(library.path()).expect("打开测试工作区");
    let profile = directory.path().join("profile");
    let vault = ReplayCredentialVault::default();
    let open = |vault: ReplayCredentialVault| {
        DesktopSetup::open_with_credentials(&workspace, &profile, Some(client.clone()), Some(vault))
    };
    let mut desktop = open(vault.clone());
    desktop.control(ControlAction::Toggled { id: REMEMBER_ID, checked: true });
    desktop.connect(&dsm.url(), ACCOUNT, PASSWORD);
    let challenge = desktop.runtime.view();
    assert_eq!(challenge.phase, SyncPhase::WaitingOtp, "{}", challenge.message);
    assert_eq!(vault.write_attempts(), 0);
    desktop.verify_code("000000");
    assert_eq!(vault.write_attempts(), 0);
    desktop.verify_code(OTP);
    let original = confirmed_source(&workspace);
    assert!(desktop.runtime.view().remembered && vault.contains(&original));
    assert_eq!(vault.write_attempts(), 1);

    desktop.connect(&dsm.url(), OTHER_ACCOUNT, "rejected-fixture-password");
    assert_eq!(desktop.runtime.view().phase, SyncPhase::WaitingLogin);
    assert_eq!(confirmed_source(&workspace), original);
    assert!(vault.contains(&original));
    drop(desktop);

    let other_device = DesktopSetup::open_with_credentials(
        &workspace,
        &directory.path().join("other-profile"),
        Some(client.clone()),
        Some(ReplayCredentialVault::default()),
    );
    assert_eq!(other_device.runtime.view().phase, SyncPhase::WaitingLogin);
    assert!(!other_device.runtime.view().remembered);
    drop(other_device);
    let mut restarted = open(vault.clone());
    assert_eq!(restarted.runtime.view().phase, SyncPhase::WaitingOtp);
    restarted.verify_code(OTP);
    assert!(restarted.runtime.view().remembered);
    assert_eq!(vault.write_attempts(), 1, "已授权密码无须在每次重登后重写");

    restarted.connect(&dsm.url(), OTHER_ACCOUNT, PASSWORD);
    restarted.verify_code(OTP);
    let replacement = confirmed_source(&workspace);
    assert_eq!(replacement.account, OTHER_ACCOUNT);
    assert!(!restarted.runtime.view().remembered && !vault.contains(&replacement));
    assert!(vault.contains(&original));
    assert_eq!(vault.write_attempts(), 1);

    restarted.connect(&dsm.url(), ACCOUNT, PASSWORD);
    restarted.verify_code(OTP);
    assert_eq!(confirmed_source(&workspace), original);
    assert!(restarted.runtime.view().remembered && restarted.settings.remember_login_checked());
    assert_eq!(vault.write_attempts(), 1, "回到原账号时复用已存在的同一密码");

    restarted.control(ControlAction::Toggled { id: REMEMBER_ID, checked: false });
    restarted.connect(&dsm.url(), ACCOUNT, PASSWORD);
    assert!(vault.contains(&original), "验证码确认前不清除旧凭据");
    restarted.verify_code(OTP);
    assert_eq!(confirmed_source(&workspace), original);
    assert!(!restarted.runtime.view().remembered && !vault.contains(&original));
    drop(restarted);

    let forgotten = open(vault);
    assert_eq!(forgotten.runtime.view().phase, SyncPhase::WaitingLogin);
}

#[test]
fn another_window_can_explicitly_connect_with_the_current_accounts_saved_credential() {
    let replay = Arc::new(Mutex::new(DsmReplay::default()));
    let captured = replay.clone();
    let dsm = MockDsm::start_https(move |request| {
        captured.lock().expect("记录本机 HTTPS 请求").respond(request)
    });
    let directory = tempfile::tempdir().expect("创建本机验收目录");
    let library = tempfile::tempdir_in(directory.path()).expect("创建共享工作区");
    let profile = tempfile::tempdir_in(directory.path()).expect("创建共享设备配置目录");
    let workspace = Workspace::open_or_initialize(library.path()).expect("打开共享工作区");
    let client = Client::from_loopback_test_root(&dsm.url(), dsm.root_der()).expect("信任回环证书");
    let vault = ReplayCredentialVault::default();
    let mut first = DesktopSetup::open_with_credentials(
        &workspace,
        profile.path(),
        Some(client.clone()),
        Some(vault.clone()),
    );
    first.control(ControlAction::Toggled { id: REMEMBER_ID, checked: true });
    first.connect(&dsm.url(), ACCOUNT, PASSWORD);
    first.verify_code(OTP);
    let original = confirmed_source(&workspace);
    assert!(vault.contains(&original));

    let mut second = DesktopSetup::open_with_credentials(
        &workspace,
        profile.path(),
        Some(client),
        Some(vault.clone()),
    );
    second.control(ControlAction::Toggled { id: REMEMBER_ID, checked: true });
    second.connect(&dsm.url(), OTHER_ACCOUNT, PASSWORD);
    second.verify_code(OTP);
    let current = confirmed_source(&workspace);
    assert!(vault.contains(&current) && vault.contains(&original));
    let request_count = replay.lock().expect("记录切换后的请求数").request_count;

    first.runtime.send(SyncAction::OpenCenter);
    first.await_snapshot();
    assert_eq!(first.runtime.view().phase, SyncPhase::WaitingLogin);
    assert_eq!(first.runtime.view().account, OTHER_ACCOUNT);
    first.input(ACCOUNT_ID, TextPayload::Plain(ACCOUNT.into()));
    first.click(CONNECT_ID);
    assert!(first.runtime.view().message.contains("请输入 DSM 密码"));
    assert_eq!(replay.lock().expect("核对没有请求").request_count, request_count);

    first.input(ACCOUNT_ID, TextPayload::Plain(OTHER_ACCOUNT.into()));
    first.click(CONNECT_ID);
    assert_eq!(
        first.runtime.view().phase,
        SyncPhase::WaitingOtp,
        "{}",
        first.runtime.view().message
    );
    first.verify_code(OTP);
    assert!(first.runtime.view().connected);
    assert!(first.runtime.view().remembered);
    assert_eq!(confirmed_source(&workspace), current);
}

#[test]
fn disconnect_cannot_be_overtaken_by_an_ongoing_credential_save() {
    let replay = Mutex::new(DsmReplay::default());
    let dsm = MockDsm::start_https(move |request| {
        replay.lock().expect("处理本机 HTTPS 请求").respond(request)
    });
    let directory = tempfile::tempdir().expect("创建本机验收目录");
    let library = tempfile::tempdir_in(directory.path()).expect("创建共享工作区");
    let profile = tempfile::tempdir_in(directory.path()).expect("创建设备配置目录");
    let workspace = Workspace::open_or_initialize(library.path()).expect("打开共享工作区");
    let client = Client::from_loopback_test_root(&dsm.url(), dsm.root_der()).expect("信任回环证书");
    let vault = ReplayCredentialVault::default();
    let mut desktop = DesktopSetup::open_with_credentials(
        &workspace,
        profile.path(),
        Some(client),
        Some(vault.clone()),
    );
    desktop.control(ControlAction::Toggled { id: REMEMBER_ID, checked: true });
    desktop.connect(&dsm.url(), ACCOUNT, PASSWORD);
    assert_eq!(desktop.runtime.view().phase, SyncPhase::WaitingOtp);

    let (saving, continue_save) = pause_next_credential_change(&vault);
    desktop.input(OTP_ID, TextPayload::Sensitive(SensitiveText::new(OTP.into())));
    let Some(SettingsOverlayAction::NoteStation(connect)) =
        desktop.settings.sync_control(ControlAction::Activated { id: CONNECT_ID })
    else {
        panic!("应提交带验证码的连接请求");
    };
    desktop.runtime.send(connect);
    saving.recv_timeout(ACTION_TIMEOUT).expect("等候合成凭据库开始保存");
    let store = Store::open(&workspace).expect("模拟另一窗口打开共享工作区");
    let active = store.active_source_activation().expect("读取活动记录").expect("来源已启用");
    assert!(store.acquire_writer().is_ok(), "系统凭据保存期间无需持有同步写入租约");
    let competing_disconnect = store.disconnect_activation(&active);
    continue_save.send(()).expect("准许完成凭据保存");
    desktop.await_snapshot();

    assert!(
        matches!(competing_disconnect, Err(StoreError::WriterBusy)),
        "凭据保存期间不能抢先断开"
    );
    assert!(vault.contains(&active.source));
    let (removing, continue_removal) = pause_next_credential_change(&vault);
    desktop.runtime.send(SyncAction::Disconnect);
    removing.recv_timeout(ACTION_TIMEOUT).expect("等候合成凭据库开始清理");
    let competing_connect = store.select_source(&dsm.url(), ACCOUNT);
    continue_removal.send(()).expect("准许完成凭据清理");
    desktop.await_snapshot();

    assert!(matches!(competing_connect, Err(StoreError::WriterBusy)), "旧凭据清理期间不能抢先重连");
    assert!(store.active_source().expect("读取断开后的来源").is_none());
    assert!(!vault.contains(&active.source));
}

fn pause_next_credential_change(
    vault: &ReplayCredentialVault,
) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (entered, waiting) = mpsc::channel();
    let (resume, release) = mpsc::channel();
    vault.before_next_change(move || {
        entered.send(()).expect("通知测试即将修改合成凭据");
        release.recv_timeout(ACTION_TIMEOUT).expect("等候测试继续修改合成凭据");
    });
    (waiting, resume)
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
mod native_login {
    use super::*;
    #[cfg(target_os = "windows")]
    use crate::note_station::remove_native_fixture_credential;

    const CHILD_DIRECTORY: &str = "NOTORA_NATIVE_LOGIN_TEST_CHILD_DIRECTORY";
    const CHILD_EXPECTATION: &str = "NOTORA_NATIVE_LOGIN_TEST_CHILD_EXPECTATION";
    const WORKSPACE_DIRECTORY: &str = "workspace";
    const PROFILE_DIRECTORY: &str = "profile";
    const FIXTURE_ROOT_CERTIFICATE: &str = "fixture-ca.der";

    #[cfg(target_os = "windows")]
    struct CredentialCleanup<'a> {
        workspace: &'a Workspace,
        server: &'a str,
    }

    #[cfg(target_os = "windows")]
    impl Drop for CredentialCleanup<'_> {
        fn drop(&mut self) {
            if Store::exists(self.workspace)
                && let Ok(store) = Store::open(self.workspace)
                && let Ok(Some(source)) = store.active_source()
                && source.server == self.server
                && source.account == ACCOUNT
            {
                let _ = remove_native_fixture_credential(&source);
            }
        }
    }

    fn check_restarted_desktop(directory: &Path) {
        let workspace = Workspace::open_or_initialize(&directory.join(WORKSPACE_DIRECTORY))
            .expect("重新打开合成工作区");
        let source = confirmed_source(&workspace);
        let certificate =
            std::fs::read(directory.join(FIXTURE_ROOT_CERTIFICATE)).expect("读取合成 HTTPS 证书");
        let client = Client::from_loopback_test_root(&source.server, &certificate)
            .expect("只信任回环服务的合成证书");
        let mut desktop = DesktopSetup::open_with_credentials(
            &workspace,
            &directory.join(PROFILE_DIRECTORY),
            Some(client),
            None,
        );
        let view = desktop.runtime.view();
        match std::env::var(CHILD_EXPECTATION).as_deref() {
            Ok("remembered") => {
                assert_eq!(view.phase, SyncPhase::WaitingOtp, "{}", view.message);
                assert!(view.remembered);
                desktop.verify_code(OTP);
                assert!(desktop.runtime.view().connected && desktop.runtime.view().remembered);
                assert_eq!(confirmed_source(&workspace), source);
            }
            Ok("forgotten") => {
                assert_eq!(view.phase, SyncPhase::WaitingLogin, "{}", view.message);
                assert!(!view.remembered && !view.connected);
            }
            _ => panic!("需要指定子进程的记住登录预期"),
        }
    }

    fn check_login_after_process_restart(
        directory: &Path,
        replay: &Mutex<DsmReplay>,
        expectation: &str,
        expected_login_attempts: usize,
    ) {
        const TEST_NAME: &str = "notora_settings_view::sync::first_pull_tests::native_login::desktop_reauthenticates_after_process_restart_with_saved_credentials";
        let login_attempts = || replay.lock().expect("读取回环登录次数").login_attempts;
        let previous_attempts = login_attempts();
        let status = std::process::Command::new(std::env::current_exe().expect("定位当前测试程序"))
            .args(["--include-ignored", "--exact", TEST_NAME])
            .env(CHILD_DIRECTORY, directory)
            .env(CHILD_EXPECTATION, expectation)
            .status()
            .expect("启动独立测试进程");
        assert!(status.success(), "独立测试进程未通过：{status}");
        assert_eq!(login_attempts() - previous_attempts, expected_login_attempts);
    }

    #[test]
    #[cfg_attr(target_os = "windows", ignore = "需要可写的本机系统凭据库")]
    fn desktop_reauthenticates_after_process_restart_with_saved_credentials() {
        if let Some(directory) = std::env::var_os(CHILD_DIRECTORY) {
            check_restarted_desktop(Path::new(&directory));
            return;
        }

        let replay = Arc::new(Mutex::new(DsmReplay::default()));
        let captured = Arc::clone(&replay);
        let dsm = MockDsm::start_https(move |request| {
            captured.lock().expect("读取回环请求").respond(request)
        });
        let server = dsm.url();
        let client =
            Client::from_loopback_test_root(&server, dsm.root_der()).expect("信任回环证书");
        let directory = tempfile::tempdir().expect("创建临时目录");
        std::fs::write(directory.path().join(FIXTURE_ROOT_CERTIFICATE), dsm.root_der())
            .expect("保存合成 HTTPS 证书");
        let workspace_directory = directory.path().join(WORKSPACE_DIRECTORY);
        std::fs::create_dir(&workspace_directory).expect("创建合成工作区目录");
        let workspace =
            Workspace::open_or_initialize(&workspace_directory).expect("打开测试工作区");
        let profile = directory.path().join(PROFILE_DIRECTORY);
        #[cfg(target_os = "windows")]
        let _cleanup = CredentialCleanup { workspace: &workspace, server: &server };
        let open = || {
            DesktopSetup::open_with_credentials(&workspace, &profile, Some(client.clone()), None)
        };

        let mut desktop = open();
        assert!(desktop.runtime.view().remember_available);
        desktop.control(ControlAction::Toggled { id: REMEMBER_ID, checked: true });
        desktop.connect(&server, ACCOUNT, PASSWORD);
        assert_eq!(desktop.runtime.view().phase, SyncPhase::WaitingOtp);
        desktop.verify_code(OTP);
        assert!(desktop.runtime.view().connected && desktop.runtime.view().remembered);
        let source = confirmed_source(&workspace);
        drop(desktop);
        check_login_after_process_restart(directory.path(), &replay, "remembered", 2);

        let mut desktop = open();
        assert_eq!(desktop.runtime.view().phase, SyncPhase::WaitingOtp);
        desktop.verify_code(OTP);
        desktop.control(ControlAction::Toggled { id: REMEMBER_ID, checked: false });
        desktop.connect(&server, ACCOUNT, PASSWORD);
        desktop.verify_code(OTP);
        assert!(desktop.runtime.view().connected && !desktop.runtime.view().remembered);
        assert_eq!(confirmed_source(&workspace), source);
        drop(desktop);
        check_login_after_process_restart(directory.path(), &replay, "forgotten", 0);
        #[cfg(target_os = "windows")]
        assert!(remove_native_fixture_credential(&source), "清除合成凭据失败");
    }
}

#[test]
fn cancelling_remember_login_survives_a_credential_delete_failure_and_restart() {
    let replay = Mutex::new(DsmReplay::default());
    let dsm =
        MockDsm::start_https(move |request| replay.lock().expect("读取回环请求").respond(request));
    let client = Client::from_loopback_test_root(&dsm.url(), dsm.root_der()).expect("信任回环证书");
    let directory = tempfile::tempdir().expect("创建临时目录");
    let library = tempfile::tempdir_in(directory.path()).expect("创建笔记目录");
    let workspace = Workspace::open_or_initialize(library.path()).expect("打开测试工作区");
    let profile = directory.path().join("profile");
    let vault = ReplayCredentialVault::default();
    let open = || {
        DesktopSetup::open_with_credentials(
            &workspace,
            &profile,
            Some(client.clone()),
            Some(vault.clone()),
        )
    };
    let mut desktop = open();
    desktop.control(ControlAction::Toggled { id: REMEMBER_ID, checked: true });
    desktop.connect(&dsm.url(), ACCOUNT, PASSWORD);
    desktop.verify_code(OTP);
    let source = confirmed_source(&workspace);
    assert!(vault.contains(&source));

    vault.reject_next_forget();
    desktop.control(ControlAction::Toggled { id: REMEMBER_ID, checked: false });
    desktop.connect(&dsm.url(), ACCOUNT, PASSWORD);
    desktop.verify_code(OTP);
    assert!(desktop.runtime.view().connected && !desktop.runtime.view().remembered);
    assert!(desktop.runtime.view().message.contains("本设备已停用自动登录"));
    assert!(vault.contains(&source), "模拟系统仍保留密码");
    drop(desktop);

    let mut restarted = open();
    assert_eq!(restarted.runtime.view().phase, SyncPhase::WaitingLogin);
    assert!(!restarted.runtime.view().remembered);
    restarted.control(ControlAction::Toggled { id: REMEMBER_ID, checked: true });
    restarted.connect(&dsm.url(), ACCOUNT, PASSWORD);
    restarted.verify_code(OTP);
    drop(restarted);
    assert_eq!(open().runtime.view().phase, SyncPhase::WaitingOtp, "重新同意后可恢复记住登录");
}

#[test]
fn an_unavailable_credential_vault_does_not_save_during_automatic_reauthentication() {
    let replay = Arc::new(Mutex::new(DsmReplay::default()));
    let captured = Arc::clone(&replay);
    let dsm = MockDsm::start_https(move |request| {
        captured.lock().expect("读取回环请求").respond(request)
    });
    let client = Client::from_loopback_test_root(&dsm.url(), dsm.root_der()).expect("信任回环证书");
    let directory = tempfile::tempdir().expect("创建临时目录");
    let workspace = Workspace::open_or_initialize(directory.path()).expect("打开测试工作区");
    let vault = ReplayCredentialVault::default();
    vault.reject_next_write();
    let mut desktop = DesktopSetup::open_with_credentials(
        &workspace,
        &directory.path().join("profile"),
        Some(client),
        Some(vault.clone()),
    );
    desktop.control(ControlAction::Toggled { id: REMEMBER_ID, checked: true });
    desktop.connect(&dsm.url(), ACCOUNT, PASSWORD);
    desktop.verify_code(OTP);
    assert!(desktop.runtime.view().connected);
    assert!(desktop.runtime.view().message.contains("密码仅用于本次会话"));
    assert!(!desktop.settings.remember_login_checked());

    desktop.preview_test_mappings();
    desktop.click(PULL_ID);
    {
        let mut server = replay.lock().expect("设置会话失效");
        server.second_revision = Some(2);
        server.expire_on_next_detail = Some(SECOND_NOTE);
    }
    desktop.click(PULL_ID);
    assert_eq!(desktop.runtime.view().phase, SyncPhase::WaitingOtp);
    assert!(!desktop.settings.remember_login_checked(), "失败的保存选择不会在自动挑战里复现");
    desktop.verify_code(OTP);
    assert_eq!(desktop.baseline(SECOND_NOTE).version, "2");
    assert!(!vault.contains(&confirmed_source(&workspace)));
    assert_eq!(vault.write_attempts(), 1, "降级后后台重登不追加保存凭据");
}

#[test]
fn desktop_requires_https_before_sending_login_credentials() {
    let dsm = MockDsm::start(|_| Response::failure(403));
    let directory = tempfile::tempdir().expect("创建临时工作区");
    let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
    let mut desktop = DesktopSetup::open(&workspace, &directory.path().join("profile"), None);

    desktop.input(SERVER_ID, TextPayload::Plain(dsm.url()));
    desktop.input(ACCOUNT_ID, TextPayload::Plain(ACCOUNT.into()));
    desktop.input(PASSWORD_ID, TextPayload::Sensitive(SensitiveText::new(PASSWORD.into())));
    desktop.click(CONNECT_ID);

    assert!(dsm.methods().is_empty(), "HTTP 地址在验证前收到了请求");
    assert!(desktop.runtime.view().message.contains("HTTPS"));
    assert!(!Store::exists(&workspace));
}

struct SyncEditorReplay {
    app: NotoraRuntime,
    _directory: tempfile::TempDir,
    _workspace_root: tempfile::TempDir,
    dsm: MockDsm,
    remote: Arc<Mutex<DsmReplay>>,
}

impl SyncEditorReplay {
    fn pull(&mut self, version: u64) {
        self.remote.lock().expect("修改模拟远端版本").first_revision = Some(version);
        run_editor_sync(&mut self.app, SyncAction::Pull);
    }

    fn hold_first_note_pull(&mut self, version: u64) -> mpsc::Sender<()> {
        let (requested, request_arrived) = mpsc::channel();
        let (release, wait_for_release) = mpsc::channel();
        {
            let mut remote = self.remote.lock().expect("暂缓第一篇笔记的详情响应");
            remote.first_revision = Some(version);
            remote.blocked_note_detail = Some(BlockedNoteDetail {
                object_id: FIRST_NOTE,
                requested,
                release: wait_for_release,
            });
        }
        self.app.dispatch_action(crate::action::NotoraAction::NoteStation(SyncAction::Pull));
        request_arrived.recv_timeout(ACTION_TIMEOUT).expect("新版详情正在等待响应");
        release
    }
}

#[test]
fn the_workspace_monitor_queues_a_confirmed_file_replacement_while_offline() {
    use notora_sync::engine::LocalAttachmentAlias;
    use notora_sync::outbox::Outbox;
    use notora_sync::write_settings::WritebackPreference;

    let SyncEditorReplay { mut app, _directory, _workspace_root, dsm, .. } =
        open_synchronized_editor();
    let workspace = Workspace::open_or_initialize(_workspace_root.path()).expect("打开回放工作区");
    let store = Store::open(&workspace).expect("打开同步库");
    let source = confirmed_source(&workspace);
    let mut baseline = store
        .baselines(&source)
        .expect("读取绑定")
        .into_iter()
        .find(|base| base.object_id == FIRST_NOTE)
        .expect("已导入含 PDF 的笔记");
    let note_path = workspace.root().join(&baseline.relative_path);
    let file = PathBuf::from("会议/已确认文件.pdf");
    let original_digest = baseline.resources[0].digest.clone();
    let markdown = "导入的会议记录。\n\n[会议材料](已确认文件.pdf)\n";
    baseline.local_markdown = Some(store.put_object(markdown.as_bytes()).expect("记录已确认正文"));
    baseline.local_attachment_aliases.push(LocalAttachmentAlias {
        local_path: file.clone(),
        digest: original_digest,
        remote_reference: String::new(),
        remote_file_id: PDF_FILE_ID.into(),
    });
    rusqlite::Connection::open(workspace.metadata_directory().join("sync/state.sqlite3"))
        .expect("打开回放数据库")
        .execute(
            "UPDATE bindings SET baseline = ?1 WHERE note_id = ?2",
            rusqlite::params![
                serde_json::to_string(&baseline).expect("准备一次已确认的附件关联"),
                baseline.note_id.to_string(),
            ],
        )
        .expect("模拟旧设备已完成附件写入并确认关联");
    std::fs::write(workspace.root().join(&file), PDF).expect("保存已确认附件副本");
    std::fs::write(&note_path, markdown).expect("保存共同基线正文");
    let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
        .expect("打开笔记目录");
    let indexed = appkit_core::file_safety::capture_revision(&note_path)
        .expect("计算已保存正文摘要")
        .content_hash;
    wait_for_sync_editor(&mut app, |_| {
        catalog
            .active_note(baseline.note_id)
            .expect("读取监控更新后的索引")
            .is_some_and(|note| note.content_hash.as_slice() == indexed.as_bytes())
    });

    let mapping = store
        .mappings(&source)
        .expect("读取映射")
        .into_iter()
        .find(|mapping| mapping.notebook_id == FIRST_NOTEBOOK)
        .expect("原映射");
    store.set_writeback_enabled(&source, &mapping, true).expect("沿用旧设备批准的映射偏好");
    run_editor_sync(&mut app, SyncAction::Pull);
    assert!(app.note_station_replay_runtime().view().mapping_writeback.iter().any(|setting| {
        setting.mapping == mapping && setting.preference == WritebackPreference::Enabled
    }));
    let outbox = Outbox::open(&store).expect("打开待发送队列");
    assert!(outbox.operations(&source).expect("无待发送记录").is_empty());
    drop(dsm);

    std::fs::write(workspace.root().join(file), OTHER_PDF).expect("只替换本地 PDF 字节");
    wait_for_sync_editor(&mut app, |_| {
        !outbox.operations(&source).expect("轮询持久化队列").is_empty()
    });
    let operations = outbox.operations(&source).expect("读取监听生成的记录");
    let [operation] = operations.as_slice() else { panic!("只记录一次附件替换") };
    assert_eq!(operation.note_id, baseline.note_id);
    let [asset] = operation.change.revision.attachments.as_slice() else {
        panic!("只保存替换后的 PDF");
    };
    assert_eq!(store.object(&asset.digest).expect("读取离线暂存字节"), OTHER_PDF);
    assert_eq!(std::fs::read_to_string(note_path).expect("正文仍保持已保存版本"), markdown);
}

#[test]
fn replacing_a_queued_new_notes_file_offline_updates_the_original_create() {
    use notora_sync::outbox::{ChangeKind, Outbox};

    const MARKDOWN: &str = "待发送的[会议稿](新建附件.pdf)\n";
    let SyncEditorReplay { mut app, _directory, _workspace_root, dsm, .. } =
        open_synchronized_editor();
    let workspace = Workspace::open_or_initialize(_workspace_root.path()).expect("打开回放工作区");
    let store = Store::open(&workspace).expect("打开同步库");
    let source = confirmed_source(&workspace);
    let mapping = store
        .mappings(&source)
        .expect("读取映射")
        .into_iter()
        .find(|mapping| mapping.notebook_id == FIRST_NOTEBOOK)
        .expect("新建所在映射");
    store.set_writeback_enabled(&source, &mapping, true).expect("模拟原设备已批准该映射");
    run_editor_sync(&mut app, SyncAction::Pull);
    drop(dsm);
    wait_for_sync_editor(&mut app, |app| app.workspace_file_monitor_is_ready());

    let notes = workspace.root().join(&mapping.directory);
    let file_path = notes.join("新建附件.pdf");
    let note_path = notes.join("草稿.md");
    let outbox = Outbox::open(&store).expect("打开待发送队列");
    std::fs::write(&file_path, PDF).expect("保存草稿原件");
    std::fs::write(&note_path, MARKDOWN).expect("保存新建草稿");
    wait_for_sync_editor(&mut app, |_| {
        !outbox.operations(&source).expect("轮询新建队列").is_empty()
    });
    let initial = outbox.operations(&source).expect("读取离线新建").remove(0);
    assert_eq!(initial.change.kind, ChangeKind::Create);
    let old_digest = &initial.change.revision.attachments[0].digest;
    assert_eq!(store.object(old_digest).expect("读取原始离线快照"), PDF);

    std::fs::write(&file_path, OTHER_PDF).expect("只更换草稿附件");
    wait_for_sync_editor(&mut app, |_| {
        outbox.operations(&source).expect("等候重新落盘").iter().any(|operation| {
            operation.change.revision.attachments.iter().any(|asset| &asset.digest != old_digest)
        })
    });
    let operations = outbox.operations(&source).expect("读取合并后的新建");
    let [updated] = operations.as_slice() else { panic!("附件替换应合并到原新建") };
    assert_eq!(updated.id, initial.id);
    assert_eq!(updated.note_id, initial.note_id);
    assert_eq!(updated.change.kind, ChangeKind::Create);
    assert_eq!(updated.change.revision.markdown_digest, initial.change.revision.markdown_digest);
    assert_eq!(
        store.object(&updated.change.revision.attachments[0].digest).expect("读取替换后的快照"),
        OTHER_PDF
    );
    assert_eq!(store.object(old_digest).expect("原快照仍可读取"), PDF);
    assert_eq!(std::fs::read_to_string(&note_path).expect("正文仍可读取"), MARKDOWN);
}

fn open_synchronized_editor() -> SyncEditorReplay {
    open_synchronized_editor_with(DsmReplay::default())
}

fn open_synchronized_editor_with(fixture: DsmReplay) -> SyncEditorReplay {
    use crate::{NotoraPaths, WorkspaceCommand};
    let replay = Arc::new(Mutex::new(fixture));
    let captured = Arc::clone(&replay);
    let dsm = MockDsm::start_https(move |request| {
        captured.lock().expect("回环请求序列").respond(request)
    });
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let workspace_root = tempfile::tempdir_in(directory.path()).expect("创建设备配置之外的工作区");
    let paths =
        NotoraPaths::from_config_directory(directory.path().join("profile")).expect("创建设备配置");
    let mut app = NotoraRuntime::with_paths(paths).expect("启动无窗口的 Notora");
    app.note_station_replay_runtime().set_replay_client(
        Client::from_loopback_test_root(&dsm.url(), dsm.root_der()).expect("信任回环证书"),
    );
    app.execute_workspace_command(WorkspaceCommand::OpenExisting {
        root: workspace_root.path().into(),
    })
    .expect("打开回放工作区");
    wait_for_sync_editor(&mut app, |app| !app.note_station_replay_runtime().view().busy);

    for code in ["", OTP] {
        run_editor_sync(
            &mut app,
            SyncAction::Connect {
                server: dsm.url(),
                account: ACCOUNT.into(),
                password: SensitiveText::new(PASSWORD.into()),
                otp: SensitiveText::new(code.into()),
                remember: RememberLogin::Disable,
            },
        );
    }
    run_editor_sync(&mut app, SyncAction::SetAutomatic(false));
    let workspace = Workspace::open_or_initialize(workspace_root.path()).expect("打开测试工作区");
    save_legacy_mapping(&workspace, FIRST_NOTEBOOK, Path::new("会议"));
    save_legacy_mapping(&workspace, "b-second", Path::new("其它笔记"));
    app.note_station_replay_runtime().send(SyncAction::OpenCenter);
    wait_for_sync_editor(&mut app, |app| !app.note_station_replay_runtime().view().busy);
    run_editor_sync(&mut app, SyncAction::Preview);
    run_editor_sync(&mut app, SyncAction::Pull);
    SyncEditorReplay {
        app,
        _directory: directory,
        _workspace_root: workspace_root,
        dsm,
        remote: replay,
    }
}

const INLINE_PNG_PIXEL: [u8; 4] = [20, 40, 80, 255];

fn open_inline_image_replay() -> (SyncEditorReplay, Vec<u8>) {
    use image::ImageEncoder;

    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png)
        .write_image(&INLINE_PNG_PIXEL, 1, 1, image::ExtendedColorType::Rgba8)
        .expect("创建用于核对像素的 PNG");
    let replay = open_synchronized_editor_with(DsmReplay {
        inline_png: Some(png.clone()),
        ..Default::default()
    });
    (replay, png)
}

fn draw_synchronized_note(
    app: &mut NotoraRuntime,
    root: &Path,
    tab_id: appkit_core::tab_set::types::TabId,
    shaper: &mut shaping::Shaper,
) -> Vec<ui::core::paint::DrawCmd> {
    let editor = app.editor_runtime_mut();
    editor.set_active_view_image_resources(
        Some(root),
        Path::new(notora_core::scan::NOTE_STATION_RESOURCES_DIRECTORY),
    );
    let mut tab = editor.tab_session_mut(tab_id).expect("绘制同一标签页");
    tab.sync_document(ui::plugin::SyncReason::Normal);
    tab.render_plugin(ui::Rect::new(0.0, 0.0, 500.0, 400.0), &ui::theme::test_theme(), shaper, 1.0)
        .cmds
}

#[test]
fn retry_redownloads_a_missing_image_and_refreshes_the_open_saved_edit() {
    use notora_core::DocumentIdentity;
    use ui::core::paint::DrawCmd;

    let (mut replay, png) = open_inline_image_replay();
    let root = std::fs::canonicalize(replay._workspace_root.path()).expect("规范工作区路径");
    let baseline = replay
        .app
        .note_station_replay_runtime()
        .view()
        .baselines
        .iter()
        .find(|base| base.object_id == FIRST_NOTE)
        .expect("已导入带图笔记")
        .clone();
    let resource = &baseline.resources[0];
    let resource_path = root.join(&resource.relative_path);
    let workspace = Workspace::open_or_initialize(&root).expect("打开回放工作区");
    let note_path = root.join(&baseline.relative_path);
    let mut saved = std::fs::read_to_string(&note_path).expect("读取原正文");
    saved.push_str("\n已保存的本地补充。\n");
    std::fs::write(&note_path, &saved).expect("模拟磁盘上的本地保存");
    std::fs::remove_file(&resource_path).expect("移除可见 PNG 副本");
    std::fs::remove_file(
        workspace.metadata_directory().join("sync/objects").join(&resource.digest),
    )
    .expect("移除回放归档，重试必须向模拟 NAS 取原件");
    let downloads_before = replay.remote.lock().expect("读取回放计数").attachment_reads;

    let app = &mut replay.app;
    run_editor_sync(app, SyncAction::OpenNote(baseline.note_id));
    let identity = DocumentIdentity::Note(baseline.note_id);
    wait_for_sync_editor(app, |app| app.document_tab_for(identity).is_some());
    let tab_id = app.document_tab_for(identity).expect("原笔记标签页");
    let mut shaper = shaping::Shaper::new().expect("初始化测试文本排版");
    wait_for_sync_editor(app, |app| {
        draw_synchronized_note(app, &root, tab_id, &mut shaper).into_iter().any(|command| {
            matches!(command, DrawCmd::TextLayout { layout, .. }
            if layout.text.contains("图片文件缺失"))
        })
    });
    assert!(app.note_station_replay_runtime().view().attachment_issues.is_empty());

    run_editor_sync(app, SyncAction::Retry(FIRST_NOTE.into()));
    assert_eq!(std::fs::read(resource_path).expect("重新下载的 PNG"), png);
    assert_eq!(replay.remote.lock().expect("核对回放计数").attachment_reads, downloads_before + 1);
    assert_eq!(app.note_station_replay_runtime().view().items[0].state, ItemState::LocalOnly);
    wait_for_sync_editor(app, |app| {
        draw_synchronized_note(app, &root, tab_id, &mut shaper).into_iter().any(|command| {
            matches!(command, DrawCmd::Image { image, .. }
            if image.pixels() == INLINE_PNG_PIXEL)
        })
    });
    assert_eq!(app.document_tab_for(identity), Some(tab_id));
    assert_eq!(
        app.editor_runtime_mut().document_text_snapshot(tab_id).expect("保留正文").text,
        saved
    );
    assert_eq!(std::fs::read_to_string(note_path).expect("磁盘正文保留"), saved);
}

#[test]
fn restoring_an_inline_image_refreshes_the_open_editor_while_offline() {
    use crate::{FocusTarget, action::NotoraAction};
    use notora_core::DocumentIdentity;
    use ui::core::paint::DrawCmd;

    let (SyncEditorReplay { mut app, _directory, _workspace_root, dsm, .. }, png) =
        open_inline_image_replay();
    let baseline = app
        .note_station_replay_runtime()
        .view()
        .baselines
        .iter()
        .find(|base| base.object_id == FIRST_NOTE)
        .expect("已导入带图片的笔记")
        .clone();
    let relative_path = baseline.resources[0].relative_path.clone();
    let root = std::fs::canonicalize(_workspace_root.path()).expect("使用工作区的规范路径");
    let resource_path = root.join(&relative_path);
    drop(dsm);
    run_editor_sync(&mut app, SyncAction::OpenNote(baseline.note_id));
    let identity = DocumentIdentity::Note(baseline.note_id);
    wait_for_sync_editor(&mut app, |app| app.document_tab_for(identity).is_some());
    let tab_id = app.document_tab_for(identity).expect("打开原笔记标签页");
    assert_eq!(app.editor_runtime_mut().active_tab_id(), Some(tab_id));
    let markdown = app.editor_runtime_mut().document_text_snapshot(tab_id).expect("正文已打开");
    assert!(markdown.text.contains("!["), "导入的图片应出现在正文中：{}", markdown.text);
    app.dispatch_action(NotoraAction::FocusRequested(FocusTarget::Editor));
    app.commit_editor_text("未保存的补充".into());
    let draft = app.editor_runtime_mut().document_text_snapshot(tab_id).expect("读取本机草稿");
    assert!(draft.text.contains("未保存的补充"));
    let mut shaper = shaping::Shaper::new().expect("初始化测试文本排版");
    let mut draw =
        |app: &mut NotoraRuntime| draw_synchronized_note(app, &root, tab_id, &mut shaper);
    for restore_in_source_view in [false, true] {
        std::fs::remove_file(&resource_path).expect("移除可见图片副本");
        run_editor_sync(&mut app, SyncAction::CheckLocalAttachments);
        wait_for_sync_editor(&mut app, |app| {
            draw(app).into_iter().any(|command| {
                matches!(command, DrawCmd::TextLayout { layout, .. }
                    if layout.text.contains("图片文件缺失"))
            })
        });
        if restore_in_source_view {
            app.dispatch_action(NotoraAction::ToggleSourceViewRequested);
            let editor = app.editor_runtime_mut();
            assert_eq!(
                editor.tab_session(tab_id).expect("原标签页").plugin_name(),
                ui::plugin::PLUGIN_EDITOR
            );
        }
        run_editor_sync(&mut app, SyncAction::RestoreAttachment(relative_path.clone()));
        if restore_in_source_view {
            app.dispatch_action(NotoraAction::ToggleSourceViewRequested);
            let editor = app.editor_runtime_mut();
            assert_eq!(
                editor.tab_session(tab_id).expect("原标签页").plugin_name(),
                ui::plugin::PLUGIN_MARKDOWN_EDITOR
            );
        }
        assert_eq!(std::fs::read(&resource_path).expect("离线恢复归档图片"), png);
        wait_for_sync_editor(&mut app, |app| {
            draw(app).into_iter().any(
                |command| matches!(command, DrawCmd::Image { image, .. } if image.pixels() == INLINE_PNG_PIXEL),
            )
        });
    }
    assert_eq!(app.document_tab_for(identity), Some(tab_id));
    assert_eq!(app.editor_runtime_mut().document_text_snapshot(tab_id).as_ref(), Some(&draft));
}

#[test]
fn detaching_a_moved_note_refreshes_its_open_image_while_offline() {
    use crate::action::NotoraAction;
    use crate::settings_overlay::CurrentSyncNote;
    use notora_core::DocumentIdentity;
    use ui::core::paint::DrawCmd;

    let (SyncEditorReplay { mut app, _directory, _workspace_root, dsm, .. }, png) =
        open_inline_image_replay();
    let baseline = app
        .note_station_replay_runtime()
        .view()
        .baselines
        .iter()
        .find(|base| base.object_id == FIRST_NOTE)
        .expect("找到已拉取的图文笔记")
        .clone();
    let root = std::fs::canonicalize(_workspace_root.path()).expect("使用规范化工作区路径");
    let directory = Path::new("本地/归档");
    std::fs::create_dir_all(root.join(directory)).expect("建立映射之外的目录");
    let identity = DocumentIdentity::Note(baseline.note_id);
    run_editor_sync(&mut app, SyncAction::OpenNote(baseline.note_id));
    wait_for_sync_editor(&mut app, |app| app.document_tab_for(identity).is_some());
    let tab = app.document_tab_for(identity).expect("使用已经打开的原标签页");
    let moved = directory.join(baseline.relative_path.file_name().expect("笔记文件名"));
    let absolute = root.join(&moved);
    app.dispatch_action(NotoraAction::MoveRequested {
        note_id: baseline.note_id,
        target_directory: directory.to_owned(),
    });
    wait_for_sync_editor(&mut app, |app| {
        app.editor_runtime_mut()
            .document_summary(tab)
            .is_some_and(|summary| summary.path.as_ref() == Some(&absolute))
    });
    drop(dsm);
    run_editor_sync(&mut app, SyncAction::ReviewDetach(FIRST_NOTE.into()));
    let expected = app
        .note_station_replay_runtime()
        .view()
        .detach_preview
        .clone()
        .expect("离线可预览解除绑定");
    run_editor_sync(&mut app, SyncAction::ConfirmDetach(Box::new(expected)));
    assert!(
        app.note_station_replay_runtime()
            .view()
            .baselines
            .iter()
            .all(|base| base.note_id != baseline.note_id)
    );
    let disk = std::fs::read_to_string(&absolute).expect("读取移动后已修正的 Markdown");
    let references = notora_core::extract_markdown_path_references(&moved, &disk);
    assert_eq!(references[0].target_relative_path, baseline.resources[0].relative_path);
    wait_for_sync_editor(&mut app, |app| {
        app.editor_runtime_mut()
            .document_text_snapshot(tab)
            .is_some_and(|snapshot| snapshot.text == disk)
    });
    assert_eq!(
        app.editor_runtime_mut().active_tab_id(),
        Some(tab),
        "移动后的原标签页仍为当前编辑器"
    );
    app.editor_runtime_mut().tab_session_mut(tab).expect("定位图片之外的正文行").set_cursor_byte(0);

    let mut shaper = shaping::Shaper::new().expect("初始化文字排版");
    wait_for_sync_editor(&mut app, |app| {
        draw_synchronized_note(app, &root, tab, &mut shaper).into_iter().any(|command| {
            matches!(command, DrawCmd::Image { image, .. } if image.pixels() == INLINE_PNG_PIXEL)
        })
    });
    assert_eq!(app.document_tab_for(identity), Some(tab));
    assert_eq!(
        std::fs::read(root.join(&baseline.resources[0].relative_path)).expect("原件仍在归档路径"),
        png
    );

    let relative_image = &baseline.resources[0].relative_path;
    let image_path = root.join(relative_image);
    std::fs::remove_file(&image_path).expect("解除后清除可见的图片副本");
    run_editor_sync(&mut app, SyncAction::CheckLocalAttachments);
    let view = app.note_station_replay_runtime().view().clone();
    let mut settings = NotoraSettingsView::new(SettingsOverlayInput {
        sync: view.clone(),
        current_sync_note: Some(CurrentSyncNote {
            note_id: baseline.note_id,
            saved_locally_modified: false,
        }),
        ..Default::default()
    });
    settings.current_sync_note_section(&view).expect("解除绑定后仍可检查本机附件");
    let action = settings.sync_draft.result_actions.values().find(|action| {
        matches!(action, SyncAction::RestoreAttachment(path) if path == relative_image)
    }).expect("从当前笔记详情恢复解除绑定的附件").clone();
    wait_for_sync_editor(&mut app, |app| {
        draw_synchronized_note(app, &root, tab, &mut shaper).into_iter().any(|command| {
            matches!(command, DrawCmd::TextLayout { layout, .. } if layout.text.contains("图片文件缺失"))
        })
    });
    run_editor_sync(&mut app, action);
    assert_eq!(std::fs::read(image_path).expect("离线恢复原件"), png);
    wait_for_sync_editor(&mut app, |app| {
        draw_synchronized_note(app, &root, tab, &mut shaper).into_iter().any(|command| {
            matches!(command, DrawCmd::Image { image, .. } if image.pixels() == INLINE_PNG_PIXEL)
        })
    });
    assert!(
        app.note_station_replay_runtime()
            .view()
            .baselines
            .iter()
            .all(|base| base.note_id != baseline.note_id)
    );
}

#[test]
fn desktop_pull_refreshes_the_open_clean_note_and_defers_while_it_has_unsaved_input() {
    use crate::FocusTarget;
    use crate::action::NotoraAction;
    use notora_core::DocumentIdentity;

    let mut replay = open_synchronized_editor();
    let note_id = replay
        .app
        .note_station_replay_runtime()
        .view()
        .baselines
        .iter()
        .find(|base| base.object_id == FIRST_NOTE)
        .expect("第一篇已同步")
        .note_id;
    let identity = DocumentIdentity::Note(note_id);
    replay.app.dispatch_action(NotoraAction::NoteStation(SyncAction::OpenNote(note_id)));
    wait_for_sync_editor(&mut replay.app, |app| app.document_tab_for(identity).is_some());
    let tab_id = replay.app.document_tab_for(identity).expect("正文已打开");
    replay.pull(2);
    wait_for_sync_editor(&mut replay.app, |app| {
        app.editor_runtime_mut()
            .document_text_snapshot(tab_id)
            .is_some_and(|snapshot| snapshot.text.contains("周会正文第 2 版"))
    });
    assert_eq!(replay.app.document_tab_for(identity), Some(tab_id));

    replay.app.dispatch_action(NotoraAction::FocusRequested(FocusTarget::Editor));
    assert!(replay.app.update_editor_preedit("拼音".into(), None));
    replay.pull(3);
    assert_eq!(replay.app.note_station_replay_runtime().view().items[0].state, ItemState::Deferred);
    assert_eq!(replay.app.editor_runtime_mut().preedit().0, "拼音");
    replay.app.commit_editor_text("尚未保存的输入".into());
    replay.pull(3);
    let view = replay.app.note_station_replay_runtime().view();
    assert_eq!(view.baselines[0].version, "2");
    assert_eq!(view.items[0].state, ItemState::Deferred);
    let snapshot =
        replay.app.editor_runtime_mut().document_text_snapshot(tab_id).expect("编辑器仍打开");
    assert!(snapshot.text.contains("尚未保存的输入"));

    let previous_success = replay.app.note_station_replay_runtime().view().last_success;
    run_editor_sync(&mut replay.app, SyncAction::SetAutomatic(true));
    {
        let mut server = replay.remote.lock().expect("记录保存后自动同步的请求");
        server.requests_for_notes.clear();
        server.second_revision = Some(2);
    }
    let editor = replay.app.editor_runtime_mut();
    let prepared = editor.prepare_save(tab_id).expect("准备保存本地编辑");
    editor.submit_save(prepared, || {}).expect("无窗口测试主动轮询保存结果");
    wait_for_sync_editor(&mut replay.app, |app| {
        app.editor_runtime_mut().document_summary(tab_id).is_some_and(|summary| !summary.dirty)
    });
    wait_for_sync_editor(&mut replay.app, |app| {
        app.process_due_scheduled_work();
        app.note_station_replay_runtime()
            .view()
            .items
            .iter()
            .any(|item| item.object_id == FIRST_NOTE && item.state == ItemState::Conflict)
    });
    let view = replay.app.note_station_replay_runtime().view();
    assert_eq!(
        view.baselines
            .iter()
            .find(|base| base.object_id == SECOND_NOTE)
            .expect("第二篇已绑定")
            .version,
        "1"
    );
    assert_eq!(view.last_success, previous_success);
    let server = replay.remote.lock().expect("检查保存后的请求范围");
    assert!(!server.requests_for_notes.is_empty());
    assert!(server.requests_for_notes.iter().all(|object_id| object_id == FIRST_NOTE));
}

#[test]
fn desktop_accepts_editor_input_while_a_note_detail_request_is_blocked() {
    use crate::FocusTarget;
    use crate::action::NotoraAction;
    use notora_core::DocumentIdentity;
    use winit::event::Ime;

    let mut replay = open_synchronized_editor();
    let original = replay
        .app
        .note_station_replay_runtime()
        .view()
        .baselines
        .iter()
        .find(|base| base.object_id == FIRST_NOTE)
        .expect("第一篇笔记已同步")
        .clone();
    let identity = DocumentIdentity::Note(original.note_id);
    replay.app.dispatch_action(NotoraAction::NoteStation(SyncAction::OpenNote(original.note_id)));
    wait_for_sync_editor(&mut replay.app, |app| app.document_tab_for(identity).is_some());
    let tab_id = replay.app.document_tab_for(identity).expect("原笔记已打开");
    replay.app.dispatch_action(NotoraAction::FocusRequested(FocusTarget::Editor));
    let path = replay._workspace_root.path().join(&original.relative_path);
    let saved = std::fs::read(&path).expect("读取原同步正文");

    let release = replay.hold_first_note_pull(2);

    replay.app.handle_ime_input(Ime::Preedit("weibaocun".into(), None));
    assert_eq!(replay.app.editor_runtime_mut().preedit().0, "weibaocun");
    replay.app.handle_ime_input(Ime::Commit(LOCAL_TEXT.into()));
    let draft =
        replay.app.editor_runtime_mut().document_text_snapshot(tab_id).expect("原编辑器仍可输入");
    assert!(draft.text.contains(LOCAL_TEXT.trim_end()));
    assert!(replay.app.note_station_replay_runtime().view().busy);

    release.send(()).expect("允许远端发送新版详情");
    wait_for_sync_editor(&mut replay.app, |app| !app.note_station_replay_runtime().view().busy);
    let view = replay.app.note_station_replay_runtime().view();
    assert!(view.baselines.contains(&original));
    assert!(
        view.items
            .iter()
            .any(|item| item.object_id == FIRST_NOTE && item.state == ItemState::Deferred)
    );
    assert_eq!(replay.app.document_tab_for(identity), Some(tab_id));
    assert_eq!(replay.app.editor_runtime_mut().document_text_snapshot(tab_id), Some(draft));
    assert_eq!(std::fs::read(path).expect("读取仍在磁盘上的原同步正文"), saved);
}

#[test]
fn a_delayed_pull_cannot_apply_to_either_of_two_new_workspaces() {
    use crate::WorkspaceCommand;
    use notora_sync::store::Error;

    let mut replay = open_synchronized_editor();
    let original =
        Workspace::open_or_initialize(replay._workspace_root.path()).expect("重新打开原工作区");
    let source = confirmed_source(&original);
    let store = Store::open(&original).expect("打开原工作区同步存储");
    let baselines = store.baselines(&source).expect("读取原基线");
    let other_roots = [
        tempfile::tempdir_in(replay._directory.path()).expect("准备中间工作区"),
        tempfile::tempdir_in(replay._directory.path()).expect("准备最终工作区"),
    ];
    let other_workspaces = other_roots
        .each_ref()
        .map(|root| Workspace::open_or_initialize(root.path()).expect("初始化隔离的工作区"));

    let release = replay.hold_first_note_pull(2);
    assert!(matches!(store.acquire_writer(), Err(Error::WriterBusy)));
    for workspace in &other_workspaces {
        replay
            .app
            .execute_workspace_command(WorkspaceCommand::OpenExisting {
                root: workspace.root().into(),
            })
            .expect("旧工作区仍等待响应时可以切换");
        wait_for_sync_editor(&mut replay.app, |app| {
            let view = app.note_station_replay_runtime().view();
            !view.busy
                && view
                    .workspace_key
                    .is_some_and(|(id, _)| id == workspace.descriptor().workspace_id)
        });
    }
    assert!(matches!(store.acquire_writer(), Err(Error::WriterBusy)));

    release.send(()).expect("让已经离开的工作区收到旧响应");
    wait_for_sync_editor(&mut replay.app, |_| match store.acquire_writer() {
        Ok(_) => true,
        Err(Error::WriterBusy) => false,
        Err(error) => panic!("无法核对原工作区的写入租约：{error}"),
    });
    replay.app.drain_product_events();
    let view = replay.app.note_station_replay_runtime().view();
    assert_eq!(
        view.workspace_key.map(|(id, _)| id),
        Some(other_workspaces[1].descriptor().workspace_id)
    );
    assert!(view.baselines.is_empty() && view.items.is_empty());
    assert_eq!(store.baselines(&source).expect("原工作区没有应用取消的拉取"), baselines);
    for workspace in &other_workspaces {
        assert!(!Store::exists(workspace));
        for baseline in &baselines {
            assert!(!workspace.root().join(&baseline.relative_path).exists());
        }
    }
}

#[test]
fn reauthentication_in_manual_mode_does_not_resume_automatic_review_after_save() {
    use crate::FocusTarget;
    use crate::action::NotoraAction;
    use notora_core::DocumentIdentity;

    let mut replay = open_synchronized_editor();
    let note_id = replay
        .app
        .note_station_replay_runtime()
        .view()
        .baselines
        .iter()
        .find(|base| base.object_id == FIRST_NOTE)
        .expect("第一篇已同步")
        .note_id;
    let identity = DocumentIdentity::Note(note_id);
    replay.app.dispatch_action(NotoraAction::NoteStation(SyncAction::OpenNote(note_id)));
    wait_for_sync_editor(&mut replay.app, |app| app.document_tab_for(identity).is_some());
    let tab_id = replay.app.document_tab_for(identity).expect("本地笔记已打开");
    replay.app.dispatch_action(NotoraAction::FocusRequested(FocusTarget::Editor));
    replay.app.commit_editor_text(LOCAL_TEXT.into());
    replay.pull(2);
    assert_eq!(replay.app.note_station_replay_runtime().view().items[0].state, ItemState::Deferred);

    run_editor_sync(&mut replay.app, SyncAction::SetAutomatic(true));
    replay.remote.lock().expect("让保存后自动复核触发验证码").expire_on_next_detail =
        Some(FIRST_NOTE);
    let editor = replay.app.editor_runtime_mut();
    let prepared = editor.prepare_save(tab_id).expect("准备保存本地编辑");
    editor.submit_save(prepared, || {}).expect("无窗口测试主动轮询保存结果");
    wait_for_sync_editor(&mut replay.app, |app| {
        app.process_due_scheduled_work();
        let view = app.note_station_replay_runtime().view();
        !view.busy && view.phase == SyncPhase::WaitingOtp
    });

    run_editor_sync(&mut replay.app, SyncAction::SetAutomatic(false));
    assert!(!replay.app.note_station_replay_runtime().view().automatic);
    replay.remote.lock().expect("只记录重登后的详情请求").requests_for_notes.clear();
    run_editor_sync(
        &mut replay.app,
        SyncAction::Connect {
            server: replay.dsm.url(),
            account: ACCOUNT.into(),
            password: SensitiveText::new(PASSWORD.into()),
            otp: SensitiveText::new(OTP.into()),
            remember: RememberLogin::Disable,
        },
    );
    assert!(replay.app.note_station_replay_runtime().view().connected);
    assert!(replay.remote.lock().expect("检查重登请求").requests_for_notes.is_empty());

    run_editor_sync(&mut replay.app, SyncAction::Retry(FIRST_NOTE.into()));
    assert_eq!(replay.app.note_station_replay_runtime().view().items[0].state, ItemState::Conflict);
    let server = replay.remote.lock().expect("核对手动重试范围");
    assert!(!server.requests_for_notes.is_empty());
    assert!(server.requests_for_notes.iter().all(|object_id| object_id == FIRST_NOTE));
}

fn run_editor_sync(app: &mut NotoraRuntime, action: SyncAction) {
    app.dispatch_action(crate::action::NotoraAction::NoteStation(action));
    wait_for_sync_editor(app, |app| !app.note_station_replay_runtime().view().busy);
}

fn wait_for_sync_editor(
    app: &mut NotoraRuntime,
    mut ready: impl FnMut(&mut NotoraRuntime) -> bool,
) {
    let deadline = Instant::now() + ACTION_TIMEOUT;
    loop {
        app.drain_product_events();
        app.drain_runtime_save_completions();
        if ready(app) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "桌面同步回放超时：{}",
            app.note_station_replay_runtime().view().message
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn desktop_adopts_a_fresh_exact_candidate_and_rejects_a_candidate_from_a_failed_preview() {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _fixture, replay) =
        setup_before_first_pull(directory.path(), &directory.path().join("profile"));
    let workspace = Workspace::open_or_initialize(directory.path()).expect("打开测试工作区");
    let source = confirmed_source(&workspace);
    let ledger = write_legacy_ledger(&workspace, &source, &[(FIRST_NOTEBOOK, FIRST_NOTE)]);
    let original_ledger = std::fs::read(&ledger).expect("记录旧账本字节");
    let relative = legacy_note_path(&source, FIRST_NOTEBOOK, FIRST_NOTE);
    let original = "# 周会\n\n周会正文第 1 版\n";
    let original_id = write_indexed_legacy_note(&workspace, &relative, original);

    desktop.click(PREVIEW_ID);
    let candidate = desktop.runtime.view().legacy_candidates.first().expect("预览列出原版").clone();
    assert!(matches!(candidate.preview, LegacyPreview::Exact { .. }));
    replay.lock().expect("让再次预览失败").repeat_next_note_page = true;
    desktop.click(PREVIEW_ID);
    desktop.runtime.send(SyncAction::Adopt(candidate));
    desktop.await_snapshot();
    assert!(desktop.runtime.view().baselines.is_empty(), "失败的预览使先前接管动作失效");
    desktop.runtime.send(SyncAction::SetLegacyDecision {
        object_id: FIRST_NOTE.into(),
        decision: LegacyDecision::Ignore,
    });
    desktop.await_snapshot();
    let store = Store::open(&workspace).expect("打开同步库");
    assert_eq!(store.legacy_decision(&source, FIRST_NOTE).expect("读取旧版接管决定"), None);

    desktop.click(PREVIEW_ID);
    let path = workspace.root().join(&relative);
    let preserved = workspace.root().join("移走的旧原件.md");
    std::fs::rename(&path, &preserved).expect("预览后移走原版");
    std::fs::write(&path, original).expect("放入名称和正文相同的新文件");
    desktop.click_legacy_action(|action| matches!(action, SyncAction::Adopt(candidate) if candidate.listing.object_id == FIRST_NOTE));
    assert!(desktop.runtime.view().message.contains("旧笔记身份、路径或内容已变化"));
    assert!(desktop.runtime.view().baselines.is_empty());
    std::fs::remove_file(&path).expect("移除测试用的替换文件");
    std::fs::rename(preserved, path).expect("将原版放回原路径");

    desktop.click(PREVIEW_ID);
    desktop.click_legacy_action(|action| matches!(action, SyncAction::Adopt(candidate) if candidate.listing.object_id == FIRST_NOTE));
    assert_eq!(desktop.baseline(FIRST_NOTE).note_id, original_id);
    assert_eq!(desktop.baseline(FIRST_NOTE).relative_path, relative);
    replay.lock().expect("只记录接管后的详情请求").requests_for_notes.clear();
    desktop.click(PULL_ID);
    desktop.click(PULL_ID);
    assert_eq!(desktop.runtime.view().baselines.len(), 2);
    assert_eq!(desktop.baseline(FIRST_NOTE).note_id, original_id);
    assert_eq!(replay.lock().expect("接管后只读取新增笔记详情").requests_for_notes, [SECOND_NOTE]);
    assert_eq!(
        std::fs::read_to_string(workspace.root().join(relative)).expect("原文件保留"),
        original
    );
    assert_eq!(std::fs::read(ledger).expect("旧账本只读"), original_ledger);
}

#[test]
fn desktop_manually_links_one_legacy_note_and_imports_another_separately() {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _fixture, _) =
        setup_before_first_pull(directory.path(), &directory.path().join("profile"));
    let workspace = Workspace::open_or_initialize(directory.path()).expect("打开测试工作区");
    let source = confirmed_source(&workspace);
    let ledger = write_legacy_ledger(
        &workspace,
        &source,
        &[(FIRST_NOTEBOOK, FIRST_NOTE), ("b-second", SECOND_NOTE)],
    );
    let original_ledger = std::fs::read(&ledger).expect("记录旧账本字节");
    let moved = Path::new("旧笔记/第一份.md");
    let separate = legacy_note_path(&source, "b-second", SECOND_NOTE);
    let moved_id = write_indexed_legacy_note(&workspace, moved, LOCAL_TEXT);
    let separate_id = write_indexed_legacy_note(&workspace, &separate, LOCAL_TEXT);

    desktop.click(PREVIEW_ID);
    assert!(desktop.runtime.view().message.contains("待确认 2 篇"));
    desktop.overview_labels();
    let id = desktop
        .settings
        .sync_draft
        .legacy_paths
        .iter()
        .find_map(|(id, object_id)| (object_id == FIRST_NOTE).then_some(*id))
        .expect("第一篇可手动关联");
    desktop.control(ControlAction::TextCommitted {
        id,
        value: TextPayload::Plain(moved.to_string_lossy().into_owned()),
    });
    desktop.click_legacy_action(|action| matches!(action, SyncAction::AdoptManual(_)));
    desktop.click_legacy_action(|action| {
        matches!(action, SyncAction::SetLegacyDecision {
        object_id, decision: LegacyDecision::ImportSeparately
    } if object_id == SECOND_NOTE)
    });
    desktop.click(PULL_ID);
    desktop.click(PULL_ID);
    assert_eq!(desktop.baseline(FIRST_NOTE).note_id, moved_id);
    assert_eq!(desktop.baseline(FIRST_NOTE).relative_path, moved);
    assert_ne!(desktop.baseline(SECOND_NOTE).note_id, separate_id);
    assert!(desktop.baseline(SECOND_NOTE).relative_path.starts_with("本地二"));
    assert_eq!(desktop.runtime.view().baselines.len(), 2);
    for path in [moved, separate.as_path()] {
        assert_eq!(
            std::fs::read_to_string(workspace.root().join(path)).expect("各自保留旧正文"),
            LOCAL_TEXT
        );
    }
    assert_eq!(std::fs::read(ledger).expect("旧账本只读"), original_ledger);
}

fn legacy_note_path(source: &Source, notebook_id: &str, object_id: &str) -> PathBuf {
    let source_key = json!([source.server, source.account, notebook_id]).to_string();
    let identity = format!("[{}, {}, {}]", json!(source_key), json!(object_id), json!("1"));
    let digest = format!("{:x}", Sha256::digest(identity));
    Path::new("Note Station").join(format!("周会 [v1-{}].md", &digest[..16]))
}

fn write_indexed_legacy_note(workspace: &Workspace, relative: &Path, body: &str) -> NoteId {
    let absolute = workspace.root().join(relative);
    std::fs::create_dir_all(absolute.parent().expect("旧笔记有父目录")).expect("创建旧笔记目录");
    std::fs::write(&absolute, body).expect("写入旧笔记夹具");
    let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
        .expect("打开测试目录索引");
    notora_core::scan::scan_workspace(workspace, &catalog).expect("将旧笔记加入索引");
    catalog
        .active_notes()
        .expect("读取已索引文档")
        .into_iter()
        .find(|note| note.relative_path == relative)
        .expect("旧笔记已索引")
        .note_id
}

#[test]
fn encrypted_note_skip_reason_is_visible_before_and_after_first_pull() {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _fixture, replay) =
        setup_before_first_pull(directory.path(), &directory.path().join("profile"));
    replay.lock().expect("模拟一篇加密笔记").first_notebook_listing =
        FirstNotebookListing::Encrypted;
    let skip_summary = "跳过 1 篇（加密笔记 1 篇）";

    desktop.click(PREVIEW_ID);
    assert_eq!(desktop.runtime.view().preview, Some(1));
    let labels = desktop.overview_labels();
    assert!(labels.iter().any(|label| label.contains(skip_summary)), "{labels:?}");

    desktop.click(PULL_ID);
    let view = desktop.runtime.view();
    assert!(view.message.contains(skip_summary), "{}", view.message);
    assert!(view.message.contains("待处理 0 篇"));
    assert!(view.last_success.is_some());
    assert_eq!(desktop.item_state(FIRST_NOTE), &ItemState::Skipped(Disposition::Encrypted));
    assert_eq!(desktop.baseline(SECOND_NOTE).version, "1");
    let labels = desktop.records_labels();
    assert!(labels.iter().any(|label| label.contains("跳过加密笔记")));
    let requests = replay.lock().expect("读取回放请求");
    assert_eq!(requests.requests_for_notes, [SECOND_NOTE]);
    assert_eq!(requests.attachment_reads, 0);
}

#[test]
fn a_legacy_note_marked_ignore_is_counted_as_skipped_in_desktop_preview() {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _fixture, _) =
        setup_before_first_pull(directory.path(), &directory.path().join("profile"));
    let workspace = Workspace::open_or_initialize(directory.path()).expect("打开测试工作区");
    let source = confirmed_source(&workspace);
    let ledger = write_legacy_ledger(&workspace, &source, &[(FIRST_NOTEBOOK, FIRST_NOTE)]);
    let original = std::fs::read(&ledger).expect("记录旧账本字节");

    desktop.click(PREVIEW_ID);
    assert!(desktop.runtime.view().message.contains("待确认 1 篇"));
    desktop.click_legacy_action(|action| {
        matches!(action,
            SyncAction::SetLegacyDecision { object_id, decision: LegacyDecision::Ignore }
                if object_id == FIRST_NOTE
        )
    });
    desktop.click(PREVIEW_ID);
    assert!(desktop.runtime.view().message.contains("新增 1 篇"));
    let skip_summary = "跳过 1 篇（原型导入已忽略 1 篇）";
    assert!(desktop.runtime.view().message.contains(skip_summary));
    assert_eq!(desktop.runtime.view().preview, Some(1));
    desktop.click(PULL_ID);
    assert!(desktop.runtime.view().message.contains(skip_summary));
    assert_eq!(desktop.item_state(FIRST_NOTE), &ItemState::LegacyIgnored);
    assert_eq!(desktop.runtime.view().baselines.len(), 1);
    assert_eq!(desktop.baseline(SECOND_NOTE).version, "1");
    assert_eq!(std::fs::read(ledger).expect("旧账本只读"), original);
}

fn write_legacy_ledger(
    workspace: &Workspace,
    source: &Source,
    objects: &[(&str, &str)],
) -> std::path::PathBuf {
    let path = workspace.metadata_directory().join("note-station.sqlite3");
    let connection = rusqlite::Connection::open(&path).expect("建立旧账本夹具");
    connection
        .execute_batch(
            "CREATE TABLE imported_revision (
            source TEXT, object_id TEXT, version TEXT, PRIMARY KEY (source, object_id, version)
        );",
        )
        .expect("建立旧账本表");
    for &(notebook_id, object_id) in objects {
        let source_key = json!([source.server, source.account, notebook_id]).to_string();
        connection
            .execute("INSERT INTO imported_revision VALUES (?1, ?2, '1')", (source_key, object_id))
            .expect("记录原型导入的版本");
    }
    path
}

#[test]
fn same_named_attachments_with_equal_sizes_keep_separate_offline_controls() {
    use ui::core::{AccessibilityContext, AccessibilityRole, Widget};

    assert_eq!(PDF.len(), OTHER_PDF.len(), "相同大小才能复现重复的附件标签");
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, dsm, replay) =
        setup_before_first_pull(directory.path(), &directory.path().join("profile"));
    replay.lock().expect("提供两份同名 PDF").include_same_named_pdf = true;
    desktop.click(PULL_ID);
    let resources = desktop.baseline(FIRST_NOTE).resources.clone();
    assert_eq!(resources.len(), 2);
    assert!(resources.iter().all(|resource| resource.name == PDF_NAME));
    assert_ne!(resources[0].relative_path, resources[1].relative_path);
    for (resource, bytes) in resources.iter().zip([PDF, OTHER_PDF]) {
        assert_eq!(
            std::fs::read(directory.path().join(&resource.relative_path)).expect("读取各自原件"),
            bytes
        );
    }

    drop(dsm);
    let workspace = Workspace::open_or_initialize(directory.path()).expect("重开原工作区");
    desktop.switch_workspace(&workspace, &directory.path().join("profile"), 2);
    assert_eq!(desktop.runtime.view().phase, SyncPhase::WaitingLogin);
    let labels = desktop.records_labels();
    assert_eq!(labels.iter().filter(|label| label.as_str() == PDF_NAME).count(), 2);
    assert!(labels.iter().any(|label| label.contains("同名附件 1/2")));
    assert!(labels.iter().any(|label| label.contains("同名附件 2/2")));
    let mut nodes = Vec::new();
    desktop
        .settings
        .form
        .collect_accessibility_nodes(&AccessibilityContext::new(0.0, 0.0), &mut nodes);
    for (index, resource) in resources.iter().enumerate() {
        let ordinal = format!("同名附件 {}/2", index + 1);
        let row = nodes
            .iter()
            .find(|node| {
                node.children.iter().any(|child| {
                    child.name.as_deref().is_some_and(|text| text.starts_with(&ordinal))
                })
            })
            .expect("重名标识与打开按钮位于同一附件行");
        let button = row
            .children
            .iter()
            .find(|node| node.role == AccessibilityRole::Button)
            .expect("附件行提供打开按钮");
        assert!(desktop.settings.sync_draft.result_actions.iter().any(|(id, action)| {
            button.id == (*id).into()
                && matches!(action, SyncAction::OpenAttachment(path) if path == &resource.relative_path)
        }));
    }
}

#[test]
fn a_pdf_replaced_during_transfer_is_retried_with_the_latest_listing_digest() {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _fixture, replay) = setup_for_reauthentication(directory.path());
    let initial = desktop.baseline(FIRST_NOTE).clone();
    let unrelated = desktop.baseline(SECOND_NOTE).clone();
    {
        let mut remote = replay.lock().expect("安排下载第 2 版时远端保存第 3 版及新原件");
        remote.first_revision = Some(2);
        remote.include_attachment_manifest_in_list = true;
        remote.listed_pdf_digest = Some(PDF_SHA256);
        remote.changes_after_pdf_reads.push_back(ChangeAfterPdfRead::ReplaceAt {
            version: 3,
            listed_digest: OTHER_PDF_SHA256,
        });
        remote.requests_for_notes.clear();
        remote.attachment_reads = 0;
        remote.note_list_pages = 0;
    }
    desktop.click(PULL_ID);

    let updated = desktop.baseline(FIRST_NOTE);
    assert_eq!(desktop.item_state(FIRST_NOTE), &ItemState::Applied);
    assert_eq!(updated.note_id, initial.note_id);
    assert_eq!(updated.version, "3");
    assert_eq!(desktop.baseline(SECOND_NOTE), &unrelated);
    assert_eq!(
        std::fs::read_to_string(directory.path().join(&updated.relative_path)).expect("读取新正文"),
        "周会正文第 3 版\n"
    );
    assert_eq!(
        std::fs::read(directory.path().join(&updated.resources[0].relative_path))
            .expect("读取新原件"),
        OTHER_PDF
    );
    assert_eq!(
        std::fs::read(directory.path().join(&initial.resources[0].relative_path))
            .expect("读取原有字节"),
        PDF
    );
    let remote = replay.lock().expect("核对目录刷新与附件下载");
    assert_eq!((remote.note_list_pages, remote.attachment_reads), (2, 2));
    assert!(remote.requests_for_notes.iter().all(|id| id == FIRST_NOTE));
}

#[test]
fn a_refreshed_listing_digest_still_rejects_mismatched_pdf_bytes() {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _fixture, replay) = setup_for_reauthentication(directory.path());
    let initial = desktop.baseline(FIRST_NOTE).clone();
    {
        let mut remote = replay.lock().expect("新版清单继续声明旧原件摘要");
        remote.first_revision = Some(2);
        remote.include_attachment_manifest_in_list = true;
        remote.listed_pdf_digest = Some(PDF_SHA256);
        remote
            .changes_after_pdf_reads
            .push_back(ChangeAfterPdfRead::ReplaceAt { version: 3, listed_digest: PDF_SHA256 });
        remote.attachment_reads = 0;
        remote.note_list_pages = 0;
    }
    desktop.click(PULL_ID);

    assert!(matches!(desktop.item_state(FIRST_NOTE), ItemState::Failed(_)));
    assert_eq!(desktop.baseline(FIRST_NOTE), &initial);
    let remote = replay.lock().expect("已重新读清单并复核新原件");
    assert_eq!((remote.note_list_pages, remote.attachment_reads), (2, 2));
}

#[test]
fn a_rename_during_transfer_at_the_same_version_retries_the_updated_title() {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _fixture, replay) = setup_for_reauthentication(directory.path());
    let renamed = "原件下载时更改的标题";
    {
        let mut remote = replay.lock().expect("安排同版本改名");
        remote.first_revision = Some(2);
        remote.changes_after_pdf_reads.push_back(ChangeAfterPdfRead::Rename(renamed));
        remote.attachment_reads = 0;
    }
    desktop.click(PULL_ID);
    assert_eq!(desktop.item_state(FIRST_NOTE), &ItemState::Applied);
    assert_eq!(desktop.baseline(FIRST_NOTE).title, renamed);
    assert_eq!(desktop.baseline(FIRST_NOTE).version, "2");
    assert_eq!(replay.lock().expect("重读同版本的新标题").attachment_reads, 2);
}

#[test]
fn repeated_changes_during_pdf_transfers_keep_the_previous_confirmed_note() {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _fixture, replay) = setup_for_reauthentication(directory.path());
    let initial = desktop.baseline(FIRST_NOTE).clone();
    let full_success = desktop.runtime.view().last_success;
    {
        let mut remote = replay.lock().expect("安排连续两次远端更新");
        remote.first_revision = Some(2);
        remote.changes_after_pdf_reads.extend([3, 4].map(|version| {
            ChangeAfterPdfRead::ReplaceAt { version, listed_digest: OTHER_PDF_SHA256 }
        }));
        remote.attachment_reads = 0;
    }
    desktop.click(PULL_ID);
    assert!(matches!(desktop.item_state(FIRST_NOTE), ItemState::Failed(_)));
    assert_eq!(desktop.baseline(FIRST_NOTE), &initial);
    assert_eq!(desktop.runtime.view().last_success, full_success);
    {
        let remote = replay.lock().expect("本轮至多重试一次");
        assert_eq!(remote.attachment_reads, 2);
        assert_eq!(remote.first_revision, Some(4));
    }
    desktop.click(PULL_ID);
    assert_eq!(desktop.baseline(FIRST_NOTE).version, "4");
    assert_eq!(desktop.baseline(FIRST_NOTE).note_id, initial.note_id);
}

#[test]
fn a_reported_attachment_change_rechecks_only_the_affected_note_at_the_same_version() {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _fixture, replay) = setup_for_reauthentication(directory.path());
    let first = desktop.baseline(FIRST_NOTE).clone();
    let second = desktop.baseline(SECOND_NOTE).clone();
    {
        let mut server = replay.lock().expect("同一远端版本的附件清单增加一份原件");
        server.include_same_named_pdf = true;
        server.include_attachment_manifest_in_list = true;
        server.requests_for_notes.clear();
    }

    desktop.click(PULL_ID);
    assert_eq!(desktop.item_state(FIRST_NOTE), &ItemState::Applied);
    let updated = desktop.baseline(FIRST_NOTE).clone();
    assert_eq!(updated.note_id, first.note_id);
    assert_eq!(updated.version, first.version);
    assert_eq!(updated.resources.len(), 2);
    assert_eq!(desktop.baseline(SECOND_NOTE), &second);
    assert_eq!(
        replay.lock().expect("核对只读取目标详情").requests_for_notes,
        [FIRST_NOTE, FIRST_NOTE]
    );
    let mut originals = updated
        .resources
        .iter()
        .map(|file| std::fs::read(directory.path().join(&file.relative_path)).expect("已归档原件"))
        .collect::<Vec<_>>();
    originals.sort();
    assert_eq!(originals, [OTHER_PDF.to_vec(), PDF.to_vec()]);

    replay.lock().expect("清空详情计数以复核无变化路径").requests_for_notes.clear();
    desktop.click(PULL_ID);
    assert_eq!(desktop.item_state(FIRST_NOTE), &ItemState::Unchanged);
    assert!(replay.lock().expect("清单相同时无详情请求").requests_for_notes.is_empty());
}

#[test]
fn a_list_only_attachment_digest_is_compared_with_the_verified_archive() {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _fixture, replay) = setup_for_reauthentication(directory.path());
    let initial = desktop.baseline(FIRST_NOTE).clone();
    {
        let mut server = replay.lock().expect("同 ID、同长度原件只在列表声明新摘要");
        server.replace_pdf_at_same_id = true;
        server.listed_pdf_digest = Some(OTHER_PDF_SHA256);
        server.include_attachment_manifest_in_list = true;
    }
    desktop.runtime.protect([initial.note_id]);
    desktop.click(PULL_ID);
    assert_eq!(desktop.item_state(FIRST_NOTE), &ItemState::Deferred);

    replay.lock().expect("仅统计暂存完成后的请求").requests_for_notes.clear();
    desktop.click(PULL_ID);
    assert_eq!(desktop.item_state(FIRST_NOTE), &ItemState::Deferred);
    assert!(replay.lock().expect("正在编辑时复用已核实的暂存").requests_for_notes.is_empty());

    desktop.runtime.protect([]);
    desktop.click(PULL_ID);
    assert_eq!(desktop.item_state(FIRST_NOTE), &ItemState::Applied);
    assert!(replay.lock().expect("从已核实暂存发布").requests_for_notes.is_empty());
    let replacement = desktop.baseline(FIRST_NOTE).clone();
    assert_eq!(replacement.version, initial.version);
    assert_ne!(replacement.resources[0].digest, initial.resources[0].digest);
    assert_eq!(
        std::fs::read(directory.path().join(&replacement.resources[0].relative_path))
            .expect("读新归档"),
        OTHER_PDF
    );

    replay.lock().expect("清空详情计数").requests_for_notes.clear();
    desktop.click(PULL_ID);
    assert_eq!(desktop.item_state(FIRST_NOTE), &ItemState::Unchanged);
    assert!(replay.lock().expect("摘要已与归档相符").requests_for_notes.is_empty());
}

#[test]
fn a_new_attachment_hint_replaces_an_obsolete_unpublished_attachment_only_stage() {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _fixture, replay) = setup_for_reauthentication(directory.path());
    let initial = desktop.baseline(FIRST_NOTE).clone();
    {
        let mut server = replay.lock().expect("同一版本首次替换普通附件");
        server.include_attachment_manifest_in_list = true;
        server.replace_pdf_at_same_id = true;
        server.listed_pdf_digest = Some(OTHER_PDF_SHA256);
    }
    desktop.runtime.protect([initial.note_id]);
    desktop.click(PULL_ID);
    assert_eq!(desktop.item_state(FIRST_NOTE), &ItemState::Deferred);
    assert_eq!(desktop.baseline(FIRST_NOTE), &initial);

    {
        let mut server = replay.lock().expect("发布前远端恢复同 ID 的原件");
        server.replace_pdf_at_same_id = false;
        server.listed_pdf_digest = Some(PDF_SHA256);
    }
    desktop.runtime.protect([]);
    desktop.click(PULL_ID);
    assert_eq!(desktop.item_state(FIRST_NOTE), &ItemState::Unchanged);
    assert_eq!(desktop.baseline(FIRST_NOTE), &initial);
}

#[test]
fn an_attachment_download_that_disagrees_with_the_list_digest_keeps_the_old_baseline() {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _fixture, replay) = setup_for_reauthentication(directory.path());
    let initial = desktop.baseline(FIRST_NOTE).clone();
    {
        let mut server = replay.lock().expect("清单已更新，下载仍提供旧内容");
        server.include_attachment_manifest_in_list = true;
        server.listed_pdf_digest = Some(OTHER_PDF_SHA256);
    }

    desktop.click(PULL_ID);
    assert!(matches!(desktop.item_state(FIRST_NOTE), ItemState::Failed(_)));
    assert_eq!(desktop.baseline(FIRST_NOTE), &initial);
    assert_eq!(desktop.item_state(SECOND_NOTE), &ItemState::Unchanged);
    assert_eq!(
        std::fs::read(directory.path().join(&initial.resources[0].relative_path))
            .expect("旧原件仍可读"),
        PDF
    );

    replay.lock().expect("下载开始提供与清单一致的新版").replace_pdf_at_same_id = true;
    desktop.click(PULL_ID);
    assert_eq!(desktop.item_state(FIRST_NOTE), &ItemState::Applied);
    assert_eq!(desktop.baseline(FIRST_NOTE).note_id, initial.note_id);
}

#[test]
fn missing_attachment_can_be_restored_from_the_local_archive_without_dsm_login() {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, dsm, _) = setup_for_reauthentication(directory.path());
    let baseline = desktop.baseline(FIRST_NOTE).clone();
    let attachment = baseline.resources.first().expect("回放笔记有附件");
    let attachment_path = directory.path().join(&attachment.relative_path);
    let note_path = directory.path().join(&baseline.relative_path);
    std::fs::write(&note_path, LOCAL_TEXT).expect("保留用户本地编辑");
    std::fs::remove_file(&attachment_path).expect("移除可打开的附件副本");
    drop(dsm);

    let workspace = Workspace::open_or_initialize(directory.path()).expect("重开原工作区");
    desktop.switch_workspace(&workspace, &directory.path().join("profile"), 2);
    assert_eq!(desktop.runtime.view().phase, SyncPhase::WaitingLogin);
    let labels = desktop.records_labels();
    assert!(labels.iter().any(|label| label == "从本地恢复"));

    let restore_control = |desktop: &DesktopSetup| {
        desktop.settings.sync_draft.result_actions.iter().find_map(|(id, action)| {
            matches!(action, SyncAction::RestoreAttachment(path) if path == &attachment.relative_path)
                .then_some(*id)
        }).expect("本地恢复按钮指向当前附件")
    };
    let replacement = b"user attachment";
    std::fs::write(&attachment_path, replacement).expect("模拟点击前写入另一份本地文件");
    desktop.click(restore_control(&desktop));
    assert!(desktop.runtime.view().message.contains("附件路径已有不同内容"));
    assert_eq!(std::fs::read(&attachment_path).expect("保留后来写入的文件"), replacement);

    std::fs::remove_file(&attachment_path).expect("清除测试用的替换文件");
    desktop.click(CHECK_ATTACHMENTS_ID);
    let _ = desktop.records_labels();
    desktop.click(restore_control(&desktop));
    assert_eq!(std::fs::read(attachment_path).expect("离线恢复本机原件"), PDF);
    assert_eq!(std::fs::read_to_string(note_path).expect("本地正文保留"), LOCAL_TEXT);
    assert_eq!(desktop.baseline(FIRST_NOTE), &baseline);
    assert_eq!(desktop.runtime.view().phase, SyncPhase::WaitingLogin);
}

#[test]
fn a_merge_attachment_can_be_restored_offline_from_sync_records() {
    use notora_sync::engine::ConflictResolution;

    let directory = tempfile::tempdir().expect("创建隔离工作区");
    let (mut desktop, dsm, replay) = setup_for_reauthentication(directory.path());
    let initial = desktop.baseline(FIRST_NOTE).clone();
    let archived = &initial.resources[0];
    let archived_path = directory.path().join(&archived.relative_path);
    let note_path = directory.path().join(&initial.relative_path);
    std::fs::write(&note_path, LOCAL_TEXT).expect("保存独立的本机编辑");
    {
        let mut nas = replay.lock().expect("设置模拟 NAS 的并发版本");
        nas.first_revision = Some(2);
        nas.first_html = Some("<p>NAS 已更换附件</p>");
        nas.replace_pdf_at_same_id = true;
    }
    desktop.click(PULL_ID);
    assert_eq!(desktop.item_state(FIRST_NOTE), &ItemState::Conflict);
    let workspace = Workspace::open_or_initialize(directory.path()).expect("打开测试工作区");
    let store = Store::open(&workspace).expect("打开同步库");
    let source = confirmed_source(&workspace);
    let version = store
        .conflict_snapshot(&source, FIRST_NOTE)
        .expect("读取冲突快照")
        .expect("并发附件修改已记录")
        .version;
    let merged =
        format!("{LOCAL_TEXT}\n\n[合并稿保留原件](<../{}>)\n", archived.relative_path.display());
    let draft = store.save_merge_draft(&source, &version, None, &merged).expect("保存合并稿");
    desktop.runtime.send(SyncAction::ResolveConflict {
        version,
        choice: ConflictResolution::UseMergeDraft(draft.revision),
    });
    desktop.await_snapshot();
    let current = desktop.baseline(FIRST_NOTE).clone();
    assert_eq!(current.note_id, initial.note_id);
    assert_ne!(current.resources, initial.resources);
    assert_eq!(std::fs::read_to_string(&note_path).expect("合并稿已应用"), merged);

    std::fs::remove_file(&archived_path).expect("模拟清理开放的附件副本");
    drop(dsm);
    desktop.switch_workspace(&workspace, &directory.path().join("profile"), 2);
    assert_eq!(desktop.runtime.view().phase, SyncPhase::WaitingLogin);
    let restore_control = |desktop: &mut DesktopSetup| {
        desktop.records_labels();
        desktop.settings.sync_draft.result_actions.iter().find_map(|(id, action)| {
            matches!(action, SyncAction::RestoreAttachment(path) if path == &archived.relative_path)
                .then_some(*id)
        })
    };
    let restore = restore_control(&mut desktop).expect("离线附件列表应提供合并原件的恢复动作");
    desktop.click(restore);
    assert_eq!(std::fs::read(&archived_path).expect("从本机归档恢复旧附件"), PDF);
    assert_eq!(std::fs::read_to_string(&note_path).expect("还原原件后正文保持"), merged);
    assert_eq!(desktop.baseline(FIRST_NOTE), &current);
    assert_eq!(desktop.runtime.view().phase, SyncPhase::WaitingLogin);

    std::fs::write(&note_path, LOCAL_TEXT).expect("从活跃正文删去旧链接");
    std::fs::remove_file(&archived_path).expect("移走可见的旧附件再检查");
    desktop.click(CHECK_ATTACHMENTS_ID);
    assert!(restore_control(&mut desktop).is_none(), "无引用的旧图只留在历史归档");

    std::fs::write(&note_path, &merged).expect("恢复正文中的合并原件链接");
    let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
        .expect("打开笔记目录");
    let moved = move_fixture_note(&workspace, &catalog, current.note_id, "本地/归档".into());
    desktop.runtime.send(SyncAction::ReviewDetach(FIRST_NOTE.into()));
    desktop.await_snapshot();
    let review = desktop.runtime.view().detach_preview.clone().expect("离线预览解除绑定");
    desktop.runtime.send(SyncAction::ConfirmDetach(Box::new(review)));
    desktop.await_snapshot();
    let attachments =
        store.detached_note_attachments(&source, &catalog).expect("读取解除后附件归档");
    let resources = &attachments[&current.note_id].resources;
    assert!(resources.contains(archived));
    assert!(resources.contains(&current.resources[0]), "独立的 NAS 附件也可离线打开");
    assert!(
        desktop.runtime.view().baselines.iter().all(|baseline| baseline.note_id != current.note_id)
    );
    desktop.runtime.send(SyncAction::RestoreAttachment(archived.relative_path.clone()));
    desktop.await_snapshot();
    assert_eq!(std::fs::read(&archived_path).expect("解除后仍可恢复旧附件"), PDF);
    let saved = std::fs::read_to_string(workspace.root().join(&moved)).expect("读取解除后正文");
    let references = notora_core::extract_markdown_path_references(&moved, &saved);
    assert_eq!(references[0].target_relative_path, archived.relative_path);
}

#[test]
fn local_writeback_review_locates_a_complex_block_and_accepts_unrelated_edits() {
    use notora_sync::outbox::Outbox;
    use notora_sync::writeback_review::ReviewState;

    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _fixture, replay) =
        setup_before_first_pull(directory.path(), &directory.path().join("profile"));
    replay.lock().expect("供应带颜色区块的远端正文").first_html =
        Some("<p>第一段</p><div style='color:red'><p>彩色段落</p></div><p>末段</p>");
    desktop.click(PULL_ID);
    let baseline = desktop.baseline(FIRST_NOTE).clone();
    let path = directory.path().join(&baseline.relative_path);
    let original = std::fs::read_to_string(&path).expect("读取本地投影");
    let edited = original.replace("彩色段落", "编辑彩色段落");
    std::fs::write(&path, &edited).expect("保存重叠复杂格式的改动");
    desktop.request_review(SyncAction::PreviewLocalChanges(FIRST_NOTEBOOK.into()));
    desktop.await_snapshot();
    let view = desktop.runtime.view();
    let entry = view
        .local_changes
        .as_ref()
        .expect("本地变更预览")
        .entries()
        .iter()
        .find(|entry| entry.note_id == baseline.note_id)
        .expect("保留待处理的本地笔记");
    let labels = super::tests::painted_sync_form_labels(&mut desktop.settings);
    assert!(labels.iter().any(|label| label.contains("本地正文第 3 行")));
    assert!(matches!(entry.state, ReviewState::Skipped(_)));
    assert_eq!(std::fs::read_to_string(&path).expect("本地编辑仍可读"), edited);
    let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
    let store = Store::open(&workspace).expect("读取同步存储");
    let source = confirmed_source(&workspace);
    assert!(
        Outbox::open(&store)
            .expect("读取发送队列")
            .operations(&source)
            .expect("读取记录")
            .is_empty()
    );

    std::fs::write(&path, original.replace("第一段", "编辑第一段")).expect("保存独立普通段落");
    desktop.request_review(SyncAction::PreviewLocalChanges(FIRST_NOTEBOOK.into()));
    desktop.await_snapshot();
    let view = desktop.runtime.view();
    let entry = view
        .local_changes
        .as_ref()
        .expect("重做本地变更预览")
        .entries()
        .iter()
        .find(|entry| entry.note_id == baseline.note_id)
        .expect("普通段落变更可核对");
    assert!(matches!(entry.state, ReviewState::Changed(_)));
}

#[test]
fn recycle_preview_lists_bound_trash_offline() {
    use notora_sync::outbox::Outbox;

    let directory = tempfile::tempdir().expect("创建测试工作区");
    let profile = directory.path().join("profile");
    let (mut desktop, fixture, _) = setup_before_first_pull(directory.path(), &profile);
    desktop.click(PULL_ID);
    let first = desktop.baseline(FIRST_NOTE).clone();
    let second = desktop.baseline(SECOND_NOTE).clone();
    drop(desktop);
    drop(fixture);

    let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
    let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
        .expect("打开笔记目录");
    let unbound_path = Path::new("本地一/仅本地.md");
    std::fs::write(workspace.root().join(unbound_path), "仅保存在此工作区")
        .expect("准备未绑定笔记");
    notora_core::scan::scan_workspace(&workspace, &catalog).expect("索引本机笔记");
    let unbound = catalog
        .active_notes()
        .expect("读取目录")
        .into_iter()
        .find(|note| note.relative_path == unbound_path)
        .expect("未绑定笔记已索引");
    for note in [&first, &second] {
        notora_core::move_to_trash(&workspace, &catalog, note.note_id).expect("仅移动到本机回收站");
    }
    notora_core::move_to_trash(&workspace, &catalog, unbound.note_id).expect("回收未绑定笔记");
    let mut offline = DesktopSetup::open(&workspace, &profile, None);
    assert!(!offline.runtime.view().connected);
    offline.click(MAINTENANCE_ID);
    let labels = super::tests::painted_sync_form_labels(&mut offline.settings);
    assert!(labels.iter().any(|label| label == "查看回收预览"));
    let open = |desktop: &mut DesktopSetup| {
        let control = local_review_control(desktop, |action| {
            matches!(action, SyncAction::PreviewRecycleBatch)
        });
        desktop.click(control);
    };
    let close = |desktop: &mut DesktopSetup| {
        let control = local_review_control(desktop, |action| {
            matches!(action, SyncAction::DismissRecycleBatch)
        });
        desktop.click(control);
        assert!(desktop.runtime.view().recycle_preview.is_none());
    };
    open(&mut offline);
    let view = offline.runtime.view();
    let entries = view.recycle_preview.as_ref().expect("打开离线预览");
    assert_eq!(entries.len(), 2, "未绑定笔记不涉及远端对象");
    for baseline in [&first, &second] {
        let entry =
            entries.iter().find(|entry| entry.note_id == baseline.note_id).expect("列出绑定对象");
        assert_eq!(entry.remote.object_id, baseline.object_id);
        assert_eq!(entry.remote.version, baseline.version);
        assert_eq!(entry.state, RecycleReviewState::Blocked(DeferredReason::RecyclingDisabled));
    }
    let labels = super::tests::painted_sync_form_labels(&mut offline.settings);
    assert!(labels.iter().any(|label| label == "回收同步预览"));
    assert!(labels.iter().any(|label| label.contains("回收仅在本机生效")));
    assert!(
        labels.iter().any(|label| label.contains(FIRST_NOTE) && label.contains("上次确认版本"))
    );
    assert!(
        labels.iter().any(|label| label.contains(SECOND_NOTE) && label.contains("上次确认版本"))
    );
    close(&mut offline);
    notora_core::restore_from_trash(&workspace, &catalog, first.note_id).expect("在本机恢复第一篇");
    open(&mut offline);
    let entries = offline.runtime.view().recycle_preview.as_ref().expect("重新预览");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].note_id, second.note_id);

    close(&mut offline);
    notora_core::restore_from_trash(&workspace, &catalog, second.note_id)
        .expect("在本机恢复第二篇");
    open(&mut offline);
    assert!(offline.runtime.view().recycle_preview.as_ref().expect("打开空预览").is_empty());
    let labels = super::tests::painted_sync_form_labels(&mut offline.settings);
    assert!(labels.iter().any(|label| label == "本机回收站中没有已绑定的笔记。"));
    close(&mut offline);

    let store = Store::open(&workspace).expect("读取同步库");
    let source = confirmed_source(&workspace);
    assert!(
        Outbox::open(&store)
            .expect("读取待发送队列")
            .operations(&source)
            .expect("读取操作")
            .is_empty()
    );
    assert_eq!(offline.baseline(FIRST_NOTE), &first);
    assert_eq!(offline.baseline(SECOND_NOTE), &second);
}

#[test]
fn format_overlap_offers_to_save_a_simplified_copy_offline() {
    use notora_sync::outbox::Outbox;
    use notora_sync::writeback_review::{ReviewState, SkipReason};

    let directory = tempfile::tempdir().expect("创建测试工作区");
    let profile = directory.path().join("profile");
    let (mut desktop, fixture, replay) = setup_before_first_pull(directory.path(), &profile);
    {
        let mut server = replay.lock().expect("供应有颜色的正文和两份同名附件");
        server.first_html =
            Some("<p>第一段</p><div style='color:red'><p>彩色段落</p></div><p>末段</p>");
        server.include_same_named_pdf = true;
    }
    desktop.click(PULL_ID);
    let baseline = desktop.baseline(FIRST_NOTE).clone();
    let path = directory.path().join(&baseline.relative_path);
    let original = std::fs::read_to_string(&path).expect("读取本地投影");
    let edited = original.replace("彩色段落", "编辑彩色段落");
    let archived_resource = &baseline.resources[0].relative_path;
    let archive_link = archived_resource
        .iter()
        .map(|part| part.to_str().expect("夹具附件路径为 UTF-8"))
        .collect::<Vec<_>>()
        .join("/");
    let edited =
        format!("{}\n\n[材料](本地附件.pdf) [NAS 原件](<../{archive_link}>)\n", edited.trim_end());
    std::fs::write(&path, &edited).expect("保存重叠复杂格式的改动");
    let attachment = path.with_file_name("本地附件.pdf");
    std::fs::write(&attachment, b"attachment A").expect("写入所选附件");
    drop(desktop);
    drop(fixture);

    let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
    let mut offline = DesktopSetup::open(&workspace, &profile, None);
    assert!(!offline.runtime.view().connected);
    offline.overview_labels();
    let preview = local_review_control(
        &mut offline,
        |action| matches!(action, SyncAction::PreviewLocalChanges(book) if book == FIRST_NOTEBOOK),
    );
    offline.click(preview);
    let labels = super::tests::painted_sync_form_labels(&mut offline.settings);
    assert!(labels.iter().any(|label| label == "另存简化副本"));
    let copy_control = |offline: &mut DesktopSetup| {
        local_review_control(
            offline,
            |action| matches!(action, SyncAction::PreserveSimplifiedCopy { note_id, .. } if *note_id == baseline.note_id),
        )
    };

    let store = Store::open(&workspace).expect("打开同步数据库");
    let source = confirmed_source(&workspace);
    for resource in &baseline.resources {
        std::fs::remove_file(workspace.root().join(&resource.relative_path))
            .expect("仅保留同步库存档的原件");
    }
    std::fs::write(&attachment, b"attachment B").expect("确认前替换同大小附件");
    let copy = copy_control(&mut offline);
    offline.click(copy);
    assert!(offline.runtime.view().message.contains("重新预览"));
    assert!(store.local_conflict_copy_note_ids().expect("检查旧确认").is_empty());

    offline.request_review(SyncAction::PreviewLocalChanges(FIRST_NOTEBOOK.into()));
    offline.await_snapshot();
    for _ in 0..2 {
        let copy = copy_control(&mut offline);
        offline.click(copy);
        assert!(offline.runtime.view().message.contains("已保存简化副本"));
    }
    let copies = store.local_conflict_copy_note_ids().expect("读取离线副本记录");
    assert_eq!(copies.len(), 1, "重复点击复用同一副本");
    let copy_id = *copies.iter().next().expect("已另存简化副本");
    assert_ne!(copy_id, baseline.note_id);
    assert_copied_format_revision(&workspace, copy_id, &path, &edited, &attachment);
    assert_eq!(offline.baseline(FIRST_NOTE), &baseline);
    assert!(store.conflicts(&source).expect("检查冲突记录").is_empty());
    assert!(
        Outbox::open(&store).expect("读取队列").operations(&source).expect("读取操作").is_empty()
    );

    offline.request_review(SyncAction::PreviewLocalChanges(FIRST_NOTEBOOK.into()));
    offline.await_snapshot();
    let view = offline.runtime.view();
    let review = view.local_changes.as_ref().expect("预览已另存的副本");
    assert!(review.entries().iter().any(|entry| {
        entry.note_id == copy_id
            && entry.state == ReviewState::Skipped(SkipReason::LocalConflictCopy)
    }));
}

fn local_review_control(
    desktop: &mut DesktopSetup,
    matches_action: impl Fn(&SyncAction) -> bool,
) -> WidgetId {
    let _ = super::tests::painted_sync_form_labels(&mut desktop.settings);
    desktop
        .settings
        .sync_draft
        .result_actions
        .iter()
        .find_map(|(id, action)| matches_action(action).then_some(*id))
        .expect("预览显示所需的动作")
}

fn assert_copied_format_revision(
    workspace: &Workspace,
    copy_id: notora_core::NoteId,
    original: &Path,
    expected_body: &str,
    original_attachment: &Path,
) {
    let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
        .expect("打开笔记目录");
    let copy = catalog.active_note(copy_id).expect("读取笔记").expect("副本拥有独立目录身份");
    assert!(copy.title.ends_with("（简化副本）"));
    let copy_body =
        std::fs::read_to_string(workspace.root().join(&copy.relative_path)).expect("读取简化副本");
    let copied_links =
        notora_core::extract_markdown_path_references(&copy.relative_path, &copy_body);
    let [local, archived, standalone] = copied_links.as_slice() else {
        panic!("副本应保留原有两处附件链接，以及独立 NAS 附件链接")
    };
    let copied_attachment = workspace.root().join(&local.target_relative_path);
    assert_ne!(copied_attachment, original_attachment);
    assert_eq!(std::fs::read(copied_attachment).expect("读取独立附件"), b"attachment B");
    assert_eq!(
        std::fs::read(workspace.root().join(&archived.target_relative_path))
            .expect("使用同步库存档复制 NAS 原件"),
        PDF
    );
    assert_ne!(standalone.target_relative_path, archived.target_relative_path);
    assert_eq!(
        std::fs::read(workspace.root().join(&standalone.target_relative_path))
            .expect("使用同步库存档复制未嵌入正文的同名 NAS 原件"),
        OTHER_PDF
    );
    assert!(copy_body.contains("编辑彩色段落"));
    assert!(!copy_body.contains("<div"));
    assert_eq!(std::fs::read_to_string(original).expect("读取原始编辑"), expected_body);
}

#[test]
fn unavailable_mapping_without_local_notes_does_not_complete_the_read_only_review() {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let profile = tempfile::tempdir().expect("在工作区之外创建测试设备配置");
    let (mut desktop, _fixture, replay) = setup_before_first_pull(directory.path(), profile.path());
    replay.lock().expect("首次拉取前撤销共享访问").first_notebook_listing =
        FirstNotebookListing::Unavailable;

    desktop.click(PULL_ID);
    let view = desktop.runtime.view();
    assert_eq!(view.baselines.len(), 1);
    assert_eq!(view.baselines[0].object_id, SECOND_NOTE);
    assert!(view.last_success.is_none());
    assert!(view.write_review_required);
    assert!(view.short_status().as_deref().is_some_and(|status| status.contains("笔记本不可访问")));

    replay.lock().expect("恢复共享访问").first_notebook_listing = FirstNotebookListing::Visible;
    desktop.click(PULL_ID);
    let view = desktop.runtime.view();
    assert_eq!(view.baselines.len(), 2);
    assert!(view.last_success.is_some());
    assert!(!view.write_review_required);
}

#[test]
fn revoked_notebook_access_keeps_local_copies_and_continues_other_mappings() {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _fixture, replay) = setup_for_reauthentication(directory.path());
    let local = desktop.baseline(FIRST_NOTE).clone();
    let attachment_path = directory.path().join(&local.resources[0].relative_path);
    let last_full_success = desktop.runtime.view().last_success;
    {
        let mut server = replay.lock().expect("模拟首个笔记本撤权");
        server.first_notebook_listing = FirstNotebookListing::Unavailable;
        server.first_revision = Some(2);
        server.second_revision = Some(2);
        server.requests_for_notes.clear();
    }

    desktop.click(PULL_ID);
    assert_eq!(desktop.baseline(SECOND_NOTE).version, "2");
    assert_eq!(desktop.baseline(FIRST_NOTE), &local);
    assert_eq!(std::fs::read(attachment_path).expect("撤权后可读本地原件"), PDF);
    assert_eq!(desktop.runtime.view().last_success, last_full_success);
    assert_eq!(desktop.item_state(FIRST_NOTE), &ItemState::NotebookUnavailable);
    assert!(!desktop.runtime.view().notebook_is_available(FIRST_NOTEBOOK));
    let labels = desktop.records_labels();
    assert!(labels.iter().any(|label| label.contains("笔记本当前不可访问")));
    assert_eq!(replay.lock().expect("核对详情读取").requests_for_notes, [SECOND_NOTE]);

    replay.lock().expect("恢复笔记本访问但隐藏单篇笔记").first_notebook_listing =
        FirstNotebookListing::MissingNote;
    desktop.runtime.send(SyncAction::Retry(FIRST_NOTE.into()));
    desktop.await_snapshot();
    assert_eq!(desktop.item_state(FIRST_NOTE), &ItemState::MissingRemote);
    replay.lock().expect("恢复单篇笔记可见性").first_notebook_listing =
        FirstNotebookListing::Visible;
    desktop.click(PULL_ID);
    assert_eq!(desktop.baseline(FIRST_NOTE).version, "2");
    assert_eq!(desktop.baseline(FIRST_NOTE).note_id, local.note_id);
}

#[test]
fn dsm_recycle_parent_preserves_the_original_mapping_and_conflicts_with_saved_changes() {
    use notora_sync::engine::{ConflictRemoteState, Disposition};

    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _fixture, replay) = setup_for_reauthentication(directory.path());
    let baseline = desktop.baseline(FIRST_NOTE).clone();
    let note_path = directory.path().join(&baseline.relative_path);
    let attachment_path = directory.path().join(&baseline.resources[0].relative_path);
    {
        let mut server = replay.lock().expect("模拟 NAS 将笔记移入回收站");
        server.first_notebook_listing = FirstNotebookListing::Recycled { listed: true };
        server.requests_for_notes.clear();
    }

    let skip_summary = "跳过 1 篇（远端已回收 1 篇）";
    desktop.click(PREVIEW_ID);
    assert!(desktop.runtime.view().message.contains(skip_summary));

    desktop.click(PULL_ID);
    assert!(desktop.runtime.view().message.contains(skip_summary));
    assert_eq!(desktop.item_state(FIRST_NOTE), &ItemState::Skipped(Disposition::Recycled));
    let visible_item = desktop
        .runtime
        .view()
        .items
        .iter()
        .find(|item| item.object_id == FIRST_NOTE)
        .expect("已绑定笔记仍归入原映射");
    assert_eq!(visible_item.notebook_id, FIRST_NOTEBOOK);
    assert_eq!(desktop.baseline(FIRST_NOTE), &baseline);
    assert!(replay.lock().expect("清单已确认回收，无须详情").requests_for_notes.is_empty());
    let labels = desktop.records_labels();
    assert!(labels.iter().any(|label| label.contains("远端已回收，本地文件已保留")));

    std::fs::write(&note_path, LOCAL_TEXT).expect("在本地继续保存已回收的笔记");
    replay.lock().expect("模拟回收笔记不出现在普通清单中").first_notebook_listing =
        FirstNotebookListing::Recycled { listed: false };
    desktop.runtime.send(SyncAction::Retry(FIRST_NOTE.into()));
    desktop.await_snapshot();
    assert_eq!(desktop.item_state(FIRST_NOTE), &ItemState::Conflict);
    assert!(!desktop.runtime.view().message.contains(skip_summary));
    let workspace = Workspace::open_or_initialize(directory.path()).expect("打开原工作区");
    let store = Store::open(&workspace).expect("读取原同步库");
    let source = confirmed_source(&workspace);
    let conflict = store.conflicts(&source).expect("读取回收冲突").pop().expect("保存冲突");
    assert_eq!(conflict.remote_state, ConflictRemoteState::Recycled);
    assert_eq!(conflict.remote.notebook_id, RECYCLE_PARENT);
    assert_eq!(conflict.base.as_ref(), Some(&baseline));
    assert_eq!(std::fs::read_to_string(&note_path).expect("本地正文仍可读"), LOCAL_TEXT);
    assert_eq!(std::fs::read(&attachment_path).expect("原附件仍可读"), PDF);
    assert_eq!(replay.lock().expect("仅按已绑定对象核对回收状态").requests_for_notes, [FIRST_NOTE]);

    {
        let mut server = replay.lock().expect("模拟从 NAS 回收站恢复");
        server.first_notebook_listing = FirstNotebookListing::Visible;
        server.first_revision = Some(2);
    }
    desktop.click(PULL_ID);
    let restored = store.conflicts(&source).expect("读取恢复后的冲突").pop().expect("保留两端版本");
    assert_eq!(restored.remote_state, ConflictRemoteState::Active);
    assert_eq!(restored.remote.notebook_id, FIRST_NOTEBOOK);
    assert_eq!(restored.remote.note_id, baseline.note_id);
    assert_eq!(std::fs::read_to_string(note_path).expect("恢复后仍保留本地正文"), LOCAL_TEXT);
    assert_eq!(std::fs::read(attachment_path).expect("恢复后仍可读原附件"), PDF);
}

#[test]
fn a_conflicting_note_remains_retryable_when_the_next_remote_read_fails() {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _fixture, replay) = setup_for_reauthentication(directory.path());
    let baseline = desktop.baseline(SECOND_NOTE).clone();
    let local_path = directory.path().join(&baseline.relative_path);
    std::fs::write(&local_path, LOCAL_TEXT).expect("保存本地修改");
    replay.lock().expect("设置远端并发修改").second_revision = Some(2);
    desktop.click(PULL_ID);
    assert_eq!(desktop.item_state(SECOND_NOTE), &ItemState::Conflict);

    let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
    let store = Store::open(&workspace).expect("打开同步数据库");
    let source = confirmed_source(&workspace);
    let read_conflict = || {
        store
            .conflict_snapshot(&source, SECOND_NOTE)
            .expect("读取冲突记录")
            .expect("冲突快照应保留")
            .version
    };
    let previous_conflict = read_conflict();
    {
        let mut server = replay.lock().expect("模拟远端再次保存及一次详情错误");
        server.second_revision = Some(3);
        server.deny_next_details.insert(SECOND_NOTE);
    }

    desktop.click(PULL_ID);

    assert!(matches!(desktop.item_state(SECOND_NOTE), ItemState::Failed(_)));
    assert!(desktop.runtime.view().failed_pull_ids().eq([SECOND_NOTE]));
    assert_eq!(
        desktop.runtime.view().short_status().as_deref(),
        Some("同步待处理 · 1 项冲突 · 1 项失败")
    );
    desktop.settings.set_input(SettingsOverlayInput {
        sync: desktop.runtime.view().clone(),
        current_sync_note: Some(crate::settings_overlay::CurrentSyncNote {
            note_id: baseline.note_id,
            saved_locally_modified: true,
        }),
        ..Default::default()
    });
    let details = desktop.current_note_labels();
    assert!(details.iter().any(|label| label.contains("已保留冲突快照 · 有本地修改")));
    assert!(details.iter().any(|label| label == "查看冲突"));
    assert!(details.iter().any(|label| label == "重试此项"));
    let labels = desktop.records_labels();
    for label in ["重试失败项", "重试此项", "查看冲突"] {
        assert!(labels.iter().any(|rendered| rendered == label), "应显示{label}");
    }
    assert!(desktop.settings.sync_draft.result_actions.values().any(|action| {
        matches!(action, SyncAction::OpenNote(note_id) if *note_id == baseline.note_id)
    }));
    assert_eq!(read_conflict(), previous_conflict);
    replay.lock().expect("开始记录批量重试范围").requests_for_notes.clear();

    desktop.click(RETRY_FAILED_ID);

    assert_eq!(desktop.item_state(SECOND_NOTE), &ItemState::Conflict);
    assert_eq!(read_conflict().remote_version, "3");
    assert_eq!(desktop.baseline(SECOND_NOTE), &baseline);
    assert_eq!(std::fs::read_to_string(local_path).expect("本地正文仍然可读"), LOCAL_TEXT);
    let requests = &replay.lock().expect("核对重试范围").requests_for_notes;
    assert!(!requests.is_empty());
    assert!(requests.iter().all(|object_id| object_id == SECOND_NOTE));
}

#[test]
fn conflict_center_requires_local_restore_before_adopting_the_remote_version() {
    use notora_sync::engine::ConflictResolution;

    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _fixture, replay) = setup_for_reauthentication(directory.path());
    let baseline = desktop.baseline(SECOND_NOTE).clone();
    let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
    let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
        .expect("打开本机笔记目录");
    let original = workspace.root().join(&baseline.relative_path);
    std::fs::write(&original, LOCAL_TEXT).expect("回收前保存本机版本");
    let trashed =
        notora_core::move_to_trash(&workspace, &catalog, baseline.note_id).expect("回收原笔记");
    replay.lock().expect("模拟独立的远端修改").second_revision = Some(2);
    desktop.click(PULL_ID);
    assert_eq!(desktop.item_state(SECOND_NOTE), &ItemState::Conflict);
    desktop.request_review(SyncAction::InspectConflict(SECOND_NOTE.into()));
    desktop.await_snapshot();

    let labels = super::tests::painted_sync_form_labels(&mut desktop.settings);
    assert!(labels.iter().any(|label| label.contains("从本机回收站恢复")));
    assert!(!labels.iter().any(|label| label == "采用远端版"));
    assert!(labels.iter().any(|label| label == "打开远端版"));
    let blocked = desktop.runtime.view().conflict_review.as_ref().expect("当前冲突存在");
    let version = blocked.latest.clone();
    replay.lock().expect("仅核对过期应用操作的请求").requests_for_notes.clear();
    desktop
        .runtime
        .send(SyncAction::ResolveConflict { version, choice: ConflictResolution::AdoptRemote });
    desktop.await_snapshot();
    assert!(desktop.runtime.view().message.contains("从本机回收站恢复"));
    assert!(replay.lock().expect("过期操作无需请求 NAS").requests_for_notes.is_empty());
    assert_eq!(
        std::fs::read_to_string(workspace.root().join(&trashed.trash_relative_path))
            .expect("从回收站读取保存的版本"),
        LOCAL_TEXT
    );

    notora_core::restore_from_trash(&workspace, &catalog, baseline.note_id)
        .expect("本机恢复原笔记");
    desktop.runtime.send(SyncAction::Retry(SECOND_NOTE.into()));
    desktop.await_snapshot();
    let labels = super::tests::painted_sync_form_labels(&mut desktop.settings);
    assert!(labels.iter().any(|label| label == "采用远端版"));
    let adopt = desktop
        .settings
        .sync_draft
        .result_actions
        .iter()
        .find_map(|(id, action)| {
            matches!(
                action,
                SyncAction::ResolveConflict { choice: ConflictResolution::AdoptRemote, .. }
            )
            .then_some(*id)
        })
        .expect("恢复后可以通过同步中心应用远端版");
    desktop.click(adopt);
    assert_eq!(desktop.baseline(SECOND_NOTE).note_id, baseline.note_id);
    assert_eq!(desktop.baseline(SECOND_NOTE).version, "2");
    assert_eq!(std::fs::read_to_string(original).expect("读取已采用正文"), "周会正文第 2 版\n");
}

#[test]
fn unified_review_only_applies_one_and_retains_other_selections() {
    exercise_two_conflicts(false);
}

#[test]
fn unified_review_skips_a_changed_note_without_blocking_the_rest_of_the_batch() {
    exercise_two_conflicts(true);
}

fn exercise_two_conflicts(batch: bool) {
    use crate::note_station::review::Decision;
    use issues::Command;
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _fixture, replay) = setup_for_reauthentication(directory.path());
    let first = desktop.baseline(FIRST_NOTE).clone();
    let second = desktop.baseline(SECOND_NOTE).clone();
    for base in [&first, &second] {
        std::fs::write(directory.path().join(&base.relative_path), LOCAL_TEXT)
            .expect("编辑同名笔记");
    }
    {
        let mut remote = replay.lock().expect("制造两个冲突");
        remote.first_revision = Some(2);
        remote.second_revision = Some(2);
    }
    desktop.click(PULL_ID);
    desktop.overview_labels();
    desktop.click(center::ISSUES_ID);
    desktop.review_action(|action| matches!(action,Command::Select(ids) if ids.len()==2));
    desktop.review_action(|action| matches!(action, Command::Bulk(Decision::Remote)));
    if batch {
        desktop.review_action(|action| matches!(action, Command::Selected));
        replay.lock().expect("第一篇在预览后更新").first_revision = Some(3);
    } else {
        desktop
            .review_action(|action| matches!(action,Command::Inspect(id) if *id==second.note_id));
        desktop.review_action(|action| matches!(action, Command::Single));
    }
    desktop.review_action(|action| matches!(action, Command::Approve));
    desktop.review_action(|action| matches!(action, Command::Apply));
    desktop.review_action(|action| matches!(action, Command::List));
    let labels = super::tests::painted_sync_form_labels(&mut desktop.settings);
    if batch {
        let report = desktop.runtime.view().review.report.as_ref().expect("批量结果");
        assert_eq!(report.outcomes.len(), 2);
        assert!(
            report.outcomes.iter().any(|o| o.note_id == first.note_id && o.result.is_err()),
            "{report:?}"
        );
        assert!(
            report.outcomes.iter().any(|o| o.note_id == second.note_id && o.result.is_ok()),
            "{report:?}"
        );
    } else {
        assert!(labels.iter().any(|s| s == "预览所选 1 篇"), "{labels:?}");
    }
    assert_eq!(desktop.item_state(SECOND_NOTE), &ItemState::Applied);
    assert_eq!(desktop.item_state(FIRST_NOTE), &ItemState::Conflict);
    assert_eq!(
        std::fs::read_to_string(directory.path().join(first.relative_path)).expect("保留本机版"),
        LOCAL_TEXT
    );
}

#[test]
fn unified_review_keeps_conflicts_out_of_the_activity_log_entry() {
    use issues::Command;
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _fixture, replay) = setup_for_reauthentication(directory.path());
    let path = desktop.baseline(SECOND_NOTE).relative_path.clone();
    std::fs::write(directory.path().join(path), LOCAL_TEXT).expect("本机保存");
    replay.lock().expect("创建并发版本").second_revision = Some(2);
    desktop.click(PULL_ID);
    let labels = desktop.overview_labels();
    assert!(labels.iter().any(|label| label == "处理问题"), "{labels:?}");
    assert!(labels.iter().any(|label| label == "查看记录"), "{labels:?}");
    desktop.records_labels();
    let inspect = desktop
        .settings
        .sync_draft
        .result_actions
        .iter()
        .find_map(|(id, action)| {
            matches!(action, SyncAction::InspectConflict(object) if object == SECOND_NOTE)
                .then_some(*id)
        })
        .expect("记录可直接进入同一比较页");
    desktop.click(inspect);
    assert!(desktop.settings.shows_sync_issues());
    let labels = super::tests::painted_sync_form_labels(&mut desktop.settings);
    assert!(labels.iter().any(|s| s == "仅处理这篇"), "{labels:?}");
    desktop.settings.navigate_back();
    desktop.overview_labels();
    desktop.click(center::ISSUES_ID);
    let labels = super::tests::painted_sync_form_labels(&mut desktop.settings);
    assert!(labels.iter().any(|s| s == "比较版本"), "{labels:?}");
    desktop.review_action(|action| matches!(action, Command::Inspect(_)));
    let labels = super::tests::painted_sync_form_labels(&mut desktop.settings);
    assert!(labels.iter().any(|s| s.contains("周会正文第 2 版")), "{labels:?}");
    desktop.review_action(|action| matches!(action, Command::Base));
    desktop.review_action(|action| {
        matches!(action, Command::Decide(crate::note_station::review::Decision::Remote))
    });
    desktop.review_action(|action| matches!(action, Command::Single));
    desktop.review_action(|action| matches!(action, Command::Approve));
    replay.lock().expect("确认前更新群晖").second_revision = Some(3);
    desktop.review_action(|action| matches!(action, Command::Apply));
    assert_eq!(desktop.item_state(SECOND_NOTE), &ItemState::Conflict);
    let report = desktop.runtime.view().review.report.as_ref().expect("处理结果");
    assert!(report.outcomes[0].result.is_err());
    desktop.review_action(|action| matches!(action, Command::Inspect(_)));
    let labels = super::tests::painted_sync_form_labels(&mut desktop.settings);
    assert!(labels.iter().any(|s| s.contains("周会正文第 3 版")), "{labels:?}");
    desktop.review_action(|action| matches!(action, Command::Add));
    desktop.review_action(|action| matches!(action, Command::Selected));
    desktop.review_action(|action| matches!(action, Command::Apply));
    let report = desktop.runtime.view().review.report.as_ref().expect("处理结果");
    assert!(report.outcomes[0].result.is_ok(), "{report:?}");
    assert_eq!(desktop.item_state(SECOND_NOTE), &ItemState::Applied);
    assert_eq!(desktop.runtime.view().review.history.len(), 2);
    desktop.review_action(|action| matches!(action, Command::List));
    desktop.review_action(|action| matches!(action, Command::History));
    let history = super::tests::painted_sync_form_labels(&mut desktop.settings);
    assert!(history.iter().any(|label| label == "处理前的本机版"), "{history:?}");
    assert!(history.iter().any(|label| label == "处理前的群晖版"), "{history:?}");
}

impl DesktopSetup {
    fn review_action(&mut self, matches: impl Fn(&issues::Command) -> bool) {
        let labels = super::tests::painted_sync_form_labels(&mut self.settings);
        let (id, action) = self
            .settings
            .sync_draft
            .issues
            .controls
            .iter()
            .find(|(_, command)| matches(command))
            .unwrap_or_else(|| panic!("未找到处理入口 {labels:?}"));
        let event = match action {
            issues::Command::Approve | issues::Command::Select(_) => {
                ControlAction::Toggled { id: *id, checked: true }
            }
            _ => ControlAction::Activated { id: *id },
        };
        self.control(event);
    }
}

#[test]
fn connected_conflict_copy_rechecks_the_selected_remote_version() {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _fixture, replay) = setup_for_reauthentication(directory.path());
    let baseline = desktop.baseline(SECOND_NOTE).clone();
    let original = directory.path().join(&baseline.relative_path);
    std::fs::write(&original, LOCAL_TEXT).expect("本机保存");
    replay.lock().expect("创建远端并发版本").second_revision = Some(2);
    desktop.click(PULL_ID);

    let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
    let store = Store::open(&workspace).expect("打开同步数据库");
    let source = confirmed_source(&workspace);
    let selected = || {
        store
            .conflict_snapshot(&source, SECOND_NOTE)
            .expect("读取冲突")
            .expect("保留已选冲突")
            .version
    };
    let before_remote_save = selected();
    replay.lock().expect("确认前再次保存远端").second_revision = Some(3);
    desktop.runtime.send(SyncAction::PreserveConflictCopy(before_remote_save.clone()));
    desktop.await_snapshot();
    assert!(
        store.local_conflict_copy_note_ids().expect("读取副本记录").is_empty(),
        "过期远端确认不能创建副本"
    );
    assert!(desktop.runtime.view().message.contains("远端笔记"));
    assert_eq!(selected(), before_remote_save);
    assert_eq!(std::fs::read_to_string(&original).expect("读取本机原件"), LOCAL_TEXT);

    desktop.click(PULL_ID);
    let refreshed = selected();
    assert_eq!(refreshed.remote_version, "3");
    desktop.runtime.send(SyncAction::PreserveConflictCopy(refreshed.clone()));
    desktop.await_snapshot();
    let copies = store.local_conflict_copy_note_ids().expect("读取新副本");
    assert_eq!(copies.len(), 1);
    assert!(!copies.contains(&baseline.note_id));

    replay.lock().expect("创建副本后再修改远端").second_revision = Some(4);
    desktop.runtime.send(SyncAction::PreserveConflictCopy(refreshed));
    desktop.await_snapshot();
    assert!(desktop.runtime.view().message.contains("已保存本地副本"));
    assert_eq!(store.local_conflict_copy_note_ids().expect("原副本保持独立"), copies);
    assert_eq!(std::fs::read_to_string(original).expect("核对本机原件"), LOCAL_TEXT);
}

#[test]
fn connected_recycled_conflict_copy_rechecks_the_explicit_recycle_state() {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _fixture, replay) = setup_for_reauthentication(directory.path());
    let baseline = desktop.baseline(FIRST_NOTE).clone();
    let original = directory.path().join(&baseline.relative_path);
    std::fs::write(&original, LOCAL_TEXT).expect("本机保存");
    replay.lock().expect("远端回收笔记").first_notebook_listing =
        FirstNotebookListing::Recycled { listed: true };
    desktop.click(PULL_ID);

    let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
    let store = Store::open(&workspace).expect("打开同步数据库");
    let source = confirmed_source(&workspace);
    let selected = store
        .conflict_snapshot(&source, FIRST_NOTE)
        .expect("读取回收冲突")
        .expect("回收冲突已归档")
        .version;

    replay.lock().expect("确认前 NAS 恢复笔记").first_notebook_listing =
        FirstNotebookListing::Visible;
    desktop.runtime.send(SyncAction::PreserveConflictCopy(selected.clone()));
    desktop.await_snapshot();
    assert!(
        store.local_conflict_copy_note_ids().expect("读取副本记录").is_empty(),
        "已恢复的远端笔记使回收确认过期"
    );
    assert!(desktop.runtime.view().message.contains("远端笔记"));

    replay.lock().expect("再次明确回收").first_notebook_listing =
        FirstNotebookListing::Recycled { listed: false };
    desktop.runtime.send(SyncAction::PreserveConflictCopy(selected));
    desktop.await_snapshot();
    assert!(desktop.runtime.view().message.contains("已保存本地副本"));
    assert_eq!(store.local_conflict_copy_note_ids().expect("读取新副本").len(), 1);
    assert_eq!(std::fs::read_to_string(original).expect("核对本机原件"), LOCAL_TEXT);
}

#[test]
fn offline_conflict_copy_can_be_created_from_the_current_archived_snapshot() {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, fixture, replay) = setup_for_reauthentication(directory.path());
    let original = directory.path().join(&desktop.baseline(SECOND_NOTE).relative_path);
    std::fs::write(&original, LOCAL_TEXT).expect("本机保存");
    replay.lock().expect("创建远端并发版本").second_revision = Some(2);
    desktop.click(PULL_ID);
    drop(desktop);
    drop(fixture);

    let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
    let store = Store::open(&workspace).expect("打开同步数据库");
    let source = confirmed_source(&workspace);
    let selected = store
        .conflict_snapshot(&source, SECOND_NOTE)
        .expect("读取本机冲突归档")
        .expect("存在仍待处理的冲突")
        .version;
    let mut offline = DesktopSetup::open(&workspace, &directory.path().join("profile"), None);
    assert!(!offline.runtime.view().connected);
    offline.runtime.send(SyncAction::PreserveConflictCopy(selected));
    offline.await_snapshot();
    assert!(offline.runtime.view().message.contains("已保存本地副本"));
    assert_eq!(store.local_conflict_copy_note_ids().expect("读取离线副本").len(), 1);
    assert_eq!(std::fs::read_to_string(original).expect("核对本机原件"), LOCAL_TEXT);
}

#[test]
fn recycled_note_conflict_archives_a_new_local_attachment_and_its_later_replacement() {
    use notora_sync::conflict::{ConflictSide, ConflictVersion};
    use notora_sync::engine::ConflictRemoteState;

    const FIRST_ORIGINAL: &[u8] = b"first independent image bytes";
    const SECOND_ORIGINAL: &[u8; FIRST_ORIGINAL.len()] = b"later independent image bytes";
    const LOCAL_IMAGE: &str = "现场图.png";
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, fixture, replay) = setup_for_reauthentication(directory.path());
    let baseline = desktop.baseline(FIRST_NOTE).clone();
    let note_path = directory.path().join(&baseline.relative_path);
    let image_path = note_path.with_file_name(LOCAL_IMAGE);
    let body = format!("{LOCAL_TEXT}\n![现场截图]({LOCAL_IMAGE})\n");
    std::fs::write(&image_path, FIRST_ORIGINAL).expect("保存尚未写回的本机图片");
    std::fs::write(&note_path, &body).expect("为本地正文添加图片引用");
    replay.lock().expect("模拟远端明确回收").first_notebook_listing =
        FirstNotebookListing::Recycled { listed: false };
    desktop.runtime.send(SyncAction::Retry(FIRST_NOTE.into()));
    desktop.await_snapshot();
    assert_eq!(desktop.item_state(FIRST_NOTE), &ItemState::Conflict);

    let workspace = Workspace::open_or_initialize(directory.path()).expect("重开原工作区");
    let store = Store::open(&workspace).expect("读取冲突归档");
    let source = confirmed_source(&workspace);
    let snapshot = || {
        store
            .conflict_snapshot(&source, FIRST_NOTE)
            .expect("读取两端冲突快照")
            .expect("存在回收冲突")
    };
    let first = snapshot();
    let local_original = |snapshot: &notora_sync::conflict::ConflictSnapshot| {
        let image = snapshot
            .local
            .as_ref()
            .expect("保留本地正文")
            .resources
            .iter()
            .find(|resource| resource.name == LOCAL_IMAGE)
            .expect("归档新加入的本机图片原件");
        store.object(&image.digest).expect("按摘要读取不可变图像")
    };
    assert_eq!(first.remote_state, ConflictRemoteState::Recycled);
    assert_eq!(local_original(&first), FIRST_ORIGINAL);
    assert_eq!(store.object(&first.remote.resources[0].digest).expect("可读回收版原件"), PDF);

    std::fs::write(&image_path, SECOND_ORIGINAL).expect("同路径同大小替换本机图片");
    desktop.runtime.send(SyncAction::Retry(FIRST_NOTE.into()));
    desktop.await_snapshot();
    let second = snapshot();
    assert_eq!(second.version.remote_version, first.version.remote_version);
    assert_ne!(second.version.snapshot_digest, first.version.snapshot_digest);
    assert_eq!(local_original(&second), SECOND_ORIGINAL);
    let archived = store
        .conflict_snapshot_at(&source, &first.version)
        .expect("读取历史冲突")
        .expect("最早快照仍在");
    std::fs::remove_file(&image_path).expect("模拟后续移走活跃文件");
    assert_eq!(local_original(&archived), FIRST_ORIGINAL);
    assert_eq!(local_original(&second), SECOND_ORIGINAL);
    for (version, expected) in
        [(&archived.version, FIRST_ORIGINAL), (&second.version, SECOND_ORIGINAL)]
    {
        let mirror = store
            .materialize_conflict_document(&source, version, ConflictSide::Local)
            .expect("重开对应本地冲突版本");
        assert_eq!(
            std::fs::read(mirror.with_file_name(LOCAL_IMAGE)).expect("原位图片引用仍能读取"),
            expected
        );
    }
    drop(fixture);
    let open_draft = |desktop: &mut DesktopSetup, version: &ConflictVersion| {
        desktop.runtime.send(SyncAction::OpenConflictDocument {
            version: version.clone(),
            document: ConflictDocumentKind::Draft,
        });
        let deadline = Instant::now() + ACTION_TIMEOUT;
        loop {
            let updates = desktop.runtime.drain(Instant::now());
            if let Some(path) = updates.opened_documents.into_iter().next() {
                desktop.await_snapshot();
                return path;
            }
            assert!(
                Instant::now() < deadline,
                "打开合并稿超时：{}",
                desktop.runtime.view().message
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let version = second.version;
    let draft = open_draft(&mut desktop, &version);
    assert_eq!(std::fs::read_to_string(&draft).expect("合并稿正文保持原有相对链接"), body);
    let resource_scope = crate::note_station::image_resource_directory(workspace.root(), &draft)
        .expect("合并稿编辑器应能读取隔离归档中的图片");
    let mirrored_image = draft.with_file_name(LOCAL_IMAGE);
    assert!(mirrored_image.starts_with(workspace.root().join(resource_scope)));
    assert_eq!(std::fs::read(mirrored_image).expect("合并稿展示快照原件"), SECOND_ORIGINAL);
    let edited_draft = format!("{body}\n人工选定的合并内容\n");
    std::fs::write(&draft, &edited_draft).expect("保存合并稿工作文件");
    desktop.runtime.send(SyncAction::SaveMergeDraft { version: version.clone(), expected: None });
    desktop.await_snapshot();
    let saved =
        store.merge_draft(&source, &version).expect("读取归档的合并稿").expect("已保存合并稿");
    assert_eq!(saved.markdown, edited_draft);
    assert_eq!(open_draft(&mut desktop, &version), draft, "同一版本重新打开原来的工作稿");

    let legacy = workspace
        .root()
        .join(notora_core::scan::NOTE_STATION_RESOURCES_DIRECTORY)
        .join(notora_sync::conflict::CONFLICT_DIRECTORY)
        .join(source.id.to_string())
        .join(&archived.version.snapshot_digest)
        .join("合并稿.md");
    let legacy_text = "旧版工作文件中尚未归档的修改\n";
    std::fs::write(&legacy, legacy_text).expect("模拟旧版本留下的编辑文件");
    assert_eq!(open_draft(&mut desktop, &archived.version), legacy);
    assert_eq!(std::fs::read_to_string(legacy).expect("读取未迁移的历史工作文件"), legacy_text);
    assert_eq!(std::fs::read_to_string(&note_path).expect("本地正文仍可读"), body);
}

#[test]
fn a_failed_preview_cannot_approve_a_mapping_using_an_earlier_preview() {
    let replay = Arc::new(Mutex::new(DsmReplay::default()));
    let captured = Arc::clone(&replay);
    let dsm = MockDsm::start_https(move |request| {
        captured.lock().expect("回环请求序列").respond(request)
    });
    let client = Client::from_loopback_test_root(&dsm.url(), dsm.root_der()).expect("信任回环证书");
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let workspace = Workspace::open_or_initialize(directory.path()).expect("打开测试工作区");
    let mut desktop =
        DesktopSetup::open(&workspace, &directory.path().join("profile"), Some(client));
    desktop.connect_and_preview_mappings(dsm.url());
    replay.lock().expect("模拟第二页重复笔记").repeat_next_note_page = true;

    desktop.click(PREVIEW_ID);
    assert!(desktop.runtime.view().message.contains("object repeated across pages"));
    desktop.runtime.send(SyncAction::Pull);
    desktop.await_snapshot();
    let source = confirmed_source(&workspace);
    let store = Store::open(&workspace).expect("打开同步库");
    assert!(!store.mappings_reviewed(&source).expect("读取映射确认状态"));
    assert!(store.baselines(&source).expect("读取笔记基线").is_empty());
    assert!(replay.lock().expect("核对未读取笔记详情").requests_for_notes.is_empty());
    assert!(desktop.runtime.view().preview.is_none());

    desktop.click(PREVIEW_ID);
    assert_eq!(desktop.runtime.view().preview, Some(2));
    desktop.click(PULL_ID);
    assert!(store.mappings_reviewed(&source).expect("成功预览后允许确认映射"));
    let imported = store.baselines(&source).expect("读取首次拉取结果");
    assert_eq!(imported.len(), 2);

    replay.lock().expect("再次模拟重复分页").repeat_next_note_page = true;
    desktop.click(PREVIEW_ID);
    assert!(desktop.runtime.view().preview.is_none());
    assert!(store.mappings_reviewed(&source).expect("失败不撤销已提交的映射确认"));
    assert_eq!(store.baselines(&source).expect("失败不影响已导入笔记"), imported);
}

#[test]
fn a_changed_mapping_requires_a_new_preview_and_full_sync_timestamp() {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _fixture, _) = setup_for_reauthentication(directory.path());
    let workspace = Workspace::open_or_initialize(directory.path()).expect("打开测试工作区");
    let store = Store::open(&workspace).expect("打开同步库");
    let source = confirmed_source(&workspace);
    assert!(desktop.runtime.view().last_success.is_some());
    let original_note = desktop.baseline(FIRST_NOTE).note_id;
    desktop.save_legacy_mapping(THIRD_NOTEBOOK, "本地三");
    assert!(!desktop.runtime.view().mappings_reviewed);
    assert_eq!(desktop.runtime.view().short_status().as_deref(), Some("待预览首次同步"));
    assert_eq!(store.last_success(&source).expect("读取新范围同步时间"), None);
    assert_eq!(desktop.runtime.view().last_success, None);
    desktop.click(PREVIEW_ID);
    assert_eq!(desktop.runtime.view().preview, Some(3));
    assert_eq!(desktop.runtime.view().last_success, None);
    desktop.click(PULL_ID);
    let last_success = desktop.runtime.view().last_success.expect("新范围完成完整同步");
    assert!(desktop.baseline("other-note").relative_path.starts_with("本地三"));
    assert_eq!(desktop.baseline(FIRST_NOTE).note_id, original_note);

    desktop.save_legacy_mapping(THIRD_NOTEBOOK, "本地三");
    assert!(desktop.runtime.view().mappings_reviewed, "重存相同目录保留已确认映射");
    assert_eq!(desktop.runtime.view().last_success, Some(last_success));
    desktop.runtime.send(SyncAction::RemoveNotebook(THIRD_NOTEBOOK.into()));
    desktop.await_snapshot();
    assert_eq!(store.last_success(&source).expect("读取缩小范围同步时间"), None);
    assert_eq!(desktop.runtime.view().last_success, None);
}

#[test]
fn failed_full_listing_stays_visible_until_a_new_full_pull_completes() {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _fixture, replay) = setup_for_reauthentication(directory.path());
    let first = desktop.baseline(FIRST_NOTE).clone();
    let second = desktop.baseline(SECOND_NOTE).clone();
    let last_success = desktop.runtime.view().last_success;
    assert!(last_success.is_some());
    {
        let mut server = replay.lock().expect("模拟下一轮重复分页");
        server.repeat_next_note_page = true;
        server.first_revision = Some(2);
        server.second_revision = Some(2);
        server.requests_for_notes.clear();
    }

    desktop.click(PULL_ID);
    let view = desktop.runtime.view();
    assert!(view.message.contains("object repeated across pages"));
    assert_eq!(view.short_status().as_deref(), Some("全量同步失败"));
    assert_eq!(view.last_success, last_success);
    assert_eq!(desktop.baseline(FIRST_NOTE), &first);
    assert_eq!(desktop.baseline(SECOND_NOTE), &second);
    assert!(replay.lock().expect("核对失败后未读取详情").requests_for_notes.is_empty());

    desktop.runtime.send(SyncAction::Retry(FIRST_NOTE.into()));
    desktop.await_snapshot();
    assert_eq!(desktop.baseline(FIRST_NOTE).version, "2");
    assert_eq!(desktop.baseline(SECOND_NOTE), &second);
    assert_eq!(desktop.runtime.view().last_success, last_success);
    assert_eq!(desktop.runtime.view().short_status().as_deref(), Some("全量同步失败"));
    let labels = desktop.overview_labels();
    assert!(labels.iter().any(|label| label.contains("全量同步失败")));
    assert!(labels.iter().any(|label| label.contains("object repeated across pages")));

    desktop.click(PULL_ID);
    assert_eq!(desktop.baseline(SECOND_NOTE).version, "2");
    assert_eq!(desktop.runtime.view().short_status().as_deref(), Some("已同步"));
}

#[test]
fn retry_failed_rechecks_only_the_failed_notes_in_one_listing() {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _fixture, replay) = setup_for_batch_retry(directory.path());
    let last_success = desktop.runtime.view().last_success.expect("完成首轮完整同步");
    assert!(matches!(desktop.item_state(FIRST_NOTE), ItemState::Failed(_)));
    assert!(matches!(desktop.item_state(SECOND_NOTE), ItemState::Failed(_)));
    assert_eq!(desktop.item_state(THIRD_NOTE), &ItemState::Unchanged);
    let labels = desktop.records_labels();
    assert!(labels.iter().any(|label| label == "重试失败项"));
    {
        let mut server = replay.lock().expect("让成功过的笔记在重试前产生新版本");
        server.third_revision = Some(2);
        server.requests_for_notes.clear();
        server.note_list_pages = 0;
    }

    desktop.click(RETRY_FAILED_ID);
    assert_eq!(desktop.baseline(FIRST_NOTE).version, "2");
    assert_eq!(desktop.baseline(SECOND_NOTE).version, "2");
    assert_eq!(desktop.baseline(THIRD_NOTE).version, "1");
    assert_eq!(desktop.runtime.view().last_success, Some(last_success));
    let labels = desktop.records_labels();
    assert!(!labels.iter().any(|label| label == "重试失败项"));
    let server = replay.lock().expect("核对批量重试的网络范围");
    assert_eq!(server.note_list_pages, 1);
    let requested = server.requests_for_notes.iter().map(String::as_str).collect::<HashSet<_>>();
    assert_eq!(requested, HashSet::from([FIRST_NOTE, SECOND_NOTE]));
}

#[test]
fn a_batch_interrupted_by_expired_authentication_resumes_only_its_unfinished_notes() {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _fixture, replay) = setup_for_batch_retry(directory.path());
    let last_success = desktop.runtime.view().last_success;
    {
        let mut server = replay.lock().expect("让批量重试在第二篇触发重新登录");
        server.expire_on_next_detail = Some(SECOND_NOTE);
        server.third_revision = Some(2);
    }

    desktop.click(RETRY_FAILED_ID);
    assert_eq!(desktop.runtime.view().phase, SyncPhase::WaitingOtp);
    assert_eq!(desktop.baseline(FIRST_NOTE).version, "2");
    assert_eq!(desktop.item_state(FIRST_NOTE), &ItemState::Applied);
    assert_eq!(desktop.baseline(SECOND_NOTE).version, "1");
    assert_eq!(desktop.runtime.view().last_success, last_success);
    replay.lock().expect("仅记录重新认证后的请求").requests_for_notes.clear();

    desktop.verify_code(OTP);
    assert_eq!(desktop.baseline(SECOND_NOTE).version, "2");
    assert_eq!(desktop.baseline(THIRD_NOTE).version, "1");
    assert_eq!(desktop.item_state(FIRST_NOTE), &ItemState::Applied);
    assert_eq!(desktop.runtime.view().last_success, last_success);
    assert_eq!(replay.lock().expect("核对重新认证后的范围").requests_for_notes, [SECOND_NOTE]);
}

#[test]
fn an_authenticated_batch_waiting_for_the_writer_retries_only_unfinished_notes() {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _fixture, replay) = setup_for_batch_retry(directory.path());
    let workspace = Workspace::open_or_initialize(directory.path()).expect("打开测试工作区");
    let competing = Store::open(&workspace).expect("打开同工作区的另一窗口");
    let last_success = desktop.runtime.view().last_success;
    let (requested, wait_for_login) = mpsc::channel();
    let (release_login, wait_for_release) = mpsc::channel();
    {
        let mut server = replay.lock().expect("让批次在第二篇触发自动登录");
        server.expire_on_next_detail = Some(SECOND_NOTE);
        server.blocked_next_password_login = Some((requested, wait_for_release));
    }
    desktop.runtime.send(SyncAction::RetryFailed);
    wait_for_login.recv_timeout(ACTION_TIMEOUT).expect("批次等候自动登录");
    let lease = competing.acquire_writer().expect("登录时由另一窗口取得写入租约");
    release_login.send(()).expect("允许自动登录成功");
    await_workspace_lease(&mut desktop);

    {
        let mut server = replay.lock().expect("第一篇已经完成后再保存一个新版本");
        server.first_revision = Some(3);
        server.requests_for_notes.clear();
    }
    drop(lease);
    desktop.await_snapshot();
    assert_eq!(desktop.baseline(FIRST_NOTE).version, "2");
    assert_eq!(desktop.baseline(SECOND_NOTE).version, "2");
    assert_eq!(desktop.runtime.view().last_success, last_success);
    assert_eq!(replay.lock().expect("核对等待租约后的恢复范围").requests_for_notes, [SECOND_NOTE]);
}

#[test]
fn a_rate_limited_batch_resumes_only_its_unfinished_notes() {
    verify_batch_retry_after_interruption(
        SyncPhase::WaitingServer { retry_after: Some(Duration::from_secs(20)) },
        |server| server.rate_limit_next_detail = Some(SECOND_NOTE),
    );
}

#[test]
fn a_disconnected_batch_resumes_only_its_unfinished_notes() {
    verify_batch_retry_after_interruption(SyncPhase::WaitingNetwork, |server| {
        server.disconnect_on_next_detail = Some(SECOND_NOTE);
    });
}

#[test]
fn a_scheduled_full_pull_obeys_manual_only_mode_set_by_another_window() {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _fixture, replay) = setup_for_reauthentication(directory.path());
    desktop.control(ControlAction::Toggled { id: AUTOMATIC_ID, checked: true });
    let scheduled = desktop.runtime.deadline().expect("已安排定时同步");
    set_manual_only_from_another_window(directory.path());
    assert!(desktop.runtime.view().automatic, "当前窗口仍持有旧快照");
    {
        let mut server = replay.lock().expect("准备可被拉取的新版本");
        server.second_revision = Some(2);
        server.note_list_pages = 0;
    }

    desktop.runtime.tick(scheduled);
    desktop.await_snapshot();
    assert_eq!(replay.lock().expect("核对定时请求数").note_list_pages, 0);
    assert!(!desktop.runtime.view().automatic);
    assert_eq!(desktop.runtime.deadline(), None);
    assert_eq!(desktop.baseline(SECOND_NOTE).version, "1");

    desktop.click(PULL_ID);
    assert_eq!(desktop.baseline(SECOND_NOTE).version, "2");
}

#[test]
fn a_scheduled_scoped_retry_obeys_manual_only_mode_set_by_another_window() {
    check_scoped_retry_after_manual_only_change(false);
}

#[test]
fn reenabling_automatic_sync_restores_the_interrupted_retry_scope() {
    check_scoped_retry_after_manual_only_change(true);
}

#[test]
fn automatic_scoped_retry_survives_manual_only_mode_during_reauthentication() {
    check_scoped_retry_after_reauthentication_in_manual_only_mode(false);
}

#[test]
fn restoring_a_suspended_scoped_retry_can_renew_an_expired_session() {
    check_scoped_retry_after_reauthentication_in_manual_only_mode(true);
}

fn check_scoped_retry_after_reauthentication_in_manual_only_mode(expire_session: bool) {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _fixture, replay) = setup_for_batch_retry(directory.path());
    desktop.control(ControlAction::Toggled { id: AUTOMATIC_ID, checked: true });
    let last_success = desktop.runtime.view().last_success;
    {
        let mut server = replay.lock().expect("安排批量重试中断并保留第三篇更新");
        server.disconnect_on_next_detail = Some(SECOND_NOTE);
        server.third_revision = Some(2);
    }
    desktop.click(RETRY_FAILED_ID);
    assert_eq!(desktop.runtime.view().phase, SyncPhase::WaitingNetwork);
    assert_eq!(desktop.baseline(FIRST_NOTE).version, "2");
    replay.lock().expect("让剩余的单篇重试需要验证码").expire_on_next_detail = Some(SECOND_NOTE);
    desktop.runtime.tick(desktop.runtime.deadline().expect("已安排断网恢复"));
    desktop.await_snapshot();
    assert_eq!(desktop.runtime.view().phase, SyncPhase::WaitingOtp);

    desktop.control(ControlAction::Toggled { id: AUTOMATIC_ID, checked: false });
    replay.lock().expect("统计登录完成后的笔记读取").requests_for_notes.clear();
    desktop.verify_code(OTP);
    assert!(desktop.runtime.view().connected);
    assert!(replay.lock().expect("仅手动期间没有拉取").requests_for_notes.is_empty());
    assert_eq!(desktop.baseline(SECOND_NOTE).version, "1");

    if expire_session {
        replay.lock().expect("让仅手动期间的会话失效").session_expired = true;
    }
    desktop.control(ControlAction::Toggled { id: AUTOMATIC_ID, checked: true });
    if expire_session {
        assert_eq!(desktop.runtime.view().phase, SyncPhase::WaitingOtp);
        desktop.verify_code(OTP);
    }
    assert_eq!(desktop.baseline(SECOND_NOTE).version, "2");
    assert_eq!(desktop.baseline(THIRD_NOTE).version, "1");
    assert_eq!(desktop.runtime.view().last_success, last_success);
    assert_eq!(replay.lock().expect("只恢复原来未完成的笔记").requests_for_notes, [SECOND_NOTE]);
}

fn check_scoped_retry_after_manual_only_change(reenable: bool) {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _fixture, replay) = setup_for_batch_retry(directory.path());
    desktop.control(ControlAction::Toggled { id: AUTOMATIC_ID, checked: true });
    {
        let mut server = replay.lock().expect("让批量重试中断并保留另一篇远端改动");
        server.disconnect_on_next_detail = Some(SECOND_NOTE);
        server.third_revision = Some(2);
    }
    desktop.click(RETRY_FAILED_ID);
    assert_eq!(desktop.runtime.view().phase, SyncPhase::WaitingNetwork);
    let scheduled = desktop.runtime.deadline().expect("已安排断网恢复后的单篇重试");
    set_manual_only_from_another_window(directory.path());
    {
        let mut server = replay.lock().expect("仅统计恢复后的请求");
        server.note_list_pages = 0;
        server.requests_for_notes.clear();
    }

    desktop.runtime.tick(scheduled);
    desktop.await_snapshot();
    assert_eq!(replay.lock().expect("核对定时请求数").note_list_pages, 0);
    assert!(!desktop.runtime.view().automatic);
    assert_eq!(desktop.runtime.deadline(), None);
    assert_eq!(desktop.baseline(SECOND_NOTE).version, "1");

    if reenable {
        desktop.control(ControlAction::Toggled { id: AUTOMATIC_ID, checked: true });
        assert_eq!(desktop.runtime.deadline(), Some(scheduled));
        desktop.runtime.tick(scheduled);
        desktop.await_snapshot();
    } else {
        desktop.click(RETRY_FAILED_ID);
    }
    assert_eq!(desktop.baseline(SECOND_NOTE).version, "2");
    assert_eq!(desktop.baseline(THIRD_NOTE).version, "1");
    assert_eq!(replay.lock().expect("仅复核中断的对象").requests_for_notes, [SECOND_NOTE]);
}

#[test]
fn reenabling_automatic_sync_restores_a_startup_reconnect() {
    let directory = tempfile::tempdir().expect("创建测试目录");
    let root = directory.path().join("workspace");
    let (mut desktop, _dsm, replay) =
        open_at_startup_login(&root, StartupLogin::NetworkInterrupted);
    let scheduled = desktop.runtime.deadline().expect("断网启动后有自动重试");
    set_manual_only_from_another_window(&root);
    let attempts = replay.lock().expect("读取连接次数").login_attempts;
    desktop.runtime.tick(scheduled);
    desktop.await_snapshot();
    assert!(!desktop.runtime.view().automatic);
    assert_eq!(desktop.runtime.deadline(), None);
    assert_eq!(replay.lock().expect("仅手动期间无重试").login_attempts, attempts);

    desktop.control(ControlAction::Toggled { id: AUTOMATIC_ID, checked: true });
    assert_eq!(desktop.runtime.deadline(), Some(scheduled));
    desktop.runtime.tick(scheduled);
    desktop.await_snapshot();
    assert_eq!(desktop.runtime.view().phase, SyncPhase::WaitingOtp);
    desktop.verify_code(OTP);
    assert_eq!(desktop.baseline(SECOND_NOTE).version, "2");
    assert_eq!(replay.lock().expect("只恢复一次登录挑战").login_attempts, attempts + 2);
}

#[test]
fn sync_center_can_pause_startup_retries_before_reconnecting_explicitly() {
    use ui::Widget;

    let directory = tempfile::tempdir().expect("创建测试目录");
    let (mut desktop, _dsm, replay) = open_at_startup_login(
        &directory.path().join("workspace"),
        StartupLogin::NetworkInterrupted,
    );
    let scheduled = desktop.runtime.deadline().expect("断网启动已安排重试");
    let attempts = replay.lock().expect("读取连接次数").login_attempts;
    let mut controls = Vec::new();
    desktop.overview_labels();
    desktop.settings.form.collect_focusable_ids(&mut controls);
    assert!(controls.contains(&PAUSE_ID), "断网等待时暂停按钮必须可操作");

    desktop.click(PAUSE_ID);
    assert_eq!(desktop.runtime.view().phase, SyncPhase::Paused);
    assert_eq!(desktop.runtime.deadline(), None);
    desktop.runtime.tick(scheduled + Duration::from_secs(1));
    desktop.await_snapshot();
    assert_eq!(replay.lock().expect("暂停后不再自动登录").login_attempts, attempts);
    controls.clear();
    desktop.overview_labels();
    desktop.settings.form.collect_focusable_ids(&mut controls);
    assert!(!controls.contains(&PAUSE_ID), "已暂停时不再提供重复暂停操作");

    desktop.settings.set_center_target(None);
    desktop.click(CONNECT_ID);
    assert_eq!(desktop.runtime.view().phase, SyncPhase::WaitingOtp);
    desktop.verify_code(OTP);
    assert!(desktop.runtime.view().connected);
    assert_eq!(desktop.baseline(SECOND_NOTE).version, "1");
    desktop.click(PULL_ID);
    assert_eq!(desktop.baseline(SECOND_NOTE).version, "2");
}

#[test]
fn valid_startup_verification_code_runs_the_initial_check_once() {
    let directory = tempfile::tempdir().expect("创建测试目录");
    let (mut desktop, _dsm, replay) = open_at_startup_login(
        &directory.path().join("workspace"),
        StartupLogin::RememberedPassword,
    );
    desktop.verify_code("000000");
    assert_eq!(desktop.runtime.view().phase, SyncPhase::WaitingOtp);
    assert_eq!(replay.lock().expect("验证码被拒绝时没有拉取").note_list_pages, 0);
    assert_eq!(desktop.baseline(SECOND_NOTE).version, "1");

    desktop.verify_code(OTP);
    assert_eq!(desktop.baseline(SECOND_NOTE).version, "2");
    assert_eq!(replay.lock().expect("只运行一次启动同步").note_list_pages, 1);
}

#[test]
fn manual_startup_login_runs_the_initial_check_after_verification() {
    let directory = tempfile::tempdir().expect("创建测试目录");
    let (mut desktop, dsm, replay) =
        open_at_startup_login(&directory.path().join("workspace"), StartupLogin::ManualPassword);
    assert_eq!(replay.lock().expect("没有密码时不自动登录").login_attempts, 2);
    desktop.connect(&dsm.url(), ACCOUNT, PASSWORD);
    assert_eq!(desktop.runtime.view().phase, SyncPhase::WaitingOtp);
    assert_eq!(replay.lock().expect("登录未完成时没有拉取").note_list_pages, 0);
    desktop.verify_code(OTP);
    assert_eq!(desktop.baseline(SECOND_NOTE).version, "2");
    assert_eq!(replay.lock().expect("只运行一次启动同步").note_list_pages, 1);
}

#[test]
fn startup_verification_rechecks_manual_only_mode_before_pulling() {
    let directory = tempfile::tempdir().expect("创建测试目录");
    let root = directory.path().join("workspace");
    let (mut desktop, _dsm, replay) =
        open_at_startup_login(&root, StartupLogin::RememberedPassword);
    set_manual_only_from_another_window(&root);
    desktop.verify_code(OTP);
    assert!(desktop.runtime.view().connected);
    assert!(!desktop.runtime.view().automatic);
    assert_eq!(replay.lock().expect("仅手动模式不拉取").note_list_pages, 0);
    assert_eq!(desktop.baseline(SECOND_NOTE).version, "1");
    desktop.click(PULL_ID);
    assert_eq!(desktop.baseline(SECOND_NOTE).version, "2");
}

enum StartupLogin {
    NetworkInterrupted,
    RememberedPassword,
    ManualPassword,
}

fn open_at_startup_login(
    root: &Path,
    mode: StartupLogin,
) -> (DesktopSetup, MockDsm, Arc<Mutex<DsmReplay>>) {
    let replay = Arc::new(Mutex::new(DsmReplay::default()));
    let captured = Arc::clone(&replay);
    let dsm = MockDsm::start_https(move |request| {
        captured.lock().expect("读取本机 HTTPS 请求").respond(request)
    });
    let client = Client::from_loopback_test_root(&dsm.url(), dsm.root_der()).expect("信任回环证书");
    std::fs::create_dir(root).expect("创建笔记目录");
    let workspace = Workspace::open_or_initialize(root).expect("打开工作区");
    let profile = root.with_file_name("profile");
    let vault = ReplayCredentialVault::default();
    let open = || {
        DesktopSetup::open_with_credentials(
            &workspace,
            &profile,
            Some(client.clone()),
            Some(vault.clone()),
        )
    };
    let mut initial = open();
    let remember_password = !matches!(mode, StartupLogin::ManualPassword);
    initial.control(ControlAction::Toggled { id: REMEMBER_ID, checked: remember_password });
    initial.connect_and_preview_mappings(dsm.url());
    initial.click(PULL_ID);
    initial.control(ControlAction::Toggled { id: AUTOMATIC_ID, checked: true });
    assert_eq!(vault.contains(&confirmed_source(&workspace)), remember_password);
    drop(initial);
    {
        let mut server = replay.lock().expect("模拟下一次启动时另一端已有更新");
        server.disconnect_on_next_login = matches!(mode, StartupLogin::NetworkInterrupted);
        server.second_revision = Some(2);
        server.note_list_pages = 0;
    }

    let desktop = open();
    let phase = match mode {
        StartupLogin::NetworkInterrupted => SyncPhase::WaitingNetwork,
        StartupLogin::RememberedPassword => SyncPhase::WaitingOtp,
        StartupLogin::ManualPassword => SyncPhase::WaitingLogin,
    };
    assert_eq!(desktop.runtime.view().phase, phase);
    assert!(!desktop.runtime.view().connected);
    (desktop, dsm, replay)
}

fn set_manual_only_from_another_window(root: &Path) {
    let workspace = Workspace::open_or_initialize(root).expect("从另一窗口打开工作区");
    let source = confirmed_source(&workspace);
    let store = Store::open(&workspace).expect("打开另一窗口的同步连接");
    store.set_automatic(&source, false).expect("保存仅手动设置");
}

fn verify_batch_retry_after_interruption(
    waiting: SyncPhase,
    interrupt: impl FnOnce(&mut DsmReplay),
) {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _fixture, replay) = setup_for_batch_retry(directory.path());
    let last_success = desktop.runtime.view().last_success;
    desktop.control(ControlAction::Toggled { id: AUTOMATIC_ID, checked: true });
    {
        let mut server = replay.lock().expect("让批量重试在第二篇暂时中断");
        server.third_revision = Some(2);
        interrupt(&mut server);
    }

    desktop.click(RETRY_FAILED_ID);
    assert_eq!(desktop.baseline(FIRST_NOTE).version, "2");
    assert_eq!(desktop.baseline(SECOND_NOTE).version, "1");
    assert_eq!(desktop.runtime.view().phase, waiting);
    let deadline = desktop.runtime.deadline().expect("自动同步已安排冷却后恢复");
    replay.lock().expect("仅核对冷却后的请求").requests_for_notes.clear();
    desktop.runtime.tick(deadline - Duration::from_millis(1));
    assert!(!desktop.runtime.view().busy);
    assert!(replay.lock().expect("退避期内无详情请求").requests_for_notes.is_empty());
    desktop.runtime.tick(deadline);
    desktop.await_snapshot();

    assert_eq!(desktop.baseline(SECOND_NOTE).version, "2");
    assert_eq!(desktop.baseline(THIRD_NOTE).version, "1");
    assert_eq!(desktop.runtime.view().last_success, last_success);
    assert_eq!(replay.lock().expect("核对范围").requests_for_notes, [SECOND_NOTE]);
}

fn setup_for_batch_retry(root: &Path) -> (DesktopSetup, MockDsm, Arc<Mutex<DsmReplay>>) {
    let (mut desktop, fixture, replay) = setup_before_first_pull(root, &root.join("profile"));
    desktop.save_legacy_mapping(THIRD_NOTEBOOK, "本地三");
    desktop.click(PREVIEW_ID);
    desktop.click(PULL_ID);
    {
        let mut server = replay.lock().expect("让两条更新暂时失败");
        server.first_revision = Some(2);
        server.second_revision = Some(2);
        server.deny_next_details.extend([FIRST_NOTE, SECOND_NOTE]);
    }
    desktop.click(PULL_ID);
    (desktop, fixture, replay)
}

#[test]
fn partial_pull_shows_pending_status_and_preserves_the_last_full_success() {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let (mut desktop, _fixture, replay) = setup_for_reauthentication(directory.path());
    let workspace = Workspace::open_or_initialize(directory.path()).expect("打开测试工作区");
    let store = Store::open(&workspace).expect("打开同步库");
    let source = confirmed_source(&workspace);
    let previous_success = std::time::UNIX_EPOCH + Duration::from_secs(60);
    assert!(store.last_success(&source).expect("读取首次同步时间").is_some());
    let lease = store.acquire_writer().expect("锁定测试工作区");
    store.record_success(&lease, &source, previous_success).expect("为上次完整同步设置固定时间");
    drop(lease);
    {
        let mut server = replay.lock().expect("模拟下一轮两个远端改动");
        server.first_revision = Some(2);
        server.second_revision = Some(2);
        server.deny_next_details.insert(SECOND_NOTE);
    }

    desktop.click(PULL_ID);
    assert_eq!(desktop.baseline(FIRST_NOTE).version, "2");
    assert_eq!(desktop.baseline(SECOND_NOTE).version, "1");
    assert_eq!(desktop.runtime.view().last_success, Some(previous_success));
    assert_eq!(desktop.runtime.view().short_status().as_deref(), Some("同步待处理 · 1 项失败"));
    let labels = desktop.overview_labels();
    assert!(labels.iter().any(|label| label.contains("本轮更新 1 篇 · 待处理 1 篇")));
    assert!(labels.iter().any(|label| label.contains("上次完整同步")));

    desktop.runtime.send(SyncAction::Retry(SECOND_NOTE.into()));
    desktop.await_snapshot();
    assert_eq!(desktop.baseline(SECOND_NOTE).version, "2");
    assert_eq!(desktop.runtime.view().last_success, Some(previous_success));
    assert_eq!(desktop.runtime.view().short_status().as_deref(), Some("已同步"));

    desktop.click(PULL_ID);
    assert!(desktop.runtime.view().last_success.is_some_and(|time| time > previous_success));
}

#[test]
fn an_expired_session_resumes_the_interrupted_pull_after_one_otp_challenge() {
    let directory = tempfile::tempdir().expect("创建测试目录");
    let (mut desktop, _fixture, replay) = setup_for_reauthentication(directory.path());
    let first = desktop.baseline(FIRST_NOTE).note_id;
    let second = desktop.baseline(SECOND_NOTE).note_id;
    {
        let mut server = replay.lock().expect("模拟下一轮的远端修改");
        server.first_revision = Some(2);
        server.second_revision = Some(2);
        server.expire_on_next_detail = Some(SECOND_NOTE);
    }

    desktop.click(PULL_ID);
    assert_eq!(desktop.runtime.view().phase, SyncPhase::WaitingOtp);
    assert_eq!(replay.lock().expect("核对自动重认证次数").login_attempts, 3);

    desktop.click(PULL_ID);
    assert_eq!(replay.lock().expect("等待验证码不再自动提交").login_attempts, 3);
    desktop.input(OTP_ID, TextPayload::Sensitive(SensitiveText::new("000000".into())));
    desktop.click(CONNECT_ID);
    assert_eq!(desktop.runtime.view().phase, SyncPhase::WaitingOtp);
    assert!(desktop.runtime.view().message.contains("验证码"));
    assert!(
        super::tests::painted_sync_form_labels(&mut desktop.settings)
            .iter()
            .any(|label| label == "验证码")
    );

    desktop.input(OTP_ID, TextPayload::Sensitive(SensitiveText::new(OTP.into())));
    desktop.click(CONNECT_ID);

    let resumed_first = desktop.baseline(FIRST_NOTE);
    let resumed_second = desktop.baseline(SECOND_NOTE);
    assert_eq!((resumed_first.note_id, resumed_first.version.as_str()), (first, "2"));
    assert_eq!((resumed_second.note_id, resumed_second.version.as_str()), (second, "2"));
    let server = replay.lock().expect("核对断点恢复的实际请求");
    assert_eq!(server.login_attempts, 5);
    assert_eq!(server.attachment_reads, 2, "重认证后已发布的原件不重复下载");
    assert_eq!(server.requests_for_notes.iter().filter(|id| id.as_str() == SECOND_NOTE).count(), 3);
}

#[test]
fn reauthenticated_single_note_retries_keep_their_scope_and_honor_pause() {
    verify_single_note_reauthentication(false);
    verify_single_note_reauthentication(true);
}

fn verify_single_note_reauthentication(pause_before_verification: bool) {
    let directory = tempfile::tempdir().expect("创建测试目录");
    let (mut desktop, _fixture, replay) = setup_for_reauthentication(directory.path());
    {
        let mut server = replay.lock().expect("模拟下一轮的远端修改");
        server.first_revision = Some(2);
        server.second_revision = Some(2);
        server.expire_on_next_detail = Some(SECOND_NOTE);
    }
    desktop.runtime.send(SyncAction::Retry(SECOND_NOTE.into()));
    desktop.await_snapshot();
    assert_eq!(desktop.runtime.view().phase, SyncPhase::WaitingOtp);
    if pause_before_verification {
        desktop.click(PAUSE_ID);
        assert_eq!(desktop.runtime.view().phase, SyncPhase::Paused);
        desktop.click(CONNECT_ID);
        assert_eq!(desktop.runtime.view().phase, SyncPhase::WaitingOtp);
    }
    desktop.input(OTP_ID, TextPayload::Sensitive(SensitiveText::new(OTP.into())));
    desktop.click(CONNECT_ID);
    if pause_before_verification {
        assert_eq!(desktop.baseline(SECOND_NOTE).version, "1", "登录不恢复已暂停的重试");
        desktop.runtime.send(SyncAction::Retry(SECOND_NOTE.into()));
        desktop.await_snapshot();
    }
    assert_eq!(desktop.baseline(SECOND_NOTE).version, "2");
    assert_eq!(desktop.baseline(FIRST_NOTE).version, "1", "单项重试不扩大到其他笔记");
    assert_eq!(replay.lock().expect("核对原件传输次数").attachment_reads, 1);
}

fn setup_for_reauthentication(root: &Path) -> (DesktopSetup, MockDsm, Arc<Mutex<DsmReplay>>) {
    let (mut desktop, dsm, replay) = setup_before_first_pull(root, &root.join("profile"));
    desktop.click(PULL_ID);
    (desktop, dsm, replay)
}

fn setup_before_first_pull(
    root: &Path,
    profile: &Path,
) -> (DesktopSetup, MockDsm, Arc<Mutex<DsmReplay>>) {
    let replay = Arc::new(Mutex::new(DsmReplay::default()));
    let captured = replay.clone();
    let dsm = MockDsm::start_https(move |request| {
        captured.lock().expect("回环请求序列").respond(request)
    });
    let client = Client::from_loopback_test_root(&dsm.url(), dsm.root_der()).expect("信任回环证书");
    let workspace = Workspace::open_or_initialize(root).expect("创建测试工作区");
    let mut desktop = DesktopSetup::open(&workspace, profile, Some(client));
    desktop.connect_and_preview_mappings(format!("{}/", dsm.url()));
    (desktop, dsm, replay)
}

#[test]
fn diagnostic_export_spans_verification_attempts_and_starts_fresh_for_another_account() {
    let dsm = MockDsm::start_https({
        let replay = Mutex::new(DsmReplay::default());
        move |request| replay.lock().expect("读取回环请求").respond(request)
    });
    let server = dsm.url();
    let client = Client::from_loopback_test_root(&server, dsm.root_der()).expect("信任回环证书");
    let root = tempfile::tempdir().expect("创建本地测试目录");
    let workspace = Workspace::open_or_initialize(root.path()).expect("创建本地工作区");
    let mut desktop = DesktopSetup::open(&workspace, &root.path().join("profile"), Some(client));
    const WRONG_OTP: &str = "654321";
    desktop.connect(&server, ACCOUNT, PASSWORD);
    desktop.verify_code(WRONG_OTP);
    desktop.verify_code(OTP);
    assert!(desktop.runtime.view().connected);

    let export = |desktop: &mut DesktopSetup| {
        desktop.click(DIAGNOSTICS_ID);
        let path =
            desktop.runtime.view().message.strip_prefix("诊断已导出至 ").expect("诊断已导出");
        assert!(Path::new(path).starts_with(workspace.root()));
        let json = std::fs::read_to_string(path).expect("读取本机诊断文件");
        for private in [
            server.as_str(),
            ACCOUNT,
            OTHER_ACCOUNT,
            PASSWORD,
            OTP,
            WRONG_OTP,
            "fixture-token",
            "fixture-session",
        ] {
            assert!(!json.contains(private), "诊断中不应出现连接参数和会话值");
        }
        serde_json::from_str::<Value>(&json).expect("解析诊断")
    };
    let login_errors = |report: &Value| {
        report["operations"]
            .as_array()
            .expect("诊断含操作列表")
            .iter()
            .filter(|operation| operation["operation"] == "login")
            .filter_map(|operation| operation["error_code"].as_i64())
            .collect::<Vec<_>>()
    };
    let report = export(&mut desktop);
    assert_eq!(login_errors(&report), [403, 404]);
    assert!(report["capabilities"]["note"]["selected_version"].is_number());

    desktop.connect(&server, OTHER_ACCOUNT, PASSWORD);
    assert_eq!(desktop.runtime.view().phase, SyncPhase::WaitingOtp);
    assert_eq!(login_errors(&export(&mut desktop)), [403]);
}

#[test]
fn new_notebook_selection_requires_preview_and_imports_only_that_book_at_the_root() {
    let dsm = {
        let replay = Mutex::new(DsmReplay::default());
        MockDsm::start_https(move |request| replay.lock().expect("读取回环请求").respond(request))
    };
    let client = Client::from_loopback_test_root(&dsm.url(), dsm.root_der()).expect("信任回环证书");
    let directory = tempfile::tempdir().expect("创建本地工作区");
    let workspace = Workspace::open_or_initialize(directory.path()).expect("打开测试工作区");
    let mut desktop =
        DesktopSetup::open(&workspace, &directory.path().join("profile"), Some(client));
    desktop.connect(&dsm.url(), ACCOUNT, PASSWORD);
    desktop.verify_code(OTP);

    let labels = super::tests::painted_sync_form_labels(&mut desktop.settings);
    let name = workspace.root().file_name().expect("工作区目录名").to_string_lossy();
    assert!(labels.contains(&format!("当前工作区 · {name}")));
    choose_notebook(
        &mut desktop,
        ui::KeyCode::Home,
        SyncAction::SelectNotebook(FIRST_NOTEBOOK.into()),
    );
    let mapping = Mapping { notebook_id: FIRST_NOTEBOOK.into(), directory: PathBuf::new() };
    assert_eq!(desktop.runtime.view().mappings.as_slice(), std::slice::from_ref(&mapping));
    let source = confirmed_source(&workspace);
    let store = Store::open(&workspace).expect("打开同步库");
    assert_eq!(
        store.writeback_preference(&source, &mapping).expect("读取初始写入设置"),
        WritebackPreference::ReadOnly
    );

    desktop.runtime.send(SyncAction::SelectNotebook("b-second".into()));
    desktop.await_snapshot();
    assert_eq!(desktop.runtime.view().mappings.as_slice(), [mapping]);
    desktop.runtime.send(SyncAction::Pull);
    desktop.await_snapshot();
    assert!(desktop.runtime.view().baselines.is_empty());

    let overview = desktop.overview_labels();
    assert!(overview.iter().any(|label| label == "预览首次同步"), "{overview:?}");
    desktop.click(PREVIEW_ID);
    assert_eq!(desktop.runtime.view().preview, Some(1));
    assert!(desktop.runtime.view().baselines.is_empty());
    let overview = desktop.overview_labels();
    assert!(overview.iter().any(|label| label.contains("新增 1 篇")), "{overview:?}");
    assert!(overview.iter().any(|label| label == "开始首次同步"));
    desktop.click(PULL_ID);
    assert!(desktop.overview_labels().iter().any(|label| label == "立即同步"));
    desktop.settings.set_center_target(None);
    let [first] = desktop.runtime.view().baselines.as_slice() else {
        panic!("只应导入已选择的笔记本");
    };
    assert_eq!(first.object_id, FIRST_NOTE);
    assert_eq!(first.relative_path.components().count(), 1);
    let local_path = workspace.root().join(&first.relative_path);
    assert!(local_path.is_file());

    choose_notebook(
        &mut desktop,
        ui::KeyCode::Down,
        SyncAction::SwitchNotebook {
            expected_notebook_id: FIRST_NOTEBOOK.into(),
            notebook_id: "b-second".into(),
        },
    );
    let view = desktop.runtime.view();
    let second = Mapping { notebook_id: "b-second".into(), directory: PathBuf::new() };
    assert_eq!(view.mappings.as_slice(), std::slice::from_ref(&second));
    assert!(view.preview.is_none() && !view.mappings_reviewed);
    assert_eq!(
        store.writeback_preference(&source, &second).expect("核对切换后的写回偏好"),
        WritebackPreference::ReadOnly
    );
    assert!(local_path.is_file());
    desktop.click(PREVIEW_ID);
    assert_eq!(desktop.runtime.view().preview, Some(1));
    choose_notebook(
        &mut desktop,
        ui::KeyCode::Home,
        SyncAction::SwitchNotebook {
            expected_notebook_id: "b-second".into(),
            notebook_id: FIRST_NOTEBOOK.into(),
        },
    );
    assert!(desktop.runtime.view().preview.is_none());
    assert!(local_path.is_file());

    choose_notebook(
        &mut desktop,
        ui::KeyCode::End,
        SyncAction::RemoveNotebook(FIRST_NOTEBOOK.into()),
    );
    assert!(desktop.runtime.view().mappings.is_empty());
    assert!(local_path.is_file());
}

fn choose_notebook(desktop: &mut DesktopSetup, navigation: ui::KeyCode, expected: SyncAction) {
    super::tests::painted_sync_form_labels(&mut desktop.settings);
    desktop.click(NOTEBOOK_PICKER_ID);
    let theme = ui::theme::test_theme();
    let mut context = ui::EventCtx::new(&theme, 1.0);
    let mut send_key = |key| {
        desktop.settings.route_event(&ui::Event::KeyDown(key, ui::Modifiers::NONE), &mut context)
    };
    assert_eq!(send_key(navigation), Some(SettingsOverlayAction::ViewChanged));
    let action = send_key(ui::KeyCode::Enter);
    assert_eq!(action, Some(SettingsOverlayAction::NoteStation(expected.clone())));
    desktop.runtime.send(expected);
    desktop.await_snapshot();
}

#[test]
fn desktop_first_pull_accepts_otp_keeps_workspace_scope_and_never_writes_remote_content() {
    let replay = Arc::new(Mutex::new(DsmReplay::default()));
    let captured = replay.clone();
    let dsm = MockDsm::start_https(move |request| {
        captured.lock().expect("回环请求序列").respond(request)
    });
    let client = Client::from_loopback_test_root(&dsm.url(), dsm.root_der())
        .expect("回环客户端只信任此夹具的 HTTPS 证书");
    let directory = tempfile::tempdir().expect("创建本地验收目录");
    let profile = directory.path().join("profile");
    let library = tempfile::tempdir_in(directory.path()).expect("创建笔记目录");
    let workspace = Workspace::open_or_initialize(library.path()).expect("打开测试工作区");
    let mut desktop = DesktopSetup::open(&workspace, &profile, Some(client.clone()));
    desktop.connect_and_preview_mappings(dsm.url());
    desktop.click(PULL_ID);
    assert!(desktop.runtime.view().mappings_reviewed);
    let first = desktop.baseline(FIRST_NOTE).clone();
    let second = desktop.baseline(SECOND_NOTE).clone();
    assert!(first.relative_path.starts_with("本地一"));
    assert!(second.relative_path.starts_with("本地二"));
    assert_eq!(first.resources.len(), 1);
    assert_eq!(
        std::fs::read(workspace.root().join(&first.resources[0].relative_path))
            .expect("原始 PDF 已发布"),
        PDF
    );
    let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
        .expect("读取工作区目录");
    assert_eq!(catalog.active_notes().expect("只索引选定的两个笔记本").len(), 2);

    let initial_detail_count = replay.lock().expect("读取首轮请求").requests_for_notes.len();
    desktop.click(PULL_ID);
    assert_eq!(desktop.baseline(FIRST_NOTE), &first);
    assert_eq!(desktop.baseline(SECOND_NOTE), &second);
    assert_eq!(replay.lock().expect("读取增量请求").requests_for_notes.len(), initial_detail_count);

    let local_path = workspace.root().join(&first.relative_path);
    std::fs::write(&local_path, LOCAL_TEXT).expect("模拟本地保存");
    replay.lock().expect("修改一条远端笔记").second_revision = Some(2);
    desktop.click(PULL_ID);
    assert_eq!(std::fs::read_to_string(local_path).expect("读本地保存后的文件"), LOCAL_TEXT);
    assert!(
        desktop
            .runtime
            .view()
            .items
            .iter()
            .any(|item| item.object_id == FIRST_NOTE && item.state == ItemState::LocalOnly)
    );
    let updated = desktop.baseline(SECOND_NOTE);
    assert_eq!((updated.note_id, updated.version.as_str()), (second.note_id, "2"));
    assert_eq!(
        &replay.lock().expect("只拉取远端有改动的笔记").requests_for_notes[initial_detail_count..],
        [SECOND_NOTE]
    );

    let other_library = tempfile::tempdir_in(directory.path()).expect("创建独立笔记目录");
    let other = Workspace::open_or_initialize(other_library.path()).expect("打开独立工作区");
    desktop.switch_workspace(&other, &profile, 2);
    assert!(desktop.runtime.view().mappings.is_empty());
    assert!(desktop.runtime.view().baselines.is_empty());
    assert!(!Store::exists(&other));
    drop(desktop);

    let restarted = DesktopSetup::open(&workspace, &profile, Some(client));
    let restored = restarted.runtime.view();
    assert_eq!(restored.phase, SyncPhase::WaitingLogin);
    assert!(!restored.connected && !restored.remembered);
    assert_eq!(restored.mappings.len(), 2);
    assert_eq!(restored.baselines.len(), 2);
    assert!(!restored.automatic);
    let captured = replay.lock().expect("核对实际回环请求");
    assert_eq!(captured.login_attempts, 2, "重新打开不自动登录");
    assert_eq!(captured.attachment_reads, 1, "后续同步未重复下载 PDF");
    assert_eq!(
        dsm.methods(),
        BTreeSet::from(["query", "login", "request", "get", "download"].map(str::to_owned))
    );
}

#[test]
fn desktop_first_upload_and_merge_require_preview_and_keep_same_titles_separate() {
    for mode in [FIRST_UPLOAD_ID, FIRST_MERGE_ID] {
        let replay = Arc::new(Mutex::new(DsmReplay { writable: true, ..Default::default() }));
        let server = Arc::clone(&replay);
        let dsm =
            MockDsm::start_https(move |request| server.lock().expect("回环请求").respond(request));
        let client = Client::from_loopback_test_root(&dsm.url(), dsm.root_der()).expect("回环证书");
        let directory = tempfile::tempdir().expect("测试工作区");
        let workspace = Workspace::open_or_initialize(directory.path()).expect("初始化");
        let catalog =
            Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3")).expect("索引");
        for title in ["本地纪要", "周会"] {
            std::fs::write(workspace.root().join(format!("{title}.md")), LOCAL_TEXT)
                .expect("本地笔记");
        }
        std::fs::write(workspace.root().join("格式示例.md"), "<script>demo()</script>\n")
            .expect("不可安全转换的笔记");
        notora_core::scan::scan_workspace(&workspace, &catalog).expect("扫描笔记");
        let mut desktop =
            DesktopSetup::open(&workspace, &directory.path().join("profile"), Some(client));
        desktop.connect(&dsm.url(), ACCOUNT, PASSWORD);
        desktop.verify_code(OTP);
        desktop.runtime.send(SyncAction::SelectNotebook(FIRST_NOTEBOOK.into()));
        desktop.await_snapshot();
        desktop.control(ControlAction::Toggled { id: AUTOMATIC_ID, checked: true });
        let labels = desktop.overview_labels();
        assert!(labels.iter().any(|s| s == "双向合并"), "{labels:?}");
        if mode == FIRST_UPLOAD_ID {
            desktop.click(mode);
        }
        desktop.click(PREVIEW_ID);
        let labels = desktop.overview_labels();
        assert!(labels.iter().any(|s| s.contains("上传 1 篇")), "{labels:?}");
        assert!(labels.iter().any(|s| s.contains("同名 1 篇")), "{labels:?}");
        assert!(labels.iter().any(|s| s.contains("仅本地 · 格式示例")), "{labels:?}");
        assert!(replay.lock().expect("读取预览").created.is_none());
        let switch =
            *desktop.settings.sync_draft.local_selection_controls.keys().next().expect("同名开关");
        desktop.control(ControlAction::Toggled { id: switch, checked: true });
        assert!(desktop.overview_labels().iter().any(|text| text.contains("上传 2 篇")));
        desktop.click(PREVIEW_ID);
        let refreshed = desktop.overview_labels();
        assert!(refreshed.iter().any(|text| text.contains("上传 1 篇")));
        desktop.click(CONFIRM_FIRST_ID);
        let view = desktop.runtime.view();
        assert!(view.mappings_reviewed, "{}", view.message);
        assert_eq!(
            view.baselines.len(),
            if mode == FIRST_UPLOAD_ID { 1 } else { 2 },
            "{}",
            view.message
        );
        assert_eq!(
            std::fs::read_to_string(workspace.root().join("周会.md")).expect("原文"),
            LOCAL_TEXT
        );
        assert_eq!(
            replay.lock().expect("读取结果").created.as_ref().expect("已创建")["title"],
            "本地纪要"
        );
        let store = Store::open(&workspace).expect("重开同步库");
        let source = store.active_source().expect("连接").expect("已连接");
        let mapping = &store.mappings(&source).expect("映射")[0];
        assert_eq!(
            store.writeback_enabled(&source, mapping).expect("日常模式"),
            mode == FIRST_MERGE_ID
        );
        if mode == FIRST_UPLOAD_ID {
            assert!(!view.automatic);
            let labels = desktop.overview_labels();
            assert!(!labels.iter().any(|label| label.contains("尚未完成首次同步")), "{labels:?}");
            assert_eq!(replay.lock().expect("检查下载").attachment_reads, 0);
        }
    }
}

#[test]
fn empty_workspace_defaults_to_merge_and_captures_new_saves_but_download_does_not() {
    use notora_sync::writeback_review::{SavedObservation, capture_observed};
    for download_only in [false, true] {
        let replay = Mutex::new(DsmReplay { writable: true, ..Default::default() });
        let dsm =
            MockDsm::start_https(move |request| replay.lock().expect("回环请求").respond(request));
        let client = Client::from_loopback_test_root(&dsm.url(), dsm.root_der()).expect("回环证书");
        let directory = tempfile::tempdir().expect("测试工作区");
        let workspace = Workspace::open_or_initialize(directory.path()).expect("初始化");
        let catalog =
            Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3")).expect("索引");
        let profile = tempfile::tempdir().expect("独立设备目录");
        let mut desktop = DesktopSetup::open(&workspace, profile.path(), Some(client));
        desktop.connect(&dsm.url(), ACCOUNT, PASSWORD);
        desktop.verify_code(OTP);
        desktop.runtime.send(SyncAction::SelectNotebook(FIRST_NOTEBOOK.into()));
        desktop.await_snapshot();
        desktop.overview_labels();
        if download_only {
            desktop.click(FIRST_DOWNLOAD_ID);
        }
        desktop.click(PREVIEW_ID);
        let labels = desktop.overview_labels();
        if !download_only {
            assert!(labels.iter().any(|s| s == "确认合并"), "{labels:?}");
        }
        desktop.click(if download_only { PULL_ID } else { CONFIRM_FIRST_ID });
        let store = Store::open(&workspace).expect("重新打开工作区");
        let source = store.active_source().expect("读取来源").expect("配置的来源");
        assert!(store.mappings_reviewed(&source).expect("已确认首次同步"));
        assert!(store.automatic(&source).expect("默认自动同步"));
        let bound = store.baselines(&source).expect("拉取的笔记").remove(0);
        let new_path = PathBuf::from("新笔记.md");
        for path in [&new_path, &bound.relative_path] {
            std::fs::write(workspace.root().join(path), "保存新正文").expect("模拟保存");
        }
        notora_core::scan::scan_workspace(&workspace, &catalog).expect("索引保存");
        let observed =
            [SavedObservation::Watcher(new_path), SavedObservation::Watcher(bound.relative_path)];
        let captured = capture_observed(&store, &catalog, &source, &observed).expect("保存通知");
        assert_eq!(captured.len(), if download_only { 0 } else { 2 });
        assert!(captured.iter().all(|item| item.operation.is_ok()));
        drop(desktop);
        let offline = PathBuf::from("关闭应用后新增.md");
        std::fs::write(workspace.root().join(&offline), "离线新增").expect("离线创建");
        notora_core::scan::scan_workspace(&workspace, &catalog).expect("启动索引");
        let _reopened = DesktopSetup::open(&workspace, profile.path(), None);
        let queue = notora_sync::outbox::Outbox::open(&store).expect("读取队列");
        let operations = queue.operations(&source).expect("启动后应补齐遗漏的保存");
        assert_eq!(operations.len(), if download_only { 0 } else { 3 });
    }
}
