use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;

use notora_core::{Catalog, Workspace};
use notora_sync::engine::{
    Attachment, Baseline, ConfirmedWrite, ConfirmedWriteError, ConfirmedWriteOutcome, Detail,
    Disposition, ItemState, Listing, PullControl, PullJob, Reader, advance_confirmed_write, pull,
};
use notora_sync::outbound_projection::{prepare_bound_edit, prepare_create, prepare_move};
use notora_sync::outbox::{
    AttachmentIntent, Change, ChangeKind, ExpectedReadBack, Observation, Operation, Outbox, Phase,
    RemoteRevision, SavedRevision, UploadedAttachment,
};
use notora_sync::store::{Mapping, Source, Store};
use serde_json::json;

const DESTINATION: &str = "archive";
const DESTINATION_DIRECTORY: &str = "归档/会议";
const ATTACHMENT_BYTES: &[u8] = b"readback fixture attachment";
const ATTACHMENT_ID: &str = "attachment-id";
const ATTACHMENT_REFERENCE: &str = "attachment-reference";
const ATTACHMENT_NAME: &str = "图.png";
const ORDINARY_FILE_NAME: &str = "会议资料.pdf";

struct Remote(Detail);

impl Remote {
    fn revision(&self) -> RemoteRevision {
        let listing = &self.0.listing;
        RemoteRevision {
            notebook_id: listing.notebook_id.clone(),
            object_id: listing.object_id.clone(),
            version: listing.version.clone(),
        }
    }

    fn new(version: u64, title: &str, html: &str) -> Self {
        Self(Detail {
            listing: Listing {
                object_id: "note".into(),
                notebook_id: "book".into(),
                version: version.to_string(),
                title: title.into(),
                disposition: Disposition::Active,
            },
            html: html.into(),
            metadata: json!({
                "object_id": "note", "parent_id": "book", "ver": version,
                "title": title, "content": html, "encrypt": false, "recycle": false,
            }),
            attachments: Vec::new(),
        })
    }

    fn with_attachment(self) -> Self {
        self.with_file(ATTACHMENT_NAME, ATTACHMENT_REFERENCE)
    }

    fn with_file(mut self, name: &str, reference: &str) -> Self {
        self.0.attachments.push(Attachment {
            file_id: ATTACHMENT_ID.into(),
            reference: reference.into(),
            name: name.into(),
            size: Some(ATTACHMENT_BYTES.len() as u64),
            content_type: None,
            sha256: None,
            md5: None,
        });
        self.0.metadata["attachment"] = json!([{
            "file_id": ATTACHMENT_ID, "ref": reference,
            "name": name, "size": ATTACHMENT_BYTES.len(),
        }]);
        self
    }
}

impl Reader for Remote {
    fn list(&self) -> io::Result<Vec<Listing>> {
        Ok(vec![self.0.listing.clone()])
    }

    fn detail(&self, _: &Listing) -> io::Result<Detail> {
        Ok(self.0.clone())
    }

    fn download(
        &self,
        _: &Detail,
        attachment: &Attachment,
        output: &mut dyn Write,
    ) -> io::Result<()> {
        assert_eq!(attachment.file_id, ATTACHMENT_ID);
        output.write_all(ATTACHMENT_BYTES)
    }
}

struct InventoryOnly(Listing);

impl Reader for InventoryOnly {
    fn list(&self) -> io::Result<Vec<Listing>> {
        Ok(vec![self.0.clone()])
    }

    fn detail(&self, _: &Listing) -> io::Result<Detail> {
        panic!("原映射恢复前不得读取移动笔记的详情");
    }

    fn download(&self, _: &Detail, _: &Attachment, _: &mut dyn Write) -> io::Result<()> {
        panic!("原映射恢复前不得下载移动笔记的附件");
    }
}

struct ExpiredRevision;

impl Reader for ExpiredRevision {
    fn list(&self) -> io::Result<Vec<Listing>> {
        Err(io::Error::other("移动后的远端版本已经不可用"))
    }

    fn detail(&self, _: &Listing) -> io::Result<Detail> {
        Err(io::Error::other("移动后的远端版本已经不可用"))
    }

    fn download(&self, _: &Detail, _: &Attachment, _: &mut dyn Write) -> io::Result<()> {
        Err(io::Error::other("移动已通过回读，但远端已不再提供该版本的附件"))
    }
}

struct Fixture {
    _directory: tempfile::TempDir,
    workspace: Workspace,
    catalog: Catalog,
    store: Store,
    source: Source,
    base: Baseline,
}

impl Fixture {
    fn new() -> Self {
        Self::from_remote(Remote::new(1, "原标题", "<p>原内容</p>"))
    }

    fn submit_ordinary_file(&self) -> (Operation, Remote, ExpectedReadBack) {
        self.submit_ordinary_file_named(ORDINARY_FILE_NAME, ORDINARY_FILE_NAME)
    }

    fn submit_ordinary_file_named(
        &self,
        name: &str,
        link_markup: &str,
    ) -> (Operation, Remote, ExpectedReadBack) {
        let local_file = self.base.relative_path.with_file_name(name);
        fs::write(self.workspace.root().join(&local_file), ATTACHMENT_BYTES).expect("保存普通附件");
        let markdown = format!("原内容\n\n[资料]({link_markup})\n");
        fs::write(self.path(), &markdown).expect("保存含普通文件链接的正文");
        let queue = Outbox::open(&self.store).expect("打开队列");
        let base = RemoteRevision {
            notebook_id: self.base.notebook_id.clone(),
            object_id: self.base.object_id.clone(),
            version: self.base.version.clone(),
        };
        queue
            .enqueue(
                &self.source,
                self.base.note_id,
                Change {
                    kind: ChangeKind::Edit,
                    notebook_id: base.notebook_id.clone(),
                    base: Some(base.clone()),
                    revision: SavedRevision {
                        title: self.base.title.clone(),
                        markdown_digest: self
                            .store
                            .put_object(markdown.as_bytes())
                            .expect("记录编辑正文"),
                        attachments: vec![AttachmentIntent {
                            name: name.into(),
                            digest: self.store.put_object(ATTACHMENT_BYTES).expect("记录附件对象"),
                            markdown_targets: Vec::new(),
                            local_path: Some(local_file),
                        }],
                    },
                },
            )
            .expect("排队编辑");
        let operation = queue.claim(&self.source).expect("领取编辑").expect("编辑已排队");
        let prepared = prepare_bound_edit(&self.store, &self.base, &operation)
            .expect("构建实际普通附件请求")
            .expect("存在变化");
        let expected = prepared.expected;
        let parameters = prepared.request.parameters();
        let html = parameters["content"].as_str().expect("请求包含正文");
        let remote = Remote::new(2, &expected.title, html).with_file(name, "");
        queue
            .begin_atomic_submission(&self.source, operation.id, Some(&base), expected.clone())
            .expect("持久化 multipart 提交检查点");
        (operation, remote, expected)
    }

    fn from_remote(remote: Remote) -> Self {
        let directory = tempfile::tempdir().expect("创建测试工作区");
        let workspace = Workspace::open_or_initialize(directory.path()).expect("初始化工作区");
        let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
            .expect("打开测试索引");
        let store = Store::open(&workspace).expect("打开同步存储");
        let source = store.select_source("https://nas.example", "reader").expect("选择当前来源");
        store
            .save_mapping(
                &source,
                &Mapping { notebook_id: "book".into(), directory: "已同步".into() },
            )
            .expect("配置笔记本映射");
        pull(&workspace, &catalog, &store, &source, &remote, &PullControl::default(), |_| {})
            .expect("创建拉取基线");
        let base = store.baselines(&source).expect("读取现有绑定").remove(0);
        Self { _directory: directory, workspace, catalog, store, source, base }
    }

    fn path(&self) -> PathBuf {
        self.workspace.root().join(&self.base.relative_path)
    }

    fn prepare(&self, kind: ChangeKind, title: &str, markdown: &str) -> Operation {
        let queue = Outbox::open(&self.store).expect("打开持久队列");
        queue
            .enqueue(
                &self.source,
                self.base.note_id,
                Change {
                    kind,
                    notebook_id: "book".into(),
                    base: Some(RemoteRevision {
                        notebook_id: "book".into(),
                        object_id: "note".into(),
                        version: "1".into(),
                    }),
                    revision: SavedRevision {
                        title: title.into(),
                        markdown_digest: self
                            .store
                            .put_object(markdown.as_bytes())
                            .expect("保存编辑器修订"),
                        attachments: Vec::new(),
                    },
                },
            )
            .expect("记录保存操作");
        queue.claim(&self.source).expect("加载待发送").expect("操作已排队")
    }

    fn confirm(&self, operation: &Operation, new_version: u64) -> Remote {
        let queue = Outbox::open(&self.store).expect("打开持久队列");
        let prepared = prepare_bound_edit(&self.store, &self.base, operation)
            .expect("计算发送候选")
            .expect("存在正文或标题变更");
        let expected = prepared.expected;
        let parameters = prepared.request.parameters();
        let remote = Remote::new(
            new_version,
            &expected.title,
            parameters
                .get("content")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("<p>原内容</p>"),
        );
        let revision = RemoteRevision {
            notebook_id: "book".into(),
            object_id: "note".into(),
            version: new_version.to_string(),
        };
        queue
            .begin_submission(
                &self.source,
                operation.id,
                operation.change.base.as_ref(),
                expected.clone(),
            )
            .expect("持久化提交意图");
        queue
            .submission_response(&self.source, operation.id, revision.clone())
            .expect("持久化响应");
        let confirmed = queue
            .confirm(&self.source, operation.id, observe(&revision, expected))
            .expect("持久化可信回读");
        assert!(matches!(confirmed.phase, Phase::Confirmed { .. }));
        remote
    }

    fn advance(
        &self,
        operation: &Operation,
        remote: &Remote,
    ) -> Result<ConfirmedWriteOutcome, ConfirmedWriteError> {
        self.advance_with_reader(&self.store, operation, &remote.0, remote)
    }

    fn advance_with_reader(
        &self,
        store: &Store,
        operation: &Operation,
        detail: &Detail,
        reader: &impl Reader,
    ) -> Result<ConfirmedWriteOutcome, ConfirmedWriteError> {
        advance_confirmed_write(&ConfirmedWrite {
            workspace: &self.workspace,
            catalog: &self.catalog,
            store,
            source: &self.source,
            operation_id: operation.id,
            reader,
            detail,
        })
    }

    fn current(&self) -> Baseline {
        self.store.baselines(&self.source).expect("读取持久基线").remove(0)
    }

    fn prepare_move(&self) -> (Operation, Remote, ExpectedReadBack, PathBuf) {
        use notora_core::{NoteCommand, execute_note_command, note_command::MoveNoteRequest};
        use notora_sync::synology::NotebookAccess;
        use notora_sync::writeback_lifecycle::{
            LifecycleCapabilities, LifecyclePolicy, LifecycleRequest, LocalConfirmation,
            MappingPolicy, MoveCapability, RecyclePolicy, RemoteEvidence, WritebackPolicy, confirm,
            plan,
        };

        self.store
            .save_mapping(
                &self.source,
                &Mapping {
                    notebook_id: DESTINATION.into(),
                    directory: DESTINATION_DIRECTORY.into(),
                },
            )
            .expect("配置目的映射");
        fs::create_dir_all(self.workspace.root().join(DESTINATION_DIRECTORY))
            .expect("创建目的目录");
        let moved = execute_note_command(
            &self.workspace,
            &self.catalog,
            NoteCommand::Move(MoveNoteRequest {
                note_id: self.base.note_id,
                target_directory: DESTINATION_DIRECTORY.into(),
            }),
        )
        .expect("目录命令以原身份移动文件");
        let queue = Outbox::open(&self.store).expect("打开队列");
        let base = RemoteRevision {
            notebook_id: self.base.notebook_id.clone(),
            object_id: self.base.object_id.clone(),
            version: self.base.version.clone(),
        };
        let mapping = MappingPolicy {
            access: NotebookAccess::ReadWrite,
            writeback: WritebackPolicy::Enabled,
            recycle: RecyclePolicy::LocalOnly,
        };
        let policy = LifecyclePolicy {
            mappings: [(base.notebook_id.clone(), mapping), (DESTINATION.into(), mapping)].into(),
            capabilities: LifecycleCapabilities {
                move_note: MoveCapability::Conditional,
                ..LifecycleCapabilities::default()
            },
        };
        let request = || LifecycleRequest {
            store: &self.store,
            catalog: &self.catalog,
            source: &self.source,
            baseline: &self.base,
            policy: &policy,
            remote: RemoteEvidence::Active(&base),
        };
        let reviewed = plan(request()).expect("预览移动");
        let saved = fs::read(self.workspace.root().join(&moved.note.relative_path))
            .expect("读取编辑器批准移动的已保存正文");
        let saved_digest = blake3::hash(&saved).to_hex().to_string();
        confirm(
            request(),
            &reviewed,
            LocalConfirmation { note_id: self.base.note_id, markdown_digest: &saved_digest },
        )
        .expect("持久化移动审批");
        let operation = queue.claim(&self.source).expect("读取队列").expect("移动可领取");
        let expected = prepare_move(&self.store, &self.base, &operation)
            .expect("重新验证批准的移动请求")
            .expected;
        queue
            .begin_submission(&self.source, operation.id, Some(&base), expected.clone())
            .expect("持久化移动尝试");
        let html = String::from_utf8(self.store.object(&self.base.html).expect("读取原始正文"))
            .expect("远端原文 UTF-8");
        let version = base.version.parse::<u64>().expect("夹具版本为整数") + 1;
        let mut remote = Remote::new(version, &expected.title, &html);
        if let Some(file) = expected.attachments.first() {
            remote = if file.reference.is_empty() {
                remote.with_file(&self.base.resources[0].name, "")
            } else {
                remote.with_attachment()
            };
        }
        remote.0.listing.notebook_id = DESTINATION.into();
        remote.0.metadata["parent_id"] = json!(DESTINATION);
        (operation, remote, expected, moved.note.relative_path)
    }

    fn confirm_move(&self, operation: &Operation, remote: &Remote, expected: ExpectedReadBack) {
        let queue = Outbox::open(&self.store).expect("打开队列");
        let revision = remote.revision();
        queue
            .submission_response(&self.source, operation.id, revision.clone())
            .expect("记录移动回执");
        queue.confirm(&self.source, operation.id, observe(&revision, expected)).expect("确认证明");
    }

    fn confirm_created_note(&self, relative: &std::path::Path) -> (Operation, Remote) {
        let local = "首次本地保存\n";
        fs::write(self.workspace.root().join(relative), local).expect("保存待创建笔记");
        notora_core::scan_workspace_paths(&self.workspace, &self.catalog, &[relative.to_owned()])
            .expect("索引待上传笔记");
        let note = self
            .catalog
            .active_notes()
            .expect("读取本地索引")
            .into_iter()
            .find(|note| note.relative_path == relative)
            .expect("新笔记有现有身份");
        let queue = Outbox::open(&self.store).expect("打开持久队列");
        let queued = queue
            .enqueue(
                &self.source,
                note.note_id,
                Change {
                    kind: ChangeKind::Create,
                    notebook_id: "book".into(),
                    base: None,
                    revision: SavedRevision {
                        title: note.title,
                        markdown_digest: self
                            .store
                            .put_object(local.as_bytes())
                            .expect("保存新建修订"),
                        attachments: Vec::new(),
                    },
                },
            )
            .expect("记录新建意图");
        let operation = queue.claim(&self.source).expect("加载待发送").expect("存在新建意图");
        assert_eq!(operation.id, queued.id);
        let prepared = prepare_create(&self.store, &operation).expect("构造新建候选");
        let expected = prepared.expected;
        let html = prepared.request.parameters()["content"].as_str().expect("包含远端正文");
        let mut remote = Remote::new(1, &expected.title, html);
        remote.0.listing.object_id = "created".into();
        remote.0.metadata["object_id"] = json!("created");
        let revision = RemoteRevision {
            notebook_id: "book".into(),
            object_id: "created".into(),
            version: "1".into(),
        };
        queue
            .begin_submission(&self.source, operation.id, None, expected.clone())
            .expect("持久化新建提交");
        queue
            .submission_response(&self.source, operation.id, revision.clone())
            .expect("记录新建回执");
        queue
            .confirm(&self.source, operation.id, observe(&revision, expected))
            .expect("提交已通过回读确认");
        (operation, remote)
    }

    fn pull_protected(&self, remote: &impl Reader) -> ItemState {
        let control = PullControl::default();
        control.protect([self.base.note_id]);
        self.pull_with_control(remote, &control)
    }

    fn pull(&self, remote: &impl Reader) -> ItemState {
        self.pull_with_control(remote, &PullControl::default())
    }

    fn pull_with_control(&self, remote: &impl Reader, control: &PullControl) -> ItemState {
        pull(&self.workspace, &self.catalog, &self.store, &self.source, remote, control, |_| {})
            .expect("再次拉取")
            .items
            .remove(0)
            .state
    }
}

fn observe(remote: &RemoteRevision, content: ExpectedReadBack) -> Observation {
    Observation {
        remote: remote.clone(),
        content,
        located_by_operation: None,
        attachment_names: Default::default(),
    }
}

#[test]
fn confirmed_move_changes_only_the_binding_and_leaves_a_later_saved_body() {
    let fixture = Fixture::new();
    let (operation, remote, snapshot, path) = fixture.prepare_move();
    fixture.confirm_move(&operation, &remote, snapshot);
    let local = fixture.workspace.root().join(&path);
    let later = "移动后的后续保存\n";
    fs::write(&local, later).expect("移动后继续编辑");

    assert_eq!(
        fixture.advance(&operation, &remote).expect("按已确认原对象推进移动基线"),
        ConfirmedWriteOutcome::Advanced
    );
    let binding = fixture.current();
    assert_eq!(binding.object_id, fixture.base.object_id);
    assert_eq!(binding.note_id, fixture.base.note_id);
    assert_eq!(binding.notebook_id, DESTINATION);
    assert_eq!(binding.version, "2");
    assert_eq!(binding.relative_path, path);
    assert_eq!(binding.expected_local_markdown(), fixture.base.expected_local_markdown());
    assert_eq!(fs::read_to_string(local).expect("读取后续保存"), later);
    assert!(!fixture.path().exists());
    assert_eq!(
        fixture.advance(&operation, &remote).expect("重复确认幂等"),
        ConfirmedWriteOutcome::AlreadyApplied
    );
}

#[test]
fn confirmed_move_refuses_a_forged_content_checkpoint() {
    let fixture = Fixture::new();
    let (operation, mut remote, mut snapshot, _) = fixture.prepare_move();
    let queue = Outbox::open(&fixture.store).expect("打开队列");
    let id = operation.id.to_string();
    remote.0.html = "<p>并非移动前的正文</p>".into();
    remote.0.metadata["content"] = json!(remote.0.html);
    snapshot.body_digest = blake3::hash(remote.0.html.as_bytes()).to_hex().to_string();
    let connection = rusqlite::Connection::open(
        fixture.workspace.metadata_directory().join("sync/state.sqlite3"),
    )
    .expect("打开 test DB");
    let mut forged = queue.operations(&fixture.source).expect("读取队列").remove(0);
    forged.phase = Phase::Confirmed {
        remote: RemoteRevision {
            notebook_id: DESTINATION.into(),
            object_id: fixture.base.object_id.clone(),
            version: "2".into(),
        },
        content: snapshot,
    };
    connection
        .execute(
            "UPDATE outbox_operations SET state='confirmed', record=?1 WHERE operation_id=?2",
            rusqlite::params![serde_json::to_string(&forged).expect("编码伪造队列"), id],
        )
        .expect("注入不可信的已确认正文");
    assert!(matches!(
        fixture.advance(&operation, &remote),
        Err(ConfirmedWriteError::ReadBackMismatch)
    ));
    assert_eq!(fixture.current(), fixture.base);
}

#[test]
fn pull_defers_only_versions_covered_by_an_in_flight_move() {
    let fixture = Fixture::new();
    let (operation, destination, expected, path) = fixture.prepare_move();
    let origin = Remote::new(1, "原标题", "<p>原内容</p>");
    let local = fixture.workspace.root().join(&path);
    fs::write(&local, "等待期间继续保存\n").expect("保存后续编辑");
    assert_eq!(fixture.pull(&origin), ItemState::Deferred);
    assert_eq!(fixture.pull(&destination), ItemState::Deferred);
    fixture.confirm_move(&operation, &destination, expected);
    assert_eq!(fixture.pull(&destination), ItemState::Deferred);
    assert_eq!(fixture.current(), fixture.base);
    assert_eq!(fs::read_to_string(local).expect("文件保持当前字节"), "等待期间继续保存\n");

    let mut newer = Remote::new(3, "原标题", "<p>另一客户端新版本</p>");
    newer.0.listing.notebook_id = DESTINATION.into();
    newer.0.metadata["parent_id"] = json!(DESTINATION);
    assert_eq!(fixture.pull(&newer), ItemState::Conflict);
}

#[test]
fn pull_waits_for_both_approved_mappings_before_processing_a_moved_notes_new_version() {
    for changed_notebook in ["book", DESTINATION] {
        let fixture = Fixture::new();
        let (operation, destination, expected, local_path) = fixture.prepare_move();
        fixture.confirm_move(&operation, &destination, expected);
        let local = fixture.workspace.root().join(&local_path);
        let local_edit = "移动后尚未同步的本地编辑\n";
        fs::write(&local, local_edit).expect("保留后续本地保存");
        let original_mapping = fixture
            .store
            .mappings(&fixture.source)
            .expect("读取已审批的映射")
            .into_iter()
            .find(|mapping| mapping.notebook_id == changed_notebook)
            .expect("来源和目标均已映射");
        fixture
            .store
            .save_mapping(
                &fixture.source,
                &Mapping { directory: "改过的目录".into(), ..original_mapping.clone() },
            )
            .expect("变更一个已批准的映射目录");
        let mut newer = Remote::new(3, "原标题", "<p>移动后的远端修改</p>");
        newer.0.listing.notebook_id = DESTINATION.into();
        newer.0.metadata["parent_id"] = json!(DESTINATION);

        let inventory = InventoryOnly(newer.0.listing.clone());
        assert_eq!(fixture.pull(&inventory), ItemState::Deferred, "变更映射 {changed_notebook}");
        assert_eq!(fixture.current(), fixture.base);
        assert_eq!(fs::read_to_string(&local).expect("读取本地新版"), local_edit);
        assert!(fixture.store.conflicts(&fixture.source).expect("读取冲突").is_empty());
        let operations = Outbox::open(&fixture.store)
            .expect("打开移动队列")
            .operations(&fixture.source)
            .expect("读取已确认的移动");
        assert!(
            operations.iter().any(|row| {
                row.id == operation.id && matches!(row.phase, Phase::Confirmed { .. })
            })
        );

        fixture.store.save_mapping(&fixture.source, &original_mapping).expect("恢复原审批映射");
        assert_eq!(
            fixture.advance(&operation, &destination).expect("先恢复已确认的移动"),
            ConfirmedWriteOutcome::Advanced
        );
        assert_eq!(fixture.current().relative_path, local_path);
        assert_eq!(fixture.pull(&newer), ItemState::Conflict);
        assert_eq!(fixture.current().note_id, fixture.base.note_id);
        assert_eq!(fs::read_to_string(local).expect("比较新版后仍可读取本地编辑"), local_edit);
    }
}

#[test]
fn pull_still_reports_the_missing_origin_of_an_unacknowledged_move() {
    let fixture = Fixture::new();
    fixture.prepare_move();
    let mut unrelated = Remote::new(1, "不相关笔记", "<p>其他正文</p>");
    unrelated.0.listing.object_id = "other".into();
    unrelated.0.listing.notebook_id = "unmapped".into();
    assert_eq!(fixture.pull(&unrelated), ItemState::MissingRemote);
}

#[test]
fn pull_and_retry_keep_an_uploaded_ordinary_file_waiting_for_its_attachment_binding() {
    let fixture = Fixture::new();
    let (operation, remote, mut expected) = fixture.submit_ordinary_file();
    let before = Remote::new(1, "原标题", "<p>原内容</p>");
    assert_eq!(fixture.pull(&before), ItemState::LocalOnly);
    assert_eq!(fixture.pull(&remote), ItemState::Deferred);

    let queue = Outbox::open(&fixture.store).expect("打开待确认队列");
    let revision = remote.revision();
    queue
        .submission_response(&fixture.source, operation.id, revision.clone())
        .expect("保存可信回执");
    let report = PullJob {
        workspace: &fixture.workspace,
        catalog: &fixture.catalog,
        store: &fixture.store,
        source: &fixture.source,
        reader: &remote,
        control: &PullControl::default(),
    }
    .retry(&revision.object_id, |_| {})
    .expect("重试当前对象");
    assert_eq!(report.items[0].state, ItemState::Deferred);
    assert_eq!(report.items[0].note_id, Some(fixture.base.note_id));

    queue.recover_interrupted(&fixture.source).expect("恢复中断的回读");
    assert_eq!(fixture.pull(&remote), ItemState::Deferred);
    let digest = operation.change.revision.attachments[0].digest.clone();
    expected.attachments.push(UploadedAttachment {
        file_id: ATTACHMENT_ID.into(),
        reference: String::new(),
        digest,
    });
    let mut observation = observe(&revision, expected);
    observation.attachment_names.insert(ATTACHMENT_ID.into(), ORDINARY_FILE_NAME.into());
    let record =
        queue.confirm(&fixture.source, operation.id, observation).expect("验证普通附件回执");
    assert!(matches!(record.phase, Phase::Confirmed { .. }));
    assert_eq!(fixture.pull(&remote), ItemState::Deferred);
    assert_eq!(fixture.current(), fixture.base);
    assert!(fixture.store.conflicts(&fixture.source).expect("检查冲突").is_empty());
    assert!(fs::read_to_string(fixture.path()).expect("读取原正文").contains(ORDINARY_FILE_NAME));
    assert_eq!(
        fixture.advance(&operation, &remote).expect("恢复普通附件对应的基线"),
        ConfirmedWriteOutcome::Advanced,
    );
    assert_eq!(fixture.current().local_attachment_aliases[0].remote_file_id, ATTACHMENT_ID);
}

#[test]
fn a_different_attachment_manifest_remains_a_conflict_during_an_ordinary_file_upload() {
    for (name, reference) in [(ORDINARY_FILE_NAME, "另一图片引用"), ("其他同字节文件.pdf", "")]
    {
        let fixture = Fixture::new();
        let (_, expected, _) = fixture.submit_ordinary_file();
        let unrelated =
            Remote::new(2, &expected.0.listing.title, &expected.0.html).with_file(name, reference);
        assert_eq!(fixture.pull(&unrelated), ItemState::Conflict, "{name} · {reference}");
        assert_eq!(fixture.current(), fixture.base);
    }
}

#[test]
fn an_ordinary_file_receipt_does_not_reserve_a_later_remote_revision() {
    let fixture = Fixture::new();
    let (operation, acknowledged, _) = fixture.submit_ordinary_file();
    let revision = RemoteRevision {
        notebook_id: acknowledged.0.listing.notebook_id.clone(),
        object_id: acknowledged.0.listing.object_id.clone(),
        version: acknowledged.0.listing.version.clone(),
    };
    Outbox::open(&fixture.store)
        .expect("打开待确认队列")
        .submission_response(&fixture.source, operation.id, revision)
        .expect("收到旧版本回执");
    let newer = Remote::new(3, &acknowledged.0.listing.title, &acknowledged.0.html)
        .with_file(ORDINARY_FILE_NAME, "");
    assert_eq!(fixture.pull(&newer), ItemState::Conflict);
    assert_eq!(fixture.current(), fixture.base);
}

#[test]
fn repeated_ordinary_attachment_rows_do_not_match_an_unconfirmed_edit() {
    let fixture = Fixture::new();
    let (_, mut remote, _) = fixture.submit_ordinary_file();
    remote.0.attachments.push(remote.0.attachments[0].clone());
    let attachment = remote.0.metadata["attachment"][0].clone();
    remote.0.metadata["attachment"].as_array_mut().expect("远端清单是数组").push(attachment);
    assert_eq!(fixture.pull(&remote), ItemState::Conflict);
}

#[test]
fn unknown_move_response_does_not_hide_changed_content_at_the_destination() {
    let fixture = Fixture::new();
    let (_, mut destination, _, path) = fixture.prepare_move();
    destination.0.html = "<p>同名但已被修改的远端正文</p>".into();
    destination.0.metadata["content"] = json!(destination.0.html);
    let local = fixture.workspace.root().join(&path);
    let original = fs::read(&local).expect("读取刚移到目的位置的笔记");

    assert_eq!(fixture.pull(&destination), ItemState::Conflict);
    assert_eq!(fixture.current(), fixture.base);
    assert_eq!(fs::read(local).expect("本地原保存仍在批准路径"), original);
}

#[test]
fn same_version_move_is_checkpointed_when_the_new_notebook_and_content_match() {
    let fixture = Fixture::new();
    let (operation, mut destination, expected, path) = fixture.prepare_move();
    destination.0.listing.version.clone_from(&fixture.base.version);
    destination.0.metadata["ver"] = json!(fixture.base.version);
    fixture.confirm_move(&operation, &destination, expected);

    assert_eq!(fixture.pull(&destination), ItemState::Deferred);
    assert_eq!(
        fixture.advance(&operation, &destination).expect("同版本移动改变了归属"),
        ConfirmedWriteOutcome::Advanced
    );
    let binding = fixture.current();
    assert_eq!(binding.version, fixture.base.version);
    assert_eq!(binding.notebook_id, DESTINATION);
    assert_eq!(binding.relative_path, path);
}

#[test]
fn confirmed_move_cannot_checkpoint_after_its_approved_origin_mapping_changes() {
    let fixture = Fixture::new();
    let (operation, destination, expected, _) = fixture.prepare_move();
    fixture.confirm_move(&operation, &destination, expected);
    fixture
        .store
        .save_mapping(
            &fixture.source,
            &Mapping {
                notebook_id: fixture.base.notebook_id.clone(),
                directory: "另一个来源目录".into(),
            },
        )
        .expect("改动批准时的来源映射");

    assert!(matches!(
        fixture.advance(&operation, &destination),
        Err(ConfirmedWriteError::BindingChanged)
    ));
    assert_eq!(fixture.current(), fixture.base);
}

#[test]
fn move_keeps_archived_attachments_openable_from_the_new_parent() {
    let html = format!("<p>正文<img ref='{ATTACHMENT_REFERENCE}' alt='归档图片'></p>");
    let fixture = Fixture::from_remote(Remote::new(1, "原标题", &html).with_attachment());
    assert_eq!(fixture.base.resources.len(), 1);
    let (operation, remote, expected, path) = fixture.prepare_move();
    let local_path = fixture.workspace.root().join(&path);
    let original_bytes = fs::read(&local_path).expect("已移动的本地正文");
    let verified_detail = remote.detail(&remote.0.listing).expect("初次远端回读取得原始详情");
    let mut verified_attachment = Vec::new();
    remote
        .download(&verified_detail, &verified_detail.attachments[0], &mut verified_attachment)
        .expect("第一次回读核验远端附件字节");
    assert_eq!(
        expected.attachments[0].digest,
        blake3::hash(&verified_attachment).to_hex().as_str()
    );
    fixture.confirm_move(&operation, &remote, expected);
    let mut unexpected_reference = verified_detail.clone();
    unexpected_reference.attachments[0].reference = "另一个引用".into();
    assert!(matches!(
        fixture.advance_with_reader(
            &fixture.store,
            &operation,
            &unexpected_reference,
            &ExpiredRevision
        ),
        Err(ConfirmedWriteError::ReadBackMismatch)
    ));
    assert_eq!(fixture.current(), fixture.base);

    assert_eq!(
        fixture
            .advance_with_reader(&fixture.store, &operation, &verified_detail, &ExpiredRevision)
            .expect("从已核实的本地附件恢复移动检查点"),
        ConfirmedWriteOutcome::Advanced
    );
    let binding = fixture.current();
    assert_eq!(binding.resources, fixture.base.resources);
    let stored_markdown = String::from_utf8(
        fixture.store.object(&binding.markdown).expect("读取新位置对应的 Markdown"),
    )
    .expect("投影为 UTF-8");
    assert_ne!(binding.markdown, fixture.base.markdown);
    assert!(stored_markdown.contains("../../Note%20Station"));
    let moved_markdown = fs::read_to_string(&local_path).expect("读取移动后的本地正文");
    assert_eq!(moved_markdown, stored_markdown);
    assert_ne!(moved_markdown.as_bytes(), original_bytes);
    assert_eq!(binding.expected_local_markdown(), binding.markdown);
    let reference = notora_core::extract_markdown_path_references(&path, &moved_markdown)
        .into_iter()
        .next()
        .expect("新目录仍能定位原件");
    assert_eq!(reference.target_relative_path, binding.resources[0].relative_path);
    assert_eq!(fixture.pull(&remote), ItemState::Unchanged);
}

#[test]
fn detaching_a_note_moved_outside_its_mapping_keeps_the_archived_image_openable() {
    use notora_core::{NoteCommand, execute_note_command, note_command::MoveNoteRequest};
    use notora_sync::engine::{
        DetachError, DetachOutcome, Error, confirm_detach, confirm_detach_with_control,
        recover_published, restore_cached_attachment,
    };
    use notora_sync::writeback_lifecycle::{
        Decision, LifecyclePolicy, LifecycleRequest, RemoteEvidence, plan,
    };

    let html = format!("<p>正文<img ref='{ATTACHMENT_REFERENCE}' alt='归档图片'></p>");
    let fixture = Fixture::from_remote(Remote::new(1, "原标题", &html).with_attachment());
    let local_folder = "本地/归档";
    fs::create_dir_all(fixture.workspace.root().join(local_folder)).expect("创建映射之外的目录");
    let original = fs::read_to_string(fixture.path()).expect("读取移动前的图片相对路径");
    let moved = execute_note_command(
        &fixture.workspace,
        &fixture.catalog,
        NoteCommand::Move(MoveNoteRequest {
            note_id: fixture.base.note_id,
            target_directory: local_folder.into(),
        }),
    )
    .expect("从本地移动笔记");
    let local_path = fixture.workspace.root().join(&moved.note.relative_path);
    let later_save = format!("{original}\n移出后继续编辑\n");
    fs::write(&local_path, &later_save).expect("保存移出映射后的补充内容");
    let policy = LifecyclePolicy::default();
    let request = || LifecycleRequest {
        store: &fixture.store,
        catalog: &fixture.catalog,
        source: &fixture.source,
        baseline: &fixture.base,
        policy: &policy,
        remote: RemoteEvidence::NotListed,
    };
    let Decision::Detach(expected) = plan(request()).expect("预览解除绑定") else {
        panic!("移出映射需单独确认解除")
    };
    let control = PullControl::default();
    control.protect([fixture.base.note_id]);
    assert!(matches!(
        confirm_detach_with_control(request(), &expected, &control),
        Err(DetachError::EditorProtected)
    ));
    assert_eq!(fixture.current(), fixture.base);
    assert_eq!(fs::read_to_string(&local_path).expect("编辑保护期间保留保存内容"), later_save);

    let database = rusqlite::Connection::open(
        fixture.workspace.metadata_directory().join("sync/state.sqlite3"),
    )
    .expect("打开测试事务数据库");
    database
        .execute_batch(
            "CREATE TRIGGER interrupt_detach_link_repair BEFORE DELETE ON detach_link_repairs
        BEGIN SELECT RAISE(ABORT, 'interrupted detachment checkpoint'); END;",
        )
        .expect("模拟正文交换之后、解除事务提交之前失败");
    assert!(confirm_detach(request(), &expected).is_err());
    assert_eq!(fixture.current(), fixture.base);
    assert_ne!(fs::read_to_string(&local_path).expect("本机正文已安全发布"), later_save);
    database.execute_batch("DROP TRIGGER interrupt_detach_link_repair").expect("解除故障注入");
    drop(database);
    assert_eq!(
        recover_published(&fixture.workspace, &fixture.catalog)
            .expect("重开时确认已发布的本地改写"),
        1
    );
    assert_eq!(fixture.current(), fixture.base);
    assert_eq!(
        confirm_detach(request(), &expected).expect("离线解除绑定"),
        DetachOutcome::Detached
    );
    assert!(fixture.store.baselines(&fixture.source).expect("读取活动绑定").is_empty());
    let body = fs::read_to_string(local_path).expect("解除后本地正文仍可打开");
    assert!(body.contains("移出后继续编辑"));
    let references =
        notora_core::extract_markdown_path_references(&moved.note.relative_path, &body);
    let [image] = references.as_slice() else { panic!("保留图片引用") };
    assert_eq!(image.target_relative_path, fixture.base.resources[0].relative_path);
    let image_path = fixture.workspace.root().join(&image.target_relative_path);
    fs::remove_file(&image_path).expect("解除绑定后删除可见的原图副本");
    let reopened = Store::open(&fixture.workspace).expect("离线重开工作区同步库");
    restore_cached_attachment(&reopened, &fixture.source, &image.target_relative_path)
        .expect("按解除绑定记录从本机归档恢复原图");
    assert_eq!(fs::read(&image_path).expect("链接仍定位到原件"), ATTACHMENT_BYTES);
    assert!(
        Outbox::open(&fixture.store)
            .expect("打开队列")
            .operations(&fixture.source)
            .expect("读取待发送操作")
            .is_empty()
    );
    let other_source = reopened
        .select_source("https://nas.example", "another-fixture-account")
        .expect("使用独立的合成来源校验归属");
    fs::remove_file(&image_path).expect("清除首次验证恢复的副本");
    assert!(matches!(
        restore_cached_attachment(&reopened, &other_source, &image.target_relative_path),
        Err(Error::AttachmentOutsideSource)
    ));
    assert!(!image_path.exists());
}

#[test]
fn move_rebases_an_archived_merge_attachment_absent_from_the_remote_manifest() {
    use notora_sync::engine::{ConflictResolution, ConflictResolutionJob};
    use notora_sync::writeback_review::{ReviewState, preview};

    let html = format!("<p>旧版正文<img ref='{ATTACHMENT_REFERENCE}'></p>");
    let mut fixture = Fixture::from_remote(Remote::new(1, "原标题", &html).with_attachment());
    let archived = fixture.base.resources[0].clone();
    let original = fs::read_to_string(fixture.path()).expect("读取最早的图片引用");
    fs::write(fixture.path(), "本机并发保存\n").expect("修改本机正文");
    let replacement = Remote::new(2, "原标题", "<p>NAS 移除了旧图</p>");
    assert_eq!(fixture.pull(&replacement), ItemState::Conflict);
    let conflict = fixture
        .store
        .conflict_snapshot(&fixture.source, "note")
        .expect("读取冲突")
        .expect("已有并发冲突");
    let merged = format!("选择保留旧图\n\n{original}");
    let draft = fixture
        .store
        .save_merge_draft(&fixture.source, &conflict.version, None, &merged)
        .expect("保存含归档原件的合并稿");
    let control = PullControl::default();
    ConflictResolutionJob {
        workspace: &fixture.workspace,
        catalog: &fixture.catalog,
        store: &fixture.store,
        source: &fixture.source,
        reader: &replacement,
        control: &control,
    }
    .resolve(&conflict.version, ConflictResolution::UseMergeDraft(draft.revision))
    .expect("应用合并稿并记录归档附件归属");
    fixture.base = fixture.current();
    assert!(fixture.base.resources.is_empty());

    let (operation, remote, expected, path) = fixture.prepare_move();
    assert!(expected.attachments.is_empty());
    fixture.confirm_move(&operation, &remote, expected);
    let moved = fixture.workspace.root().join(&path);
    let saved = format!("{merged}\n等待读回时再次保存\n");
    fs::write(&moved, &saved).expect("追加本地正文");
    assert_eq!(fixture.pull_protected(&remote), ItemState::Deferred);
    assert_eq!(fs::read_to_string(&moved).expect("暂缓期间保存内容保留"), saved);
    let reopened = Store::open(&fixture.workspace).expect("重开已保存发布意图的同步库");
    assert_eq!(
        fixture
            .advance_with_reader(&reopened, &operation, &remote.0, &remote)
            .expect("在目标笔记本恢复移动回读"),
        ConfirmedWriteOutcome::Advanced
    );
    let published = fs::read_to_string(&moved).expect("读取新目录中的本地保存");
    assert!(published.contains("等待读回时再次保存"));
    let links = notora_core::extract_markdown_path_references(&path, &published);
    let [link] = links.as_slice() else { panic!("移动后保留一处图片") };
    assert_eq!(link.target_relative_path, archived.relative_path);
    assert_eq!(
        fs::read(fixture.workspace.root().join(&link.target_relative_path)).expect("原件仍可打开"),
        ATTACHMENT_BYTES
    );
    assert_eq!(fixture.current().note_id, fixture.base.note_id);
    assert_eq!(fixture.current().notebook_id, DESTINATION);
    assert!(fixture.current().resources.is_empty());
    assert_eq!(fixture.pull(&remote), ItemState::LocalOnly);

    let review = preview(&fixture.store, &fixture.catalog, &fixture.source, DESTINATION)
        .expect("在目标映射预览合并稿写回");
    let ReviewState::Changed(change) = &review.entries()[0].state else {
        panic!("搬到新目录后仍可审批归档图片")
    };
    assert_eq!(change.attachments[0].relative_path, archived.relative_path);
}

#[test]
fn move_preserves_the_markdown_link_to_a_confirmed_ordinary_attachment() {
    let fixture = confirmed_ordinary_attachment_fixture();
    let local_file = fixture.base.local_attachment_aliases[0].local_path.clone();

    let (operation, remote, expected, path) = fixture.prepare_move();
    fixture.confirm_move(&operation, &remote, expected);
    fixture.advance(&operation, &remote).expect("推进普通附件的移动基线");
    let markdown =
        fs::read_to_string(fixture.workspace.root().join(&path)).expect("读取移动后正文");
    let references = notora_core::extract_markdown_path_references(&path, &markdown);
    assert_eq!(references[0].target_relative_path, local_file);
    assert!(markdown.starts_with("原内容\n\n[资料]("));
    assert_eq!(fixture.pull(&remote), ItemState::Unchanged);
}

#[test]
fn confirmed_move_keeps_an_entity_encoded_attachment_link_openable() {
    let fixture = confirmed_ordinary_attachment_named(
        "R&D(终稿).pdf",
        r#"R&amp;D\(终稿\).pdf?download=1&amp;from=本地#页 "原始链接标题""#,
    );
    let original = fixture.base.local_attachment_aliases[0].local_path.clone();
    let (operation, remote, expected, path) = fixture.prepare_move();
    fixture.confirm_move(&operation, &remote, expected);
    assert_eq!(
        fixture.advance(&operation, &remote).expect("完成移动确认"),
        ConfirmedWriteOutcome::Advanced
    );
    let markdown =
        fs::read_to_string(fixture.workspace.root().join(&path)).expect("读取新目录的 Markdown");
    assert!(markdown.contains("?download=1&amp;from=本地#页 \"原始链接标题\""));
    let destinations = notora_core::extract_markdown_path_references(&path, &markdown);
    assert_eq!(destinations[0].target_relative_path, original);
    assert_eq!(
        fs::read(fixture.workspace.root().join(original)).expect("移动后仍可打开同一个原件"),
        ATTACHMENT_BYTES
    );
    assert_eq!(fixture.pull(&remote), ItemState::Unchanged);
}

#[test]
fn moving_an_ordinary_attachment_keeps_unconfirmed_replacement_bytes_local() {
    let fixture = confirmed_ordinary_attachment_fixture();
    let attachment = &fixture.base.local_attachment_aliases[0].local_path;
    let local_file = fixture.workspace.root().join(attachment);
    let (operation, remote, expected, path) = fixture.prepare_move();
    fixture.confirm_move(&operation, &remote, expected);
    let unconfirmed = b"replaced ordinary attachment";
    fs::write(&local_file, unconfirmed).expect("在移动确认前重存同名附件");
    assert_eq!(fixture.pull_protected(&remote), ItemState::Deferred);
    assert_eq!(fixture.current(), fixture.base);

    let reopened = Store::open(&fixture.workspace).expect("重新打开已暂存的发布");
    fixture
        .advance_with_reader(&reopened, &operation, &remote.0, &remote)
        .expect("恢复移动并保留本地附件变更");
    assert_eq!(fs::read(local_file).expect("读取替换后的附件"), unconfirmed);
    let markdown =
        fs::read_to_string(fixture.workspace.root().join(&path)).expect("读取新目录的本地链接");
    let references = notora_core::extract_markdown_path_references(&path, &markdown);
    assert_eq!(references[0].target_relative_path, *attachment);
    assert!(markdown.starts_with("原内容\n\n[资料]("));
    assert_eq!(fixture.pull(&remote), ItemState::LocalOnly);
}

fn confirmed_ordinary_attachment_fixture() -> Fixture {
    confirmed_ordinary_attachment_named(ORDINARY_FILE_NAME, ORDINARY_FILE_NAME)
}

fn confirmed_ordinary_attachment_named(name: &str, link_markup: &str) -> Fixture {
    let mut fixture = Fixture::new();
    let (upload, ordinary, mut expected) = fixture.submit_ordinary_file_named(name, link_markup);
    let revision = RemoteRevision {
        notebook_id: "book".into(),
        object_id: "note".into(),
        version: "2".into(),
    };
    let queue = Outbox::open(&fixture.store).expect("打开已批准的上传队列");
    queue.submission_response(&fixture.source, upload.id, revision.clone()).expect("记录编辑回执");
    expected.attachments.push(UploadedAttachment {
        file_id: ATTACHMENT_ID.into(),
        reference: String::new(),
        digest: blake3::hash(ATTACHMENT_BYTES).to_hex().to_string(),
    });
    let mut evidence = observe(&revision, expected);
    evidence.attachment_names.insert(ATTACHMENT_ID.into(), name.into());
    queue.confirm(&fixture.source, upload.id, evidence).expect("回读普通附件");
    fixture.advance(&upload, &ordinary).expect("保存普通附件的本地链接基线");
    fixture.base = fixture.current();
    fixture
}

#[test]
fn confirmed_move_rebases_unchanged_attachment_links_in_a_later_saved_body() {
    let fixture = confirmed_ordinary_attachment_fixture();
    let attachment = &fixture.base.local_attachment_aliases[0].local_path;
    let (operation, remote, expected, path) = fixture.prepare_move();
    fixture.confirm_move(&operation, &remote, expected);
    let local_path = fixture.workspace.root().join(&path);
    let original = fs::read_to_string(&local_path).expect("读取移动后的原正文");
    let saved = format!("# 后续保存\n\n{original}\n补充段落。\n");
    fs::write(&local_path, &saved).expect("添写新段落，保留原附件链接");

    assert_eq!(fixture.pull_protected(&remote), ItemState::Deferred);
    assert_eq!(fs::read_to_string(&local_path).expect("暂缓时保留后续保存"), saved);
    let reopened = Store::open(&fixture.workspace).expect("重开后续保存的发布意图");
    fixture
        .advance_with_reader(&reopened, &operation, &remote.0, &remote)
        .expect("恢复并应用已核对的附件路径");
    let published = fs::read_to_string(&local_path).expect("读取移动后正文");
    let references = notora_core::extract_markdown_path_references(&path, &published);
    assert_eq!(references[0].target_relative_path, *attachment);
    assert!(published.starts_with("# 后续保存\n\n原内容\n\n[资料]("));
    assert!(published.ends_with("\n补充段落。\n"));
    assert_eq!(fixture.pull(&remote), ItemState::LocalOnly);
}

#[test]
fn a_later_save_can_keep_a_relative_link_to_a_different_file_in_the_new_directory() {
    let fixture = confirmed_ordinary_attachment_fixture();
    let (operation, remote, expected, path) = fixture.prepare_move();
    fixture.confirm_move(&operation, &remote, expected);
    let local_path = fixture.workspace.root().join(&path);
    let original = fs::read_to_string(&local_path).expect("读取原相对链接");
    let saved = format!("{original}\n请查看新目录中的同名报告。\n");
    let local_target =
        notora_core::extract_markdown_path_references(&path, &saved).remove(0).target_relative_path;
    assert_ne!(local_target, fixture.base.local_attachment_aliases[0].local_path);
    fs::write(fixture.workspace.root().join(local_target), b"different local report")
        .expect("创建新目录中已能打开的同名文件");
    fs::write(&local_path, &saved).expect("保存明确引用同名报告的正文");

    fixture.advance(&operation, &remote).expect("完成远端移动确认");
    assert_eq!(fs::read_to_string(local_path).expect("现有的本机文件引用保留"), saved);
}

#[test]
fn moving_a_note_with_an_attachment_keeps_a_newer_local_save() {
    let html = format!("<p>正文<img ref='{ATTACHMENT_REFERENCE}' alt='归档图片'></p>");
    let fixture = Fixture::from_remote(Remote::new(1, "原标题", &html).with_attachment());
    let (operation, remote, expected, path) = fixture.prepare_move();
    fixture.confirm_move(&operation, &remote, expected);
    let local_path = fixture.workspace.root().join(path);
    let newer = "移动后重新编辑并替换了图片段落\n";
    fs::write(&local_path, newer).expect("保存后续正文");

    fixture.advance(&operation, &remote).expect("推进移动基线并保留后续保存");
    assert_eq!(fixture.current().notebook_id, DESTINATION);
    assert_eq!(fs::read_to_string(local_path).expect("读取保存的版本"), newer);
    assert_eq!(fixture.pull(&remote), ItemState::LocalOnly);
}

#[test]
fn confirms_once_and_keeps_the_saved_markdown_spelling_as_local_baseline() {
    let fixture = Fixture::new();
    let local = "可编辑的 __局部加粗__\n";
    fs::write(fixture.path(), local).expect("保存非规范 Markdown 拼写");
    let operation = fixture.prepare(ChangeKind::Edit, "原标题", local);
    let remote = fixture.confirm(&operation, 2);

    assert_eq!(
        fixture.advance(&operation, &remote).expect("推进共同基线"),
        ConfirmedWriteOutcome::Advanced
    );
    assert_eq!(
        fixture.advance(&operation, &remote).expect("重复应用"),
        ConfirmedWriteOutcome::AlreadyApplied
    );
    let baseline = fixture.current();
    assert_eq!(baseline.version, "2");
    assert_eq!(baseline.note_id, fixture.base.note_id);
    assert_eq!(baseline.relative_path, fixture.base.relative_path);
    assert_eq!(
        baseline.local_markdown.as_deref(),
        Some(operation.change.revision.markdown_digest.as_str())
    );
    assert_ne!(baseline.markdown, operation.change.revision.markdown_digest);
    assert_eq!(fixture.pull(&remote), ItemState::Unchanged);
    assert_eq!(fs::read_to_string(fixture.path()).expect("读取原本地正文"), local);
}

#[test]
fn later_editor_save_remains_local_when_the_earlier_write_is_confirmed() {
    let fixture = Fixture::new();
    let operation = fixture.prepare(ChangeKind::Edit, "原标题", "已经提交\n");
    let remote = fixture.confirm(&operation, 2);
    let later = "发送期间的新编辑\n";
    fs::write(fixture.path(), later).expect("模拟发送时用户继续保存");

    assert_eq!(
        fixture.advance(&operation, &remote).expect("推进远端基线"),
        ConfirmedWriteOutcome::Advanced
    );
    assert_eq!(fixture.pull(&remote), ItemState::LocalOnly);
    assert_eq!(fs::read_to_string(fixture.path()).expect("读取较新的本地文件"), later);

    let third = Remote::new(3, "原标题", "<p>其它客户端修改</p>");
    assert_eq!(fixture.pull(&third), ItemState::Conflict);
    assert_eq!(fs::read_to_string(fixture.path()).expect("冲突仍保留后续本地保存"), later);
}

#[test]
fn rename_does_not_claim_a_body_that_was_never_sent() {
    let fixture = Fixture::new();
    let body = "改名之前还有正文编辑\n";
    fs::write(fixture.path(), body).expect("保存仍未发送的正文");
    let operation = fixture.prepare(ChangeKind::Rename, "修改标题", body);
    let remote = fixture.confirm(&operation, 2);

    fixture.advance(&operation, &remote).expect("推进改名基线");
    let baseline = fixture.current();
    assert_eq!(baseline.title, "修改标题");
    assert_eq!(baseline.markdown, fixture.base.markdown);
    assert_eq!(baseline.local_markdown, fixture.base.local_markdown);
    assert_eq!(fs::read_to_string(fixture.path()).expect("读取同一个笔记文件"), body);
    assert_eq!(fixture.pull(&remote), ItemState::LocalOnly);
}

#[test]
fn cannot_advance_an_unconfirmed_or_mismatched_read_back() {
    let fixture = Fixture::new();
    let operation = fixture.prepare(ChangeKind::Edit, "原标题", "编辑\n");
    let foreign = Remote::new(2, "原标题", "<p>外来正文</p>");

    assert!(matches!(fixture.advance(&operation, &foreign), Err(ConfirmedWriteError::Unconfirmed)));
    let remote = fixture.confirm(&operation, 2);
    assert!(matches!(
        fixture.advance(&operation, &foreign),
        Err(ConfirmedWriteError::ReadBackMismatch)
    ));
    let mut mismatched_metadata = remote.0;
    mismatched_metadata.metadata["ver"] = json!(3);
    assert!(matches!(
        fixture.advance(&operation, &Remote(mismatched_metadata)),
        Err(ConfirmedWriteError::ReadBackMismatch)
    ));
    assert_eq!(fixture.current(), fixture.base);
}

#[test]
fn does_not_overwrite_a_newer_binding_or_advance_an_inactive_source() {
    let fixture = Fixture::new();
    let operation = fixture.prepare(ChangeKind::Edit, "原标题", "编辑\n");
    let remote = fixture.confirm(&operation, 2);
    let newer = Remote::new(3, "原标题", "<p>当前远端已经推进</p>");
    assert_eq!(fixture.pull(&newer), ItemState::Applied);
    assert!(matches!(
        fixture.advance(&operation, &remote),
        Err(ConfirmedWriteError::BindingChanged)
    ));

    fixture.store.disconnect(&fixture.source).expect("断开工作区当前来源");
    assert!(matches!(fixture.advance(&operation, &remote), Err(ConfirmedWriteError::Store(_))));
    assert_eq!(fixture.current().version, "3");
}

#[test]
fn confirmed_create_binds_the_existing_path_and_preserves_later_edits() {
    let fixture = Fixture::new();
    let relative = PathBuf::from("已同步/新笔记.md");
    let (operation, remote) = fixture.confirm_created_note(&relative);
    let later = "上传等待期间继续编辑\n";
    fs::write(fixture.workspace.root().join(&relative), later).expect("模拟后续用户保存");

    assert_eq!(
        fixture.advance(&operation, &remote).expect("绑定已确认的新笔记"),
        ConfirmedWriteOutcome::Advanced
    );
    assert_eq!(
        fixture.advance(&operation, &remote).expect("重复确认不会新建"),
        ConfirmedWriteOutcome::AlreadyApplied
    );
    let created = fixture
        .store
        .baselines(&fixture.source)
        .expect("读取同步绑定")
        .into_iter()
        .find(|binding| binding.object_id == "created")
        .expect("新笔记已绑定");
    assert_eq!(created.note_id, operation.note_id);
    assert_eq!(created.relative_path, relative);
    assert_eq!(
        created.local_markdown.as_deref(),
        Some(operation.change.revision.markdown_digest.as_str())
    );
    assert_eq!(fixture.pull(&remote), ItemState::LocalOnly);
    assert_eq!(fixture.catalog.active_notes().expect("读取索引").len(), 2);
    assert_eq!(
        fs::read_to_string(fixture.workspace.root().join(relative)).expect("读取本地文件"),
        later
    );
}

#[test]
fn confirmed_create_refuses_a_local_note_outside_the_current_mapping() {
    let fixture = Fixture::new();
    let (operation, remote) = fixture.confirm_created_note(std::path::Path::new("映射之外.md"));

    assert!(matches!(
        fixture.advance(&operation, &remote),
        Err(ConfirmedWriteError::BindingChanged)
    ));
    assert_eq!(fixture.store.baselines(&fixture.source).expect("同步绑定保持原样"), [fixture.base]);
}

#[test]
fn pending_move_takes_precedence_over_historical_receipts_until_a_conflict_exists() {
    for kind in [ChangeKind::Create, ChangeKind::Edit] {
        let fixture = Fixture::new();
        let (mut previous, destination, mut content, path) = fixture.prepare_move();
        previous.id = uuid::Uuid::new_v4();
        previous.change.kind = kind;
        previous.move_approval = None;
        let mut remote = destination.revision();
        if kind == ChangeKind::Create {
            previous.note_id = notora_core::NoteId::generate();
            previous.change.base = None;
        } else {
            remote.notebook_id.clone_from(&fixture.base.notebook_id);
            content.notebook_id.clone_from(&remote.notebook_id);
            previous.change.notebook_id.clone_from(&remote.notebook_id);
        }
        previous.phase = Phase::Confirmed { remote, content };
        let db = rusqlite::Connection::open(
            fixture.workspace.metadata_directory().join("sync/state.sqlite3"),
        )
        .expect("打开历史库");
        let record = serde_json::to_string(&previous).expect("编码早期确认记录");
        db.execute(
            "INSERT INTO outbox_operations (operation_id, source_id, note_id, state, record)
             VALUES (?1, ?2, ?3, 'confirmed', ?4)",
            rusqlite::params![
                previous.id.to_string(),
                fixture.source.id.to_string(),
                previous.note_id.to_string(),
                record,
            ],
        )
        .expect("模拟历史操作");
        let saved = "移动后的未同步编辑";
        fs::write(fixture.workspace.root().join(&path), saved).expect("移动后保存");
        assert_eq!(fixture.pull(&destination), ItemState::Deferred);
        let mut newer = Remote::new(3, "原标题", "<p>其他客户端的编辑</p>");
        newer.0.listing.notebook_id = DESTINATION.into();
        newer.0.metadata["parent_id"] = json!(DESTINATION);
        assert_eq!(fixture.pull(&newer), ItemState::Conflict);
        assert_eq!(fixture.pull(&destination), ItemState::Conflict);
        assert_eq!(fixture.current(), fixture.base);
        assert_eq!(
            fs::read_to_string(fixture.workspace.root().join(path)).expect("检查本地正文"),
            saved
        );
    }
}
