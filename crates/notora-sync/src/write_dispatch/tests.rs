use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use notora_core::catalog::{NotePathOperation, NotePathOperationKind, NotePathOperationState};
use notora_core::note_command::MoveNoteRequest;
use notora_core::{Catalog, NoteCommand, UpdateNoteTitleRequest, Workspace, execute_note_command};
use serde_json::json;

use crate::engine::{ItemState, PullControl, SessionReader, pull};
use crate::outbox::{Outbox, Phase};
use crate::store::{Mapping, Store};
use crate::synology::write_fixture::{HttpsFixture, Reply, Request};
use crate::synology::{LoginOutcome, ReleaseEvidence};
use crate::write_device::WriteReview;
use crate::write_recovery::WritebackState;
use crate::writeback_review::{
    SavedObservation, capture_observed_in_mapping, enqueue_selection, preview,
};

use super::*;

const NOTEBOOK: &str = "dispatch-book";
const MOVED_NOTEBOOK: &str = "moved-book";
const OBJECT: &str = "dispatch-note";
const TITLE: &str = "会议";
const RENAMED_TITLE: &str = "改名后的会议";
const ACCOUNT: &str = "dispatcher";
const ORIGINAL: &str = "<p>原始正文</p>";
const ENCRYPTED_MARKER: &str = "<!-- textora-encrypted-markdown:v1\n";
// A complete, one-pixel PNG so the download's file-type check is exercised.
const SCREENSHOT: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
    0xde, 0x00, 0x00, 0x00, 0x0c, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x90, 0x6b, 0xba, 0x04,
    0x00, 0x02, 0x34, 0x01, 0x73, 0x80, 0xdb, 0xf5, 0xce, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e,
    0x44, 0xae, 0x42, 0x60, 0x82,
];
const SCREENSHOT_NAME: &str = "截图.png";
const SCREENSHOT_CONTENT_TYPE: &str = "image/png";
const ATTACHMENT_ID: &str = "assigned-file-id";
const DOCUMENT_NAME: &str = "notes.pdf";
const SUPPLEMENT_NAME: &str = "supplement.pdf";
const SUPPLEMENT_ID: &str = "alternate-assignment";
const DOCUMENT_CONTENT_TYPE: &str = "application/pdf";
const DOCUMENT_BYTES: &[u8] = b"%PDF-1.7\n%original fixture document\n%%EOF\n";
const REPLACEMENT_DOCUMENT: &[u8] = b"%PDF-1.7\n%replacement fixture document\n%%EOF\n";

struct RemoteAttachment {
    file_id: String,
    name: String,
    content_type: &'static str,
    reference: String,
    bytes: Vec<u8>,
}

#[derive(Clone, Copy)]
enum NotebookSide {
    Origin,
    Destination,
}

struct Remote {
    notebook_id: &'static str,
    destination_writable: bool,
    version: u64,
    html: String,
    title: String,
    can_write: bool,
    lose_reply: bool,
    submitted: usize,
    submitted_mtime: Option<u64>,
    encrypt_during_get: Option<PathBuf>,
    attachments: Vec<RemoteAttachment>,
    reject_attachment_write: bool,
    reject_stale_revision: bool,
    throttle_submission: bool,
    pause_during_get: Option<Arc<PullControl>>,
    revoke_write_permission_during_get: Option<NotebookSide>,
    pause_after_move_readback: Option<Arc<PullControl>>,
    move_gets: usize,
    pause_after_attachment_readback: Option<Arc<PullControl>>,
    attachment_gets: usize,
    during_get: Option<Box<dyn FnOnce() + Send>>,
    before_post: Option<Box<dyn FnOnce() + Send>>,
    drop_attachment_on_post: Option<String>,
    tags: Option<Vec<String>>,
    submitted_tags: Option<Vec<String>>,
}

impl Remote {
    fn serve(&mut self, request: Request) -> Reply {
        let fields = request.fields();
        match (fields["api"].as_str(), fields["method"].as_str()) {
            ("SYNO.Entry.Request", "request") => {
                let operations: serde_json::Value =
                    serde_json::from_str(&fields["compound"]).expect("解析只读分页请求");
                let api = operations[0]["api"].as_str().expect("分页 API");
                assert_eq!(operations[0]["method"], "list");
                let result = match api {
                    "SYNO.NoteStation.Notebook" => json!({
                        "total": 2,
                        "notebooks": [
                            {"object_id": NOTEBOOK, "title": "会议", "perm": if self.can_write { "rw" } else { "ro" }},
                            {"object_id": MOVED_NOTEBOOK, "title": "归档", "perm": if self.destination_writable { "rw" } else { "ro" }}
                        ]
                    }),
                    "SYNO.NoteStation.Note" => json!({"total": 1, "notes": [self.detail()]}),
                    other => panic!("unexpected list API {other}"),
                };
                Reply::json(json!({"success": true, "data": {
                    "result": [{"api": api, "success": true, "data": result}]
                }}))
            }
            ("SYNO.NoteStation.Note", "get") => {
                if let Some(hook) = self.during_get.take() {
                    hook();
                }
                if let Some(control) = self.pause_during_get.take() {
                    control.pause();
                }
                match self.revoke_write_permission_during_get.take() {
                    Some(NotebookSide::Origin) => self.can_write = false,
                    Some(NotebookSide::Destination) => self.destination_writable = false,
                    None => {}
                }
                if let Some(path) = self.encrypt_during_get.take() {
                    fs::write(path, ENCRYPTED_MARKER).expect("预读期间模拟本地加密");
                }
                let reply = Reply::json(json!({"success": true, "data": self.detail()}));
                if self.notebook_id == MOVED_NOTEBOOK {
                    self.move_gets += 1;
                    if self.move_gets == 2
                        && let Some(control) = self.pause_after_move_readback.take()
                    {
                        control.pause();
                        self.version += 1;
                        self.html = "<p>另一个客户端在回读后保存</p>".into();
                    }
                }
                if !self.attachments.is_empty() {
                    self.attachment_gets += 1;
                    if self.attachment_gets == 2
                        && let Some(control) = self.pause_after_attachment_readback.take()
                    {
                        control.pause();
                        self.version += 1;
                        self.html = "<p>回读完成后其他客户端保存的正文</p>".into();
                    }
                }
                reply
            }
            ("SYNO.NoteStation.Note", "set") => {
                if let Some(hook) = self.before_post.take() {
                    hook();
                }
                assert_eq!(fields["check_conflict"], "true");
                assert_eq!(fields["object_id"], json!(OBJECT).to_string());
                self.submitted += 1;
                self.submitted_mtime = fields.get("mtime").and_then(|seconds| seconds.parse().ok());
                if !self.can_write
                    || (fields.contains_key("parent_id") && !self.destination_writable)
                {
                    return Reply::json(json!({"success": false, "error": {"code": 105}}));
                }
                if self.reject_stale_revision && fields["ver"] != self.version.to_string() {
                    return Reply::json(json!({"success": false, "error": {"code": 1064}}));
                }
                assert_eq!(fields["ver"], self.version.to_string());
                if self.throttle_submission {
                    return Reply::Status { line: "429 Too Many Requests", retry_after: "37" };
                }
                if self.reject_attachment_write && fields.contains_key("attachment") {
                    return Reply::json(json!({"success": false, "error": {"code": 999}}));
                }
                self.version += 1;
                if let Some(destination) = fields.get("parent_id") {
                    assert_eq!(destination, &json!(MOVED_NOTEBOOK).to_string());
                    assert!(
                        !fields.contains_key("title")
                            && !fields.contains_key("content")
                            && !fields.contains_key("attachment")
                    );
                    self.notebook_id = MOVED_NOTEBOOK;
                }
                if let Some(content) = fields.get("content") {
                    self.html = serde_json::from_str(content).expect("写入内容编码为 JSON");
                }
                if let Some(title) = fields.get("title") {
                    self.title = serde_json::from_str(title).expect("写入标题编码为 JSON");
                }
                if let Some(tags) = fields.get("tag") {
                    self.submitted_tags = serde_json::from_str(tags).expect("标签编码为 JSON 数组");
                }
                if let Some(manifest) = fields.get("attachment") {
                    let manifest: serde_json::Value =
                        serde_json::from_str(manifest).expect("multipart 清单为 JSON");
                    let mut parts = request.parts();
                    for entry in manifest.as_array().expect("multipart 清单数组") {
                        let part_name = entry["name"].as_str().expect("清单记录附件 part");
                        let index = parts
                            .iter()
                            .position(|part| part.name == part_name && part.filename.is_some())
                            .expect("按清单定位原件");
                        let part = parts.swap_remove(index);
                        let name = part.filename.expect("附件 part 带原名");
                        let (reference, content_type) = if name == DOCUMENT_NAME
                            || name == SUPPLEMENT_NAME
                        {
                            assert!(entry.get("ref").is_none());
                            assert!(
                                part.bytes == DOCUMENT_BYTES || part.bytes == REPLACEMENT_DOCUMENT
                            );
                            (String::new(), DOCUMENT_CONTENT_TYPE)
                        } else {
                            assert_eq!(part.bytes, SCREENSHOT);
                            (
                                entry["ref"].as_str().expect("图片有内嵌引用").to_owned(),
                                SCREENSHOT_CONTENT_TYPE,
                            )
                        };
                        let file_id = if name == SUPPLEMENT_NAME {
                            SUPPLEMENT_ID.to_owned()
                        } else if self.attachments.is_empty() {
                            ATTACHMENT_ID.to_owned()
                        } else {
                            format!("{ATTACHMENT_ID}-{}", self.attachments.len() + 1)
                        };
                        self.attachments.push(RemoteAttachment {
                            file_id,
                            name,
                            reference,
                            content_type,
                            bytes: part.bytes,
                        });
                    }
                }
                if let Some(file_id) = self.drop_attachment_on_post.take() {
                    self.attachments.retain(|file| file.file_id != file_id);
                }
                if self.lose_reply {
                    return Reply::Disconnect;
                }
                Reply::json(json!({"success": true}))
            }
            ("SYNO.NoteStation.Note", "download") => {
                assert_eq!(fields["ver"], self.version.to_string());
                let file_id: String =
                    serde_json::from_str(&fields["file_id"]).expect("解码请求的文件标识");
                let file = self
                    .attachments
                    .iter()
                    .find(|file| file.file_id == file_id)
                    .expect("远端已存所请求的原件");
                Reply::Binary { media_type: file.content_type, bytes: file.bytes.clone() }
            }
            other => panic!("unexpected loopback API {other:?}"),
        }
    }

    fn detail(&self) -> serde_json::Value {
        let attachments = self
            .attachments
            .iter()
            .map(|file| {
                json!({
                    "file_id": file.file_id, "ref": file.reference, "name": file.name,
                    "size": file.bytes.len(), "content_type": file.content_type
                })
            })
            .collect::<Vec<_>>();
        let mut detail = json!({
            "object_id": OBJECT, "parent_id": self.notebook_id, "ver": self.version,
            "title": self.title, "content": self.html, "attachment": attachments
        });
        if let Some(tags) = &self.tags {
            detail["tag"] = json!(tags);
        }
        detail
    }
}

struct Fixture {
    _directory: tempfile::TempDir,
    _server: HttpsFixture,
    remote: Arc<Mutex<Remote>>,
    session: Session,
    store: Store,
    catalog: Catalog,
    source: Source,
    mapping: Mapping,
    queued: Uuid,
    control: Arc<PullControl>,
}

struct ImportedDevice {
    directory: tempfile::TempDir,
    session: Session,
    store: Store,
    catalog: Catalog,
    source: Source,
    mapping: Mapping,
}

impl ImportedDevice {
    fn connect(server: &HttpsFixture) -> Self {
        let LoginOutcome::Authenticated(session) =
            server.client().login(ACCOUNT, "fixture password", None).expect("测试连接可认证")
        else {
            panic!("此夹具无需二次认证")
        };
        let directory = tempfile::tempdir().expect("创建测试工作区");
        let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
        let store = Store::open(&workspace).expect("打开同步存储");
        let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
            .expect("打开笔记索引");
        let source = store.select_source(&server.url(), ACCOUNT).expect("记录同步来源");
        let mapping = Mapping { notebook_id: NOTEBOOK.to_owned(), directory: "会议".into() };
        store.save_mapping(&source, &mapping).expect("建立目录映射");
        pull(
            &workspace,
            &catalog,
            &store,
            &source,
            &SessionReader::new(&session),
            &PullControl::default(),
            |_| {},
        )
        .expect("使用实际 HTTPS 拉取建立共同基线");
        Self { directory, session, store, catalog, source, mapping }
    }
}

#[track_caller]
fn approve_saved_note(store: &Store, catalog: &Catalog, source: &Source, note_id: NoteId) -> Uuid {
    let review = preview(store, catalog, source, NOTEBOOK).expect("预览本地修订");
    enqueue_selection(store, catalog, source, &review, &[note_id])
        .expect("逐项审批")
        .remove(0)
        .operation
        .expect("已批准的本地修订入队")
}

impl Fixture {
    #[track_caller]
    fn remote(&self) -> std::sync::MutexGuard<'_, Remote> {
        self.remote.lock().expect("访问回环服务的模拟状态")
    }

    fn enabled() -> Self {
        let fixture = Self::new();
        fixture.enable();
        fixture
    }

    fn reopen_store(&self) -> Store {
        Store::open(self.store.workspace()).expect("重新打开同步库")
    }

    fn note_path(&self) -> PathBuf {
        self.store.workspace().root().join(self.binding().relative_path)
    }

    #[track_caller]
    fn resume_pull_after_restart(&self, reopened: &Store) -> Baseline {
        self.control.resume();
        let report = crate::engine::PullJob {
            workspace: reopened.workspace(),
            catalog: &self.catalog,
            store: reopened,
            source: &self.source,
            reader: &SessionReader::new(&self.session),
            control: &self.control,
        }
        .retry(OBJECT, |_| {})
        .expect("先恢复已确认的检查点，再处理第 3 版");
        assert_eq!(report.items[0].state, ItemState::Applied);
        assert!(reopened.conflicts(&self.source).expect("读取冲突记录").is_empty());
        let binding = self.binding();
        assert_eq!(binding.version, "3");
        binding
    }

    fn new() -> Self {
        Self::with_approval(|store, catalog, source, _, baseline| {
            fs::write(store.workspace().root().join(&baseline.relative_path), "批准发送的正文\n")
                .expect("保存本地修订");
            approve_saved_note(store, catalog, source, baseline.note_id)
        })
    }

    fn renamed() -> Self {
        Self::renamed_with_attachment(None)
    }

    fn renamed_with_attachment(attachment: Option<RemoteAttachment>) -> Self {
        Self::with_initial_attachment(attachment, |store, catalog, source, mapping, baseline| {
            store.set_writeback_enabled(source, mapping, true).expect("启用标题捕获");
            let original = catalog
                .note_editor_metadata(baseline.note_id)
                .expect("读取原笔记元数据")
                .expect("基线笔记活动");
            let renamed = execute_note_command(
                store.workspace(),
                catalog,
                NoteCommand::UpdateTitle(UpdateNoteTitleRequest {
                    note_id: baseline.note_id,
                    expected_title_revision: original.title_revision,
                    title: RENAMED_TITLE.to_owned(),
                }),
            )
            .expect("标题命令同时修改当前文件名");
            let metadata = catalog
                .note_editor_metadata(baseline.note_id)
                .expect("读取新标题修订")
                .expect("基线笔记活动");
            assert_eq!(renamed.previous_relative_path, Some(baseline.relative_path.clone()));
            let observations = [SavedObservation::Title {
                note_id: baseline.note_id,
                relative_path: renamed.note.relative_path,
                title_revision: metadata.title_revision,
            }];
            *capture_observed_in_mapping(store, catalog, source, mapping, &observations)
                .expect("捕获新的标题修订")[0]
                .operation
                .as_ref()
                .expect("准备发送纯标题变更")
        })
    }

    fn moved() -> Self {
        Self::moved_with_attachment(None, "归档")
    }

    fn moved_with_attachment(attachment: Option<RemoteAttachment>, directory: &str) -> Self {
        let fixture = Self::with_initial_attachment(
            attachment,
            |store, catalog, source, mapping, baseline| {
                let destination =
                    Mapping { notebook_id: MOVED_NOTEBOOK.into(), directory: directory.into() };
                store.save_mapping(source, &destination).expect("保存目标映射");
                store.set_writeback_enabled(source, &destination, true).expect("启用目标写入");
                fs::create_dir_all(store.workspace().root().join(&destination.directory))
                    .expect("创建目标目录");
                let moved = execute_note_command(
                    store.workspace(),
                    catalog,
                    NoteCommand::Move(MoveNoteRequest {
                        note_id: baseline.note_id,
                        target_directory: destination.directory.clone(),
                    }),
                )
                .expect("本地先完成移动");
                let change = crate::outbox::Change {
                    kind: ChangeKind::Move,
                    notebook_id: destination.notebook_id.clone(),
                    base: Some(crate::outbox::RemoteRevision {
                        notebook_id: baseline.notebook_id.clone(),
                        object_id: baseline.object_id.clone(),
                        version: baseline.version.clone(),
                    }),
                    revision: crate::outbox::SavedRevision {
                        title: baseline.title.clone(),
                        markdown_digest: baseline.markdown.clone(),
                        attachments: vec![],
                    },
                };
                Outbox::open(store)
                    .expect("打开队列")
                    .enqueue_move(
                        source,
                        baseline.note_id,
                        change,
                        crate::outbox::MoveApproval {
                            origin: mapping.clone(),
                            destination,
                            local_path: moved.note.relative_path,
                        },
                    )
                    .expect("确认跨映射移动")
                    .id
            },
        );
        fixture.enable();
        fixture
    }

    #[track_caller]
    fn pause_after_confirmed_move(&self, original: &Baseline) {
        self.remote().pause_after_move_readback = Some(Arc::clone(&self.control));
        assert_eq!(
            self.run_move().expect("远端移动后暂停本地绑定"),
            WriteDispatchOutcome::AwaitingReadBack(self.queued)
        );
        assert!(matches!(self.phase(), Phase::Confirmed { .. }));
        assert_eq!(&self.binding(), original);
    }

    #[track_caller]
    fn assert_move_advanced(&self) {
        assert_eq!(
            self.run_move().expect("发送并核对已批准的操作"),
            WriteDispatchOutcome::Advanced(self.queued)
        );
    }

    fn run_move(&self) -> Result<WriteDispatchOutcome, Error> {
        run_granted_write(
            &self.store,
            &self.catalog,
            &self.source,
            &self.session,
            &self.control,
            [NOTEBOOK, MOVED_NOTEBOOK]
                .into_iter()
                .map(|id| WriteGrant::move_fixture(&self.session, &self.source, id))
                .collect(),
        )
    }

    fn retry_write(&self, store: &Store, object_id: &str) -> Result<WriteDispatchOutcome, Error> {
        recover_next_write_in_scope_with_progress(
            store,
            &self.catalog,
            &self.source,
            &self.session,
            &self.control,
            &PullScope::Notes([object_id.to_owned()].into()),
            WriteObserver::Silent,
        )
    }

    fn with_approval(
        approve: impl FnOnce(&Store, &Catalog, &Source, &Mapping, &Baseline) -> Uuid,
    ) -> Self {
        Self::with_initial_attachment(None, approve)
    }

    fn with_initial_attachment(
        attachment: Option<RemoteAttachment>,
        approve: impl FnOnce(&Store, &Catalog, &Source, &Mapping, &Baseline) -> Uuid,
    ) -> Self {
        let html = attachment.as_ref().map_or_else(
            || ORIGINAL.to_owned(),
            |file| format!("<p>原始正文<img ref='{}' alt='截图'></p>", file.reference),
        );
        Self::with_remote_note(html, attachment.into_iter().collect(), approve)
    }

    fn with_remote_note(
        html: String,
        attachments: Vec<RemoteAttachment>,
        approve: impl FnOnce(&Store, &Catalog, &Source, &Mapping, &Baseline) -> Uuid,
    ) -> Self {
        Self::with_remote_note_and_tags(html, attachments, None, approve)
    }

    fn with_remote_note_and_tags(
        html: String,
        attachments: Vec<RemoteAttachment>,
        tags: Option<Vec<String>>,
        approve: impl FnOnce(&Store, &Catalog, &Source, &Mapping, &Baseline) -> Uuid,
    ) -> Self {
        let remote = Arc::new(Mutex::new(Remote {
            notebook_id: NOTEBOOK,
            destination_writable: true,
            version: 1,
            html,
            title: TITLE.to_owned(),
            can_write: true,
            lose_reply: false,
            submitted: 0,
            submitted_mtime: None,
            encrypt_during_get: None,
            attachments,
            reject_attachment_write: false,
            reject_stale_revision: false,
            throttle_submission: false,
            pause_during_get: None,
            revoke_write_permission_during_get: None,
            pause_after_move_readback: None,
            move_gets: 0,
            pause_after_attachment_readback: None,
            attachment_gets: 0,
            during_get: None,
            before_post: None,
            drop_attachment_on_post: None,
            tags,
            submitted_tags: None,
        }));
        let state = remote.clone();
        let server =
            HttpsFixture::start(move |request| state.lock().expect("控制模拟远端").serve(request));
        let ImportedDevice { directory, session, store, catalog, source, mapping } =
            ImportedDevice::connect(&server);
        let baseline = store.baselines(&source).expect("读取基线").remove(0);
        let queued = approve(&store, &catalog, &source, &mapping, &baseline);
        Self {
            _directory: directory,
            _server: server,
            remote,
            session,
            store,
            catalog,
            source,
            mapping,
            queued,
            control: Arc::new(PullControl::default()),
        }
    }

    fn grant(&self) -> WriteGrant {
        WriteGrant::fixture(&self.session, &self.source, NOTEBOOK, AttachmentCapability::Atomic)
    }

    #[track_caller]
    fn assert_edit_advanced(&self, operation: Uuid) {
        assert_eq!(
            self.run_with_grant().expect("发送并核对已批准的操作"),
            WriteDispatchOutcome::Advanced(operation)
        );
    }

    fn run_with_grant(&self) -> Result<WriteDispatchOutcome, Error> {
        self.dispatch(self.grant(), WriteObserver::Silent)
    }

    fn standalone_grant(&self) -> WriteGrant {
        WriteGrant::standalone_fixture(&self.session, &self.source, NOTEBOOK)
    }

    #[track_caller]
    fn assert_standalone_advanced(&self, operation: Uuid) {
        assert_eq!(
            self.run_with_standalone_grant().expect("发送并核对已批准的操作"),
            WriteDispatchOutcome::Advanced(operation)
        );
    }

    fn run_with_standalone_grant(&self) -> Result<WriteDispatchOutcome, Error> {
        self.dispatch(self.standalone_grant(), WriteObserver::Silent)
    }

    fn dispatch(
        &self,
        grant: WriteGrant,
        observe: WriteObserver<'_>,
    ) -> Result<WriteDispatchOutcome, Error> {
        run_granted_dispatch(
            &self.store,
            &self.catalog,
            &self.source,
            &self.session,
            &self.control,
            vec![grant],
            DispatchOptions { authority: DispatchAuthority::Fixture, observe },
        )
    }

    fn approve_current_file(&self) -> Uuid {
        self.approve_note(self.binding().note_id)
    }

    fn approve_note(&self, note_id: NoteId) -> Uuid {
        approve_saved_note(&self.store, &self.catalog, &self.source, note_id)
    }

    fn run_on_device(&self, device: &WriteDevice) -> Result<WriteDispatchOutcome, Error> {
        run_granted_dispatch(
            &self.store,
            &self.catalog,
            &self.source,
            &self.session,
            &self.control,
            vec![self.grant()],
            DispatchOptions {
                authority: DispatchAuthority::Device(device),
                observe: WriteObserver::Silent,
            },
        )
    }

    fn verify_device(&self, device: &WriteDevice) -> WritebackState {
        let WriteReview::Required(held) =
            device.prepare_review(&self.store, &self.source).expect("启动设备只读核对")
        else {
            panic!("从未验证的设备须先核对")
        };
        let _pulled = self.pull();
        self.store
            .confirm_mappings(&self.source, std::slice::from_ref(&self.mapping))
            .expect("确认当前映射");
        assert!(device.complete_review(&self.store, &self.source, held).expect("完成设备核对"));
        self.enable();
        self.store.writeback_state(&self.source).expect("读取设备见证状态").expect("已保存核对状态")
    }

    fn approve_again(&self) {
        assert_eq!(self.approve_current_file(), self.queued);
    }

    fn phase(&self) -> Phase {
        Outbox::open(&self.store)
            .expect("打开队列")
            .operations(&self.source)
            .expect("读取队列")
            .remove(0)
            .phase
    }

    fn enable(&self) {
        self.store
            .set_writeback_enabled(&self.source, &self.mapping, true)
            .expect("在测试映射上明确开启写回");
    }

    fn binding(&self) -> Baseline {
        self.store.baselines(&self.source).expect("读取共同基线").remove(0)
    }

    fn pull(&self) -> ItemState {
        pull(
            self.store.workspace(),
            &self.catalog,
            &self.store,
            &self.source,
            &SessionReader::new(&self.session),
            &PullControl::default(),
            |_| {},
        )
        .expect("从同一 HTTPS 端点重新拉取")
        .items
        .remove(0)
        .state
    }

    fn adopt_remote_conflict(&self) -> Result<ItemState, crate::engine::Error> {
        use crate::engine::{ConflictResolution, ConflictResolutionJob};

        let conflict = self
            .store
            .conflict_snapshot(&self.source, OBJECT)
            .expect("读取当前冲突")
            .expect("有可采用的远端版本");
        let job = ConflictResolutionJob {
            workspace: self.store.workspace(),
            catalog: &self.catalog,
            store: &self.store,
            source: &self.source,
            reader: &SessionReader::new(&self.session),
            control: &self.control,
        };
        job.resolve(&conflict.version, ConflictResolution::AdoptRemote)
    }
}

#[test]
fn a_moved_note_is_reconciled_after_lost_response_without_overwriting_a_later_save() {
    let fixture = Fixture::moved();
    let original = fixture.binding();
    let note =
        fixture.catalog.active_note(original.note_id).expect("读取索引").expect("移动保留身份");
    let path = fixture.store.workspace().root().join(&note.relative_path);
    fs::write(&path, "移动后保存的新正文\n").expect("保存后继本地正文");
    let retry = |object_id| fixture.retry_write(&fixture.store, object_id).expect("单项回读移动");
    assert_eq!(retry(OBJECT), WriteDispatchOutcome::Idle);
    assert_eq!(fixture.phase(), Phase::Queued);
    assert_eq!(fixture.remote().submitted, 0);

    fixture.remote().lose_reply = true;
    assert!(matches!(
        fixture.run_move(),
        Err(Error::Sending(crate::send_engine::Error::SubmissionUncertain(_)))
    ));
    let pending = fixture.phase();
    {
        let mut remote = fixture.remote();
        remote.can_write = false;
        remote.destination_writable = false;
    }
    assert_eq!(retry("another-object"), WriteDispatchOutcome::Idle);
    assert_eq!(fixture.phase(), pending);
    assert_eq!(retry(OBJECT), WriteDispatchOutcome::Advanced(fixture.queued));
    let moved = fixture.binding();
    assert_eq!(moved.note_id, original.note_id);
    assert_eq!(moved.object_id, original.object_id);
    assert_eq!(moved.notebook_id, MOVED_NOTEBOOK);
    assert_eq!(moved.relative_path, note.relative_path);
    assert_eq!(fs::read_to_string(path).expect("读取后继版本"), "移动后保存的新正文\n");
    assert_eq!(retry(OBJECT), WriteDispatchOutcome::Idle);
    assert_eq!(fixture.remote().submitted, 1);
}

#[test]
fn a_scoped_move_readback_requires_both_original_mappings() {
    let fixture = Fixture::moved();
    fixture.remote().lose_reply = true;
    assert!(fixture.run_move().is_err());
    let before = fixture.phase();
    for mapping in fixture.store.mappings(&fixture.source).expect("读取原映射") {
        let remapped = Mapping { directory: "改过的映射".into(), ..mapping.clone() };
        fixture.store.save_mapping(&fixture.source, &remapped).expect("改变已批准的映射");
        assert_eq!(
            fixture.retry_write(&fixture.store, OBJECT).expect("核对映射"),
            WriteDispatchOutcome::Idle
        );
        assert_eq!(fixture.phase(), before);
        fixture.store.save_mapping(&fixture.source, &mapping).expect("复原测试映射");
    }
    let remote = fixture.remote();
    assert_eq!(remote.submitted, 1);
    assert_eq!(remote.move_gets, 0);
}

#[test]
fn denied_destination_and_changed_origin_prevent_the_move_post() {
    let fixture = Fixture::moved();
    fixture.remote().destination_writable = false;
    assert_eq!(fixture.run_move().expect("不能写入目标"), WriteDispatchOutcome::Idle);
    assert_eq!(fixture.phase(), Phase::Queued);
    {
        let mut remote = fixture.remote();
        remote.destination_writable = true;
        remote.version += 1;
    }
    assert_eq!(
        fixture.run_move().expect("远端已经变化"),
        WriteDispatchOutcome::RemoteChanged(fixture.queued)
    );
    assert_eq!(fixture.remote().submitted, 0);
}

#[test]
fn a_move_is_never_submitted_when_either_permission_changes_during_preflight() {
    for side in [NotebookSide::Origin, NotebookSide::Destination] {
        let fixture = Fixture::moved();
        let original = fixture.binding();
        fixture.remote().revoke_write_permission_during_get = Some(side);

        let outcome = fixture.run_move();
        assert_eq!(fixture.remote().submitted, 0);
        assert_eq!(
            outcome.expect("预检发现撤权，应保留待发送记录"),
            WriteDispatchOutcome::local_pending(
                fixture.queued,
                LocalPendingReason::MovePermissionChanged
            )
        );
        assert_eq!(fixture.phase(), Phase::Preparing);
        assert_eq!(fixture.binding(), original);

        {
            let mut remote = fixture.remote();
            remote.can_write = true;
            remote.destination_writable = true;
        }
        fixture.assert_move_advanced();
        let bound = fixture.binding();
        assert_eq!((bound.note_id, bound.object_id), (original.note_id, original.object_id));
        assert_eq!(bound.notebook_id, MOVED_NOTEBOOK);
        assert_eq!(fixture.remote().submitted, 1);
    }
}

#[test]
fn an_already_sent_move_can_reconcile_after_mapping_pause_and_permission_downgrade() {
    let fixture = Fixture::moved();
    fixture.remote().lose_reply = true;
    assert!(fixture.run_move().is_err());
    fixture
        .store
        .set_writeback_enabled(&fixture.source, &fixture.mapping, false)
        .expect("发送后暂停原笔记本的写入");
    {
        let mut remote = fixture.remote();
        remote.can_write = false;
        remote.destination_writable = false;
    }

    fixture.assert_move_advanced();
    assert_eq!(fixture.binding().notebook_id, MOVED_NOTEBOOK);
    assert_eq!(fixture.remote().submitted, 1);
}

#[test]
fn confirmed_move_checkpoint_survives_a_restart_and_a_newer_remote_edit() {
    let fixture = Fixture::moved();
    let original = fixture.binding();
    fixture.pause_after_confirmed_move(&original);

    let reopened = fixture.reopen_store();
    fixture.control.resume();
    assert_eq!(
        fixture.retry_write(&reopened, OBJECT).expect("从原确认快照单项恢复本地绑定"),
        WriteDispatchOutcome::Advanced(fixture.queued)
    );
    let moved = fixture.binding();
    assert_eq!(moved.note_id, original.note_id);
    assert_eq!(moved.notebook_id, MOVED_NOTEBOOK);
    assert_eq!(moved.version, "2");
    let remote = fixture.remote();
    assert_eq!(remote.submitted, 1);
    assert_eq!(remote.move_gets, 2);
}

#[test]
fn confirmed_move_republishes_attachment_paths_after_editor_protection_is_released() {
    let fixture = moved_screenshot_fixture();
    let original = fixture.binding();
    let moved = fixture
        .catalog
        .active_note(original.note_id)
        .expect("读取活动笔记")
        .expect("本地移动已完成");
    let path = fixture.store.workspace().root().join(&moved.relative_path);
    let prior_markdown = fs::read_to_string(&path).expect("读取编辑器持有的原版本");
    fixture.control.protect([original.note_id]);
    assert_eq!(
        fixture.run_move().expect("保护状态下只确认远端移动"),
        WriteDispatchOutcome::LocalPending {
            operation_id: fixture.queued,
            reason: LocalPendingReason::MoveBindingUnavailable,
        }
    );
    assert_eq!(fixture.binding(), original);
    assert_eq!(fs::read_to_string(&path).expect("读取保护中的正文"), prior_markdown);

    fixture.control.protect([]);
    fixture.assert_move_advanced();
    let markdown = fs::read_to_string(path).expect("读取已重定位的正文");
    let paths = notora_core::extract_markdown_path_references(&moved.relative_path, &markdown);
    assert_eq!(paths[0].target_relative_path, original.resources[0].relative_path);
    assert_eq!(fixture.binding().notebook_id, MOVED_NOTEBOOK);
    assert_eq!(fixture.remote().submitted, 1);
}

fn moved_screenshot_fixture() -> Fixture {
    Fixture::moved_with_attachment(Some(remote_screenshot()), "归档/子目录")
}

fn remote_screenshot() -> RemoteAttachment {
    RemoteAttachment {
        file_id: ATTACHMENT_ID.into(),
        name: SCREENSHOT_NAME.into(),
        content_type: SCREENSHOT_CONTENT_TYPE,
        reference: "archived-screenshot".into(),
        bytes: SCREENSHOT.to_vec(),
    }
}

#[test]
fn confirmed_move_recovers_link_publication_after_the_local_note_is_renamed() {
    let fixture = moved_screenshot_fixture();
    let original = fixture.binding();
    fixture.control.protect([original.note_id]);
    fixture.run_move().expect("保护期间留下待发布的移动意图");
    let note =
        fixture.catalog.active_note(original.note_id).expect("读取本地绑定").expect("活动笔记");
    let renamed = note.relative_path.with_file_name("改名后的正文.md");
    let workspace = fixture.store.workspace();
    fs::rename(workspace.root().join(&note.relative_path), workspace.root().join(&renamed))
        .expect("在目标目录内外部重命名同一笔记");
    fixture
        .catalog
        .update_active_note_path(note.note_id, &renamed)
        .expect("扫描器记录同一身份的新文件名");
    fixture.control.protect([]);

    fixture.assert_move_advanced();
    let markdown = fs::read_to_string(workspace.root().join(&renamed)).expect("读取重命名后的文件");
    let references = notora_core::extract_markdown_path_references(&renamed, &markdown);
    assert_eq!(references[0].target_relative_path, original.resources[0].relative_path);
    assert_eq!(fixture.binding().relative_path, renamed);
    assert_eq!(fixture.remote().submitted, 1);
}

#[test]
fn move_checkpoint_captures_a_save_displaced_during_publication_as_a_conflict() {
    let fixture = moved_screenshot_fixture();
    let original = fixture.binding();
    fixture.control.protect([original.note_id]);
    fixture.run_move().expect("保护状态下停在本地发布前");
    let serialized: String = fixture
        .store
        .connection()
        .query_row(
            "SELECT record FROM intents WHERE source_id = ?1 AND object_id = ?2",
            [&fixture.source.id.to_string(), OBJECT],
            |row| row.get(0),
        )
        .expect("发布意图已经落盘");
    let intent: serde_json::Value = serde_json::from_str(&serialized).expect("解析发布意图");
    let target = &intent["target"];
    let digest = target["markdown"].as_str().expect("本地重定位稿的摘要");
    let note =
        fixture.store.workspace().root().join(target["relative_path"].as_str().expect("移动目标"));
    let displaced = note.with_file_name(format!(".notora-sync-{}-{digest}.tmp", original.note_id));
    let latest = "在原子交换窗口写下的后续保存\n";
    fs::write(note, fixture.store.object(digest).expect("读取已发布的正文"))
        .expect("模拟已经交换到目标路径");
    fs::write(displaced, latest).expect("模拟交换保存的外部文件");

    fixture.control.protect([]);
    assert_eq!(
        fixture.run_move().expect("检测到冲突后等待处理"),
        WriteDispatchOutcome::LocalPending {
            operation_id: fixture.queued,
            reason: LocalPendingReason::MoveBindingUnavailable,
        }
    );
    let conflict = fixture.store.conflicts(&fixture.source).expect("读取可处理的冲突").remove(0);
    let saved = fixture
        .store
        .object(conflict.local.as_deref().expect("保存了交换中的版本"))
        .expect("恢复外部保存正文");
    assert_eq!(saved, latest.as_bytes());
    assert_eq!(conflict.remote.notebook_id, MOVED_NOTEBOOK);
    assert_eq!(fixture.remote().submitted, 1);
}

#[test]
fn pull_and_retry_restore_the_confirmed_move_before_a_newer_revision() {
    for (targeted, saved_later) in [(false, false), (true, false), (true, true)] {
        let fixture = moved_screenshot_fixture();
        let original = fixture.binding();
        let local = fixture
            .catalog
            .active_note(original.note_id)
            .expect("读取索引")
            .expect("本地移动保留原身份");
        let path = fixture.store.workspace().root().join(&local.relative_path);
        let before = fs::read_to_string(&path).expect("读取待重定位的正文");
        fixture.pause_after_confirmed_move(&original);
        fixture.control.resume();
        fixture.control.protect([original.note_id]);
        let pull_current = || {
            let job = crate::engine::PullJob {
                workspace: fixture.store.workspace(),
                catalog: &fixture.catalog,
                store: &fixture.store,
                source: &fixture.source,
                reader: &SessionReader::new(&fixture.session),
                control: &fixture.control,
            };
            let report = if targeted { job.retry(OBJECT, |_| {}) } else { job.run(|_| {}) };
            let item = report.expect("只读拉取与本地检查点完成").items.remove(0);
            assert_eq!(item.note_id, Some(original.note_id));
            item.state
        };

        assert_eq!(pull_current(), ItemState::Deferred);
        assert_eq!(fixture.binding(), original);
        assert_eq!(fs::read_to_string(&path).expect("读取受保护正文"), before);
        assert!(fixture.store.conflicts(&fixture.source).expect("读取冲突").is_empty());

        let later = "编辑器保护期间保存的本地正文\n";
        if saved_later {
            fs::write(&path, later).expect("写入后续保存");
        }
        fixture.control.protect([]);
        let state = pull_current();
        let binding = fixture.binding();
        assert_eq!(binding.notebook_id, MOVED_NOTEBOOK);
        assert_eq!(binding.note_id, original.note_id);
        assert_eq!(binding.relative_path, local.relative_path);
        let contents = fs::read_to_string(&path).expect("读取移动后的正文");
        if saved_later {
            assert_eq!(state, ItemState::Conflict);
            assert_eq!(binding.version, "2");
            assert_eq!(contents, later);
        } else {
            assert_eq!(state, ItemState::Applied);
            assert_eq!(binding.version, "3");
            assert!(contents.contains("另一个客户端在回读后保存"));
        }
        assert_eq!(fixture.remote().submitted, 1);
    }
}

#[test]
fn title_bound_rename_over_https_keeps_the_new_path_and_later_local_body() {
    let fixture = Fixture::renamed();
    let before = fixture.binding();
    let current =
        fixture.catalog.active_note(before.note_id).expect("读取笔记").expect("保留相同身份");
    let local = fixture.store.workspace().root().join(&current.relative_path);
    let later = "改名后的下一次正文保存\n";
    fs::write(&local, later).expect("保存后续本地编辑");

    fixture.assert_edit_advanced(fixture.queued);
    let binding = fixture.binding();
    assert_eq!(binding.note_id, before.note_id);
    assert_eq!(binding.relative_path, current.relative_path);
    assert_eq!(binding.version, "2");
    assert_eq!(binding.title, RENAMED_TITLE);
    assert_eq!(binding.markdown, before.markdown);
    assert_eq!(fs::read_to_string(&local).expect("本地编辑保留"), later);
    assert!(!fixture.store.workspace().root().join(before.relative_path).exists());
    {
        let remote = fixture.remote();
        assert_eq!(remote.title, RENAMED_TITLE);
        assert_eq!(remote.html, ORIGINAL);
        assert_eq!(remote.submitted, 1);
    }
    assert_eq!(fixture.pull(), ItemState::LocalOnly);
    assert_eq!(fs::read_to_string(&local).expect("拉取后正文依然保留"), later);

    let edit = fixture.approve_note(binding.note_id);
    fixture.assert_edit_advanced(edit);
    assert_eq!(fixture.binding().relative_path, current.relative_path);
    assert_eq!(fixture.binding().version, "3");
    let remote = fixture.remote();
    assert_eq!(remote.title, RENAMED_TITLE);
    assert_eq!(remote.html, "<p>改名后的下一次正文保存</p>");
}

#[test]
fn title_bound_rename_can_reconcile_after_pull_advanced_the_checkpoint() {
    let fixture = Fixture::renamed();
    let before = fixture.binding();
    fixture.remote().lose_reply = true;
    assert!(fixture.run_with_grant().is_err());
    assert!(matches!(fixture.phase(), Phase::NeedsReconciliation { .. }));
    assert_eq!(fixture.binding(), before);

    assert_eq!(fixture.pull(), ItemState::Applied);
    let pulled = fixture.binding();
    assert_eq!(pulled.version, "2");
    assert_eq!(pulled.title, RENAMED_TITLE);
    assert_ne!(pulled.relative_path, before.relative_path);
    assert_eq!(
        fixture.retry_write(&fixture.store, OBJECT).expect("仅回读所选笔记先前的改名"),
        WriteDispatchOutcome::Advanced(fixture.queued)
    );
    assert_eq!(fixture.binding(), pulled);
    assert_eq!(fixture.run_with_grant().expect("已完成操作不再读取"), WriteDispatchOutcome::Idle);
    assert_eq!(fixture.remote().submitted, 1);
}

#[test]
fn moving_to_a_different_parent_within_the_mapping_prevents_an_approved_edit_post() {
    let fixture = Fixture::enabled();
    fs::create_dir(fixture.store.workspace().root().join("会议/子目录")).expect("建立同映射子目录");
    execute_note_command(
        fixture.store.workspace(),
        &fixture.catalog,
        NoteCommand::Move(MoveNoteRequest {
            note_id: fixture.binding().note_id,
            target_directory: "会议/子目录".into(),
        }),
    )
    .expect("移动到同映射的另一父目录");

    assert_eq!(fixture.run_with_grant().expect("移动仍交生命周期处理"), WriteDispatchOutcome::Idle);
    assert_eq!(fixture.phase(), Phase::Queued);
    assert_eq!(fixture.remote().submitted, 0);
}

#[test]
fn an_unfinished_path_operation_blocks_an_approved_rename_until_it_is_resolved() {
    let fixture = Fixture::renamed();
    let note_id = fixture.binding().note_id;
    let current = fixture.catalog.active_note(note_id).expect("查找笔记").expect("活动笔记");
    let metadata =
        fixture.catalog.note_editor_metadata(note_id).expect("读取标题修订").expect("活动笔记");
    let path_operation = Uuid::new_v4();
    fixture
        .catalog
        .prepare_note_path_operation(&NotePathOperation {
            operation_id: path_operation,
            note_id,
            kind: NotePathOperationKind::TitleRename,
            source_relative_path: current.relative_path.clone(),
            target_relative_path: current.relative_path.with_file_name("尚未改名.md"),
            expected_title_revision: metadata.title_revision,
            state: NotePathOperationState::Prepared,
        })
        .expect("记录未完成路径操作");

    assert_eq!(fixture.run_with_grant().expect("路径操作期间等待"), WriteDispatchOutcome::Idle);
    assert_eq!(fixture.phase(), Phase::Queued);
    assert_eq!(fixture.remote().submitted, 0);
    fixture
        .catalog
        .update_note_path_operation_state(path_operation, NotePathOperationState::RolledBack)
        .expect("本地路径操作已经回滚");
    fixture.assert_edit_advanced(fixture.queued);
}

#[test]
fn verified_build_evidence_is_bound_to_the_exact_authenticated_deployment() {
    let fixture = Fixture::new();
    let session = &fixture.session;
    let source = &fixture.source;
    let digest = deployment_fingerprint(source, session, NOTEBOOK);
    let release =
        ReleaseEvidence { dsm_version: "7.4.1-90080 Update 1".into(), note_station_build: 3938 };
    let read_release = || Ok(release.clone());
    let manifest = serde_json::json!({
        "format": deployments::FORMAT,
        "deployments": [{
            "notebook_id": NOTEBOOK,
            "fingerprint": digest.to_hex().as_str(),
            "release": release,
            "scope": "acknowledged_plain_create"
        }]
    });
    let parsed = parse_deployments(Some(&manifest.to_string()));
    let grants = grants_for_deployments(source, session, &parsed, read_release);
    let [grant] = grants.as_slice() else {
        panic!("同一部署应有且仅有一个写入许可")
    };
    assert!(grant.allows(source, NOTEBOOK, &session.note_write_path(), WRITE_API_VERSION));
    assert!(grant.allows_create());
    assert!(!grant.allows_create_attachments());
    assert!(!grant.allows_attachments());
    assert!(!grant.allows_standalone_attachments());
    assert!(!grant.allows_move());
    assert!(!grant.allows(
        source,
        "untested-notebook",
        &session.note_write_path(),
        WRITE_API_VERSION
    ));

    let mut edits = manifest.clone();
    edits["deployments"][0]["scope"] = "version_checked_edits_and_multipart_create".into();
    let profile = tempfile::tempdir().expect("独立设备配置");
    let file = profile.path().join("local-verified-write-deployments.json");
    fs::write(&file, edits.to_string()).expect("保存本机验收结果");
    let parsed_edits = deployments::load_deployments(None, profile.path());
    assert_eq!(parsed_edits.len(), 1);
    assert!(deployments::load_deployments(Some("broken"), profile.path()).is_empty());
    fs::write(&file, "broken").expect("模拟损坏的验收记录");
    assert!(deployments::load_deployments(None, profile.path()).is_empty());
    let edit_grants = grants_for_deployments(source, session, &parsed_edits, read_release);
    assert_eq!(edit_grants.len(), 1);
    assert!(edit_grants[0].allows_edit());
    assert!(edit_grants[0].allows_create_attachments());
    assert!(!edit_grants[0].allows_move());
    assert!(!grant.allows_edit());

    let mut tampered = manifest.clone();
    tampered["deployments"][0]["notebook_id"] = "untested-notebook".into();
    assert!(
        grants_for_deployments(
            source,
            session,
            &parse_deployments(Some(&tampered.to_string())),
            read_release
        )
        .is_empty()
    );
    tampered["deployments"][0]["conditional_move"] = true.into();
    assert!(parse_deployments(Some(&tampered.to_string())).is_empty());
    assert!(parse_deployments(Some("invalid release evidence")).is_empty());
    let another_account = Source { account: "another-account".into(), ..source.clone() };
    assert!(grants_for_deployments(&another_account, session, &parsed, read_release).is_empty());

    let mut multipart = manifest.clone();
    multipart["deployments"][0]["scope"] = "acknowledged_multipart_create".into();
    let verified = parse_deployments(Some(&multipart.to_string()));
    let multipart_grants = grants_for_deployments(source, session, &verified, read_release);
    let [multipart_grant] = multipart_grants.as_slice() else {
        panic!("该部署应能独立登记附件新建资格")
    };
    assert!(multipart_grant.allows_create());
    assert!(multipart_grant.allows_create_attachments());
    assert!(!multipart_grant.allows_edit());
    assert!(!multipart_grant.allows_move());
    assert!(grants_for_deployments(&another_account, session, &verified, read_release).is_empty());

    fixture.enable();
    let outcome = run_granted_write(
        &fixture.store,
        &fixture.catalog,
        source,
        session,
        &fixture.control,
        grants,
    )
    .expect("新建资格应保留已绑定笔记的本地编辑");
    assert_eq!(
        outcome,
        WriteDispatchOutcome::LocalPending {
            operation_id: fixture.queued,
            reason: LocalPendingReason::EditCapability,
        }
    );
    assert_eq!(fixture.phase(), Phase::Queued);
    assert_eq!(fixture.remote().submitted, 0);

    let mut old_format = manifest.clone();
    old_format["format"] = 1.into();
    assert!(parse_deployments(Some(&old_format.to_string())).is_empty());
    let mut obsolete = manifest;
    obsolete["deployments"][0]["scope"] = "note_edits_plain_create_atomic_attachments".into();
    assert!(parse_deployments(Some(&obsolete.to_string())).is_empty());
}

#[test]
fn an_upgrade_with_the_same_write_api_invalidates_the_verified_deployment() {
    let release = Arc::new(Mutex::new(("DSM 7.4.1-90080 Update 1", 3938)));
    let served = release.clone();
    let server = HttpsFixture::start_with_registry(
        json!({
            "SYNO.API.Auth": {"path": "entry.cgi", "minVersion": 3, "maxVersion": 7},
            "SYNO.NoteStation.Note": {"path": "entry.cgi", "minVersion": 2, "maxVersion": 3},
            "SYNO.DSM.Info": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 2}
        }),
        move |request| {
            let (dsm, package) = *served.lock().expect("读模拟服务的已安装版本");
            match request.fields()["api"].as_str() {
                "SYNO.Entry.Request" => Reply::json(json!({"success": true, "data": {
                    "result": [{"api": "SYNO.NoteStation.Info", "success": true, "data": {
                        "version": {"build": package}
                    }}]
                }})),
                "SYNO.DSM.Info" => Reply::json(json!({"success": true, "data": {
                    "version": 90080, "version_string": dsm
                }})),
                _ => panic!("版本核对不应调用正文写入或其他笔记 API"),
            }
        },
    );
    let client = server.client();
    let LoginOutcome::Authenticated(session) =
        client.login(ACCOUNT, "fixture-password", None).expect("认证隔离的模拟账号")
    else {
        panic!("模拟 NAS 应支持正常认证");
    };
    let source =
        Source { id: Uuid::new_v4(), server: client.server().into(), account: ACCOUNT.into() };
    let manifest = json!({
        "format": deployments::FORMAT,
        "deployments": [{
            "notebook_id": NOTEBOOK,
            "fingerprint": deployment_fingerprint(&source, &session, NOTEBOOK).to_hex().as_str(),
            "release": {"dsm_version": "7.4.1-90080 Update 1", "note_station_build": 3938},
            "scope": "acknowledged_multipart_create"
        }]
    });
    let deployments = parse_deployments(Some(&manifest.to_string()));
    let fresh = || {
        grants_for_deployments(&source, &session, &deployments, || {
            session.write_release_evidence(true)
        })
    };
    assert_eq!(fresh().len(), 1);
    *release.lock().expect("模拟 Note Station 套件升级") = ("DSM 7.4.1-90080 Update 1", 3939);
    assert!(fresh().is_empty());
    assert!(
        grants_for_deployments(&source, &session, &deployments, || session
            .write_release_evidence(false))
        .is_empty()
    );
    *release.lock().expect("模拟 DSM 更新") = ("DSM 7.4.1-90080 Update 2", 3938);
    assert!(fresh().is_empty());
    *release.lock().expect("模拟服务暂时无法报告套件版本") = ("DSM 7.4.1-90080 Update 1", 0);
    assert!(fresh().is_empty());
    *release.lock().expect("模拟可验证版本恢复") = ("DSM 7.4.1-90080 Update 1", 3938);
    assert_eq!(fresh().len(), 1);
}

#[test]
fn a_writable_notebook_and_local_opt_in_do_not_supply_release_evidence() {
    let fixture = Fixture::new();
    let profile = tempfile::tempdir().expect("创建设备配置");
    let device = WriteDevice::new(profile.path().into());
    fixture.enable();
    assert!(verified_write_notebooks(&fixture.source, &fixture.session).is_empty());
    assert_eq!(
        run_next_write(
            &fixture.store,
            &fixture.catalog,
            &fixture.source,
            &fixture.session,
            &fixture.control,
            &device,
        )
        .expect("现有 NAS 保持只读"),
        WriteDispatchOutcome::Idle
    );
    assert_eq!(fixture.phase(), Phase::Queued);
    assert_eq!(fixture.remote().submitted, 0);
}

#[test]
fn paused_mapping_or_revoked_permissions_leave_the_approved_item_queued() {
    let fixture = Fixture::new();
    assert_eq!(fixture.run_with_grant().expect("映射未开启"), WriteDispatchOutcome::Idle);
    fixture.enable();
    fixture.remote().can_write = false;
    assert_eq!(fixture.run_with_grant().expect("共享权限已撤销"), WriteDispatchOutcome::Idle);
    assert_eq!(fixture.phase(), Phase::Queued);
    assert_eq!(fixture.remote().submitted, 0);
}

#[test]
fn bound_edits_and_renames_are_never_submitted_after_permission_changes_during_preflight() {
    for (open, expected_title, expected_html) in [
        (Fixture::new as fn() -> Fixture, TITLE, "<p>批准发送的正文</p>"),
        (Fixture::renamed, RENAMED_TITLE, ORIGINAL),
    ] {
        let fixture = open();
        fixture.enable();
        let original = fixture.binding();
        let note = fixture
            .catalog
            .active_note(original.note_id)
            .expect("读取原笔记索引")
            .expect("原笔记活动");
        let path = fixture.store.workspace().root().join(&note.relative_path);
        let contents = fs::read(&path).expect("读取已保存的本地文件");
        fixture.remote().revoke_write_permission_during_get = Some(NotebookSide::Origin);

        let outcome = fixture.run_with_grant();
        assert_eq!(fixture.remote().submitted, 0);
        assert_eq!(
            outcome.expect("预检发现撤权，应保留待发送记录"),
            WriteDispatchOutcome::local_pending(
                fixture.queued,
                LocalPendingReason::EditPermissionChanged
            )
        );
        assert_eq!(fixture.phase(), Phase::Preparing);
        assert_eq!(fixture.binding(), original);

        fixture.remote().can_write = true;
        fixture.assert_edit_advanced(fixture.queued);
        let bound = fixture.binding();
        assert_eq!((bound.note_id, bound.object_id), (original.note_id, original.object_id));
        assert_eq!(bound.relative_path, note.relative_path);
        assert_eq!(fs::read(path).expect("读取保留的本地文件"), contents);
        let remote = fixture.remote();
        assert_eq!(
            (remote.submitted, remote.title.as_str(), remote.html.as_str()),
            (1, expected_title, expected_html)
        );
    }
}

#[test]
fn unified_review_metadata_refresh_retries_a_blocked_save_against_the_new_version() {
    let fixture = Fixture::enabled();
    fixture.remote().version = 2;
    assert_eq!(
        fixture.run_with_grant().expect("旧版本不能直接覆盖群晖"),
        WriteDispatchOutcome::RemoteChanged(fixture.queued)
    );
    assert_eq!(fixture.phase(), Phase::BaseChanged);
    assert_eq!(fixture.pull(), ItemState::LocalOnly);
    assert_eq!(fixture.binding().version, "2");
    assert_eq!(fixture.phase(), Phase::Queued);
    fixture.assert_edit_advanced(fixture.queued);
    assert_eq!(fixture.remote().submitted, 1);
}

#[test]
fn a_same_version_remote_body_change_prevents_the_conditional_post() {
    let fixture = Fixture::enabled();
    fixture.remote().html = "<p>远端先改了正文</p>".to_owned();
    assert_eq!(
        fixture.run_with_grant().expect("写前核对发现远端变化"),
        WriteDispatchOutcome::RemoteChanged(fixture.queued)
    );
    assert_eq!(fixture.phase(), Phase::BaseChanged);
    assert_eq!(fixture.remote().submitted, 0);
}

#[test]
fn adopting_remote_retires_a_stale_write_when_publication_recovers_after_a_failure() {
    let fixture = Fixture::enabled();
    let earlier = fixture.binding();
    {
        let mut remote = fixture.remote();
        remote.version = 2;
        remote.html = "<p>另一设备的正文</p>".into();
    }
    assert_eq!(
        fixture.run_with_grant().expect("阻止旧基线提交"),
        WriteDispatchOutcome::RemoteChanged(fixture.queued)
    );
    assert_eq!(fixture.pull(), ItemState::Conflict);
    let conflict = fixture
        .store
        .conflict_snapshot(&fixture.source, OBJECT)
        .expect("读取原冲突")
        .expect("已保留冲突");
    let outbox = Outbox::open(&fixture.store).expect("读取队列");
    let pending = outbox.operations(&fixture.source).expect("读取原待发送操作");
    fixture
        .store
        .connection()
        .execute_batch(
            "CREATE TRIGGER fail_adopt_baseline BEFORE UPDATE ON bindings
         BEGIN SELECT RAISE(ABORT, 'fixture baseline commit failed'); END;",
        )
        .expect("令本地索引提交后的同步库结算失败");

    assert!(fixture.adopt_remote_conflict().is_err());
    assert_eq!(outbox.operations(&fixture.source).expect("失败时原队列仍在"), pending);
    assert_eq!(fixture.binding(), earlier);
    fixture
        .store
        .connection()
        .execute_batch("DROP TRIGGER fail_adopt_baseline")
        .expect("解除模拟故障");
    assert_eq!(
        crate::engine::recover_published(fixture.store.workspace(), &fixture.catalog)
            .expect("重开后继续结算已经落盘的采用操作"),
        1
    );
    let current = fixture.binding();
    assert_eq!(current.version, "2");
    assert_eq!(current.note_id, earlier.note_id);
    assert!(outbox.operations(&fixture.source).expect("读取恢复后的队列").is_empty());
    assert_eq!(
        fixture
            .store
            .conflict_snapshot_at(&fixture.source, &conflict.version)
            .expect("读取历史冲突")
            .expect("历史仍保留")
            .local,
        conflict.local
    );

    let saved = "采用远端后另行保存的正文\n";
    fs::write(fixture.store.workspace().root().join(&current.relative_path), saved)
        .expect("新的正文保存");
    let observed = SavedObservation::Editor {
        note_id: current.note_id,
        relative_path: current.relative_path,
        digest: blake3::hash(saved.as_bytes()).to_hex().to_string(),
    };
    let approved = capture_observed_in_mapping(
        &fixture.store,
        &fixture.catalog,
        &fixture.source,
        &fixture.mapping,
        &[observed],
    )
    .expect("捕获新基线上的保存")
    .remove(0)
    .operation
    .expect("新保存可以正常入队");
    fixture.assert_edit_advanced(approved);
    assert_eq!(fixture.remote().submitted, 1);
}

#[test]
fn adopting_remote_retires_an_unsent_successor_but_keeps_the_in_flight_write() {
    let fixture = Fixture::enabled();
    fixture.remote().lose_reply = true;
    assert!(fixture.run_with_grant().is_err());
    let binding = fixture.binding();
    fs::write(
        fixture.store.workspace().root().join(&binding.relative_path),
        "在途期间保存的后继修改\n",
    )
    .expect("保存后续正文");
    let later = fixture.approve_current_file();
    let outbox = Outbox::open(&fixture.store).expect("打开队列");
    let pending = outbox.operations(&fixture.source).expect("读取在途及后续操作");
    assert!(matches!(pending[0].phase, Phase::NeedsReconciliation { .. }));
    assert_eq!(pending[1].id, later);
    assert_eq!(pending[1].phase, Phase::Queued);
    {
        let mut remote = fixture.remote();
        remote.version += 1;
        remote.html = "<p>远端又保存了一版</p>".into();
    }
    assert_eq!(fixture.pull(), ItemState::Conflict);
    assert_eq!(fixture.adopt_remote_conflict().expect("采用已复核的远端正文"), ItemState::Applied);
    assert_eq!(
        outbox.operations(&fixture.source).expect("仅保留无法断定结果的请求"),
        [pending[0].clone()]
    );
    assert_eq!(
        fixture.run_with_grant().expect("按原请求核对"),
        WriteDispatchOutcome::AwaitingReadBack(fixture.queued)
    );
    assert_eq!(fixture.remote().submitted, 1);
}

#[test]
fn adopting_remote_keeps_a_queue_revision_changed_after_the_resolution_was_staged() {
    let fixture = Fixture::enabled();
    {
        let mut remote = fixture.remote();
        remote.version = 2;
        remote.html = "<p>另一设备的正文</p>".into();
    }
    assert_eq!(fixture.pull(), ItemState::Conflict);
    fixture
        .store
        .connection()
        .execute_batch(
            "CREATE TRIGGER fail_adopt_baseline BEFORE UPDATE ON bindings
         BEGIN SELECT RAISE(ABORT, 'fixture baseline commit failed'); END;",
        )
        .expect("令首次采用停在事务结算之前");
    assert!(fixture.adopt_remote_conflict().is_err());

    let outbox = Outbox::open(&fixture.store).expect("打开待发送队列");
    let before = outbox.operations(&fixture.source).expect("读取被选择的旧修订").remove(0);
    let mut revision = before.change.clone();
    revision.revision.markdown_digest =
        fixture.store.put_object("另一条独立保存\n".as_bytes()).expect("准备下一份待发送快照");
    let updated = outbox
        .enqueue(&fixture.source, before.note_id, revision)
        .expect("模拟队列同 ID 的修订变化");
    assert_eq!(updated.id, before.id);
    assert_ne!(updated.change.revision, before.change.revision);
    fixture
        .store
        .connection()
        .execute_batch("DROP TRIGGER fail_adopt_baseline")
        .expect("允许恢复结算");
    assert_eq!(
        crate::engine::recover_published(fixture.store.workspace(), &fixture.catalog)
            .expect("恢复已经发布的远端版本"),
        1
    );
    assert_eq!(outbox.operations(&fixture.source).expect("读取恢复后的队列"), [updated]);
    assert_eq!(fixture.binding().version, "2");
    assert_eq!(fixture.remote().submitted, 0);
}

#[test]
fn a_revision_rejected_after_preflight_can_be_resolved_without_an_uncertain_submission() {
    verify_revision_rejection_after_preflight(Fixture::new(), false);
}

#[test]
fn an_atomic_edit_rejected_after_preflight_keeps_the_local_original() {
    let fixture = Fixture::with_approval(|store, catalog, source, _, baseline| {
        let note = store.workspace().root().join(&baseline.relative_path);
        fs::write(note.with_file_name(SCREENSHOT_NAME), SCREENSHOT).expect("保存本地 PNG");
        fs::write(note, format!("本地正文和 ![截图]({SCREENSHOT_NAME})\n"))
            .expect("绑定待发送的图片引用");
        approve_saved_note(store, catalog, source, baseline.note_id)
    });
    verify_revision_rejection_after_preflight(fixture, true);
}

fn verify_revision_rejection_after_preflight(fixture: Fixture, with_image: bool) {
    use crate::engine::{ConflictResolution, ConflictResolutionJob};

    const PEER: &str = "第二个工作区先提交的修订\n";
    const MERGED: &str = "解决并发冲突后的合并正文\n";
    fixture.enable();
    fixture.remote().reject_stale_revision = true;
    let peer = ImportedDevice::connect(&fixture._server);
    peer.store.set_writeback_enabled(&peer.source, &peer.mapping, true).expect("启用第二个工作区");
    let peer_base = peer.store.baselines(&peer.source).expect("读取第二个工作区的基线").remove(0);
    fs::write(peer.store.workspace().root().join(&peer_base.relative_path), PEER)
        .expect("保存第二个工作区的本地正文");
    let approved_peer =
        approve_saved_note(&peer.store, &peer.catalog, &peer.source, peer_base.note_id);

    let outcome = fixture
        .dispatch(
            fixture.grant(),
            WriteObserver::Stages(&|progress| {
                if progress.stage == WriteStage::Submitting {
                    assert_eq!(fixture.remote().version, 1);
                    assert_eq!(
                        run_granted_write(
                            &peer.store,
                            &peer.catalog,
                            &peer.source,
                            &peer.session,
                            &PullControl::default(),
                            vec![WriteGrant::fixture(
                                &peer.session,
                                &peer.source,
                                NOTEBOOK,
                                AttachmentCapability::Atomic
                            )]
                        )
                        .expect("第二个工作区在核对与提交间写回"),
                        WriteDispatchOutcome::Advanced(approved_peer),
                    );
                }
            }),
        )
        .expect("明确拒绝应进入冲突状态");
    assert_eq!(outcome, WriteDispatchOutcome::RemoteChanged(fixture.queued));
    assert_eq!(fixture.phase(), Phase::BaseChanged);
    assert_eq!(fixture.run_with_grant().expect("过期的请求不可重发"), WriteDispatchOutcome::Idle);
    {
        let remote = fixture.remote();
        assert_eq!(remote.version, 2);
        assert_eq!(remote.submitted, 2);
        assert!(remote.html.contains(PEER.trim()));
        assert!(remote.attachments.is_empty());
    }
    assert_eq!(fixture.pull(), ItemState::Conflict);
    let conflict = fixture
        .store
        .conflict_snapshot(&fixture.source, OBJECT)
        .expect("读取快照")
        .expect("保存三方冲突");
    assert_eq!(conflict.remote.markdown, PEER);
    if with_image {
        let local = conflict.local.as_ref().expect("保留本地图片引用");
        let [image] = local.resources.as_slice() else { panic!("归档一份本地图片") };
        assert_eq!(fixture.store.object(&image.digest).expect("保留被拒绝的原件"), SCREENSHOT);
    }
    let draft = fixture
        .store
        .save_merge_draft(&fixture.source, &conflict.version, None, MERGED)
        .expect("保存人工合并稿");
    let reader = SessionReader::new(&fixture.session);
    let resolver = ConflictResolutionJob {
        workspace: fixture.store.workspace(),
        catalog: &fixture.catalog,
        store: &fixture.store,
        source: &fixture.source,
        reader: &reader,
        control: &fixture.control,
    };
    assert_eq!(
        resolver
            .resolve(&conflict.version, ConflictResolution::UseMergeDraft(draft.revision))
            .expect("应用人工合并稿"),
        ItemState::Applied
    );
    assert_eq!(fixture.approve_current_file(), fixture.queued);
    fixture.assert_edit_advanced(fixture.queued);
    let remote = fixture.remote();
    assert_eq!(remote.version, 3);
    assert_eq!(remote.submitted, 3);
    assert!(remote.html.contains(MERGED.trim()));
}

#[test]
fn a_lost_response_is_reconciled_over_https_without_resubmission() {
    let fixture = Fixture::enabled();
    fixture.remote().lose_reply = true;
    let stages = std::cell::RefCell::new(Vec::new());
    let dispatch = || {
        fixture.dispatch(
            fixture.grant(),
            WriteObserver::Stages(&|progress| {
                assert_eq!(progress.notebook_id, NOTEBOOK);
                assert_eq!(progress.kind, ChangeKind::Edit);
                assert!(!progress.title.is_empty());
                if progress.stage == WriteStage::Submitting {
                    assert!(matches!(fixture.phase(), Phase::Submitting { .. }));
                    assert_eq!(fixture.remote().submitted, 0);
                }
                stages.borrow_mut().push(progress.stage);
            }),
        )
    };
    assert!(dispatch().is_err(), "提交后断线应报告待核对");
    assert!(matches!(fixture.phase(), Phase::NeedsReconciliation { .. }));
    assert_eq!(stages.take(), [WriteStage::Preflight, WriteStage::Submitting]);
    assert_eq!(
        dispatch().expect("通过原真实 Session 回读并推进基线"),
        WriteDispatchOutcome::Advanced(fixture.queued)
    );
    assert_eq!(stages.take(), [WriteStage::ReadingBack, WriteStage::Applying]);
    let binding = fixture.binding();
    assert_eq!(binding.version, "2");
    assert_eq!(fixture.remote().submitted, 1);
}

#[test]
fn a_scoped_retry_recovers_a_lost_edit_response_with_only_read_permission() {
    let fixture = Fixture::enabled();
    fixture.remote().lose_reply = true;
    assert!(fixture.run_with_grant().is_err());
    let pending = fixture.phase();
    assert!(matches!(pending, Phase::NeedsReconciliation { .. }));
    fixture.remote().can_write = false;
    let retry =
        |object_id: &str| fixture.retry_write(&fixture.store, object_id).expect("单条只读回读");
    assert_eq!(retry("another-note"), WriteDispatchOutcome::Idle);
    assert_eq!(fixture.phase(), pending);
    assert_eq!(fixture.binding().version, "1");
    assert_eq!(retry(OBJECT), WriteDispatchOutcome::Advanced(fixture.queued));
    assert_eq!(fixture.binding().version, "2");
    assert_eq!(retry(OBJECT), WriteDispatchOutcome::Idle);
    assert_eq!(fixture.remote().submitted, 1);
}

#[test]
fn a_confirmed_body_edit_uses_its_readback_when_a_newer_revision_arrives() {
    let fixture = Fixture::enabled();
    let published = fixture
        .dispatch(
            fixture.grant(),
            WriteObserver::Stages(&|progress| {
                if progress.stage == WriteStage::Applying {
                    assert!(matches!(fixture.phase(), Phase::Confirmed { .. }));
                    let mut remote = fixture.remote();
                    assert_eq!(remote.version, 2);
                    remote.version += 1;
                    remote.html = "<p>另一客户端保存的新版本</p>".into();
                }
            }),
        )
        .expect("本地应用只需先前已核对的第 2 版");
    assert_eq!(published, WriteDispatchOutcome::Advanced(fixture.queued));
    assert_eq!(fixture.binding().version, "2");

    assert_eq!(fixture.pull(), ItemState::Applied);
    assert_eq!(fixture.binding().version, "3");
    let path = fixture.note_path();
    assert_eq!(fs::read_to_string(path).expect("读取后续版本"), "另一客户端保存的新版本\n");
    assert_eq!(fixture.remote().submitted, 1);
}

#[test]
fn retry_restores_the_confirmed_rename_and_its_original_file_before_pulling_a_newer_revision() {
    let fixture = Fixture::renamed_with_attachment(Some(remote_screenshot()));
    let before = fixture.binding();
    let [resource] = before.resources.as_slice() else { panic!("基线有一份原件") };
    let archived = fixture.store.workspace().metadata_directory().join("sync/objects");
    fixture.remote().before_post = Some(Box::new({
        let path = archived.join(&resource.digest);
        move || fs::remove_file(path).expect("清除可由远端回读补回的归档")
    }));
    assert_eq!(
        fixture
            .dispatch(
                fixture.grant(),
                WriteObserver::Stages(&|progress| {
                    if progress.stage == WriteStage::ReadingBack {
                        let mut remote = fixture.remote();
                        remote.attachment_gets = 0;
                        remote.pause_after_attachment_readback = Some(Arc::clone(&fixture.control));
                    }
                }),
            )
            .expect("改名及原件已经独立核对"),
        WriteDispatchOutcome::AwaitingReadBack(fixture.queued)
    );
    assert!(matches!(fixture.phase(), Phase::Confirmed { .. }));
    assert_eq!(fixture.binding(), before);

    let reopened = fixture.reopen_store();
    assert_eq!(reopened.object(&resource.digest).expect("回读补回归档原件"), SCREENSHOT);
    let binding = fixture.resume_pull_after_restart(&reopened);
    assert_eq!(binding.note_id, before.note_id);
    assert_eq!(binding.title, RENAMED_TITLE);
    assert_eq!(binding.resources, before.resources);
    assert_eq!(fixture.remote().submitted, 1);
}

#[test]
fn two_offline_edits_can_send_an_approved_merge_after_the_stale_write_is_blocked() {
    use crate::engine::{ConflictResolution, ConflictResolutionJob};

    const PEER_TEXT: &str = "第二个工作区的离线正文\n";
    const MERGED: &str = "合并两边后保存的正文\n";
    let first = Fixture::enabled();
    let ImportedDevice { directory: _peer_directory, session, store, catalog, source, mapping } =
        ImportedDevice::connect(&first._server);
    store.set_writeback_enabled(&source, &mapping, true).expect("开启第二个工作区的写回");
    let base = store.baselines(&source).expect("读取第二个工作区基线").remove(0);
    assert_eq!(base.version, first.binding().version);
    assert_ne!(base.note_id, first.binding().note_id);
    let note_path = store.workspace().root().join(&base.relative_path);
    let approve = || approve_saved_note(&store, &catalog, &source, base.note_id);
    fs::write(&note_path, PEER_TEXT).expect("保存第二个工作区的离线编辑");
    let stale = approve();

    first.remote().lose_reply = true;
    assert!(first.run_with_grant().is_err());
    assert_eq!(
        first.run_with_grant().expect("独立回读确认原请求"),
        WriteDispatchOutcome::Advanced(first.queued)
    );
    first.remote().lose_reply = false;
    let control = PullControl::default();
    let run = || {
        run_granted_write(
            &store,
            &catalog,
            &source,
            &session,
            &control,
            vec![WriteGrant::fixture(&session, &source, NOTEBOOK, AttachmentCapability::Atomic)],
        )
        .expect("第二个工作区的写回结果")
    };
    assert_eq!(run(), WriteDispatchOutcome::RemoteChanged(stale));
    assert_eq!(first.remote().submitted, 1);

    let reader = SessionReader::new(&session);
    let report = pull(store.workspace(), &catalog, &store, &source, &reader, &control, |_| {})
        .expect("拉取第一个工作区已提交的版本");
    assert_eq!(report.items[0].state, ItemState::Conflict);
    let conflict =
        store.conflict_snapshot(&source, OBJECT).expect("读取三方快照").expect("已保存冲突");
    assert_eq!(conflict.base.as_ref().expect("共同正文").markdown, "原始正文\n");
    assert_eq!(conflict.local.as_ref().expect("本地正文").markdown, PEER_TEXT);
    assert_eq!(conflict.remote.markdown, "批准发送的正文\n");
    assert_eq!(fs::read_to_string(&note_path).expect("冲突未覆盖本地正文"), PEER_TEXT);
    let draft =
        store.save_merge_draft(&source, &conflict.version, None, MERGED).expect("保存人工合并稿");
    let resolver = ConflictResolutionJob {
        workspace: store.workspace(),
        catalog: &catalog,
        store: &store,
        source: &source,
        reader: &reader,
        control: &control,
    };
    assert_eq!(
        resolver
            .resolve(&conflict.version, ConflictResolution::UseMergeDraft(draft.revision))
            .expect("应用合并稿"),
        ItemState::Applied
    );
    assert_eq!(fs::read_to_string(note_path).expect("合并稿已应用"), MERGED);
    assert!(
        store.conflict_history(&source, OBJECT).expect("保留历史冲突").contains(&conflict.version)
    );
    assert_eq!(first.remote().submitted, 1);

    let approved = approve();
    assert_eq!(approved, stale);
    assert_eq!(run(), WriteDispatchOutcome::Advanced(approved));
    assert_eq!(first.pull(), ItemState::Applied);
    let final_base = first.binding();
    assert_eq!(final_base.version, "3");
    assert_eq!(
        first.store.object(final_base.expected_local_markdown()).expect("另一台设备收到合并稿"),
        MERGED.as_bytes()
    );
    assert_eq!(first.remote().submitted, 2);
}

#[test]
fn explicit_approval_after_resolving_a_same_version_conflict_can_resume_the_write() {
    use crate::engine::{ConflictResolution, ConflictResolutionJob};

    const MERGED: &str = "本地与远端的合并结果\n";
    let fixture = Fixture::enabled();
    let queue = Outbox::open(&fixture.store).expect("打开待发送队列");
    queue.claim(&fixture.source).expect("领取原操作").expect("原操作正等待提交");
    fs::write(fixture.note_path(), MERGED).expect("先保存上一项等待期间的后续正文");
    assert_ne!(fixture.approve_current_file(), fixture.queued);
    fixture.remote().html = "<p>远端修改</p>".into();
    assert_eq!(
        fixture.run_with_grant().expect("旧快照不能提交"),
        WriteDispatchOutcome::RemoteChanged(fixture.queued)
    );
    assert_eq!(fixture.pull(), ItemState::Conflict);
    let conflict = fixture
        .store
        .conflict_snapshot(&fixture.source, OBJECT)
        .expect("读取冲突快照")
        .expect("相同版本也记录内容冲突");
    let draft = fixture
        .store
        .save_merge_draft(&fixture.source, &conflict.version, None, MERGED)
        .expect("保留人工合并稿");
    let reader = SessionReader::new(&fixture.session);
    let resolver = ConflictResolutionJob {
        workspace: fixture.store.workspace(),
        catalog: &fixture.catalog,
        store: &fixture.store,
        source: &fixture.source,
        reader: &reader,
        control: &fixture.control,
    };
    assert_eq!(
        resolver
            .resolve(&conflict.version, ConflictResolution::UseMergeDraft(draft.revision))
            .expect("复核远端内容后保存合并稿"),
        ItemState::Applied
    );
    assert_eq!(fixture.binding().version, "1");
    assert_eq!(fixture.phase(), Phase::BaseChanged);
    assert_eq!(fixture.approve_current_file(), fixture.queued);
    assert_eq!(queue.operations(&fixture.source).expect("同一条待发送记录").len(), 1);
    fixture.assert_edit_advanced(fixture.queued);
    assert_eq!(fixture.binding().version, "2");
    assert_eq!(fixture.remote().submitted, 1);
}

#[test]
fn acknowledged_edits_do_not_revisit_older_confirmed_queue_entries() {
    let fixture = Fixture::enabled();
    fixture.assert_edit_advanced(fixture.queued);
    let base = fixture.binding();
    fs::write(fixture.store.workspace().root().join(&base.relative_path), "后续保存的正文\n")
        .expect("保存后续修订");
    let next = fixture.approve_note(base.note_id);
    fixture.assert_edit_advanced(next);
    assert_eq!(
        fixture.run_with_grant().expect("已处理的历史不会阻断队列"),
        WriteDispatchOutcome::Idle
    );
    assert_eq!(fixture.remote().submitted, 2);
}

#[test]
fn encrypting_a_note_after_approval_keeps_its_old_plaintext_out_of_the_request() {
    let fixture = Fixture::enabled();
    let baseline = fixture.binding();
    let path = fixture.store.workspace().root().join(baseline.relative_path);
    fs::write(path, ENCRYPTED_MARKER).expect("模拟磁盘替换为加密笔记");
    assert_eq!(fixture.run_with_grant().expect("已加密笔记不再发送"), WriteDispatchOutcome::Idle);
    assert_eq!(fixture.phase(), Phase::Queued);
    assert_eq!(fixture.remote().submitted, 0);
}

#[test]
fn encrypting_during_https_preflight_stops_the_prepared_post() {
    let fixture = Fixture::enabled();
    let baseline = fixture.binding();
    let path = fixture.store.workspace().root().join(&baseline.relative_path);
    let approved_bytes = fs::read(&path).expect("保存加密前已经批准的本地修订");
    fixture.remote().encrypt_during_get = Some(path.clone());
    assert_eq!(
        fixture.run_with_grant().expect("加密后的单篇笔记应等待后续核对"),
        WriteDispatchOutcome::local_pending(fixture.queued, LocalPendingReason::LocalNoteChanged)
    );
    assert_eq!(fixture.phase(), Phase::Preparing);
    assert_eq!(fixture.remote().submitted, 0);
    assert_eq!(fixture.binding(), baseline);

    fs::write(path, approved_bytes).expect("恢复原先批准的明文修订");
    fixture.assert_edit_advanced(fixture.queued);
    assert_eq!(fixture.remote().submitted, 1);
}

#[test]
fn multipart_upload_reports_the_original_bytes_before_https_readback() {
    let fixture = Fixture::enabled();
    let base = fixture.binding();
    let path = fixture.store.workspace().root().join(base.relative_path);
    fs::write(path.with_file_name(SCREENSHOT_NAME), SCREENSHOT).expect("保存待发送图片");
    fs::write(path.with_file_name(DOCUMENT_NAME), DOCUMENT_BYTES).expect("保存待发送 PDF");
    fs::write(&path, format!("正文和 ![截图]({SCREENSHOT_NAME})\n\n[资料]({DOCUMENT_NAME})\n"))
        .expect("保存图片与附件链接");
    let approved = fixture.approve_note(base.note_id);
    let stages = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&stages);
    assert_eq!(
        fixture
            .dispatch(
                fixture.standalone_grant(),
                WriteObserver::Shared(Arc::new(move |progress| {
                    assert_eq!(progress.notebook_id, NOTEBOOK);
                    observed.lock().expect("记录写入进度").push(progress.stage);
                })),
            )
            .expect("通过 HTTPS 上传并回读两个原件"),
        WriteDispatchOutcome::Advanced(approved)
    );
    let stages = stages.lock().expect("读取写入进度");
    let [
        WriteStage::Preflight,
        WriteStage::Submitting,
        uploads @ ..,
        WriteStage::ReadingBack,
        WriteStage::Applying,
    ] = stages.as_slice()
    else {
        panic!("上传字节进度应在提交与回读之间，实际进度 {stages:?}");
    };
    let total = (SCREENSHOT.len() + DOCUMENT_BYTES.len()) as u64;
    let mut previous = 0;
    assert!(uploads.len() >= 2, "两个原件应分别产生上传进度");
    for &stage in uploads {
        let WriteStage::UploadingAttachments { sent, size } = stage else {
            panic!("上传过程只应报告附件字节进度");
        };
        assert_eq!(size, total);
        assert!(sent > previous && sent <= size);
        previous = sent;
    }
    assert_eq!(previous, total);
    let baseline = fixture.binding();
    assert_eq!(baseline.resources.len(), 2);
    for (name, original) in [(SCREENSHOT_NAME, SCREENSHOT), (DOCUMENT_NAME, DOCUMENT_BYTES)] {
        let resource = baseline
            .resources
            .iter()
            .find(|resource| resource.name == name)
            .expect("已按原名保存回读附件");
        assert_eq!(
            fs::read(fixture.store.workspace().root().join(&resource.relative_path))
                .expect("读回的附件已持久化"),
            original
        );
    }
    assert_eq!(fixture.remote().submitted, 1);
}

#[test]
fn removing_inline_mentions_keeps_the_original_attachment_and_requires_it_in_readback() {
    let original_file = remote_screenshot();
    let html = format!(
        "<p>甲段<img ref='{}' alt='第一处'></p><p>乙段<img ref='{}' alt='第二处'></p>",
        original_file.reference, original_file.reference
    );
    let fixture = Fixture::with_remote_note(
        html,
        vec![original_file],
        |store, catalog, source, _, baseline| {
            let path = store.workspace().root().join(&baseline.relative_path);
            let imported = fs::read_to_string(&path).expect("读取同一原件的两处引用");
            assert_eq!(imported.matches("![").count(), 2);
            let saved =
                imported.lines().map(|line| if line.starts_with("甲段") { "甲段" } else { line });
            let saved = saved.collect::<Vec<_>>().join("\n") + "\n";
            assert_eq!(saved.matches("![").count(), 1);
            fs::write(path, saved).expect("移除正文中的第一处引用");
            approve_saved_note(store, catalog, source, baseline.note_id)
        },
    );
    fixture.enable();
    let original = fixture.binding();
    fixture.assert_edit_advanced(fixture.queued);
    let once = fixture.binding();
    assert_eq!(once.note_id, original.note_id);
    assert_eq!(once.resources, original.resources);
    {
        let remote = fixture.remote();
        assert_eq!(remote.html.matches("<img").count(), 1);
        assert!(remote.html.contains("第二处"));
        assert_eq!(remote.attachments.len(), 1);
        assert_eq!(remote.attachments[0].file_id, ATTACHMENT_ID);
        assert_eq!(remote.attachments[0].bytes, SCREENSHOT);
    }

    let workspace = fixture.store.workspace();
    let path = workspace.root().join(&once.relative_path);
    let edited = "甲段\n\n乙段\n";
    fs::write(&path, edited).expect("移除最后一处引用");
    let last = fixture.approve_current_file();
    fixture.remote().drop_attachment_on_post = Some(ATTACHMENT_ID.into());
    for _ in 0..2 {
        assert_eq!(
            fixture.run_with_grant().expect("回读缺少应保留的原件"),
            WriteDispatchOutcome::AwaitingReadBack(last)
        );
        assert_eq!(fixture.binding(), once);
        assert_eq!(
            fs::read(workspace.root().join(&once.resources[0].relative_path))
                .expect("离线原件可继续读取"),
            SCREENSHOT
        );
    }

    fixture.remote().attachments.push(remote_screenshot());
    fixture.assert_edit_advanced(last);
    let retained = fixture.binding();
    assert_eq!(retained.note_id, original.note_id);
    assert_eq!(retained.resources, original.resources);
    assert_eq!(fixture.pull(), ItemState::Unchanged);
    assert_eq!(fs::read_to_string(path).expect("读取最终正文"), edited);
    let remote = fixture.remote();
    assert!(!remote.html.contains("<img"));
    assert_eq!(remote.attachments[0].file_id, ATTACHMENT_ID);
    assert_eq!(remote.submitted, 2, "两次有意保存各提交一次");
}

#[test]
fn ordinary_files_round_trip_through_the_attachment_list_and_preserve_the_local_link() {
    let fixture = Fixture::enabled();
    let note = fixture.note_path();
    let file = note.with_file_name(DOCUMENT_NAME);
    fs::write(&file, DOCUMENT_BYTES).expect("保存普通文件");
    fs::write(&note, format!("原始正文\n\n[**会议资料**]({DOCUMENT_NAME})\n"))
        .expect("保存普通附件链接");
    let first = fixture.approve_current_file();
    assert_eq!(
        fixture.run_with_grant().expect("图片能力不授权普通附件"),
        WriteDispatchOutcome::LocalPending {
            operation_id: first,
            reason: LocalPendingReason::StandaloneAttachmentCapability
        }
    );
    fixture.assert_standalone_advanced(first);
    let confirmed = fixture.binding();
    assert_eq!(confirmed.local_attachment_aliases[0].remote_file_id, ATTACHMENT_ID);
    assert!(confirmed.local_attachment_aliases[0].remote_reference.is_empty());
    assert!(fs::read_to_string(&note).expect("读取本地正文").contains(DOCUMENT_NAME));
    {
        let remote = fixture.remote();
        assert_eq!(remote.attachments.len(), 1);
        assert_eq!(remote.attachments[0].bytes, DOCUMENT_BYTES);
        assert_eq!(remote.attachments[0].name, DOCUMENT_NAME);
        assert!(remote.html.contains("<strong>会议资料</strong>"));
        assert!(!remote.html.contains(DOCUMENT_NAME));
    }

    fs::write(&note, format!("后继保存\n\n[**会议资料**]({DOCUMENT_NAME})\n")).expect("只更新正文");
    let next = fixture.approve_current_file();
    fixture.assert_standalone_advanced(next);
    assert_eq!(fixture.remote().attachments.len(), 1);

    fs::write(file, REPLACEMENT_DOCUMENT).expect("在同一路径保存新原件");
    let replacement = fixture.approve_current_file();
    fixture.assert_standalone_advanced(replacement);
    let confirmed = fixture.binding();
    let remote = fixture.remote();
    assert_eq!(remote.attachments.len(), 2);
    assert_eq!(remote.attachments[0].bytes, DOCUMENT_BYTES);
    assert_eq!(remote.attachments[1].bytes, REPLACEMENT_DOCUMENT);
    assert_eq!(confirmed.local_attachment_aliases[0].remote_file_id, remote.attachments[1].file_id);
}

#[test]
fn ordinary_files_with_the_same_bytes_keep_the_server_identity_of_each_file_name() {
    let fixture = Fixture::enabled();
    let note = fixture.note_path();
    for name in [DOCUMENT_NAME, SUPPLEMENT_NAME] {
        fs::write(note.with_file_name(name), DOCUMENT_BYTES).expect("保存内容相同的两个普通文件");
    }
    fs::write(&note, format!("[资料]({DOCUMENT_NAME})\n\n[补充]({SUPPLEMENT_NAME})\n"))
        .expect("保存两个名称不同的本地链接");
    let approved = fixture.approve_current_file();
    fixture.assert_standalone_advanced(approved);
    let binding = fixture.binding();
    let remote = fixture.remote();
    assert_eq!(binding.local_attachment_aliases.len(), 2);
    assert_eq!(remote.attachments[0].name, DOCUMENT_NAME);
    assert!(remote.attachments[1].file_id < remote.attachments[0].file_id);
    for alias in &binding.local_attachment_aliases {
        let name = alias.local_path.file_name().expect("本地附件名");
        let observed = remote
            .attachments
            .iter()
            .find(|file| name == file.name.as_str())
            .expect("保留原名的远端附件");
        assert_eq!(alias.remote_file_id, observed.file_id);
    }
}

#[test]
fn rejecting_the_ordinary_file_submission_preserves_the_remote_and_local_versions() {
    let fixture = Fixture::enabled();
    let before = fixture.binding();
    let note = fixture.store.workspace().root().join(&before.relative_path);
    let text = format!("已保存的本地正文\n\n[资料]({DOCUMENT_NAME})\n");
    fs::write(note.with_file_name(DOCUMENT_NAME), DOCUMENT_BYTES).expect("保存普通附件");
    fs::write(&note, &text).expect("保存本地正文");
    let approved = fixture.approve_current_file();
    fixture.remote().reject_attachment_write = true;
    assert!(matches!(
        fixture.run_with_standalone_grant(),
        Err(Error::Sending(crate::send_engine::Error::SubmissionUncertain(_)))
    ));
    assert_eq!(
        fixture.run_with_standalone_grant().expect("后续调用只读对账"),
        WriteDispatchOutcome::AwaitingReadBack(approved)
    );
    assert_eq!(fixture.binding(), before);
    assert_eq!(fs::read_to_string(note).expect("读取本地保存"), text);
    let remote = fixture.remote();
    assert_eq!(remote.version, 1);
    assert_eq!(remote.html, ORIGINAL);
    assert!(remote.attachments.is_empty());
    assert_eq!(remote.submitted, 1);
}

#[test]
fn write_dispatch_preserves_server_cooldown_in_the_error_chain_without_resubmission() {
    let fixture = Fixture::enabled();
    fixture.remote().throttle_submission = true;
    let error = fixture.run_with_grant().expect_err("已发出的限流响应应进入待核对");
    assert!(matches!(fixture.phase(), Phase::NeedsReconciliation { .. }));
    let root: &(dyn std::error::Error + 'static) = &error;
    let retry = std::iter::successors(Some(root), |cause| cause.source())
        .find_map(|cause| cause.downcast_ref::<crate::synology::Error>()?.retry_hint());
    assert_eq!(
        retry,
        Some(crate::synology::RetryHint::ServerBusy {
            retry_after: Some(std::time::Duration::from_secs(37)),
        })
    );

    fixture.remote().throttle_submission = false;
    assert_eq!(
        fixture.run_with_grant().expect("恢复时只核对旧提交"),
        WriteDispatchOutcome::AwaitingReadBack(fixture.queued)
    );
    assert_eq!(fixture.remote().submitted, 1);
}

#[test]
fn ordinary_file_readback_recovers_a_missing_local_object_from_verified_bytes() {
    let fixture = Fixture::enabled();
    let note = fixture.note_path();
    fs::write(note.with_file_name(DOCUMENT_NAME), DOCUMENT_BYTES).expect("保存附件原件");
    fs::write(&note, format!("[资料]({DOCUMENT_NAME})\n")).expect("保存附件链接");
    let approved = fixture.approve_current_file();
    let digest = blake3::hash(DOCUMENT_BYTES).to_hex().to_string();
    let stored = fixture.store.workspace().metadata_directory().join("sync/objects").join(&digest);
    assert_eq!(fs::read(&stored).expect("批准已固定本地原件"), DOCUMENT_BYTES);
    fixture.remote().before_post =
        Some(Box::new(move || fs::remove_file(stored).expect("删除已发送的本地对象副本")));

    fixture.assert_standalone_advanced(approved);
    assert_eq!(fixture.store.object(&digest).expect("读取恢复的不可变对象"), DOCUMENT_BYTES);
    assert_eq!(fixture.remote().submitted, 1);
}

#[test]
fn confirmed_ordinary_attachment_checkpoint_survives_restart_and_newer_remote_edit() {
    let (fixture, approved, markdown) = paused_ordinary_attachment_checkpoint();
    let note = fixture.note_path();
    let reopened = fixture.reopen_store();
    reopened
        .set_writeback_enabled(&fixture.source, &fixture.mapping, false)
        .expect("暂停发送后仍允许完成已验证的本地基线");
    fixture.remote().can_write = false;
    fixture.control.resume();
    assert_eq!(
        fixture.retry_write(&reopened, OBJECT).expect("使用独立回读快照完成本地绑定"),
        WriteDispatchOutcome::Advanced(approved)
    );
    let confirmed = fixture.binding();
    assert_eq!(confirmed.version, "2");
    assert_eq!(confirmed.local_attachment_aliases[0].remote_file_id, ATTACHMENT_ID);
    assert_eq!(fs::read_to_string(note).expect("读取本地正文"), markdown);
    let remote = fixture.remote();
    assert_eq!(remote.version, 3);
    assert_eq!(remote.attachment_gets, 2);
    assert_eq!(remote.submitted, 1);
}

#[test]
fn retry_checkpoints_an_ordinary_attachment_before_pulling_a_newer_remote_edit() {
    let (fixture, _, _) = paused_ordinary_attachment_checkpoint();
    let reopened = fixture.reopen_store();
    let binding = fixture.resume_pull_after_restart(&reopened);
    assert_eq!(binding.local_attachment_aliases[0].remote_file_id, ATTACHMENT_ID);
    assert_eq!(fixture.remote().submitted, 1);
}

fn paused_ordinary_attachment_checkpoint() -> (Fixture, Uuid, String) {
    let fixture = Fixture::enabled();
    let before = fixture.binding();
    let note = fixture.store.workspace().root().join(&before.relative_path);
    let markdown = format!("本地保存\n\n[资料]({DOCUMENT_NAME})\n");
    fs::write(note.with_file_name(DOCUMENT_NAME), DOCUMENT_BYTES).expect("保存普通附件");
    fs::write(&note, &markdown).expect("保存普通附件链接");
    let approved = fixture.approve_current_file();
    fixture.remote().pause_after_attachment_readback = Some(Arc::clone(&fixture.control));
    assert_eq!(
        fixture.run_with_standalone_grant().expect("独立读取提交后的正文和附件"),
        WriteDispatchOutcome::AwaitingReadBack(approved)
    );
    assert_eq!(fixture.binding(), before);
    (fixture, approved, markdown)
}

#[test]
fn pausing_during_the_remote_preflight_blocks_a_post() {
    let fixture = Fixture::enabled();
    fixture.remote().pause_during_get = Some(fixture.control.clone());
    assert_eq!(fixture.run_with_grant().expect("暂停是本地操作结果"), WriteDispatchOutcome::Idle);
    assert!(fixture.control.is_paused());
    assert_eq!(fixture.remote().submitted, 0);
    assert!(matches!(fixture.phase(), Phase::Queued | Phase::Preparing));
    fixture.control.resume();
    fixture.assert_edit_advanced(fixture.queued);
    assert_eq!(fixture.remote().submitted, 1);
}

#[test]
fn old_approval_cannot_post_after_device_recovery_until_reviewed_again() {
    let fixture = Fixture::new();
    let original = tempfile::tempdir().expect("创建原设备配置");
    let original_device = WriteDevice::new(original.path().into());
    let original_state = fixture.verify_device(&original_device);
    fixture.approve_again();

    let profile = tempfile::tempdir().expect("创建另一设备配置");
    let device = WriteDevice::new(profile.path().into());
    let needs_review = WriteDispatchOutcome::LocalPending {
        operation_id: fixture.queued,
        reason: LocalPendingReason::DeviceReviewRequired,
    };
    assert_eq!(fixture.run_on_device(&device).expect("设备核对前不能发送"), needs_review);
    assert_eq!(fixture.remote().submitted, 0);

    let restored = fixture.verify_device(&device);
    assert_ne!(restored.approval_epoch, original_state.approval_epoch);
    assert_eq!(fixture.run_on_device(&device).expect("旧审批留待逐项核对"), needs_review,);
    assert_eq!(fixture.phase(), Phase::Queued);
    assert_eq!(fixture.remote().submitted, 0);

    fixture.approve_again();
    assert_eq!(
        fixture.run_on_device(&device).expect("本轮重批后可发送"),
        WriteDispatchOutcome::Advanced(fixture.queued)
    );
    assert_eq!(fixture.remote().submitted, 1);
}

#[test]
fn durable_device_marker_and_submitting_phase_precede_the_network_post() {
    let fixture = Fixture::new();
    let profile = tempfile::tempdir().expect("创建设备配置");
    let device = WriteDevice::new(profile.path().into());
    let reviewed = fixture.verify_device(&device);
    fixture.approve_again();
    let workspace = fixture.store.workspace().clone();
    let source = fixture.source.clone();
    let queued = fixture.queued;
    fixture.remote().before_post = Some(Box::new(move || {
        let independent = Store::open(&workspace).expect("独立连接读取请求前的持久记录");
        let marker = independent
            .writeback_state(&source)
            .expect("读取待发送设备轮次")
            .expect("已有设备状态");
        assert_eq!(marker.approval_epoch, reviewed.approval_epoch);
        assert!(marker.submission_marker.is_some());
        assert_ne!(marker.submission_marker, reviewed.submission_marker);
        let queue = Outbox::open(&independent).expect("打开持久发送队列");
        let entry = queue
            .operations(&source)
            .expect("读取持久发送队列")
            .into_iter()
            .find(|entry| entry.id == queued)
            .expect("写入条目未丢失");
        assert!(matches!(entry.phase, Phase::Submitting { .. }));
    }));

    assert_eq!(
        fixture.run_on_device(&device).expect("设备和队列持久后发送"),
        WriteDispatchOutcome::Advanced(fixture.queued)
    );
    assert_eq!(fixture.remote().submitted, 1);
}

#[test]
fn losing_the_device_witness_during_preflight_is_known_to_have_never_sent() {
    let fixture = Fixture::new();
    let profile = tempfile::tempdir().expect("创建设备配置");
    let device = WriteDevice::new(profile.path().into());
    let verified = fixture.verify_device(&device);
    fixture.approve_again();
    let profile_path = profile.path().join("note-station-writeback");
    fixture.remote().during_get = Some(Box::new(move || {
        fs::remove_dir_all(profile_path).expect("移除测试设备见证");
    }));

    assert_eq!(
        fixture.run_on_device(&device).expect("预检后设备见证缺失"),
        WriteDispatchOutcome::LocalPending {
            operation_id: fixture.queued,
            reason: LocalPendingReason::DeviceReviewRequired
        },
    );
    assert_eq!(fixture.phase(), Phase::Preparing);
    assert_eq!(
        fixture.store.writeback_state(&fixture.source).expect("读取未推进的设备状态"),
        Some(verified)
    );
    assert_eq!(fixture.remote().submitted, 0);
}

#[test]
fn an_already_sent_edit_can_reconcile_without_a_new_device_marker() {
    let fixture = Fixture::new();
    let profile = tempfile::tempdir().expect("创建设备配置");
    let device = WriteDevice::new(profile.path().into());
    let before = fixture.verify_device(&device);
    fixture.approve_again();
    fixture.remote().lose_reply = true;
    assert!(matches!(
        fixture.run_on_device(&device),
        Err(Error::Sending(crate::send_engine::Error::SubmissionUncertain(_)))
    ));
    assert!(matches!(fixture.phase(), Phase::NeedsReconciliation { .. }));
    let submitted = fixture.store.writeback_state(&fixture.source).expect("读取已经发送的设备记录");
    assert_ne!(submitted, Some(before));
    fs::remove_dir_all(profile.path().join("note-station-writeback")).expect("移除测试设备见证");

    assert_eq!(
        fixture.run_on_device(&device).expect("设备见证缺失时仍可只读核对"),
        WriteDispatchOutcome::Advanced(fixture.queued)
    );
    assert_eq!(
        fixture.store.writeback_state(&fixture.source).expect("核对期间设备标记无需改变"),
        submitted
    );
    assert_eq!(fixture.remote().submitted, 1);
}

#[test]
fn unified_review_sends_only_the_selected_merge_and_preserves_unrelated_queue_entries() {
    use crate::engine::ConflictResolutionJob;
    use crate::writeback_review::{ConflictWrite, enqueue_reviewed_conflict};
    let fixture = Fixture::new();
    let profile = tempfile::tempdir().expect("设备目录");
    let device = WriteDevice::new(profile.path().into());
    fixture.verify_device(&device);
    {
        let mut remote = fixture.remote();
        remote.version = 2;
        remote.html = "<p>第二版</p>".into();
    }
    assert_eq!(fixture.pull(), ItemState::Conflict);
    let source = &fixture.source;
    let store = &fixture.store;
    let snapshot = store.conflict_snapshot(source, OBJECT).expect("读取冲突").expect("存在冲突");
    let draft = store
        .save_merge_draft(source, &snapshot.version, None, "合并后的正文\n")
        .expect("记录合并稿");
    let job = ConflictResolutionJob {
        workspace: store.workspace(),
        catalog: &fixture.catalog,
        store,
        source,
        reader: &SessionReader::new(&fixture.session),
        control: &fixture.control,
    };
    let mut grant = fixture.grant();
    grant.acknowledged_create = Some(AttachmentCapability::Atomic);
    let policy = VerifiedWriteCapabilities { grants: vec![grant] };
    let choose = |choice| {
        enqueue_reviewed_conflict(&job, &fixture.mapping, &snapshot.version, choice, &policy)
    };
    let copy = choose(ConflictWrite::SaveCopy).expect("独立排队的另一篇笔记").id;
    let selected = choose(ConflictWrite::Merge(draft.revision)).expect("合并稿排队");
    let queue = Outbox::open(store).expect("打开队列");
    let send = |expected: &Operation| {
        run_granted_dispatch(
            store,
            &fixture.catalog,
            source,
            &fixture.session,
            &fixture.control,
            vec![fixture.grant()],
            DispatchOptions {
                authority: DispatchAuthority::Reviewed(&device, expected),
                observe: WriteObserver::Silent,
            },
        )
        .expect("只发送所选记录")
    };
    let mut stale = selected.clone();
    stale.change.revision.markdown_digest = store.put_object(b"earlier draft").expect("旧稿");
    assert_eq!(send(&stale), WriteDispatchOutcome::Idle);
    assert_eq!(fixture.remote().submitted, 0);
    assert_eq!(send(&selected), WriteDispatchOutcome::Advanced(selected.id));
    assert!(
        queue
            .operations(source)
            .expect("读取副本")
            .iter()
            .any(|op| op.id == copy && op.phase == Phase::Queued)
    );
    assert!(fixture.remote().html.contains("合并后的正文"));
}

#[test]
fn conflict_copy_and_overwrite_are_separate_and_a_second_remote_change_stops_the_write() {
    use crate::engine::ConflictResolutionJob;
    use crate::writeback_review::{ConflictWrite, enqueue_conflict_write};

    let fixture = Fixture::new();
    let profile = tempfile::tempdir().expect("设备目录");
    let device = WriteDevice::new(profile.path().into());
    fixture.verify_device(&device);
    {
        let mut remote = fixture.remote();
        remote.version = 2;
        remote.html = "<p>第二版</p>".into();
    }
    assert_eq!(fixture.pull(), ItemState::Conflict);
    let snapshot = fixture
        .store
        .conflict_snapshot(&fixture.source, OBJECT)
        .expect("读取当前冲突")
        .expect("冲突存在");
    let job = ConflictResolutionJob {
        workspace: fixture.store.workspace(),
        catalog: &fixture.catalog,
        store: &fixture.store,
        source: &fixture.source,
        reader: &SessionReader::new(&fixture.session),
        control: &fixture.control,
    };
    let mut grant = fixture.grant();
    grant.acknowledged_create = Some(AttachmentCapability::Atomic);
    let policy = VerifiedWriteCapabilities { grants: vec![grant] };
    let choose =
        |choice| enqueue_conflict_write(&job, &fixture.mapping, &snapshot.version, choice, &policy);
    let copy = choose(ConflictWrite::SaveCopy).expect("保留双方");
    assert!(choose(ConflictWrite::SaveCopy).is_err());
    let operations = Outbox::open(&fixture.store)
        .expect("读取队列")
        .operations(&fixture.source)
        .expect("副本已排队");
    let created = operations.iter().find(|item| item.id == copy).expect("副本操作");
    assert_eq!(created.change.kind, ChangeKind::Create);
    assert_ne!(created.note_id, fixture.binding().note_id);
    assert_eq!(fixture.binding().version, "1");
    let overwrite = choose(ConflictWrite::Overwrite).expect("仅覆盖已审阅的版本");
    assert!(choose(ConflictWrite::Overwrite).is_err());
    assert_eq!(fixture.binding().version, "2");
    {
        let mut remote = fixture.remote();
        remote.version = 3;
        remote.html = "<p>第三版</p>".into();
    }
    assert_eq!(
        fixture.run_on_device(&device).expect("阻止旧确认"),
        WriteDispatchOutcome::RemoteChanged(overwrite)
    );
    assert_eq!(fixture.pull(), ItemState::Conflict);
    assert!(choose(ConflictWrite::Overwrite).is_err());
}

#[test]
fn path_tag_readback_mismatch_keeps_the_original_binding_until_verified() {
    let fixture = Fixture::with_remote_note_and_tags(
        ORIGINAL.to_owned(),
        vec![],
        Some(vec!["普通标签".into()]),
        |store, catalog, source, _, baseline| {
            let root = Mapping { notebook_id: NOTEBOOK.into(), directory: PathBuf::new() };
            store.save_mapping(source, &root).expect("改用工作区根映射");
            store.set_writeback_enabled(source, &root, true).expect("允许测试写回");
            fs::write(store.workspace().root().join(&baseline.relative_path), "修改正文\n")
                .expect("保存子目录笔记");
            approve_saved_note(store, catalog, source, baseline.note_id)
        },
    );
    let original = fixture.binding();
    assert_eq!(
        fixture.run_with_grant().expect("提交后核对服务端忽略的标签"),
        WriteDispatchOutcome::AwaitingReadBack(fixture.queued)
    );
    assert_eq!(fixture.binding(), original);
    assert_eq!(fixture.pull(), ItemState::Deferred);
    assert_eq!(fixture.binding(), original);
    let desired = crate::path_tag::for_note(&original.relative_path).expect("笔记仍在子目录");
    {
        let mut remote = fixture.remote();
        assert_eq!(remote.submitted, 1);
        assert_eq!(remote.submitted_tags, Some(vec!["普通标签".into(), desired.clone()]));
        assert_eq!(remote.title, TITLE);
        remote.tags = Some(vec![desired, "普通标签".into()]);
    }
    let reopened = fixture.reopen_store();
    assert_eq!(
        fixture.retry_write(&reopened, OBJECT).expect("重启后独立回读标签"),
        WriteDispatchOutcome::Advanced(fixture.queued)
    );
    assert_eq!(fixture.binding().version, "2");
    assert_eq!(fixture.remote().submitted, 1);
}

#[test]
fn saved_bound_edit_dispatches_once_without_manual_selection() {
    let fixture = Fixture::enabled();
    fixture.assert_edit_advanced(fixture.queued);
    let bound = fixture.binding();
    let mapping = fixture.store.mappings(&fixture.source).expect("已配置的映射").remove(0);
    let body = "编辑器保存后自动上传";
    fs::write(fixture.note_path(), body).expect("保存修改");
    let capture = |event| {
        capture_observed_in_mapping(
            &fixture.store,
            &fixture.catalog,
            &fixture.source,
            &mapping,
            &[event],
        )
        .expect("观察本地保存")
    };
    let mut queued = capture(SavedObservation::Editor {
        note_id: bound.note_id,
        relative_path: bound.relative_path.clone(),
        digest: blake3::hash(body.as_bytes()).to_hex().to_string(),
    });
    assert_eq!(queued.len(), 1);
    fixture.assert_edit_advanced(queued.remove(0).operation.expect("自动排队"));
    assert!(fixture.remote().html.contains(body));
    assert!(capture(SavedObservation::Watcher(bound.relative_path)).is_empty());
    assert_eq!(fixture.remote().submitted, 2);
}

#[test]
fn edit_before_catalog_rescan_uses_the_saved_file_modification_time() {
    use std::time::{Duration, UNIX_EPOCH};
    const SAVED_SECONDS: u64 = 1_650_000_123;
    let fixture = Fixture::enabled();
    fixture.assert_edit_advanced(fixture.queued);
    let path = fixture.note_path();
    fs::write(&path, "上次离线保存的内容").expect("模拟尚未索引的外部编辑");
    fs::File::options()
        .write(true)
        .open(path)
        .expect("打开笔记")
        .set_modified(UNIX_EPOCH + Duration::from_secs(SAVED_SECONDS))
        .expect("保留原保存时间");
    let edit = fixture.approve_note(fixture.binding().note_id);
    fixture.assert_edit_advanced(edit);
    assert_eq!(fixture.remote().submitted_mtime, Some(SAVED_SECONDS));
}

fn queue_equivalent_edit(fixture: &Fixture) -> Uuid {
    fixture.assert_edit_advanced(fixture.queued);
    let mut markdown = fs::read_to_string(fixture.note_path()).expect("已同步的正文");
    markdown.push_str("\n\n");
    fs::write(fixture.note_path(), markdown).expect("只增加末尾空行");
    fixture.approve_note(fixture.binding().note_id)
}

#[test]
fn equivalent_edit_settles_locally_without_requeueing_on_restart() {
    let fixture = Fixture::enabled();
    queue_equivalent_edit(&fixture);
    let previous = fixture.binding();
    assert_eq!(fixture.run_with_grant().expect("核对等价修订"), WriteDispatchOutcome::Idle);
    let store = fixture.reopen_store();
    notora_core::scan::scan_workspace(store.workspace(), &fixture.catalog)
        .expect("重新索引保存的文件");
    let observed = [SavedObservation::Watcher(previous.relative_path.clone())];
    let saves = capture_observed_in_mapping(
        &store,
        &fixture.catalog,
        &fixture.source,
        &fixture.mapping,
        &observed,
    )
    .expect("启动核对");
    assert!(saves.is_empty());
    let operations = Outbox::open(&store).expect("队列").operations(&fixture.source).expect("读取");
    assert!(operations.iter().all(|op| matches!(op.phase, Phase::Confirmed { .. })));
    let binding = fixture.binding();
    assert_eq!(binding.version, previous.version);
    assert_eq!(
        binding.expected_local_markdown(),
        blake3::hash(&fs::read(fixture.note_path()).expect("本地正文")).to_hex().as_str()
    );
    assert_eq!(fixture.remote().submitted, 1);
}

#[test]
fn preparing_equivalent_edit_releases_the_next_real_save_in_the_same_cycle() {
    let fixture = Fixture::enabled();
    let empty = queue_equivalent_edit(&fixture);
    let queue = Outbox::open(&fixture.store).expect("队列");
    assert_eq!(queue.claim(&fixture.source).expect("模拟旧版").expect("队首").id, empty);
    let path = fixture.note_path();
    let content = format!("{}新增的段落\n\n", fs::read_to_string(&path).expect("上次保存"));
    fs::write(&path, &content).expect("保存下一段");
    let bound = fixture.binding();
    let observed = [SavedObservation::Editor {
        note_id: bound.note_id,
        relative_path: bound.relative_path,
        digest: blake3::hash(content.as_bytes()).to_hex().to_string(),
    }];
    let successor = capture_observed_in_mapping(
        &fixture.store,
        &fixture.catalog,
        &fixture.source,
        &fixture.mapping,
        &observed,
    )
    .expect("捕获连续保存")
    .remove(0)
    .operation
    .expect("入队");
    assert_ne!(empty, successor);
    fixture.assert_edit_advanced(successor);
    assert_eq!(fixture.remote().submitted, 2);
    assert!(fixture.remote().html.contains("新增的段落"));
    assert_eq!(fixture.run_with_grant().expect("再次同步"), WriteDispatchOutcome::Idle);
}
