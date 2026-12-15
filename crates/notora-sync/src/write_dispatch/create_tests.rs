use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use notora_core::scan::scan_workspace;
use notora_core::{NoteId, Workspace};
use serde_json::{Value, json};

use crate::engine::{ItemState, PullJob, SessionReader, pull};
use crate::outbox::{ChangeKind, Reconciliation, ReconciliationReason};
use crate::synology::LoginOutcome;
use crate::synology::write_fixture::{HttpsFixture, Reply, Request};
use crate::write_device::WriteReview;
use crate::write_recovery::WritebackState;
use crate::write_settings::WritebackPreference;
use crate::writeback_review::{
    SavedObservation, capture_observed_in_mapping, enqueue_reviewed_copy, enqueue_selection,
    preview,
};

use super::*;

const NOTEBOOK: &str = "create-book";
const OBJECT: &str = "created-note";
const SECOND_OBJECT: &str = "second-created-note";
const NOTE_PATH: &str = "会议/归档/新笔记.md";
const SECOND_NOTE_PATH: &str = "会议/下一篇.md";
const DSM_ACCESS_DENIED: i64 = 105;
const DSM_SESSION_EXPIRED: i64 = 119;
const DSM_BUSY: i64 = 110;
const DSM_NOTE_NOT_FOUND: i64 = 1054;
const DSM_NOTE_CONFLICT: i64 = 1064;
const SAVED_BODY: &str = "一篇已批准的新笔记\n";
const SAVED_IMAGE_BODY: &str = "![截图](原件.png)\n\n![同一张截图](./原件.png)\n";
const IMAGE_ORIGINAL: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
    0xde, 0x00, 0x00, 0x00, 0x0c, 0x49, 0x44, 0x41, 0x54, 0x08, 0xd7, 0x63, 0xf8, 0xcf, 0xc0, 0x00,
    0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xdd, 0x8d, 0xb1, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e,
    0x44, 0xae, 0x42, 0x60, 0x82,
];
const IMAGE_ID: &str = "new-image";
const REPORT_ID: &str = "new-report";
const REPORT_NAME: &str = "报告.pdf";
const REPORT_ORIGINAL: &[u8] = b"%PDF-1.4\nsynthetic report\n%%EOF\n";

#[derive(Default)]
enum CreateResponse {
    #[default]
    Receipt,
    Disconnected,
    MissingVersion,
}

enum DownloadEffect {
    Error(i64),
    Disconnect,
    ReviseNote,
    CorruptOriginal,
}

struct Remote {
    response: CreateResponse,
    notes: Vec<Value>,
    create_requests: usize,
    creations: usize,
    rejected_edits: usize,
    details: usize,
    downloads: usize,
    temporarily_hide_detail: bool,
    first_detail_error: Option<i64>,
    next_download_effect: Option<DownloadEffect>,
    pause_after_verified_detail: Option<Arc<PullControl>>,
    can_write: bool,
    next_notebook_error: Option<i64>,
    reject_next_edit: bool,
}

impl Remote {
    fn serve(&mut self, request: Request) -> Reply {
        let fields = request.fields();
        match (fields["api"].as_str(), fields["method"].as_str()) {
            ("SYNO.Entry.Request", "request") => {
                let operations: Value =
                    serde_json::from_str(&fields["compound"]).expect("解析列表请求");
                let api = operations[0]["api"].as_str().expect("读取列表 API");
                let result = match api {
                    "SYNO.NoteStation.Notebook" => {
                        if let Some(code) = self.next_notebook_error.take() {
                            return Reply::json(json!({"success": false, "error": {"code": code}}));
                        }
                        json!({
                            "total": 1,
                            "notebooks": [{"object_id": NOTEBOOK, "title": "测试", "perm": if self.can_write { "rw" } else { "ro" }}]
                        })
                    }
                    "SYNO.NoteStation.Note" => {
                        json!({"total": self.notes.len(), "notes": self.notes})
                    }
                    _ => panic!("未知列表 API {api}"),
                };
                Reply::json(json!({"success": true, "data": {
                    "result": [{"api": api, "success": true, "data": result}]
                }}))
            }
            ("SYNO.NoteStation.Note", "create") => {
                self.create_requests += 1;
                if !self.can_write {
                    return Reply::json(
                        json!({"success": false,"error":{"code":DSM_ACCESS_DENIED}}),
                    );
                }
                assert_eq!(fields["version"], "3");
                assert_eq!(fields["parent_id"], json!(NOTEBOOK).to_string());
                let attachments = fields.get("attachment").map_or_else(Vec::new, |manifest| {
                    create_attachment_manifest(&request, manifest, &fields["content"])
                });
                let object = [OBJECT, SECOND_OBJECT][self.creations];
                self.creations += 1;
                self.notes.push(json!({
                    "object_id": object, "parent_id": NOTEBOOK, "ver": 1,
                    "title": serde_json::from_str::<Value>(&fields["title"]).expect("读取标题"),
                    "content": serde_json::from_str::<Value>(&fields["content"]).expect("读取正文"),
                    "mtime": fields.get("mtime").and_then(|value|value.parse::<u64>().ok()),
                    "attachment": attachments,
                    "tag": ["普通标签"],
                }));
                match self.response {
                    CreateResponse::Receipt => {
                        Reply::json(json!({"success":true,"data":{"object_id":object,"ver":1}}))
                    }
                    CreateResponse::Disconnected => Reply::Disconnect,
                    CreateResponse::MissingVersion => {
                        Reply::json(json!({"success":true,"data":{"object_id":object}}))
                    }
                }
            }
            ("SYNO.NoteStation.Note", "get") => {
                let object: String =
                    serde_json::from_str(&fields["object_id"]).expect("读取详情对象 ID");
                self.details += 1;
                if self.temporarily_hide_detail {
                    return Reply::Disconnect;
                }
                if object == OBJECT
                    && let Some(code) = self.first_detail_error
                {
                    return Reply::json(json!({"success": false, "error": {"code": code}}));
                }
                let note = self
                    .notes
                    .iter_mut()
                    .find(|note| note["object_id"] == object)
                    .expect("远端已新建所选笔记");
                let reply = Reply::json(json!({"success":true,"data":note}));
                if self.details == 2
                    && let Some(control) = self.pause_after_verified_detail.take()
                {
                    control.pause();
                    note["ver"] = json!(2);
                    note["content"] = json!("<p>第二个客户端随后编辑</p>");
                }
                reply
            }
            ("SYNO.NoteStation.Note", "set") => {
                if let Some(tags) = fields.get("tag") {
                    assert_eq!(fields["object_id"], json!(OBJECT).to_string());
                    assert_eq!(fields["check_conflict"], "true");
                    assert_eq!(fields["ver"], self.notes[0]["ver"].to_string());
                    assert!(!fields.contains_key("content") && !fields.contains_key("title"));
                    assert!(!fields.contains_key("attachment"));
                    self.notes[0]["mtime"] =
                        json!(fields.get("mtime").and_then(|value| value.parse::<u64>().ok()));
                    self.notes[0]["tag"] = serde_json::from_str(tags).expect("读取标签");
                    self.notes[0]["ver"] =
                        json!(self.notes[0]["ver"].as_u64().expect("数字版本") + 1);
                    return Reply::json(json!({"success": true}));
                }
                assert!(std::mem::take(&mut self.reject_next_edit), "不应发出编辑请求");
                assert_eq!(fields["object_id"], json!(OBJECT).to_string());
                assert_eq!(fields["check_conflict"], "true");
                self.rejected_edits += 1;
                self.record_competing_save();
                Reply::json(json!({"success": false, "error": {"code": DSM_NOTE_CONFLICT}}))
            }
            ("SYNO.NoteStation.Note", "download") => {
                let object: String =
                    serde_json::from_str(&fields["object_id"]).expect("读取下载对象 ID");
                let note = self
                    .notes
                    .iter()
                    .find(|note| note["object_id"] == object)
                    .expect("远端附件所属笔记");
                assert_eq!(fields["ver"], note["ver"].to_string());
                let file: String =
                    serde_json::from_str(&fields["file_id"]).expect("读取下载文件 ID");
                let (media_type, bytes) = match file.as_str() {
                    IMAGE_ID => ("image/png", IMAGE_ORIGINAL),
                    REPORT_ID => ("application/pdf", REPORT_ORIGINAL),
                    _ => panic!("未知下载对象 {file}"),
                };
                self.downloads += 1;
                match self.next_download_effect.take() {
                    Some(DownloadEffect::Error(code)) => {
                        return Reply::json(json!({"success": false, "error": {"code": code}}));
                    }
                    Some(DownloadEffect::Disconnect) => return Reply::Disconnect,
                    Some(DownloadEffect::ReviseNote) => {
                        self.notes[0]["ver"] = json!(2);
                        self.notes[0]["content"] = json!("<p>附件核对期间远端换成新版</p>");
                    }
                    Some(DownloadEffect::CorruptOriginal) => {
                        let mut altered = bytes.to_vec();
                        *altered.last_mut().expect("附件夹具包含原始字节") ^= 1;
                        return Reply::Binary { media_type, bytes: altered };
                    }
                    None => {}
                }
                Reply::Binary { media_type, bytes: bytes.to_vec() }
            }
            other => panic!("不应调用 {other:?}"),
        }
    }

    fn record_competing_save(&mut self) {
        self.notes[0]["ver"] = json!(2);
        self.notes[0]["content"] = json!("<p>另一端保存的新正文</p>");
    }
}

fn create_attachment_manifest(request: &Request, manifest: &str, content: &str) -> Vec<Value> {
    let descriptors: Vec<Value> = serde_json::from_str(manifest).expect("读取附件描述");
    let body: String = serde_json::from_str(content).expect("读取正文");
    let originals = request.parts();
    assert_eq!(originals.iter().filter(|part| part.filename.is_some()).count(), descriptors.len());
    descriptors.into_iter().map(|descriptor| {
        let upload = originals.iter().find(|part| descriptor["name"] == part.name)
            .expect("描述对应上传字段");
        let filename = upload.filename.as_deref().expect("包含文件名");
        if filename == REPORT_NAME {
            assert!(descriptor.get("ref").is_none());
            assert_eq!(upload.bytes, REPORT_ORIGINAL);
            return json!({"file_id": REPORT_ID, "name": REPORT_NAME, "size": REPORT_ORIGINAL.len(), "type": "application/pdf"});
        }
        let reference = descriptor["ref"].as_str().expect("图片有正文引用");
        assert_eq!(body.matches(&format!(r#"ref="{reference}""#)).count(), 2);
        assert_eq!(upload.bytes, IMAGE_ORIGINAL);
        json!({"file_id": IMAGE_ID, "ref": reference, "name": "原件.png", "size": IMAGE_ORIGINAL.len(), "type": "image/png"})
    }).collect()
}

struct Fixture {
    _directory: tempfile::TempDir,
    server: HttpsFixture,
    remote: Arc<Mutex<Remote>>,
    session: Session,
    store: Store,
    catalog: Catalog,
    source: Source,
    note_id: NoteId,
    queued: Uuid,
}

impl Fixture {
    #[track_caller]
    fn remote(&self) -> std::sync::MutexGuard<'_, Remote> {
        self.remote.lock().expect("访问回环服务的模拟状态")
    }

    fn new(body: &str) -> Self {
        Self::in_directory(body, "会议", NOTE_PATH)
    }

    fn in_directory(body: &str, mapped: &str, relative: &str) -> Self {
        let remote = Arc::new(Mutex::new(Remote {
            response: CreateResponse::Receipt,
            notes: Vec::new(),
            create_requests: 0,
            creations: 0,
            rejected_edits: 0,
            details: 0,
            downloads: 0,
            temporarily_hide_detail: false,
            first_detail_error: None,
            next_download_effect: None,
            pause_after_verified_detail: None,
            can_write: true,
            next_notebook_error: None,
            reject_next_edit: false,
        }));
        let state = Arc::clone(&remote);
        let server =
            HttpsFixture::start(move |request| state.lock().expect("控制回环服务").serve(request));
        let LoginOutcome::Authenticated(session) =
            server.client().login("creator", "fixture", None).expect("测试连接已认证")
        else {
            panic!("测试连接无需二次认证")
        };
        let directory = tempfile::tempdir().expect("创建工作区");
        let workspace = Workspace::open_or_initialize(directory.path()).expect("初始化工作区");
        let store = Store::open(&workspace).expect("打开同步存储");
        let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
            .expect("打开目录索引");
        let source = store.select_source(&server.url(), "creator").expect("保存同步来源");
        let mapping =
            Mapping { notebook_id: NOTEBOOK.to_owned(), directory: PathBuf::from(mapped) };
        store.save_mapping(&source, &mapping).expect("保存映射");
        store.set_writeback_enabled(&source, &mapping, true).expect("启用夹具映射");
        let path = workspace.root().join(relative);
        fs::create_dir_all(path.parent().expect("笔记位于目录中")).expect("创建映射目录");
        fs::write(path.with_file_name("原件.png"), IMAGE_ORIGINAL).expect("写入夹具附件");
        fs::write(path, body).expect("写入正文");
        scan_workspace(&workspace, &catalog).expect("索引本地保存");
        let note_id = catalog.active_notes().expect("读取本地笔记")[0].note_id;
        let review = preview(&store, &catalog, &source, NOTEBOOK).expect("逐项预览");
        let selected = enqueue_selection(&store, &catalog, &source, &review, &[note_id])
            .expect("批准本地笔记");
        let queued = *selected[0].operation.as_ref().expect("新建意图已入队");
        Self {
            _directory: directory,
            server,
            remote,
            session,
            store,
            catalog,
            source,
            note_id,
            queued,
        }
    }

    fn dispatch(&self, store: &Store, grant: WriteGrant) -> Result<WriteDispatchOutcome, Error> {
        self.dispatch_with_control(store, grant, &PullControl::default())
    }

    fn dispatch_with_control(
        &self,
        store: &Store,
        grant: WriteGrant,
        control: &PullControl,
    ) -> Result<WriteDispatchOutcome, Error> {
        run_granted_write(store, &self.catalog, &self.source, &self.session, control, vec![grant])
    }

    fn create_grant(&self) -> WriteGrant {
        WriteGrant::create_fixture(&self.session, &self.source, NOTEBOOK)
    }

    fn leave_first_create_waiting_for_readback(&self) {
        self.remote().temporarily_hide_detail = true;
        assert!(self.dispatch(&self.store, self.create_grant()).is_err());
        assert!(matches!(
            self.phase(&self.store),
            Phase::NeedsReconciliation {
                pending: Reconciliation::Submission { response: Some(_), .. },
                ..
            }
        ));
        self.remote().temporarily_hide_detail = false;
    }

    fn with_paused_multipart_create() -> Self {
        let fixture = Self::new(SAVED_IMAGE_BODY);
        let control = Arc::new(PullControl::default());
        fixture.remote().pause_after_verified_detail = Some(Arc::clone(&control));
        assert_eq!(
            fixture.dispatch_multipart(&control, WriteObserver::Silent).expect("可信回读后暂停"),
            WriteDispatchOutcome::AwaitingReadBack(fixture.queued)
        );
        fixture
    }

    fn confirmed_create_without_archived_snapshot() -> Self {
        let fixture = Self::with_paused_multipart_create();
        let operation = fixture.operations(&fixture.store).remove(0);
        let detail = load_verified_snapshot(&fixture.store, &fixture.source, &operation)
            .expect("读取已核实的详情")
            .expect("初次回读已经留存快照");
        fixture.remote().notes[0] = detail.metadata;
        assert_eq!(fixture.store.connection().execute(
            "DELETE FROM move_readback_snapshots WHERE source_id = ?1 AND operation_id = ?2",
            [&fixture.source.id.to_string(), &fixture.queued.to_string()],
        ).expect("模拟旧数据库未留存原始快照"), 1);
        fixture
    }

    fn approve_another_create(&self) -> (Uuid, NoteId) {
        let note_id = self.save_second_note();
        (self.approve_saved_note(note_id), note_id)
    }

    fn save_second_note(&self) -> NoteId {
        let workspace = self.store.workspace();
        fs::write(workspace.root().join(SECOND_NOTE_PATH), "独立的新建笔记\n")
            .expect("保存另一篇笔记");
        scan_workspace(workspace, &self.catalog).expect("索引新笔记");
        self.catalog
            .active_notes()
            .expect("读取本机笔记")
            .into_iter()
            .find(|note| note.relative_path == Path::new(SECOND_NOTE_PATH))
            .expect("新笔记已有本机身份")
            .note_id
    }

    fn approve_saved_note(&self, note_id: NoteId) -> Uuid {
        let review =
            preview(&self.store, &self.catalog, &self.source, NOTEBOOK).expect("预览本地保存");
        let selected =
            enqueue_selection(&self.store, &self.catalog, &self.source, &review, &[note_id])
                .expect("批准选中的保存");
        *selected[0].operation.as_ref().expect("已批准的本地保存已入队")
    }

    fn phase(&self, store: &Store) -> Phase {
        self.operations(store).remove(0).phase
    }

    fn operations(&self, store: &Store) -> Vec<Operation> {
        Outbox::open(store).expect("打开队列").operations(&self.source).expect("读取队列")
    }

    #[track_caller]
    fn assert_queued(&self, store: &Store, id: Uuid) {
        assert!(self.operations(store).iter().any(|op| op.id == id && op.phase == Phase::Queued));
    }

    fn reopen_store(&self) -> Store {
        Store::open(self.store.workspace()).expect("重新打开同步库")
    }

    fn note_path(&self) -> PathBuf {
        self.store.workspace().root().join(NOTE_PATH)
    }

    fn grant_for_body(&self, body: &str) -> WriteGrant {
        if body == SAVED_IMAGE_BODY {
            return WriteGrant::multipart_create_fixture(&self.session, &self.source, NOTEBOOK);
        }
        self.create_grant()
    }

    fn recover_create(&self, store: &Store) -> Result<WriteDispatchOutcome, Error> {
        recover_next_create_with_progress(
            store,
            &self.catalog,
            &self.source,
            &self.session,
            &PullControl::default(),
            WriteObserver::Silent,
        )
    }

    fn dispatch_create(&self) -> Result<WriteDispatchOutcome, Error> {
        self.dispatch(&self.store, self.create_grant())
    }

    #[track_caller]
    fn assert_advanced(&self, store: &Store, operation: Uuid) {
        assert_eq!(
            self.dispatch(store, self.create_grant()).expect("处理已批准的操作"),
            WriteDispatchOutcome::Advanced(operation)
        );
    }

    #[track_caller]
    fn assert_create_retry(&self, grant: WriteGrant) {
        assert_eq!(
            self.dispatch(&self.store, grant).expect("按原审批重新发送"),
            WriteDispatchOutcome::Advanced(self.queued)
        );
        let baseline = self.store.baselines(&self.source).expect("读取原笔记的绑定").remove(0);
        assert_eq!((baseline.note_id, baseline.object_id.as_str()), (self.note_id, OBJECT));
        assert_eq!(self.remote().create_requests, 1);
    }

    fn with_first_binding() -> (Self, Baseline) {
        let fixture = Self::new(SAVED_BODY);
        fixture.assert_advanced(&fixture.store, fixture.queued);
        let baseline =
            fixture.store.baselines(&fixture.source).expect("读取原笔记的绑定").remove(0);
        (fixture, baseline)
    }

    fn with_approved_edit(body: &str) -> (Self, Baseline, Uuid) {
        let (fixture, baseline) = Self::with_first_binding();
        fs::write(fixture.note_path(), body).expect("编辑第一篇笔记");
        let edit = fixture.approve_saved_note(fixture.note_id);
        (fixture, baseline, edit)
    }

    fn dispatch_multipart(
        &self,
        control: &PullControl,
        observe: WriteObserver<'_>,
    ) -> Result<WriteDispatchOutcome, Error> {
        let grant = WriteGrant::multipart_create_fixture(&self.session, &self.source, NOTEBOOK);
        self.dispatch_with_observer(grant, control, observe)
    }

    fn dispatch_multipart_on_device(
        &self,
        device: &WriteDevice,
    ) -> Result<WriteDispatchOutcome, Error> {
        run_granted_dispatch(
            &self.store,
            &self.catalog,
            &self.source,
            &self.session,
            &PullControl::default(),
            vec![WriteGrant::multipart_create_fixture(&self.session, &self.source, NOTEBOOK)],
            DispatchOptions {
                authority: DispatchAuthority::Device(device),
                observe: WriteObserver::Silent,
            },
        )
    }

    fn restore_sync_database(self, backup: &Path) -> Self {
        let workspace = self.store.workspace().clone();
        let database = PathBuf::from(self.store.connection().path().expect("同步库有实际文件"));
        drop(self.store);
        fs::copy(backup, database).expect("在原位置恢复提交之前的同步库");
        Self { store: Store::open(&workspace).expect("打开恢复的同步库"), ..self }
    }

    fn back_up_sync_database(&self, backup: &Path) {
        self.store
            .connection()
            .execute("VACUUM INTO ?1", [backup.to_str().expect("合成备份路径可用")])
            .expect("备份提交前的工作区同步库");
    }

    fn dispatch_with_observer(
        &self,
        grant: WriteGrant,
        control: &PullControl,
        observe: WriteObserver<'_>,
    ) -> Result<WriteDispatchOutcome, Error> {
        run_granted_dispatch(
            &self.store,
            &self.catalog,
            &self.source,
            &self.session,
            control,
            vec![grant],
            DispatchOptions { authority: DispatchAuthority::Fixture, observe },
        )
    }
}

#[test]
fn remapping_a_notebook_requires_explicit_reapproval_of_an_old_create() {
    let fixture = Fixture::new(SAVED_BODY);
    let mapping = Mapping { notebook_id: NOTEBOOK.to_owned(), directory: "会议/归档".into() };
    fixture.store.save_mapping(&fixture.source, &mapping).expect("将映射改为原先的下级目录");
    fixture.store.set_writeback_enabled(&fixture.source, &mapping, true).expect("启用新映射");
    fs::write(fixture.note_path(), "新目录下继续保存").expect("保存同一笔记");
    let observations = [SavedObservation::Editor {
        note_id: fixture.note_id,
        relative_path: NOTE_PATH.into(),
        digest: blake3::hash("新目录下继续保存".as_bytes()).to_hex().to_string(),
    }];
    assert!(
        capture_observed_in_mapping(
            &fixture.store,
            &fixture.catalog,
            &fixture.source,
            &mapping,
            &observations
        )
        .expect("观察新目录内保存")
        .is_empty()
    );
    assert!(
        matches!(fixture.dispatch_create().expect("旧范围不能使用新许可"), WriteDispatchOutcome::LocalPending { operation_id, .. } if operation_id == fixture.queued)
    );
    assert_eq!(fixture.remote().creations, 0);
    assert_eq!(fixture.approve_saved_note(fixture.note_id), fixture.queued);
    fixture.assert_advanced(&fixture.store, fixture.queued);
    assert_eq!(fixture.remote().creations, 1);
}

#[test]
fn confirmed_create_can_checkpoint_the_original_detail_after_restart_and_remote_edit() {
    let fixture = Fixture::new(SAVED_BODY);
    let control = Arc::new(PullControl::default());
    fixture.remote().pause_after_verified_detail = Some(Arc::clone(&control));
    assert_eq!(
        fixture
            .dispatch_with_control(&fixture.store, fixture.create_grant(), &control)
            .expect("回读后暂停等待本地绑定"),
        WriteDispatchOutcome::AwaitingReadBack(fixture.queued)
    );
    assert!(matches!(fixture.phase(&fixture.store), Phase::Confirmed { .. }));
    assert!(fixture.store.baselines(&fixture.source).expect("暂停时未落绑定").is_empty());

    let reopened = fixture.reopen_store();
    fixture.assert_advanced(&reopened, fixture.queued);
    let binding = reopened.baselines(&fixture.source).expect("读取原回执的绑定").remove(0);
    assert_eq!(binding.version, "1");
    assert_eq!(binding.note_id, fixture.note_id);
    let remote = fixture.remote();
    assert_eq!(remote.creations, 1);
    assert_eq!(remote.details, 2);
}

#[test]
fn confirmed_multipart_create_resumes_with_archived_originals_and_preserves_the_later_local_save() {
    let fixture = Fixture::with_paused_multipart_create();
    assert!(matches!(fixture.phase(&fixture.store), Phase::Confirmed { .. }));
    assert!(fixture.store.baselines(&fixture.source).expect("尚未绑定").is_empty());

    let local = format!("{SAVED_IMAGE_BODY}\n回读完成后保存的正文。\n");
    let path = fixture.note_path();
    fs::write(&path, &local).expect("保存后续正文");
    let reopened = fixture.reopen_store();
    let mapping = reopened.mappings(&fixture.source).expect("读取映射").remove(0);
    reopened.set_writeback_enabled(&fixture.source, &mapping, false).expect("暂停新的发送");
    fixture.remote().can_write = false;
    fixture.assert_advanced(&reopened, fixture.queued);
    let binding = reopened.baselines(&fixture.source).expect("读取确认基线").remove(0);
    assert_eq!(binding.version, "1");
    assert_eq!(binding.note_id, fixture.note_id);
    assert_eq!(binding.local_attachment_aliases.len(), 1);
    assert_eq!(binding.local_attachment_aliases[0].remote_file_id, IMAGE_ID);
    assert_eq!(binding.local_attachment_aliases[0].local_path, PathBuf::from("会议/归档/原件.png"));
    assert_eq!(binding.resources.len(), 1);
    assert_eq!(
        fs::read(reopened.workspace().root().join(&binding.resources[0].relative_path))
            .expect("已发布供离线使用的原件"),
        IMAGE_ORIGINAL
    );
    assert_eq!(fs::read_to_string(path).expect("读取当前本地正文"), local);
    let remote = fixture.remote();
    assert_eq!((remote.creations, remote.details, remote.downloads), (1, 2, 1));
}

#[test]
fn pulling_after_multipart_create_uses_the_confirmed_snapshot_before_comparing_later_edits() {
    let fixture = Fixture::with_paused_multipart_create();
    let path = fixture.note_path();
    let local = format!("{SAVED_IMAGE_BODY}\n本机后来保存的正文。\n");
    fs::write(&path, &local).expect("保存本地后续正文");
    let reopened = fixture.reopen_store();
    let report = pull(
        reopened.workspace(),
        &fixture.catalog,
        &reopened,
        &fixture.source,
        &SessionReader::new(&fixture.session),
        &PullControl::default(),
        |_| {},
    )
    .expect("正常拉取先恢复确认基线，再核对后续远端版本");
    let binding = reopened.baselines(&fixture.source).expect("读取原笔记绑定").remove(0);
    assert_eq!((binding.note_id, binding.version.as_str()), (fixture.note_id, "1"));
    assert!(report.items.iter().any(|item| item.state == crate::engine::ItemState::Conflict));
    assert_eq!(fs::read_to_string(path).expect("读取本机后续正文"), local);
    assert_eq!(fixture.catalog.active_notes().expect("检查本机身份").len(), 1);
    assert_eq!(fixture.remote().creations, 1);
}

#[test]
fn approved_create_uses_its_receipt_to_bind_the_original_saved_note() {
    let fixture = Fixture::new(SAVED_BODY);
    let edit_only = WriteGrant::fixture(
        &fixture.session,
        &fixture.source,
        NOTEBOOK,
        AttachmentCapability::Unavailable,
    );
    assert_eq!(
        fixture.dispatch(&fixture.store, edit_only).expect("旧资格不能新建"),
        WriteDispatchOutcome::LocalPending {
            operation_id: fixture.queued,
            reason: LocalPendingReason::CreateCapability
        }
    );
    assert_eq!(fixture.phase(&fixture.store), Phase::Queued);

    fixture.assert_advanced(&fixture.store, fixture.queued);
    let binding = fixture.store.baselines(&fixture.source).expect("读取确认的绑定").remove(0);
    assert_eq!(binding.note_id, fixture.note_id);
    assert_eq!(binding.object_id, OBJECT);
    assert_eq!(binding.relative_path, PathBuf::from(NOTE_PATH));
    assert_eq!(fs::read_to_string(fixture.note_path()).expect("本地文件仍可读"), SAVED_BODY);
    assert_eq!(
        fixture.dispatch_create().expect("已确认项目不会再发送"),
        WriteDispatchOutcome::Idle
    );
    let remote = fixture.remote();
    assert_eq!(remote.creations, 1);
    assert!(remote.details > 0);
}

#[test]
fn missing_create_receipt_never_retries_even_after_reopening_the_queue() {
    for response in [CreateResponse::Disconnected, CreateResponse::MissingVersion] {
        let fixture = Fixture::new(SAVED_BODY);
        fixture.remote().response = response;
        match fixture.dispatch_create() {
            Ok(WriteDispatchOutcome::AwaitingReadBack(id)) => assert_eq!(id, fixture.queued),
            Err(Error::Sending(crate::send_engine::Error::SubmissionUncertain(_))) => {}
            result => panic!("缺少可信新建回执，应等待核对，实际 {result:?}"),
        }
        let reopened = fixture.reopen_store();
        assert!(matches!(
            fixture.phase(&reopened),
            Phase::NeedsReconciliation {
                pending: Reconciliation::Submission { response: None, .. },
                reason: ReconciliationReason::UnverifiedCreate,
            }
        ));
        assert_eq!(
            fixture.dispatch(&reopened, fixture.create_grant()).expect("可恢复核对"),
            WriteDispatchOutcome::AwaitingReadBack(fixture.queued)
        );
        assert_eq!(
            fixture.recover_create(&reopened).expect("无回执时只读恢复不猜测远端身份"),
            WriteDispatchOutcome::Idle
        );
        assert!(reopened.baselines(&fixture.source).expect("读取绑定").is_empty());
        let remote = fixture.remote();
        assert_eq!(remote.creations, 1);
        assert_eq!(remote.details, 0);
    }
}

#[test]
fn dropping_a_successful_create_reply_at_the_client_does_not_replay_the_post() {
    let fixture = Fixture::new(SAVED_BODY);
    fixture.session.discard_next_create_reply_for_acceptance();
    assert!(matches!(
        fixture.dispatch_create(),
        Err(Error::Sending(crate::send_engine::Error::SubmissionUncertain(_)))
    ));
    let reopened = fixture.reopen_store();
    assert_eq!(
        fixture.dispatch(&reopened, fixture.create_grant()).expect("可恢复核对"),
        WriteDispatchOutcome::AwaitingReadBack(fixture.queued)
    );
    assert!(reopened.baselines(&fixture.source).expect("未凭猜测创建绑定").is_empty());
    assert_eq!(fixture.remote().creations, 1);
}

#[test]
fn pull_defers_a_create_with_a_known_receipt_until_verified_read_back() {
    let fixture = Fixture::new(SAVED_BODY);
    fixture.leave_first_create_waiting_for_readback();
    pull(
        fixture.store.workspace(),
        &fixture.catalog,
        &fixture.store,
        &fixture.source,
        &SessionReader::new(&fixture.session),
        &PullControl::default(),
        |_| {},
    )
    .expect("独立拉取不会抢先创建本地副本");
    assert_eq!(fixture.catalog.active_notes().expect("读取本地笔记").len(), 1);
    fixture.assert_advanced(&fixture.store, fixture.queued);
    assert_eq!(
        fixture.store.baselines(&fixture.source).expect("建立原笔记绑定")[0].note_id,
        fixture.note_id
    );
    assert_eq!(fixture.remote().creations, 1);
}

#[test]
fn trusted_create_receipts_recover_after_the_write_qualification_is_lost() {
    for body in [SAVED_BODY, SAVED_IMAGE_BODY] {
        let fixture = Fixture::new(body);
        fixture.remote().temporarily_hide_detail = true;
        let grant = fixture.grant_for_body(body);
        assert!(fixture.dispatch(&fixture.store, grant).is_err());
        assert!(matches!(
            fixture.phase(&fixture.store),
            Phase::NeedsReconciliation {
                pending: Reconciliation::Submission { response: Some(_), .. },
                ..
            }
        ));
        {
            let mut remote = fixture.remote();
            remote.temporarily_hide_detail = false;
            remote.can_write = false;
        }
        let reopened = fixture.reopen_store();
        let profile = tempfile::tempdir().expect("新设备配置尚无审核记录");
        let device = WriteDevice::new(profile.path().to_path_buf());
        assert!(verified_write_notebooks(&fixture.source, &fixture.session).is_empty());
        let expected_mapping = reopened.mappings(&fixture.source).expect("原映射")[0].clone();
        let moved = Mapping { directory: "新目录".into(), ..expected_mapping.clone() };
        reopened.save_mapping(&fixture.source, &moved).expect("调整原映射");
        let before = fixture.remote().details;
        assert_eq!(
            fixture.recover_create(&reopened).expect("映射变化时保留可信回执待处理"),
            WriteDispatchOutcome::LocalPending {
                operation_id: fixture.queued,
                reason: LocalPendingReason::CreateMappingChanged,
            }
        );
        assert_eq!(fixture.remote().details, before);
        reopened.save_mapping(&fixture.source, &expected_mapping).expect("恢复原映射");
        assert_eq!(
            run_next_write(
                &reopened,
                &fixture.catalog,
                &fixture.source,
                &fixture.session,
                &PullControl::default(),
                &device,
            )
            .expect("只读会话可按可信回执确认原操作"),
            WriteDispatchOutcome::Advanced(fixture.queued)
        );
        let baselines = reopened.baselines(&fixture.source).expect("读取回读检查点");
        assert_eq!(baselines.len(), 1);
        let baseline = &baselines[0];
        assert_eq!((baseline.note_id, baseline.object_id.as_str()), (fixture.note_id, OBJECT));
        assert_eq!(baseline.resources.len(), usize::from(body == SAVED_IMAGE_BODY));
        assert_eq!(fixture.remote().creations, 1);
    }
}

#[test]
fn a_confirmed_attachments_readback_failure_stays_scoped_to_its_note() {
    for effect in [DownloadEffect::Error(DSM_ACCESS_DENIED), DownloadEffect::ReviseNote] {
        let fixture = Fixture::confirmed_create_without_archived_snapshot();
        let pending = fixture.phase(&fixture.store);
        let (second_id, second_note_id) = fixture.approve_another_create();
        fixture.remote().next_download_effect = Some(effect);

        fixture.assert_advanced(&fixture.store, second_id);

        assert_eq!(fixture.phase(&fixture.store), pending);
        let bindings = fixture.store.baselines(&fixture.source).expect("核对已落盘的绑定");
        let [binding] = bindings.as_slice() else { panic!("应只绑定独立笔记") };
        assert_eq!(binding.note_id, second_note_id);
        let remote = fixture.remote();
        assert_eq!(remote.creations, 2, "两篇各新建一次");
        assert_eq!(remote.downloads, 2, "失败发生在重新获取之前已确认的附件时");
    }
}

#[test]
fn a_corrupt_readback_original_does_not_block_an_independent_create() {
    use sha2::{Digest, Sha256};

    let fixture = Fixture::confirmed_create_without_archived_snapshot();
    let pending = fixture.phase(&fixture.store);
    let (second, second_note_id) = fixture.approve_another_create();
    let original_digest = blake3::hash(IMAGE_ORIGINAL).to_hex().to_string();
    {
        let mut remote = fixture.remote();
        remote.notes[0]["attachment"][0]["sha256"] =
            json!(format!("{:x}", Sha256::digest(IMAGE_ORIGINAL)));
        remote.next_download_effect = Some(DownloadEffect::CorruptOriginal);
    }

    let reopened = fixture.reopen_store();
    fixture.assert_advanced(&reopened, second);
    assert_eq!(fixture.phase(&reopened), pending);
    let baselines = reopened.baselines(&fixture.source).expect("核对保留下来的绑定");
    assert_eq!(baselines.len(), 1);
    assert_eq!(baselines[0].note_id, second_note_id);
    assert_eq!(reopened.object(&original_digest).expect("读取批准的原件"), IMAGE_ORIGINAL);

    fixture.assert_advanced(&reopened, fixture.queued);
    let restored = reopened
        .baselines(&fixture.source)
        .expect("读取原笔记的绑定")
        .into_iter()
        .find(|baseline| baseline.note_id == fixture.note_id)
        .expect("绑定沿用原 NoteId");
    assert_eq!(restored.object_id, OBJECT);
    assert_eq!(restored.resources[0].digest, original_digest);
    assert_eq!(fixture.remote().create_requests, 2);
}

#[test]
fn a_confirmed_attachments_connection_failure_still_stops_the_round() {
    for (effect, kind, code) in [
        (
            DownloadEffect::Error(DSM_SESSION_EXPIRED),
            ErrorKind::AuthenticationRequired,
            Some(DSM_SESSION_EXPIRED),
        ),
        (DownloadEffect::Error(DSM_BUSY), ErrorKind::ServerBusy, Some(DSM_BUSY)),
        (DownloadEffect::Disconnect, ErrorKind::Network, None),
    ] {
        let fixture = Fixture::confirmed_create_without_archived_snapshot();
        let (second_id, _) = fixture.approve_another_create();
        fixture.remote().next_download_effect = Some(effect);

        let failure = fixture.dispatch_create().expect_err("连接级故障应暂停本轮");

        assert!(matches!(failure, Error::Confirmed(ConfirmedWriteError::Pull(error))
                if error.synology_error().is_some_and(|error| error.kind() == kind && error.code() == code)));
        fixture.assert_queued(&fixture.store, second_id);
        assert_eq!(fixture.remote().creations, 1);
    }
}

#[test]
fn a_denied_readback_does_not_prevent_an_independent_approved_create() {
    assert_readback_failure_isolates_one_create(DSM_ACCESS_DENIED);
}

#[test]
fn a_missing_readback_target_does_not_prevent_an_independent_approved_create() {
    assert_readback_failure_isolates_one_create(DSM_NOTE_NOT_FOUND);
}

#[test]
fn a_local_edit_that_cannot_be_verified_does_not_delay_an_independent_create() {
    let approved_text = "第一篇已批准的正文编辑\n";
    let (fixture, original, edit) = Fixture::with_approved_edit(approved_text);
    let original_path = fixture.note_path();
    let moved_path = original_path.with_extension("saved");

    let (second, second_note_id) = fixture.approve_another_create();
    let move_edited_file = |progress: WriteProgress<'_>| {
        if (progress.kind, progress.stage) == (ChangeKind::Edit, WriteStage::Submitting) {
            fs::rename(&original_path, &moved_path).expect("模拟最终复核前移走第一篇文件");
        }
    };

    assert_eq!(
        fixture
            .dispatch_with_observer(
                fixture.create_grant(),
                &PullControl::default(),
                WriteObserver::Stages(&move_edited_file),
            )
            .expect("第一篇的本机变化不阻断独立新建"),
        WriteDispatchOutcome::Advanced(second)
    );

    let operations = fixture.operations(&fixture.store);
    let pending =
        operations.iter().find(|operation| operation.id == edit).expect("原编辑仍在队列中");
    assert_eq!((pending.note_id, &pending.phase), (fixture.note_id, &Phase::Preparing));
    let bindings = fixture.store.baselines(&fixture.source).expect("读取两篇的绑定");
    assert!(bindings.contains(&original));
    assert!(bindings.iter().any(|binding| {
        binding.note_id == second_note_id && binding.object_id == SECOND_OBJECT
    }));
    assert_eq!(fs::read_to_string(moved_path).expect("读取移走的本地编辑"), approved_text);
    assert_eq!(fixture.remote().create_requests, 2);
}

#[test]
fn an_invalid_edit_detail_does_not_block_an_independent_create_before_submission() {
    let approved_text = "保留正在等待发送的本机编辑\n";
    let (fixture, baseline, edit) = Fixture::with_approved_edit(approved_text);
    let path = fixture.note_path();
    let (second, second_note_id) = fixture.approve_another_create();
    fixture.remote().notes[0]["attachment"] = json!(false);

    fixture.assert_advanced(&fixture.store, second);
    assert_eq!(
        fixture.dispatch_create().expect("保留单篇的等待原因"),
        WriteDispatchOutcome::local_pending(edit, LocalPendingReason::PreflightNoteUnavailable)
    );
    let baselines = fixture.store.baselines(&fixture.source).expect("核对基线未被错误推进");
    assert!(baselines.contains(&baseline));
    assert!(baselines.iter().any(|binding| binding.note_id == second_note_id));
    assert_eq!(fs::read_to_string(path).expect("读取原本机编辑"), approved_text);
    let remote = fixture.remote();
    assert_eq!(remote.create_requests, 2);
    assert_eq!(remote.rejected_edits, 0);
}

#[test]
fn edit_preflight_isolates_an_unreadable_note_and_stops_for_connection_failures() {
    for (code, isolates_note) in [
        (DSM_ACCESS_DENIED, true),
        (DSM_NOTE_NOT_FOUND, true),
        (DSM_SESSION_EXPIRED, false),
        (DSM_BUSY, false),
    ] {
        let approved_text = "尚待发送的本地编辑\n";
        let (fixture, original, edit) = Fixture::with_approved_edit(approved_text);
        let path = fixture.note_path();
        let (second, second_note_id) = fixture.approve_another_create();
        fixture.remote().first_detail_error = Some(code);

        let outcome = fixture.dispatch_create();
        let operations = fixture.operations(&fixture.store);
        let pending = operations.iter().find(|operation| operation.id == edit).expect("保留原编辑");
        assert_eq!(pending.phase, Phase::Preparing);
        let bindings = fixture.store.baselines(&fixture.source).expect("核对保存后的本地基线");
        assert!(bindings.contains(&original));
        assert_eq!(fs::read_to_string(path).expect("读取保留的本地编辑"), approved_text);

        if isolates_note {
            assert_eq!(outcome.expect("另一篇可独立新建"), WriteDispatchOutcome::Advanced(second));
            assert!(bindings.iter().any(|binding| binding.note_id == second_note_id));
            assert_eq!(
                fixture.dispatch_create().expect("只剩第一篇需要核对"),
                WriteDispatchOutcome::local_pending(
                    edit,
                    LocalPendingReason::PreflightNoteUnavailable
                ),
            );
            assert_eq!(fixture.remote().create_requests, 2);
        } else {
            assert!(matches!(outcome, Err(Error::Sending(crate::send_engine::Error::Preflight(
                TransportError::Session(error),
            ))) if error.code() == Some(code)));
            assert!(
                operations
                    .iter()
                    .any(|operation| operation.id == second && operation.phase == Phase::Queued)
            );
            assert_eq!(bindings.len(), 1);
            assert_eq!(fixture.remote().create_requests, 1);
        }
    }
}

#[test]
fn a_stale_edit_only_uses_the_rounds_write_slot_if_its_request_was_sent() {
    for rejected_at_submission in [false, true] {
        let approved_text = "第一篇已批准的正文编辑\n";
        let (fixture, original, edit) = Fixture::with_approved_edit(approved_text);
        let path = fixture.note_path();
        let (second, second_note_id) = fixture.approve_another_create();
        {
            let mut remote = fixture.remote();
            if rejected_at_submission {
                remote.reject_next_edit = true;
            } else {
                remote.record_competing_save();
            }
        }

        let outcome = fixture.dispatch_create().expect("处理首轮写入");
        let queue = Outbox::open(&fixture.store).expect("打开持久化队列");
        if rejected_at_submission {
            assert_eq!(outcome, WriteDispatchOutcome::RemoteChanged(edit));
            assert!(
                queue
                    .operations(&fixture.source)
                    .expect("读取队列")
                    .iter()
                    .any(|operation| operation.id == second && operation.phase == Phase::Queued)
            );
            assert_eq!(fixture.remote().create_requests, 1);
            fixture.assert_advanced(&fixture.store, second);
        } else {
            assert_eq!(outcome, WriteDispatchOutcome::Advanced(second));
        }

        let operations = queue.operations(&fixture.source).expect("读取待重新核对的原编辑");
        let pending = operations.iter().find(|operation| operation.id == edit).expect("保留原编辑");
        assert_eq!(pending.phase, Phase::BaseChanged);
        let bindings = fixture.store.baselines(&fixture.source).expect("读取两篇的绑定");
        assert!(bindings.contains(&original));
        assert!(bindings.iter().any(|binding| binding.note_id == second_note_id));
        assert_eq!(fs::read_to_string(path).expect("读取第一篇本地编辑"), approved_text);
        let remote = fixture.remote();
        assert_eq!(
            (remote.create_requests, remote.rejected_edits),
            (2, usize::from(rejected_at_submission))
        );
    }
}

#[test]
fn an_unapplied_edit_checkpoint_holds_its_successor_but_allows_an_independent_create() {
    let (fixture, baseline) = Fixture::with_first_binding();
    let (edited_id, observation) = record_first_edit_receipt(&fixture, &baseline);
    let first_path = fixture.note_path();
    let later_save = "原提交之后的另一次本地保存\n";
    fs::write(&first_path, later_save).expect("保存后继修订");
    let successor = fixture.approve_saved_note(fixture.note_id);
    let (second, second_note_id) = fixture.approve_another_create();
    let queue = Outbox::open(&fixture.store).expect("读取持久化队列");
    let confirmed = queue
        .confirm(&fixture.source, edited_id, observation)
        .expect("模拟可信回读后尚未来得及更新本地基线");
    assert!(matches!(confirmed.phase, Phase::Confirmed { .. }));
    {
        let mut remote = fixture.remote();
        remote.notes[0]["ver"] = json!(3);
        remote.notes[0]["content"] = json!("<p>另一客户端的后续保存</p>");
    }

    fixture.assert_advanced(&fixture.store, second);

    let operations = queue.operations(&fixture.source).expect("读取本轮后的队列");
    assert!(operations.contains(&confirmed));
    let waiting = operations.iter().find(|row| row.id == successor).expect("保留后继修订");
    assert_eq!(waiting.phase, Phase::Queued);
    assert_eq!(waiting.change.base.as_ref().expect("后继关联已确认提交").version, "2");
    let bindings = fixture.store.baselines(&fixture.source).expect("读取两篇绑定");
    assert!(bindings.contains(&baseline));
    assert!(bindings.iter().any(|binding| binding.note_id == second_note_id));
    assert_eq!(fs::read_to_string(first_path).expect("本地后继保存仍可读取"), later_save);
    assert_eq!(fixture.remote().creations, 2);
}

fn record_first_edit_receipt(
    fixture: &Fixture,
    baseline: &Baseline,
) -> (Uuid, crate::outbox::Observation) {
    use crate::outbox::{Observation, RemoteRevision};

    fs::write(fixture.note_path(), "已批准的正文编辑\n").expect("保存第一篇的编辑");
    let operation_id = fixture.approve_saved_note(fixture.note_id);
    let queue = Outbox::open(&fixture.store).expect("打开编辑队列");
    let operation = queue.claim(&fixture.source).expect("读取编辑意图").expect("已批准编辑");
    assert_eq!(operation.id, operation_id);
    let edit = outbound_projection::prepare_bound_edit(&fixture.store, baseline, &operation)
        .expect("投影原编辑")
        .expect("正文含变化");
    let remote = RemoteRevision {
        object_id: baseline.object_id.clone(),
        notebook_id: baseline.notebook_id.clone(),
        version: "2".into(),
    };
    queue
        .begin_submission(
            &fixture.source,
            operation.id,
            operation.change.base.as_ref(),
            edit.expected.clone(),
        )
        .expect("持久化原提交");
    queue
        .submission_response(&fixture.source, operation.id, remote.clone())
        .expect("持久化编辑回执");
    let observation = Observation {
        remote,
        content: edit.expected,
        attachment_names: Default::default(),
        located_by_operation: None,
    };
    (operation.id, observation)
}

fn assert_readback_failure_isolates_one_create(code: i64) {
    let fixture = Fixture::new(SAVED_BODY);
    fixture.leave_first_create_waiting_for_readback();
    let first_path = fixture.note_path();
    let next_body = "第一篇的下一次保存\n";
    fs::write(&first_path, next_body).expect("保存等待原回执的后继修订");
    let successor = fixture.approve_saved_note(fixture.note_id);
    let (second, second_note_id) = fixture.approve_another_create();
    let pending = fixture.phase(&fixture.store);
    fixture.remote().first_detail_error = Some(code);

    fixture.assert_advanced(&fixture.store, second);
    assert_eq!(fixture.phase(&fixture.store), pending);
    fixture.assert_queued(&fixture.store, successor);
    let baselines = fixture.store.baselines(&fixture.source).expect("核对第二篇的绑定");
    let [binding] = baselines.as_slice() else { panic!("此时只绑定第二篇") };
    assert_eq!((binding.object_id.as_str(), binding.note_id), (SECOND_OBJECT, second_note_id));
    let error = fixture.dispatch_create().expect_err("没有其他可处理项时，仍返回第一篇的回读错误");
    assert!(matches!(
        error,
        Error::Sending(crate::send_engine::Error::ReadBack(TransportError::Session(error)))
            if error.code() == Some(code)
    ));

    fixture.remote().first_detail_error = None;
    fixture.assert_advanced(&fixture.store, fixture.queued);
    assert_eq!(fixture.store.baselines(&fixture.source).expect("两篇分别绑定").len(), 2);
    assert_eq!(fs::read_to_string(first_path).expect("读取后继保存"), next_body);
    assert_eq!(fixture.remote().creations, 2);
}

#[test]
fn a_malformed_detail_does_not_block_an_independent_create_after_restart() {
    let fixture = Fixture::new(SAVED_BODY);
    fixture.leave_first_create_waiting_for_readback();
    let later_save = "第一篇仍待核对时的本地保存\n";
    let first_path = fixture.note_path();
    fs::write(&first_path, later_save).expect("保存第一篇后继正文");
    let successor = fixture.approve_saved_note(fixture.note_id);
    let (second, second_note_id) = fixture.approve_another_create();
    let initial = fixture.phase(&fixture.store);
    let original_content = {
        let mut remote = fixture.remote();
        std::mem::replace(&mut remote.notes[0]["content"], Value::Null)
    };

    let reopened = fixture.reopen_store();
    fixture.assert_advanced(&reopened, second);
    assert_eq!(fixture.phase(&reopened), initial);
    fixture.assert_queued(&reopened, successor);
    let baselines = reopened.baselines(&fixture.source).expect("读取已确认的绑定");
    let [binding] = baselines.as_slice() else { panic!("只有独立笔记可完成绑定") };
    assert_eq!((binding.object_id.as_str(), binding.note_id), (SECOND_OBJECT, second_note_id));
    let error = fixture.dispatch(&reopened, fixture.create_grant()).expect_err("保留单篇回读错误");
    assert!(matches!(
        error,
        Error::Sending(crate::send_engine::Error::ReadBack(TransportError::Session(error)))
            if error.kind() == ErrorKind::InvalidNoteDetail
    ));

    fixture.remote().notes[0]["content"] = original_content;
    fixture.assert_advanced(&reopened, fixture.queued);
    assert_eq!(reopened.baselines(&fixture.source).expect("两篇都绑定原 NoteId").len(), 2);
    assert_eq!(fs::read_to_string(first_path).expect("本机后继保存保留"), later_save);
    assert_eq!(fixture.remote().create_requests, 2);
}

#[test]
fn a_denied_readback_of_the_current_submission_keeps_the_next_write_for_another_round() {
    let fixture = Fixture::new(SAVED_BODY);
    let (second, _) = fixture.approve_another_create();
    fixture.remote().first_detail_error = Some(DSM_ACCESS_DENIED);
    assert!(fixture.dispatch_create().is_err());
    assert_eq!(fixture.remote().creations, 1);
    fixture.assert_advanced(&fixture.store, second);
    assert_eq!(fixture.remote().creations, 2);
}

#[test]
fn a_new_submission_spends_the_write_slot_even_when_its_local_binding_must_wait() {
    let fixture = Fixture::new(SAVED_BODY);
    let (second, _) = fixture.approve_another_create();
    let original = fixture.note_path();
    let moved = original.with_file_name("回读期间移开的本地笔记.md");
    let move_while_reading_back = |progress: WriteProgress<'_>| {
        if progress.stage == WriteStage::ReadingBack && original.is_file() {
            fs::rename(&original, &moved).expect("模拟确认期间原路径暂时不可用");
        }
    };

    let outcome = fixture
        .dispatch_with_observer(
            fixture.create_grant(),
            &PullControl::default(),
            WriteObserver::Stages(&move_while_reading_back),
        )
        .expect("已确认的新建等待原本地笔记");

    assert_eq!(
        outcome,
        WriteDispatchOutcome::LocalPending {
            operation_id: fixture.queued,
            reason: LocalPendingReason::CreateBindingUnavailable,
        }
    );
    assert!(matches!(fixture.phase(&fixture.store), Phase::Confirmed { .. }));
    fixture.assert_queued(&fixture.store, second);
    assert_eq!(fixture.remote().creations, 1);

    fs::rename(moved, original).expect("恢复第一篇的原路径");
    fixture.assert_advanced(&fixture.store, fixture.queued);
    fixture.assert_advanced(&fixture.store, second);
    assert_eq!(fixture.remote().creations, 2);
}

#[test]
fn a_readback_session_failure_stops_later_creates_in_the_same_round() {
    for code in [DSM_SESSION_EXPIRED, DSM_BUSY] {
        let fixture = Fixture::new(SAVED_BODY);
        fixture.leave_first_create_waiting_for_readback();
        let (second_id, _) = fixture.approve_another_create();
        fixture.remote().first_detail_error = Some(code);
        let failure = fixture.dispatch_create().expect_err("认证或限流会停止本轮");
        assert!(matches!(
            failure,
            Error::Sending(crate::send_engine::Error::ReadBack(TransportError::Session(error)))
                if error.code() == Some(code)
        ));
        let queue = Outbox::open(&fixture.store).expect("检查原队列");
        let second = queue
            .operations(&fixture.source)
            .expect("检查待发送项")
            .into_iter()
            .find(|operation| operation.id == second_id)
            .expect("第二篇意图仍存在");
        assert_eq!(second.phase, Phase::Queued);
        assert_eq!(fixture.remote().creations, 1);
    }
}

#[test]
fn create_with_attachments_waits_without_claiming_or_sending() {
    let fixture = Fixture::new("![截图](原件.png)\n");
    let operations = fixture.operations(&fixture.store);
    assert_eq!(operations[0].change.kind, ChangeKind::Create);
    assert_eq!(operations[0].change.revision.attachments.len(), 1);
    assert_eq!(
        fixture.dispatch_create().expect("新建附件能力待验证"),
        WriteDispatchOutcome::LocalPending {
            operation_id: fixture.queued,
            reason: LocalPendingReason::AttachmentCapability,
        }
    );
    assert_eq!(fixture.phase(&fixture.store), Phase::Queued);
    assert_eq!(fixture.remote().creations, 0);
}

#[test]
fn another_remote_note_receives_the_reviewed_copy_without_an_edit_request() {
    let fixture = Fixture::new(SAVED_BODY);
    fixture.dispatch_create().expect("首次建立原笔记绑定");
    let original = fixture.remote().notes[0].clone();
    let profile = tempfile::tempdir().expect("创建设备配置");
    let device = WriteDevice::new(profile.path().to_path_buf());
    let mapping = fixture.store.mappings(&fixture.source).expect("读取映射").remove(0);
    fixture
        .store
        .confirm_mappings(&fixture.source, std::slice::from_ref(&mapping))
        .expect("确认已选映射后核对设备");
    complete_fixture_read_only_review(&fixture, &device);
    fixture.store.set_writeback_enabled(&fixture.source, &mapping, true).expect("审核后开启写入");
    let workspace = fixture.store.workspace();
    let path = workspace.root().join(NOTE_PATH);
    fs::write(path.with_file_name(REPORT_NAME), REPORT_ORIGINAL).expect("保存 PDF 原件");
    let edited = format!("已编辑的正文\n\n{SAVED_IMAGE_BODY}\n[报告]({REPORT_NAME})\n");
    fs::write(&path, &edited).expect("保存原笔记本地修改");
    scan_workspace(workspace, &fixture.catalog).expect("刷新本地索引");
    let original_edit = fixture.approve_saved_note(fixture.note_id);
    let review = preview(&fixture.store, &fixture.catalog, &fixture.source, NOTEBOOK)
        .expect("预览已保存的本地编辑");
    let copy = enqueue_reviewed_copy(
        &fixture.store,
        &fixture.catalog,
        &fixture.source,
        &review,
        fixture.note_id,
        AttachmentCapability::Atomic,
    )
    .expect("另存为可发送副本");

    let reopened = Store::open(workspace).expect("重开发送队列和副本发布记录");
    let recovered_profile = tempfile::tempdir().expect("模拟恢复设备的配置");
    let recovered_device = WriteDevice::new(recovered_profile.path().to_path_buf());
    complete_fixture_read_only_review(&fixture, &recovered_device);
    reopened.set_writeback_enabled(&fixture.source, &mapping, true).expect("重新启用此映射");
    assert!(matches!(
        fixture.dispatch_multipart_on_device(&recovered_device).expect("恢复前的审批已失效"),
        WriteDispatchOutcome::LocalPending { reason: LocalPendingReason::DeviceReviewRequired, .. }
    ));
    assert_eq!(fixture.remote().create_requests, 1);
    let stale_copy = fixture
        .operations(&reopened)
        .into_iter()
        .find(|operation| operation.note_id == copy.note_id)
        .expect("原副本仍在队列");
    let attachment = stale_copy
        .change
        .revision
        .attachments
        .iter()
        .find(|attachment| attachment.name == REPORT_NAME)
        .expect("已保存合成 PDF");
    let cache = workspace.root().join(attachment.local_path.as_ref().expect("附件缓存路径"));
    fs::remove_file(&cache).expect("模拟恢复后副本的 PDF 缓存缺失");
    let recovery_review = preview(&reopened, &fixture.catalog, &fixture.source, NOTEBOOK)
        .expect("从新审批代际预览副本");
    assert!(!cache.exists(), "预览只核对归档");
    let approved = enqueue_selection(
        &reopened,
        &fixture.catalog,
        &fixture.source,
        &recovery_review,
        &[copy.note_id],
    )
    .expect("重新审批副本");
    assert_eq!(*approved[0].operation.as_ref().expect("继续原操作"), stale_copy.id);
    assert_eq!(fs::read(cache).expect("从归档恢复 PDF"), REPORT_ORIGINAL);

    assert!(matches!(
        fixture.dispatch_multipart_on_device(&recovered_device).expect("回读确认副本"),
        WriteDispatchOutcome::Advanced(id) if id == stale_copy.id
    ));
    let baselines = fixture.store.baselines(&fixture.source).expect("读取两个独立绑定");
    assert!(
        baselines
            .iter()
            .any(|baseline| baseline.note_id == fixture.note_id && baseline.object_id == OBJECT)
    );
    let copied = baselines
        .iter()
        .find(|baseline| baseline.note_id == copy.note_id)
        .expect("副本绑定独立对象");
    assert_eq!(copied.object_id, SECOND_OBJECT);
    assert_eq!(copied.resources.len(), 2);
    let review = preview(&reopened, &fixture.catalog, &fixture.source, NOTEBOOK)
        .expect("副本完成后仍可查看原笔记的本地编辑");
    assert_eq!(
        enqueue_reviewed_copy(
            &reopened,
            &fixture.catalog,
            &fixture.source,
            &review,
            fixture.note_id,
            AttachmentCapability::Atomic,
        )
        .expect("重复确认复用已经确认的副本"),
        copy
    );
    assert!(
        matches!(fixture.dispatch_multipart_on_device(&recovered_device).expect("原编辑未在本轮批准"),
        WriteDispatchOutcome::LocalPending { operation_id, reason: LocalPendingReason::DeviceReviewRequired } if operation_id == original_edit)
    );
    assert!(
        fixture
            .operations(&fixture.store)
            .iter()
            .any(|operation| operation.id == original_edit && operation.phase == Phase::Queued)
    );
    assert_eq!(fs::read_to_string(path).expect("原编辑仍可读取"), edited);
    let current = fixture.remote();
    assert_eq!(current.notes[0], original);
    assert!(current.notes[1]["content"].as_str().expect("读取副本 HTML").contains("已编辑的正文"));
    assert_eq!((current.create_requests, current.creations, current.rejected_edits), (2, 2, 0));
}

#[test]
fn multipart_create_streams_the_approved_bytes_once_and_keeps_its_receipt_when_readback_fails() {
    let fixture = Fixture::new(SAVED_IMAGE_BODY);
    fixture.remote().temporarily_hide_detail = true;
    let image_path = fixture.note_path().with_file_name("原件.png");
    fs::write(image_path, b"a later unapproved file").expect("模拟审批后的新保存");
    let progress = Arc::new(Mutex::new(Vec::new()));
    let stages = Arc::clone(&progress);
    let observe = WriteObserver::Shared(Arc::new(move |report| {
        if let WriteStage::UploadingAttachments { sent, size } = report.stage {
            stages.lock().expect("记录上传阶段").push((sent, size));
        }
    }));
    assert!(matches!(
        fixture.dispatch_multipart(&PullControl::default(), observe),
        Err(Error::Sending(crate::send_engine::Error::ReadBack(_)))
    ));
    assert!(matches!(fixture.phase(&fixture.store), Phase::NeedsReconciliation {
        pending: Reconciliation::Submission {
            expected: crate::outbox::SubmissionExpectation::ReceiptCreateWithAttachments { .. },
            response: Some(ref receipt),
        }, ..
    } if receipt.object_id == OBJECT));
    let bytes = IMAGE_ORIGINAL.len() as u64;
    assert_eq!(progress.lock().expect("读取上传进度").last(), Some(&(bytes, bytes)));
    assert_eq!(fixture.remote().creations, 1);
}

#[test]
fn dropping_a_successful_multipart_create_reply_keeps_the_operation_pending_across_restart() {
    let fixture = Fixture::new(SAVED_IMAGE_BODY);
    fixture.session.discard_next_create_reply_for_acceptance();
    assert!(matches!(
        fixture.dispatch_multipart(&PullControl::default(), WriteObserver::Silent),
        Err(Error::Sending(crate::send_engine::Error::SubmissionUncertain(_)))
    ));
    let reopened = fixture.reopen_store();
    assert_eq!(
        fixture.dispatch(&reopened, fixture.create_grant()).expect("缺少原回执时可恢复队列"),
        WriteDispatchOutcome::AwaitingReadBack(fixture.queued)
    );
    assert!(matches!(
        fixture.phase(&reopened),
        Phase::NeedsReconciliation {
            pending: Reconciliation::Submission {
                expected: crate::outbox::SubmissionExpectation::ReceiptCreateWithAttachments { .. },
                response: None,
            },
            reason: ReconciliationReason::UnverifiedCreate,
        }
    ));
    assert!(reopened.baselines(&fixture.source).expect("读取本机绑定").is_empty());
    let remote = fixture.remote();
    assert_eq!((remote.creations, remote.details, remote.downloads), (1, 0, 0));
}

#[test]
fn restoring_a_backup_before_a_lost_multipart_receipt_does_not_replay_the_create() {
    let fixture = Fixture::new(SAVED_IMAGE_BODY);
    let profile = tempfile::tempdir().expect("创建同机设备配置");
    let device = WriteDevice::new(profile.path().into());
    let mapping = fixture.store.mappings(&fixture.source).expect("读取新建所在映射").remove(0);
    fixture
        .store
        .confirm_mappings(&fixture.source, std::slice::from_ref(&mapping))
        .expect("确认新建所在映射");
    let original = complete_fixture_read_only_review(&fixture, &device);
    fixture.store.set_writeback_enabled(&fixture.source, &mapping, true).expect("启用原映射");
    assert_eq!(fixture.approve_saved_note(fixture.note_id), fixture.queued);
    let saved = fixture.operations(&fixture.store).remove(0);
    assert!(saved.can_submit_in_epoch(original.approval_epoch));
    let backup = profile.path().join("pre-submission.sqlite3");
    fixture.back_up_sync_database(&backup);

    fixture.session.discard_next_create_reply_for_acceptance();
    assert!(matches!(
        fixture.dispatch_multipart_on_device(&device),
        Err(Error::Sending(crate::send_engine::Error::SubmissionUncertain(_)))
    ));
    assert_eq!(fixture.remote().creations, 1);

    let fixture = fixture.restore_sync_database(&backup);
    let recovered = complete_fixture_read_only_review(&fixture, &device);
    assert_ne!(recovered.approval_epoch, original.approval_epoch);
    assert_eq!(
        fixture
            .store
            .writeback_preference(&fixture.source, &mapping)
            .expect("读取恢复后的映射状态"),
        WritebackPreference::Paused
    );
    fixture.store.set_writeback_enabled(&fixture.source, &mapping, true).expect("仅重新启用映射");
    assert_eq!(
        fixture.dispatch_multipart_on_device(&device).expect("旧审批留待逐项处理"),
        WriteDispatchOutcome::LocalPending {
            operation_id: fixture.queued,
            reason: LocalPendingReason::DeviceReviewRequired,
        }
    );
    assert_restored_multipart_create(&fixture, saved);
}

fn assert_restored_multipart_create(fixture: &Fixture, saved: Operation) {
    let queued = fixture.operations(&fixture.store);
    assert_eq!(queued, [saved]);
    let original = fixture
        .catalog
        .active_note(fixture.note_id)
        .expect("查询原本机 NoteId")
        .expect("原本机笔记仍在目录中");
    assert_eq!(original.relative_path, Path::new(NOTE_PATH));
    let path = fixture.store.workspace().root().join(original.relative_path);
    assert_eq!(fs::read_to_string(&path).expect("读取原本机正文"), SAVED_IMAGE_BODY);
    assert_eq!(fs::read(path.with_file_name("原件.png")).expect("读取原本机图片"), IMAGE_ORIGINAL);
    let imported = fixture.store.baselines(&fixture.source).expect("查询只读核对的基线");
    let [baseline] = imported.as_slice() else { panic!("只读核对只发现一个远端对象") };
    assert_eq!(baseline.object_id, OBJECT);
    assert_ne!(baseline.note_id, fixture.note_id, "缺少回执时不猜测绑定");
    let [image] = baseline.resources.as_slice() else {
        panic!("只读核对已归档一份远端图片")
    };
    assert_eq!(fixture.store.object(&image.digest).expect("读取归档原件"), IMAGE_ORIGINAL);
    let remote = fixture.remote();
    assert_eq!((remote.create_requests, remote.creations), (1, 1));
    assert_eq!(remote.notes.len(), 1);
    assert!(remote.downloads > 0, "只读核对确实读取了已提交的远端原件");
}

fn complete_fixture_read_only_review(fixture: &Fixture, device: &WriteDevice) -> WritebackState {
    let WriteReview::Required(held) =
        device.prepare_review(&fixture.store, &fixture.source).expect("检查设备及工作区备份状态")
    else {
        panic!("工作区必须先完成只读核对");
    };
    let report = PullJob {
        workspace: fixture.store.workspace(),
        catalog: &fixture.catalog,
        store: &fixture.store,
        source: &fixture.source,
        reader: &SessionReader::new(&fixture.session),
        control: &PullControl::default(),
    }
    .run_reviewed(&PullScope::Full, |_| {})
    .expect("从模拟 NAS 完成只读核对");
    assert!(!report.paused && report.unavailable_mappings == 0 && report.retry.is_none());
    assert!(!report.items.iter().any(|item| matches!(item.state, ItemState::Failed(_))));
    assert!(
        device.complete_review(&fixture.store, &fixture.source, held).expect("保存只读核对结果")
    );
    fixture
        .store
        .writeback_state(&fixture.source)
        .expect("读取核对后的检查点")
        .expect("检查点已建立")
}

#[test]
fn a_legacy_create_for_a_detached_note_is_never_replayed_under_another_account() {
    let fixture = Fixture::new(SAVED_BODY);
    let previous = fixture.operations(&fixture.store).remove(0);
    fixture.assert_advanced(&fixture.store, previous.id);
    detach_created_note_and_return_to_mapping(&fixture);

    let server = &fixture.server;
    let account = "another-creator";
    let source = fixture.store.select_source(&server.url(), account).expect("切换到新账号");
    let LoginOutcome::Authenticated(session) =
        server.client().login(account, "fixture", None).expect("新账号登录模拟 NAS")
    else {
        panic!("测试账号无需二次认证");
    };
    let mapping = fixture.store.mappings(&fixture.source).expect("读取原映射").remove(0);
    fixture.store.save_mapping(&source, &mapping).expect("新账号复用原目录");
    fixture.store.set_writeback_enabled(&source, &mapping, true).expect("启用新账号写回");
    let legacy = Outbox::open(&fixture.store)
        .expect("打开队列")
        .enqueue_for_mapping(&source, fixture.note_id, previous.change, &mapping)
        .expect("模拟旧版留下的已审批新建项");

    let reopened = fixture.reopen_store();
    let dispatch = || {
        run_granted_write(
            &reopened,
            &fixture.catalog,
            &source,
            &session,
            &PullControl::default(),
            vec![WriteGrant::create_fixture(&session, &source, NOTEBOOK)],
        )
        .expect("运行新账号的写入调度")
    };
    assert_eq!(dispatch(), WriteDispatchOutcome::Idle);
    assert_eq!(dispatch(), WriteDispatchOutcome::Idle);
    let queue = Outbox::open(&reopened).expect("读回待发送队列");
    assert_eq!(queue.operations(&source).expect("旧意图仍可核对"), [legacy]);
    assert!(reopened.baselines(&source).expect("读取新账号绑定").is_empty());
    assert_eq!(fixture.remote().create_requests, 1);

    let fresh_note_id = fixture.save_second_note();
    let review = preview(&reopened, &fixture.catalog, &source, NOTEBOOK).expect("预览独立新笔记");
    let approved =
        enqueue_selection(&reopened, &fixture.catalog, &source, &review, &[fresh_note_id])
            .expect("批准当前账号的新笔记");
    let fresh = *approved[0].operation.as_ref().expect("独立新笔记已入队");
    assert_eq!(dispatch(), WriteDispatchOutcome::Advanced(fresh));
    assert_eq!(dispatch(), WriteDispatchOutcome::Idle);
    let baselines = reopened.baselines(&source).expect("读取新账号的共同基线");
    assert_eq!(baselines.len(), 1);
    assert_eq!(baselines[0].note_id, fresh_note_id);
    let remote = fixture.remote();
    assert_eq!((remote.create_requests, remote.creations), (2, 2));
    assert_eq!(remote.notes[0]["object_id"], OBJECT);
}

fn detach_created_note_and_return_to_mapping(fixture: &Fixture) {
    use crate::engine::{DetachOutcome, confirm_detach};
    use crate::writeback_lifecycle::{
        Decision, LifecyclePolicy, LifecycleRequest, RemoteEvidence, plan,
    };
    use notora_core::note_command::{MoveNoteRequest, NoteCommand, execute_note_command};

    let workspace = fixture.store.workspace();
    let outside = Path::new("本地保留");
    fs::create_dir(workspace.root().join(outside)).expect("创建同步范围外的目录");
    let move_to = |directory: &Path| {
        execute_note_command(
            workspace,
            &fixture.catalog,
            NoteCommand::Move(MoveNoteRequest {
                note_id: fixture.note_id,
                target_directory: directory.to_path_buf(),
            }),
        )
        .expect("移动并保留原 NoteId");
    };
    move_to(outside);
    let baseline = fixture.store.baselines(&fixture.source).expect("读取共同基线").remove(0);
    let policy = LifecyclePolicy::default();
    let request = || LifecycleRequest {
        store: &fixture.store,
        catalog: &fixture.catalog,
        source: &fixture.source,
        baseline: &baseline,
        policy: &policy,
        remote: RemoteEvidence::NotListed,
    };
    let Decision::Detach(expected) = plan(request()).expect("生成解除绑定预览") else {
        panic!("笔记已移出原映射");
    };
    assert_eq!(
        confirm_detach(request(), &expected).expect("解除旧账号绑定"),
        DetachOutcome::Detached
    );
    move_to(Path::new(NOTE_PATH).parent().expect("原笔记位于映射目录下"));
}

#[test]
fn plain_create_stops_if_access_is_revoked_at_submission() {
    let fixture = Fixture::new(SAVED_BODY);
    let revoke = |progress: WriteProgress<'_>| {
        if progress.stage == WriteStage::Submitting {
            fixture.remote().can_write = false;
        }
    };
    let outcome = fixture.dispatch_with_observer(
        fixture.create_grant(),
        &PullControl::default(),
        WriteObserver::Stages(&revoke),
    );
    assert_eq!(fixture.remote().create_requests, 0);
    assert_eq!(
        outcome.expect("检查发现撤权，应保留原操作"),
        WriteDispatchOutcome::local_pending(
            fixture.queued,
            LocalPendingReason::CreatePermissionChanged
        )
    );
    assert_eq!(fixture.phase(&fixture.store), Phase::Preparing);
    fixture.remote().can_write = true;
    fixture.assert_create_retry(fixture.create_grant());
}

#[test]
fn create_can_retry_after_a_permission_lookup_fails_before_any_write() {
    for body in [SAVED_IMAGE_BODY, SAVED_BODY] {
        let fixture = Fixture::new(body);
        let grant = || fixture.grant_for_body(body);
        let break_lookup = |progress: WriteProgress<'_>| {
            if progress.stage == WriteStage::Submitting {
                fixture.remote().next_notebook_error = Some(DSM_BUSY);
            }
        };
        let outcome = fixture.dispatch_with_observer(
            grant(),
            &PullControl::default(),
            WriteObserver::Stages(&break_lookup),
        );
        assert_eq!(fixture.remote().create_requests, 0);
        assert_eq!(fixture.phase(&fixture.store), Phase::Preparing);
        assert!(matches!(outcome, Err(Error::Sending(crate::send_engine::Error::Preflight(
            TransportError::Session(error),
        ))) if error.code() == Some(DSM_BUSY)));

        fixture.assert_create_retry(grant());
    }
}

#[test]
fn create_can_retry_after_the_local_catalog_fails_before_transmission() {
    let fixture = Fixture::new(SAVED_BODY);
    let catalog_path = fixture.store.workspace().metadata_directory().join("catalog.sqlite3");
    let catalog = rusqlite::Connection::open(catalog_path).expect("打开测试目录索引");
    let fail_lookup = |progress: WriteProgress<'_>| {
        if progress.stage == WriteStage::Submitting {
            catalog.execute_batch(
                "ALTER TABLE note_path_operations RENAME TO temporarily_unavailable_path_operations",
            ).expect("使提交前的路径检查暂时无法读取");
        }
    };
    let outcome = fixture.dispatch_with_observer(
        fixture.create_grant(),
        &PullControl::default(),
        WriteObserver::Stages(&fail_lookup),
    );
    catalog
        .execute_batch(
            "ALTER TABLE temporarily_unavailable_path_operations RENAME TO note_path_operations",
        )
        .expect("恢复测试目录索引");

    assert_eq!(fixture.remote().create_requests, 0);
    let reopened = fixture.reopen_store();
    assert_eq!(fixture.phase(&reopened), Phase::Preparing);
    assert!(matches!(
        outcome,
        Err(Error::Sending(crate::send_engine::Error::Preflight(TransportError::LocalCheck(_),)))
    ));
    let path = fixture.note_path();
    assert_eq!(fs::read_to_string(path).expect("读取本地草稿"), SAVED_BODY);
    fixture.assert_advanced(&reopened, fixture.queued);
    let bindings = reopened.baselines(&fixture.source).expect("读取确认的同一笔记");
    assert_eq!(bindings[0].note_id, fixture.note_id);
    assert_eq!(fixture.remote().create_requests, 1);
}

#[test]
fn multipart_create_stops_if_paused_or_access_is_revoked_at_submission() {
    for pause in [true, false] {
        let fixture = Fixture::new(SAVED_IMAGE_BODY);
        let control = PullControl::default();
        let mut reached = false;
        let mark_reached = Mutex::new(&mut reached);
        let stop = |progress: WriteProgress<'_>| {
            if progress.stage == WriteStage::Submitting {
                **mark_reached.lock().expect("记录提交边界") = true;
                if pause {
                    control.pause();
                } else {
                    fixture.remote().can_write = false;
                }
            }
        };
        fixture
            .dispatch_multipart(&control, WriteObserver::Stages(&stop))
            .expect("发送前已安全停止");
        assert!(reached);
        assert_eq!(fixture.remote().create_requests, 0);
        assert_eq!(fixture.phase(&fixture.store), Phase::Preparing);
    }
}

#[test]
fn root_create_only_schedules_a_durable_tag_edit_for_a_subdirectory() {
    for relative in ["新笔记.md", NOTE_PATH] {
        let fixture = Fixture::in_directory(SAVED_BODY, "", relative);
        fixture.assert_advanced(&fixture.store, fixture.queued);
        let reopened = fixture.reopen_store();
        let operations = fixture.operations(&reopened);
        if relative == NOTE_PATH {
            assert_eq!(operations.len(), 2);
            assert_eq!(operations[1].change.kind, ChangeKind::Edit);
            fixture.assert_advanced(&reopened, operations[1].id);
            assert_eq!(
                fixture.remote().notes[0]["tag"],
                json!(["普通标签", "Notora:path/会议/归档"])
            );
        } else {
            assert_eq!(operations.len(), 1);
            assert_eq!(fixture.remote().notes[0]["tag"], json!(["普通标签"]));
        }
        assert_eq!(
            fixture.dispatch(&reopened, fixture.create_grant()).expect("没有重复写入"),
            WriteDispatchOutcome::Idle
        );
        assert_eq!(fixture.remote().creations, 1);
        let binding = reopened.baselines(&fixture.source).expect("读取本地绑定").remove(0);
        assert_eq!(binding.relative_path, Path::new(relative));
        assert_eq!(binding.title, "新笔记");
    }
}

#[test]
fn moving_a_bound_root_note_updates_only_its_path_tag_in_both_directions() {
    use notora_core::note_command::{MoveNoteRequest, NoteCommand, execute_note_command};

    let fixture = Fixture::in_directory(SAVED_BODY, "", "新笔记.md");
    fixture.assert_advanced(&fixture.store, fixture.queued);
    let workspace = fixture.store.workspace();
    fs::create_dir(workspace.root().join("归档")).expect("新建子目录");
    for (directory, expected) in
        [("归档", json!(["普通标签", "Notora:path/归档"])), ("", json!(["普通标签"]))]
    {
        let moved = execute_note_command(
            workspace,
            &fixture.catalog,
            NoteCommand::Move(MoveNoteRequest {
                note_id: fixture.note_id,
                target_directory: directory.into(),
            }),
        )
        .expect("移动同一篇笔记")
        .note;
        let edit = fixture.approve_saved_note(fixture.note_id);
        let reopened = fixture.reopen_store();
        fixture.assert_advanced(&reopened, edit);
        assert_eq!(fixture.remote().notes[0]["tag"], expected);
        let binding = reopened.baselines(&fixture.source).expect("检查移动结果").remove(0);
        assert_eq!(binding.relative_path, moved.relative_path);
        assert_eq!(binding.note_id, fixture.note_id);
        assert_eq!(fixture.remote().creations, 1);
    }
}

#[test]
fn returning_a_note_before_sync_withdraws_the_unsent_directory_change() {
    use notora_core::note_command::{MoveNoteRequest, NoteCommand, execute_note_command};

    let fixture = Fixture::in_directory(SAVED_BODY, "", "新笔记.md");
    fixture.assert_advanced(&fixture.store, fixture.queued);
    let workspace = fixture.store.workspace();
    fs::create_dir(workspace.root().join("临时归档")).expect("新建子目录");
    let mapping = fixture.store.mappings(&fixture.source).expect("读取根映射").remove(0);
    for (directory, count) in [("临时归档", 2), ("", 1)] {
        let moved = execute_note_command(
            workspace,
            &fixture.catalog,
            NoteCommand::Move(MoveNoteRequest {
                note_id: fixture.note_id,
                target_directory: directory.into(),
            }),
        )
        .expect("移动笔记")
        .note;
        capture_observed_in_mapping(
            &fixture.store,
            &fixture.catalog,
            &fixture.source,
            &mapping,
            &[SavedObservation::Watcher(moved.relative_path)],
        )
        .expect("观察目录变更");
        assert_eq!(fixture.operations(&fixture.store).len(), count, "{directory}");
    }
    assert_eq!(fixture.dispatch_create().expect("无需写回路径"), WriteDispatchOutcome::Idle);
    assert_eq!(fixture.remote().notes[0]["tag"], json!(["普通标签"]));
}

const HISTORICAL_SECONDS: u64 = 1_600_123_456;

impl Fixture {
    fn first_upload_fixture() -> Self {
        let fixture = Self::in_directory(SAVED_BODY, "", "pending.md");
        let mapping = &fixture.store.mappings(&fixture.source).expect("读取映射")[0];
        fixture.store.set_writeback_enabled(&fixture.source, mapping, false).expect("关闭日常写回");
        let workspace = fixture.store.workspace();
        let upload = workspace.root().join("upload.md");
        fs::write(&upload, SAVED_BODY).expect("写入待上传笔记");
        fs::File::options()
            .write(true)
            .open(upload)
            .expect("打开历史笔记")
            .set_modified(
                std::time::UNIX_EPOCH + std::time::Duration::new(HISTORICAL_SECONDS, 870_000_000),
            )
            .expect("模拟首次索引前的本地修改时间");
        fs::write(workspace.root().join("image.md"), SAVED_IMAGE_BODY).expect("写入附件笔记");
        scan_workspace(workspace, &fixture.catalog).expect("索引工作区");
        fixture
    }

    fn first_job<'a>(&'a self, control: &'a PullControl) -> WriteDispatchJob<'a> {
        WriteDispatchJob {
            store: &self.store,
            catalog: &self.catalog,
            source: &self.source,
            session: &self.session,
            control,
            observe: WriteObserver::Silent,
        }
    }
}

#[test]
fn first_upload_only_creates_reviewed_plain_notes_without_enabling_background_writes() {
    let fixture = Fixture::first_upload_fixture();
    let control = PullControl::default();
    let job = fixture.first_job(&control);
    let inventory = SessionReader::new(job.session).inventory().expect("读取远端");
    let plan = job.preview_first_upload(&inventory).expect("生成上传预览");
    assert_eq!(plan.upload_count(), 1);
    assert_eq!(fixture.remote().create_requests, 0);
    let lease = job.store.acquire_writer().expect("锁定工作区");
    job.first_upload_locked(&plan, &[], &lease).expect("仅上传已确认的新笔记");
    assert_eq!(fixture.remote().creations, 1);
    assert_eq!(job.store.baselines(job.source).expect("检查回读绑定").len(), 1);
    assert!(matches!(fixture.phase(job.store), Phase::Queued));
    assert!(!job.store.writeback_enabled(job.source, plan.mapping()).expect("检查日常写入"));
    assert!(job.first_upload_locked(&plan, &[], &lease).is_err());
    assert_eq!(fixture.remote().create_requests, 1);
}

#[test]
fn first_upload_rechecks_permissions_inventory_and_saved_revision() {
    let fixture = Fixture::first_upload_fixture();
    let control = PullControl::default();
    let job = fixture.first_job(&control);
    let reader = SessionReader::new(job.session);
    let plan = job.preview_first_upload(&reader.inventory().expect("读取远端")).expect("预览");
    let lease = job.store.acquire_writer().expect("锁定工作区");
    fixture.remote().can_write = false;
    assert!(job.first_upload_locked(&plan, &[], &lease).is_err());
    fixture.remote().can_write = true;
    fixture
        .remote()
        .notes
        .push(json!({"object_id":"other","parent_id":NOTEBOOK,"ver":1,"title":"UPLOAD"}));
    assert!(job.first_upload_locked(&plan, &[], &lease).is_err());
    let conflict =
        job.preview_first_upload(&reader.inventory().expect("读取同名项")).expect("预览");
    assert_eq!(conflict.upload_count(), 0);
    assert_eq!(conflict.conflicts().len(), 1);
    assert!(job.first_upload_locked(&conflict, &[], &lease).is_err());
    fs::write(job.store.workspace().root().join("upload.md"), "已更改").expect("模拟预览后编辑");
    assert!(
        job.first_upload_locked(&conflict, &[conflict.conflicts()[0].note_id], &lease).is_err()
    );
    assert_eq!(fixture.remote().create_requests, 0);
}

#[test]
fn first_upload_requires_explicit_copy_and_never_replays_an_uncertain_create() {
    let fixture = Fixture::first_upload_fixture();
    let profile = tempfile::tempdir().expect("设备配置目录");
    let device = WriteDevice::new(profile.path().to_path_buf());
    let WriteReview::Required(state) =
        device.prepare_review(&fixture.store, &fixture.source).expect("检查设备")
    else {
        panic!("首次使用需要复核")
    };
    let control = PullControl::default();
    let job = fixture.first_job(&control);
    fixture
        .remote()
        .notes
        .push(json!({"object_id":"other","parent_id":NOTEBOOK,"ver":1,"title":"upload"}));
    let reader = SessionReader::new(job.session);
    let plan = job.preview_first_upload(&reader.inventory().expect("读取同名笔记")).expect("预览");
    let copy = plan.conflicts()[0].note_id;
    let lease = job.store.acquire_writer().expect("锁定工作区");
    assert!(job.first_upload_locked(&plan, &[fixture.note_id], &lease).is_err());
    assert_eq!(fixture.remote().create_requests, 0);
    fixture.remote().response = CreateResponse::Disconnected;
    assert!(job.first_upload_locked(&plan, &[copy], &lease).is_err());
    assert_eq!(fixture.remote().creations, 1);
    let after =
        job.preview_first_upload(&reader.inventory().expect("重新读取列表")).expect("重新预览");
    assert!(after.conflicts().is_empty());
    assert_eq!(after.upload_count(), 0);
    assert!(job.first_upload_locked(&plan, &[copy], &lease).is_err());
    assert_eq!(fixture.remote().create_requests, 1);
    let created = fixture
        .operations(job.store)
        .into_iter()
        .find(|op| op.note_id == copy)
        .expect("保留回读线索");
    assert!(!created.can_submit_in_epoch(state.approval_epoch));
}

#[test]
fn first_upload_never_persists_background_approval() {
    let fixture = Fixture::first_upload_fixture();
    let profile = tempfile::tempdir().expect("设备配置目录");
    let device = WriteDevice::new(profile.path().to_path_buf());
    let WriteReview::Required(state) =
        device.prepare_review(&fixture.store, &fixture.source).expect("检查设备")
    else {
        panic!("首次使用需要复核")
    };
    let control = PullControl::default();
    let job = fixture.first_job(&control);
    let inventory = SessionReader::new(job.session).inventory().expect("读取远端");
    let plan = job.preview_first_upload(&inventory).expect("生成上传预览");
    let lease = job.store.acquire_writer().expect("锁定工作区");
    job.first_upload_locked(&plan, &[], &lease).expect("上传普通笔记");
    let mut created = fixture
        .operations(job.store)
        .into_iter()
        .find(|op| op.note_id != fixture.note_id)
        .expect("创建操作");
    created.phase = Phase::Queued;
    assert!(!created.can_submit_in_epoch(state.approval_epoch));
}

#[test]
fn first_upload_excludes_unconvertible_markdown_before_queueing_and_finishes_other_notes() {
    let fixture = Fixture::first_upload_fixture();
    let workspace = fixture.store.workspace();
    fs::write(workspace.root().join("blocked.md"), "<script>alert(1)</script>\n")
        .expect("写入无法安全转换的本地笔记");
    scan_workspace(workspace, &fixture.catalog).expect("索引笔记");
    let control = PullControl::default();
    let job = fixture.first_job(&control);
    let inventory = SessionReader::new(job.session).inventory().expect("读取远端");
    let plan = job.preview_first_upload(&inventory).expect("预览");
    assert_eq!(plan.upload_count(), 1);
    let lease = job.store.acquire_writer().expect("锁定工作区");
    job.first_upload_locked(&plan, &[], &lease).expect("完成其余笔记");
    assert_eq!(fixture.remote().creations, 1);
    assert_eq!(fixture.operations(job.store).len(), 2);
}

#[test]
fn first_upload_recovers_the_same_preparing_revision_after_preview_without_replaying_the_queue() {
    let fixture = Fixture::first_upload_fixture();
    let control = PullControl::default();
    let job = fixture.first_job(&control);
    let reader = SessionReader::new(job.session);
    let inventory = reader.inventory().expect("读取远端");
    let review = preview(job.store, job.catalog, job.source, NOTEBOOK).expect("旧版预览");
    let note = review.entries().iter().find(|entry| entry.title == "upload").expect("本地笔记");
    let queue = Outbox::open(job.store).expect("队列");
    let mut changes = crate::writeback_review::stage_first_creates(
        job.store,
        job.catalog,
        job.source,
        &review,
        &[note.note_id],
    )
    .expect("待发修订");
    let saved = changes.pop().expect("一篇笔记");
    let pending = queue
        .enqueue_approved(
            job.source,
            saved.note_id,
            saved.change,
            Some(crate::outbox::MappingApproval::FirstCreate(review.mapping())),
            None,
            None,
        )
        .expect("旧版入队");
    queue
        .claim_matching(job.source, |op| op.id == pending.id)
        .expect("旧版停在转换前")
        .expect("已领取");
    let plan = job.preview_first_upload(&inventory).expect("重新预览");
    assert_eq!(plan.upload_count(), 1);
    assert!(plan.conflicts().is_empty());
    assert_eq!(fixture.remote().create_requests, 0);
    let lease = job.store.acquire_writer().expect("锁定工作区");
    job.first_upload_locked(&plan, &[], &lease).expect("确认后继续同一操作");
    fixture.assert_queued(job.store, fixture.queued);
    assert_eq!(fixture.remote().create_requests, 1);
    assert_eq!(fixture.remote().notes[0]["mtime"], HISTORICAL_SECONDS);
    let operations = fixture.operations(job.store);
    assert_eq!(operations.len(), 2);
    assert!(
        operations
            .iter()
            .any(|op| op.id == pending.id && matches!(op.phase, Phase::Confirmed { .. }))
    );
    assert!(job.first_upload_locked(&plan, &[], &lease).is_err());
    assert_eq!(fixture.remote().create_requests, 1);
}

#[test]
fn first_upload_uses_local_modification_time_in_unix_seconds() {
    let fixture = Fixture::first_upload_fixture();
    let control = PullControl::default();
    let job = fixture.first_job(&control);
    let inventory = SessionReader::new(job.session).inventory().expect("读取远端");
    let plan = job.preview_first_upload(&inventory).expect("生成预览");
    let lease = job.store.acquire_writer().expect("锁定工作区");
    job.first_upload_locked(&plan, &[], &lease).expect("上传本地历史笔记");
    assert_eq!(fixture.remote().notes[0]["mtime"], HISTORICAL_SECONDS);
}

#[test]
fn queued_create_and_path_tag_keep_the_original_modification_time_across_restart() {
    use std::time::{Duration, UNIX_EPOCH};
    let fixture = Fixture::in_directory(SAVED_BODY, "", NOTE_PATH);
    let path = fixture.store.workspace().root().join(NOTE_PATH);
    let original = path
        .metadata()
        .expect("读取原始时间")
        .modified()
        .expect("修改时间")
        .duration_since(UNIX_EPOCH)
        .expect("有效时间")
        .as_secs();
    fs::File::options()
        .write(true)
        .open(&path)
        .expect("打开笔记")
        .set_modified(UNIX_EPOCH + Duration::from_secs(original - 3600))
        .expect("模拟入队后文件时间变化");
    scan_workspace(fixture.store.workspace(), &fixture.catalog).expect("重新扫描");
    let reopened = fixture.reopen_store();
    fixture.assert_advanced(&reopened, fixture.queued);
    assert_eq!(fixture.remote().notes[0]["mtime"], original);
    let follow_up = fixture.operations(&reopened)[1].id;
    fixture.assert_advanced(&reopened, follow_up);
    assert_eq!(fixture.remote().notes[0]["mtime"], original);
}

#[test]
fn observed_save_replaces_queued_modification_time_for_multipart_create() {
    use std::time::{Duration, UNIX_EPOCH};
    let fixture = Fixture::new(SAVED_BODY);
    let path = fixture.note_path();
    fs::write(&path, SAVED_IMAGE_BODY).expect("保存含附件的修订");
    fs::File::options()
        .write(true)
        .open(&path)
        .expect("打开笔记")
        .set_modified(UNIX_EPOCH + Duration::from_secs(HISTORICAL_SECONDS))
        .expect("模拟离线保存时间");
    let mapping = fixture.store.mappings(&fixture.source).expect("读取映射").remove(0);
    let observed = SavedObservation::Editor {
        note_id: fixture.note_id,
        relative_path: NOTE_PATH.into(),
        digest: blake3::hash(SAVED_IMAGE_BODY.as_bytes()).to_hex().to_string(),
    };
    capture_observed_in_mapping(
        &fixture.store,
        &fixture.catalog,
        &fixture.source,
        &mapping,
        &[observed],
    )
    .expect("观察编辑器保存");
    assert_eq!(
        fixture
            .dispatch_multipart(&PullControl::default(), WriteObserver::Silent)
            .expect("发送含附件的笔记"),
        WriteDispatchOutcome::Advanced(fixture.queued)
    );
    let remote = fixture.remote();
    assert_eq!(remote.notes[0]["mtime"], HISTORICAL_SECONDS);
    assert_eq!(remote.notes[0]["attachment"].as_array().expect("附件列表").len(), 1);
}
