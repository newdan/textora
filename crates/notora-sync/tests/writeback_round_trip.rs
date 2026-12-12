use std::cell::RefCell;
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;

use notora_core::{Catalog, NoteId, Workspace};
use notora_sync::engine::{
    Attachment, Baseline, ConfirmedWrite, ConfirmedWriteOutcome, ConflictResolution,
    ConflictResolutionJob, Detail, Disposition, Error, ItemState, Listing, PullControl, Reader,
    advance_confirmed_write, pull,
};
use notora_sync::outbound_projection::prepare_bound_edit;
use notora_sync::outbox::{
    ExpectedReadBack, Observation, Operation, Outbox, RemoteDisposition, RemoteRevision,
    UploadedAttachment,
};
use notora_sync::send_engine::{
    AttachmentCapability, Lookup, SendOutcome, Sender, Transport, WriteCapability,
};
use notora_sync::store::{Mapping, Source, Store};
use notora_sync::writeback_review::{ReviewState, enqueue_selection, preview};
use serde_json::{Map, Value, json};
use uuid::Uuid;

const NOTEBOOK: &str = "meeting-book";
const OBJECT_ID: &str = "meeting-note";
const TITLE: &str = "周会";
const UNTOUCHED: &str = "<p style='color:red'>未编辑的颜色区块</p>";
const LOCAL_IMAGE_NAME: &str = "截图.png";
const IMAGE_BYTES: &[u8] = b"opaque mock image payload";
const REPLACEMENT_IMAGE_BYTES: &[u8] = b"replacement opaque mock image payload";
const LOCAL_DOCUMENT_NAME: &str = "附件.pdf";
const DOCUMENT_BYTES: &[u8] = b"mock PDF payload";

struct PendingEdit {
    parameters: Map<String, Value>,
    image: Option<Vec<u8>>,
}

struct SimulatedNas {
    source: Source,
    version: u64,
    html: String,
    pending: Option<PendingEdit>,
    images: Vec<(Attachment, Vec<u8>)>,
    edit_during_detail: RefCell<Option<(PathBuf, Vec<u8>)>>,
    writes: usize,
}

impl SimulatedNas {
    fn new(source: &Source, html: impl Into<String>) -> Self {
        Self {
            source: source.clone(),
            version: 1,
            html: html.into(),
            pending: None,
            images: vec![],
            edit_during_detail: RefCell::new(None),
            writes: 0,
        }
    }

    fn reconcile_lost_response(
        &mut self,
        queue: &Outbox<'_>,
        source: &Source,
        operation_id: Uuid,
        expected: ExpectedReadBack,
    ) {
        let sender = Sender::new(queue);
        assert!(sender.send(source, operation_id, expected, self).is_err());
        assert!(matches!(
            sender.reconcile(source, operation_id, self).expect("丢失响应后回读"),
            SendOutcome::Confirmed(_)
        ));
    }

    fn advance(
        &self,
        workspace: &Workspace,
        catalog: &Catalog,
        store: &Store,
        source: &Source,
        operation_id: Uuid,
    ) -> ConfirmedWriteOutcome {
        advance_confirmed_write(&ConfirmedWrite {
            workspace,
            catalog,
            store,
            source,
            operation_id,
            reader: self,
            detail: &self.current_detail(),
        })
        .expect("推进写回基线")
    }

    fn revision(&self) -> RemoteRevision {
        RemoteRevision {
            notebook_id: NOTEBOOK.into(),
            object_id: OBJECT_ID.into(),
            version: self.version.to_string(),
        }
    }

    fn current_detail(&self) -> Detail {
        let attachments = self.images.iter().map(|(file, _)| file.clone()).collect::<Vec<_>>();
        let manifest = attachments
            .iter()
            .map(|item| {
                json!({
                    "file_id": item.file_id, "ref": item.reference, "name": item.name,
                    "size": item.size, "content_type": item.content_type,
                })
            })
            .collect::<Vec<_>>();
        Detail {
            listing: Listing {
                object_id: OBJECT_ID.into(),
                notebook_id: NOTEBOOK.into(),
                version: self.version.to_string(),
                title: TITLE.into(),
                disposition: Disposition::Active,
            },
            html: self.html.clone(),
            metadata: json!({"object_id": OBJECT_ID, "parent_id": NOTEBOOK, "ver": self.version, "title": TITLE, "content": self.html, "attachment": manifest}),
            attachments,
        }
    }
}

impl Reader for SimulatedNas {
    fn list(&self) -> io::Result<Vec<Listing>> {
        Ok(vec![self.current_detail().listing])
    }

    fn detail(&self, _: &Listing) -> io::Result<Detail> {
        if let Some((path, bytes)) = self.edit_during_detail.borrow_mut().take() {
            fs::write(path, bytes)?;
        }
        Ok(self.current_detail())
    }

    fn download(
        &self,
        _: &Detail,
        attachment: &Attachment,
        output: &mut dyn Write,
    ) -> io::Result<()> {
        let (file, contents) = self
            .images
            .iter()
            .find(|(file, _)| file.file_id == attachment.file_id)
            .expect("模拟笔记有此附件");
        assert_eq!(attachment, file);
        output.write_all(contents)
    }
}

impl Transport for SimulatedNas {
    type Failure = io::Error;

    fn source(&self) -> &Source {
        &self.source
    }

    fn capability(&self, _: &Operation) -> WriteCapability {
        WriteCapability::ConditionalUpdate(AttachmentCapability::Atomic)
    }

    fn preflight(&mut self, _: &RemoteRevision) -> io::Result<Option<RemoteRevision>> {
        Ok(Some(self.revision()))
    }

    fn submit(
        &mut self,
        operation: &Operation,
    ) -> io::Result<notora_sync::send_engine::Submission> {
        assert_eq!(operation.change.base.as_ref(), Some(&self.revision()));
        let PendingEdit { parameters, image } = self.pending.take().expect("请求只允许发送一次");
        assert_eq!(parameters["ver"], self.version);
        assert_eq!(parameters["check_conflict"], true);
        self.html = parameters["content"].as_str().expect("请求带有正文").to_owned();
        if let Some(bytes) = image {
            let reference = parameters["attachment"][0]["ref"].as_str().unwrap_or_default();
            let attachment = &operation.change.revision.attachments[0];
            let content_type = if reference.is_empty() { "application/pdf" } else { "image/png" };
            self.images.push((
                Attachment {
                    file_id: format!("nas-assigned-{}", self.images.len()),
                    reference: reference.to_owned(),
                    name: attachment.name.clone(),
                    size: Some(bytes.len() as u64),
                    content_type: Some(content_type.to_owned()),
                    sha256: None,
                    md5: None,
                },
                bytes,
            ));
        }
        self.version += 1;
        self.writes += 1;
        Err(io::Error::new(io::ErrorKind::ConnectionReset, "提交已生效，响应丢失"))
    }

    fn read_back(&mut self, lookup: Lookup<'_>) -> io::Result<Option<Observation>> {
        assert_eq!(lookup, Lookup::Object { notebook_id: NOTEBOOK, object_id: OBJECT_ID });
        Ok(Some(Observation {
            remote: self.revision(),
            content: ExpectedReadBack {
                notebook_id: NOTEBOOK.into(),
                title: TITLE.into(),
                body_digest: blake3::hash(self.html.as_bytes()).to_hex().to_string(),
                attachments: self
                    .images
                    .iter()
                    .map(|(file, bytes)| UploadedAttachment {
                        file_id: file.file_id.clone(),
                        reference: file.reference.clone(),
                        digest: blake3::hash(bytes).to_hex().to_string(),
                    })
                    .collect(),
                disposition: RemoteDisposition::Active,
            },
            located_by_operation: None,
            attachment_names: Default::default(),
        }))
    }
}

#[test]
fn approved_edit_round_trips_after_a_lost_response_without_overwriting_a_later_save() {
    exercise_round_trip(false);
}

#[test]
fn approved_inline_image_round_trips_only_when_both_its_reference_and_bytes_match() {
    exercise_round_trip(true);
}

#[test]
fn merged_archived_image_round_trips_and_accepts_the_next_remote_revision() {
    let directory = tempfile::tempdir().expect("准备隔离工作区");
    let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
    let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
        .expect("打开笔记索引");
    let store = Store::open(&workspace).expect("打开同步库");
    let source = store.select_source("https://nas.example", "writer").expect("设置合成来源");
    store
        .save_mapping(&source, &Mapping { notebook_id: NOTEBOOK.into(), directory: "会议".into() })
        .expect("映射合成笔记本");
    let control = PullControl::default();
    let mut nas = SimulatedNas {
        source: source.clone(),
        version: 1,
        html: "<p>初稿<img ref=\"old-image\"></p>".into(),
        pending: None,
        images: vec![(
            Attachment {
                file_id: "archived-image".into(),
                reference: "old-image".into(),
                name: LOCAL_IMAGE_NAME.into(),
                size: Some(IMAGE_BYTES.len() as u64),
                content_type: Some("image/png".into()),
                sha256: None,
                md5: None,
            },
            IMAGE_BYTES.to_vec(),
        )],
        edit_during_detail: RefCell::new(None),
        writes: 0,
    };
    let pull_note = |nas: &SimulatedNas| {
        pull(&workspace, &catalog, &store, &source, nas, &control, |_| {})
            .expect("拉取模拟 NAS 笔记")
            .items[0]
            .state
            .clone()
    };
    assert_eq!(pull_note(&nas), ItemState::Applied);
    let original = store.baselines(&source).expect("读取初始附件基线").remove(0);
    let note_path = workspace.root().join(&original.relative_path);
    let initial_markdown = fs::read_to_string(&note_path).expect("读出含原图的正文");
    fs::write(&note_path, "我在本机继续写。\n").expect("保存并发本机修改");
    nas.version += 1;
    nas.html = "<p>远端删除旧图</p>".into();
    nas.images.clear();
    assert_eq!(pull_note(&nas), ItemState::Conflict);
    let conflict =
        store.conflict_snapshot(&source, OBJECT_ID).expect("读取两侧修改").expect("已记录冲突");
    let merged = format!("{initial_markdown}\n合并后保留图\n");
    let draft =
        store.save_merge_draft(&source, &conflict.version, None, &merged).expect("保存合并稿");
    ConflictResolutionJob {
        workspace: &workspace,
        catalog: &catalog,
        store: &store,
        source: &source,
        reader: &nas,
        control: &control,
    }
    .resolve(&draft.version, ConflictResolution::UseMergeDraft(draft.revision))
    .expect("应用经程序核验的合并稿");

    let latest = store.baselines(&source).expect("读取写回前的远端基线").remove(0);
    let operation_id = queue_saved_revision(&store, &catalog, &source, latest.note_id);
    let queue = Outbox::open(&store).expect("打开显式审批队列");
    let operation = queue.claim(&source).expect("领取审批").expect("已生成合并稿编辑操作");
    assert_eq!(operation.id, operation_id);
    let prepared = prepare_bound_edit(&store, &latest, &operation)
        .expect("构造真实条件写请求")
        .expect("旧图需要重新提交");
    assert_eq!(prepared.file_digests, [original.resources[0].digest.as_str()]);
    nas.pending = Some(PendingEdit {
        parameters: prepared.request.parameters().clone(),
        image: Some(store.object(prepared.file_digests[0]).expect("加载审批通过的原图字节")),
    });
    nas.reconcile_lost_response(&queue, &source, operation_id, prepared.expected);
    assert_eq!(nas.writes, 1);
    assert_eq!(
        nas.advance(&workspace, &catalog, &store, &source, operation_id),
        ConfirmedWriteOutcome::Advanced
    );
    let confirmed = store.baselines(&source).expect("读取回读后的共同基线").remove(0);
    assert_eq!(confirmed.note_id, original.note_id);
    assert_eq!(confirmed.resources, original.resources);

    nas.version += 1;
    nas.html.push_str("<p>远端后续追加</p>");
    assert_eq!(pull_note(&nas), ItemState::Applied);
    let updated = fs::read_to_string(&note_path).expect("读取更新后的同一笔记");
    assert!(updated.contains("远端后续追加"));
    assert!(updated.contains("合并后保留图"));
    assert_eq!(nas.images[0].1, IMAGE_BYTES);
    assert_eq!(nas.writes, 1);
}

#[test]
fn remote_body_changes_keep_the_confirmed_ordinary_link_and_reuse_the_file() {
    let fixture = OrdinaryAttachmentPull::confirmed_save();
    let mut nas = fixture.nas;
    nas.version += 1;
    nas.html = "<p>会议资料 附件</p><p>远端修改</p>".into();
    let control = PullControl::default();
    let run = |nas: &SimulatedNas| {
        pull(
            &fixture.workspace,
            &fixture.catalog,
            &fixture.store,
            &fixture.source,
            nas,
            &control,
            |_| {},
        )
        .expect("拉取远端版本")
    };
    assert_eq!(run(&nas).items[0].state, ItemState::Applied);
    let read_base = || fixture.store.baselines(&fixture.source).expect("读取基线").remove(0);
    let pulled = read_base();
    assert_eq!(pulled.local_attachment_aliases, fixture.base.local_attachment_aliases);
    assert_eq!(
        fs::read_to_string(&fixture.path).expect("读取更新后的正文"),
        "会议资料 [附件](附件.pdf)\n\n远端修改\n"
    );
    assert_eq!(run(&nas).items[0].state, ItemState::Unchanged);

    let body = fs::read_to_string(&fixture.path).expect("正文可读取");
    fs::write(&fixture.path, format!("{body}\n本地补充\n")).expect("在拉取后保存正文");
    let review = preview(&fixture.store, &fixture.catalog, &fixture.source, NOTEBOOK)
        .expect("可预览本地正文");
    let ReviewState::Changed(change) = &review.entries()[0].state else {
        panic!("应检测到本地改动")
    };
    assert!(change.attachments.is_empty(), "同一路径的普通附件仍应使用已确认的远端文件");
    fs::write(&fixture.path, body).expect("恢复此前拉取的正文");

    nas.version += 1;
    nas.images[0].1 = vec![b'X'; DOCUMENT_BYTES.len()];
    assert_eq!(run(&nas).items[0].state, ItemState::Applied);
    assert!(read_base().local_attachment_aliases.is_empty());
    assert_eq!(
        fs::read_to_string(&fixture.path).expect("读取远端替换后的正文"),
        "会议资料 附件\n\n远端修改\n"
    );
}

#[test]
fn pull_does_not_guess_plain_link_placement_in_repeated_or_styled_paragraphs() {
    for html in [
        "<p>会议资料 附件</p><p>会议资料 附件</p>",
        "<p>会议资料 <strong>附件</strong></p>",
        "<p>会议资料 <span style='color:purple'>附件</span></p>",
    ] {
        let mut fixture = OrdinaryAttachmentPull::confirmed_save();
        fixture.nas.version += 1;
        fixture.nas.html = html.into();
        assert_eq!(fixture.pull(), ItemState::Applied);
        let pulled = fixture.store.baselines(&fixture.source).expect("读取最新基线").remove(0);
        assert_eq!(pulled.local_attachment_aliases, fixture.base.local_attachment_aliases);
        assert!(pulled.local_markdown.is_none(), "无法唯一证明的位置不应恢复本地链接");
        assert!(!fs::read_to_string(&fixture.path).expect("读取已发布正文").contains("附件.pdf"));
    }
}

#[test]
fn pull_drops_the_ordinary_alias_when_the_file_is_removed_or_its_identity_changes() {
    for replacement in [None, Some(("another-id", "")), Some(("nas-assigned-0", "new-reference"))] {
        let mut fixture = OrdinaryAttachmentPull::confirmed_save();
        fixture.nas.version += 1;
        if let Some((file_id, reference)) = replacement {
            fixture.nas.images[0].0.file_id = file_id.into();
            fixture.nas.images[0].0.reference = reference.into();
        } else {
            fixture.nas.images.clear();
        }
        assert_eq!(fixture.pull(), ItemState::Applied);
        let pulled = fixture.store.baselines(&fixture.source).expect("读取最新基线").remove(0);
        assert!(pulled.local_attachment_aliases.is_empty());
        assert!(pulled.local_markdown.is_none());
    }
}

#[test]
fn a_concurrent_local_save_keeps_its_links_and_the_conflict_has_the_remote_projection() {
    let mut fixture = OrdinaryAttachmentPull::confirmed_save();
    let saved = "会议资料 [附件](附件.pdf)\n\n本地保存\n";
    fs::write(&fixture.path, saved).expect("保存本地改动");
    fixture.nas.version += 1;
    fixture.nas.html = "<p>会议资料 附件</p><p>远端修改</p>".into();
    assert_eq!(fixture.pull(), ItemState::Conflict);
    assert_eq!(fs::read_to_string(&fixture.path).expect("读取保存的正文"), saved);
    let conflict = fixture.store.conflicts(&fixture.source).expect("读取冲突").remove(0);
    assert!(conflict.remote.local_markdown.is_none());
    assert_eq!(
        fixture.store.object(&conflict.remote.markdown).expect("读取远端冲突投影"),
        "会议资料 附件\n\n远端修改\n".as_bytes()
    );
}

struct OrdinaryAttachmentPull {
    _directory: tempfile::TempDir,
    workspace: Workspace,
    catalog: Catalog,
    store: Store,
    source: Source,
    nas: SimulatedNas,
    base: Baseline,
    path: PathBuf,
}

impl OrdinaryAttachmentPull {
    fn pull(&self) -> ItemState {
        pull(
            &self.workspace,
            &self.catalog,
            &self.store,
            &self.source,
            &self.nas,
            &PullControl::default(),
            |_| {},
        )
        .expect("读取模拟远端修改")
        .items
        .pop()
        .expect("有拉取项目")
        .state
    }

    fn confirmed_save() -> Self {
        let directory = tempfile::tempdir().expect("测试工作区可用");
        let workspace = Workspace::open_or_initialize(directory.path()).expect("初始化工作区");
        let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
            .expect("打开目录索引");
        let store = Store::open(&workspace).expect("打开同步存储");
        let source = store.select_source("https://nas.example:5001", "writer").expect("选定来源");
        store
            .save_mapping(
                &source,
                &Mapping { notebook_id: NOTEBOOK.into(), directory: "会议".into() },
            )
            .expect("设置本地映射");
        let mut nas = SimulatedNas::new(&source, "<p>会议资料 附件</p><p>初始正文</p>");
        pull(&workspace, &catalog, &store, &source, &nas, &PullControl::default(), |_| {})
            .expect("首次拉取模拟 NAS");
        let base = store.baselines(&source).expect("读取初始基线").remove(0);
        let path = workspace.root().join(&base.relative_path);
        fs::write(path.with_file_name(LOCAL_DOCUMENT_NAME), DOCUMENT_BYTES).expect("保存附件");
        fs::write(&path, "会议资料 [附件](附件.pdf)\n\n初始正文\n").expect("保存普通附件链接");
        notora_core::scan_workspace(&workspace, &catalog).expect("保存的正文已索引");
        confirm_ordinary_attachment(&workspace, &catalog, &store, &source, &mut nas, &base);
        let base = store.baselines(&source).expect("读取普通附件的已确认基线").remove(0);
        assert_eq!(base.local_attachment_aliases.len(), 1);
        assert!(base.local_attachment_aliases[0].remote_reference.is_empty());
        Self { _directory: directory, workspace, catalog, store, source, nas, base, path }
    }
}

fn confirm_ordinary_attachment(
    workspace: &Workspace,
    catalog: &Catalog,
    store: &Store,
    source: &Source,
    nas: &mut SimulatedNas,
    base: &Baseline,
) {
    let accepted = queue_saved_revision(store, catalog, source, base.note_id);
    let queue = Outbox::open(store).expect("打开发送队列");
    let operation = queue.claim(source).expect("领取正常").expect("已有批准操作");
    assert_eq!(operation.id, accepted);
    let prepared =
        prepare_bound_edit(store, base, &operation).expect("准备附件发送").expect("有附件变更");
    let bytes = store.object(prepared.file_digests[0]).expect("读取附件对象");
    nas.pending =
        Some(PendingEdit { parameters: prepared.request.parameters().clone(), image: Some(bytes) });
    nas.reconcile_lost_response(&queue, source, operation.id, prepared.expected);
    nas.advance(workspace, catalog, store, source, operation.id);
}

fn exercise_round_trip(include_image: bool) {
    let directory = tempfile::tempdir().expect("测试工作区可用");
    let workspace = Workspace::open_or_initialize(directory.path()).expect("初始化工作区");
    let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
        .expect("打开目录索引");
    let store = Store::open(&workspace).expect("打开同步存储");
    let source = store.select_source("https://nas.example:5001", "writer").expect("选定来源");
    store
        .save_mapping(
            &source,
            &Mapping { notebook_id: NOTEBOOK.into(), directory: PathBuf::from("会议") },
        )
        .expect("设置本地映射");
    let mut nas =
        SimulatedNas::new(&source, format!("<p>请 <strong>审核</strong> 旧决议。</p>{UNTOUCHED}"));
    pull(&workspace, &catalog, &store, &source, &nas, &PullControl::default(), |_| {})
        .expect("首次从模拟 NAS 拉取");
    let base = store.baselines(&source).expect("基线可读取").remove(0);
    let path = workspace.root().join(&base.relative_path);
    let mut saved = fs::read_to_string(&path).expect("本地正文存在").replace("旧决议", "新决议");
    if include_image {
        saved = saved.replace("新决议。", &format!("新决议。 ![截图]({LOCAL_IMAGE_NAME})"));
        fs::write(path.with_file_name(LOCAL_IMAGE_NAME), IMAGE_BYTES).expect("保存附件本地原件");
    }
    fs::write(&path, &saved).expect("写入已保存修订");
    notora_core::scan_workspace(&workspace, &catalog).expect("文件变更已索引");

    let accepted_id = queue_saved_revision(&store, &catalog, &source, base.note_id);
    let queue = Outbox::open(&store).expect("打开发送队列");
    let operation = queue.claim(&source).expect("尝试领取").expect("存在所选操作");
    assert_eq!(operation.id, accepted_id);
    let prepared =
        prepare_bound_edit(&store, &base, &operation).expect("构造写回请求").expect("存在正文改动");
    assert_eq!(prepared.request.method(), "set");
    let image =
        prepared.file_digests.first().map(|digest| store.object(digest).expect("原件已入队"));
    assert_eq!(image.as_deref(), include_image.then_some(IMAGE_BYTES));
    nas.pending = Some(PendingEdit { parameters: prepared.request.parameters().clone(), image });
    let sender = Sender::new(&queue);
    assert!(sender.send(&source, operation.id, prepared.expected, &mut nas).is_err());
    assert_eq!(nas.writes, 1);
    assert!(nas.html.contains("<strong>审核</strong> 新决议。"));
    assert!(nas.html.ends_with(UNTOUCHED));

    let later = format!("{saved}\n新的离线补充\n");
    fs::write(&path, &later).expect("编辑器再次保存");
    let reopened = Store::open(&workspace).expect("重启后能重新打开同步存储");
    let queue = Outbox::open(&reopened).expect("恢复发送队列");
    let successor_id = include_image.then(|| {
        notora_core::scan_workspace(&workspace, &catalog).expect("再次保存已索引");
        queue_saved_revision(&reopened, &catalog, &source, base.note_id)
    });
    if include_image {
        let lookup = Lookup::Object { notebook_id: NOTEBOOK, object_id: OBJECT_ID };
        let mut wrong = nas.read_back(lookup).expect("读回").expect("模拟远端有记录");
        wrong.content.attachments[0].reference = "different-reference".to_owned();
        assert!(matches!(
            queue.confirm(&source, operation.id, wrong).expect("核对不同 ref"),
            Operation { phase: notora_sync::outbox::Phase::NeedsReconciliation { .. }, .. }
        ));
    }
    assert!(matches!(
        Sender::new(&queue).reconcile(&source, operation.id, &mut nas).expect("读回远端结果"),
        SendOutcome::Confirmed(_)
    ));
    assert_eq!(nas.writes, 1, "丢失响应后只回读");
    assert!(queue.claim(&source).expect("核对后继是否可领取").is_none());
    let detail = nas.current_detail();
    let checkpoint = ConfirmedWrite {
        workspace: &workspace,
        catalog: &catalog,
        store: &reopened,
        source: &source,
        operation_id: operation.id,
        reader: &nas,
        detail: &detail,
    };
    assert_eq!(
        advance_confirmed_write(&checkpoint).expect("核实回读后推进基线"),
        ConfirmedWriteOutcome::Advanced
    );
    assert_eq!(fs::read_to_string(&path).expect("磁盘版本仍在"), later);
    let confirmed = reopened.baselines(&source).expect("同步基线可读取").remove(0);
    assert_eq!(confirmed.version, "2");
    assert_eq!(confirmed.expected_local_markdown(), operation.change.revision.markdown_digest);
    if include_image {
        assert_eq!(confirmed.resources.len(), 1);
        assert_eq!(
            fs::read(workspace.root().join(&confirmed.resources[0].relative_path))
                .expect("确认后归档原始图片"),
            IMAGE_BYTES
        );
        let aliases = &confirmed.local_attachment_aliases;
        assert_eq!(aliases.len(), 1);
        let image = nas.images.first().expect("远端含已确认图片");
        let original_path = base.relative_path.with_file_name(LOCAL_IMAGE_NAME);
        assert_eq!(aliases[0].local_path, original_path);
        assert_eq!(aliases[0].remote_file_id, image.0.file_id);
        assert_eq!(aliases[0].remote_reference, image.0.reference);
        assert_eq!(aliases[0].digest, blake3::hash(IMAGE_BYTES).to_hex().as_str());
        check_attachment_alias_repair(&checkpoint, &confirmed);
    }
    let pull_after_send =
        pull(&workspace, &catalog, &reopened, &source, &nas, &PullControl::default(), |_| {})
            .expect("能再次拉取已确认版本");
    assert_eq!(pull_after_send.items[0].state, ItemState::LocalOnly);
    if let Some(successor_id) = successor_id {
        let next = queue.claim(&source).expect("后继可领取").expect("存在后续保存");
        assert_eq!(next.id, successor_id);
        confirm_successor(&workspace, &reopened, &catalog, &source, &confirmed, &next, &mut nas);
        assert_eq!(fs::read_to_string(&path).expect("第二轮正文仍在磁盘"), later);
        replace_confirmed_image(&workspace, &reopened, &catalog, &source, &mut nas);
        assert_eq!(fs::read_to_string(path).expect("替换图片后正文仍在磁盘"), later);
        assert_attachment_edit_conflicts_with_remote_body(
            &workspace, &reopened, &catalog, &source, &mut nas,
        );
    }
}

fn assert_attachment_edit_conflicts_with_remote_body(
    workspace: &Workspace,
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    nas: &mut SimulatedNas,
) {
    let base = store.baselines(source).expect("读取图片已确认的基线").remove(0);
    let alias = &base.local_attachment_aliases[0];
    let note_path = workspace.root().join(&base.relative_path);
    let before = fs::read(&note_path).expect("原正文仍在");
    let edited = vec![b'x'; REPLACEMENT_IMAGE_BYTES.len()];
    let photo = workspace.root().join(&alias.local_path);
    fs::write(&photo, &edited).expect("仅在本地换成等长图片");
    let control = PullControl::default();
    let local_only =
        pull(workspace, catalog, store, source, nas, &control, |_| {}).expect("拉取相同的远端版本");
    assert_eq!(local_only.items[0].state, ItemState::LocalOnly, "图片变化应视为本地修改");
    fs::write(&photo, REPLACEMENT_IMAGE_BYTES).expect("让拉取先观察到已确认附件");
    nas.edit_during_detail.replace(Some((photo.clone(), edited.clone())));
    nas.version += 1;
    nas.html.push_str("<p>远端更新正文</p>");
    let conflict = pull(workspace, catalog, store, source, nas, &control, |_| {})
        .expect("拉取变更后的远端正文");
    assert_eq!(conflict.items[0].state, ItemState::Conflict);
    assert_eq!(fs::read(&note_path).expect("保留原正文和本地图片引用"), before);
    assert_eq!(fs::read(&photo).expect("保留本地图片字节"), edited);
    let first = store.conflicts(source).expect("读取活动冲突").remove(0);
    let first_snapshot = first.local_attachments.expect("捕获了本地图片");
    assert_eq!(first_snapshot.note_path, base.relative_path);
    let first_resource = &first_snapshot.resources[0];
    assert_eq!(first_resource.relative_path, alias.local_path);
    assert_eq!(store.object(&first_resource.digest).expect("保存了图片原字节"), edited);
    let initial = store
        .conflict_snapshot(source, OBJECT_ID)
        .expect("可读冲突")
        .expect("活动冲突存在")
        .version;
    let draft = store
        .save_merge_draft(source, &initial, None, "已保存的手工合并稿")
        .expect("保留人工合并稿");
    let later_edit = vec![b'y'; edited.len()];
    fs::write(&photo, &later_edit).expect("查看冲突后再次替换图片");
    let job =
        ConflictResolutionJob { workspace, catalog, store, source, reader: nas, control: &control };
    assert!(matches!(
        job.resolve(&initial, ConflictResolution::AdoptRemote),
        Err(Error::ConflictLocalChanged)
    ));
    assert_eq!(fs::read(&note_path).expect("过期选择不会替换正文"), before);
    let refreshed = pull(workspace, catalog, store, source, nas, &control, |_| {})
        .expect("从同一远端版本刷新附件冲突");
    assert_eq!(refreshed.items[0].state, ItemState::Conflict);
    let current = store
        .conflict_snapshot(source, OBJECT_ID)
        .expect("可读更新后的冲突")
        .expect("活动冲突仍在")
        .version;
    assert_ne!(current, initial);
    assert_eq!(current.remote_version, initial.remote_version);
    assert_eq!(
        store
            .merge_draft(source, &initial)
            .expect("历史合并稿可读")
            .expect("仍保留旧合并稿")
            .revision,
        draft.revision
    );
    assert_eq!(store.object(&first_resource.digest).expect("历史快照原件仍可读"), edited);
}

fn check_attachment_alias_repair(
    checkpoint: &ConfirmedWrite<'_, SimulatedNas>,
    confirmed: &Baseline,
) {
    let connection = rusqlite::Connection::open(
        checkpoint.workspace.metadata_directory().join("sync/state.sqlite3"),
    )
    .expect("打开夹具中的数据库");
    let mut observed_by_pull = confirmed.clone();
    observed_by_pull.local_attachment_aliases.clear();
    let recorded = serde_json::to_string(&observed_by_pull).expect("保存单次只读拉取得到的基线");
    connection
        .execute(
            "UPDATE bindings SET baseline = ?1 WHERE source_id = ?2 AND object_id = ?3",
            rusqlite::params![recorded, checkpoint.source.id.to_string(), confirmed.object_id],
        )
        .expect("模拟只读拉取先填写同一版本");
    let pending = serde_json::to_string(&json!({
        "target": confirmed,
        "expected_body": confirmed.expected_local_markdown(),
        "expected_title": confirmed.title,
    }))
    .expect("可序列化本地意图");
    connection
        .execute(
            "INSERT INTO intents (source_id, object_id, record) VALUES (?1, ?2, ?3)",
            rusqlite::params![checkpoint.source.id.to_string(), confirmed.object_id, pending],
        )
        .expect("模拟仍待处理的本地意图");
    assert_eq!(
        advance_confirmed_write(checkpoint).expect("已有版本可补齐附件关联"),
        ConfirmedWriteOutcome::AlreadyApplied,
    );
    let repaired = checkpoint.store.baselines(checkpoint.source).expect("读取已复核基线").remove(0);
    assert_eq!(repaired.local_attachment_aliases, confirmed.local_attachment_aliases);
    let retained: String = connection
        .query_row(
            "SELECT record FROM intents WHERE source_id = ?1 AND object_id = ?2",
            rusqlite::params![checkpoint.source.id.to_string(), confirmed.object_id],
            |row| row.get(0),
        )
        .expect("补齐关联时保留已暂存的本地意图");
    assert_eq!(retained, pending);
    connection
        .execute(
            "DELETE FROM intents WHERE source_id = ?1 AND object_id = ?2",
            rusqlite::params![checkpoint.source.id.to_string(), confirmed.object_id],
        )
        .expect("移除夹具的示例意图");
}

fn queue_saved_revision(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    note_id: NoteId,
) -> Uuid {
    let review = preview(store, catalog, source, NOTEBOOK).expect("显示待批准改动");
    let accepted = enqueue_selection(store, catalog, source, &review, &[note_id])
        .expect("用户的所选修订已批准");
    assert_eq!(accepted.len(), 1);
    *accepted[0].operation.as_ref().expect("所选项目已入队")
}

fn confirm_successor(
    workspace: &Workspace,
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    base: &Baseline,
    operation: &Operation,
    nas: &mut SimulatedNas,
) {
    assert!(operation.change.revision.attachments.is_empty());
    let prepared =
        prepare_bound_edit(store, base, operation).expect("原图片引用可复用").expect("正文有改动");
    assert!(prepared.request.files().is_empty());
    assert_eq!(prepared.expected.attachments.len(), 1);
    let image = nas.images.first().expect("原图片仍在").0.clone();
    nas.pending =
        Some(PendingEdit { parameters: prepared.request.parameters().clone(), image: None });
    let queue = Outbox::open(store).expect("恢复发送队列");
    nas.reconcile_lost_response(&queue, source, operation.id, prepared.expected);
    assert_eq!(nas.images.len(), 1);
    assert_eq!(nas.images[0].0, image);
    assert_eq!(nas.writes, 2);
    assert_eq!(
        nas.advance(workspace, catalog, store, source, operation.id),
        ConfirmedWriteOutcome::Advanced,
    );
    let updated = store.baselines(source).expect("同步基线可读取").remove(0);
    assert_eq!(updated.local_attachment_aliases, base.local_attachment_aliases);
    assert_eq!(updated.version, "3");
}

fn replace_confirmed_image(
    workspace: &Workspace,
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    nas: &mut SimulatedNas,
) {
    let base = store.baselines(source).expect("可读取基线").remove(0);
    let alias = &base.local_attachment_aliases[0];
    fs::write(workspace.root().join(&alias.local_path), REPLACEMENT_IMAGE_BYTES)
        .expect("仅替换图片原件");
    let replacement = queue_saved_revision(store, catalog, source, base.note_id);
    let queue = Outbox::open(store).expect("恢复发送队列");
    let operation = queue.claim(source).expect("可领取替换").expect("已批准替换");
    assert_eq!(operation.id, replacement);
    assert_eq!(operation.change.revision.markdown_digest, base.expected_local_markdown());
    let prepared = prepare_bound_edit(store, &base, &operation)
        .expect("可构造附件替换")
        .expect("字节变化需要更新远端正文引用");
    let parameters = prepared.request.parameters().clone();
    assert_eq!(prepared.file_digests.len(), 1);
    let new_reference = parameters["attachment"][0]["ref"].as_str().expect("替换有新引用");
    assert_ne!(new_reference, alias.remote_reference);
    assert_eq!(prepared.expected.attachments[0].reference, alias.remote_reference);
    let html = parameters["content"].as_str().expect("出站正文");
    assert!(html.contains(new_reference));
    assert!(html.contains(UNTOUCHED));
    assert!(!html.contains(&alias.remote_reference));
    let bytes = store.object(prepared.file_digests[0]).expect("保存了替换原件");
    assert_eq!(bytes, REPLACEMENT_IMAGE_BYTES);
    nas.pending = Some(PendingEdit { parameters, image: Some(bytes) });
    nas.reconcile_lost_response(&queue, source, operation.id, prepared.expected);
    assert_eq!(
        nas.advance(workspace, catalog, store, source, operation.id),
        ConfirmedWriteOutcome::Advanced,
    );
    let updated = store.baselines(source).expect("同步基线可读取").remove(0);
    assert_eq!(updated.local_attachment_aliases.len(), 1);
    assert_eq!(updated.local_attachment_aliases[0].local_path, alias.local_path);
    assert_eq!(updated.local_attachment_aliases[0].remote_reference, nas.images[1].0.reference);
    assert_eq!(
        updated.local_attachment_aliases[0].digest,
        blake3::hash(REPLACEMENT_IMAGE_BYTES).to_hex().as_str()
    );
    assert_eq!(updated.resources.len(), 2);
    assert_eq!(nas.images[0].1, IMAGE_BYTES);
    assert_eq!(nas.images[1].1, REPLACEMENT_IMAGE_BYTES);
    assert_eq!(nas.writes, 3);
}
