use std::cell::{Cell, RefCell};
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;

use notora_core::{Catalog, Workspace};
use notora_sync::engine::{
    Attachment, Baseline, ConflictRemoteState, Detail, Disposition, ItemState, Listing, NoteStage,
    Progress, PullControl, PullJob, Reader, Resource, pull,
};
use notora_sync::store::{Mapping, Source, Store};

struct FixtureReader {
    version: Cell<u32>,
    detail_requests: Cell<usize>,
    body: RefCell<String>,
    title: RefCell<String>,
    disposition: Cell<Disposition>,
}

impl Reader for FixtureReader {
    fn list(&self) -> io::Result<Vec<Listing>> {
        Ok(vec![self.listing()])
    }

    fn detail(&self, _: &Listing) -> io::Result<Detail> {
        self.detail_requests.set(self.detail_requests.get() + 1);
        let listing = self.listing();
        let html = self.body.borrow().clone();
        let metadata = serde_json::json!({
            "object_id": listing.object_id,
            "parent_id": listing.notebook_id,
            "ver": listing.version,
            "title": listing.title,
            "content": html,
            "attachment": [],
        });
        Ok(Detail { listing, html, metadata, attachments: vec![] })
    }

    fn download(&self, _: &Detail, _: &Attachment, _: &mut dyn Write) -> io::Result<()> {
        panic!("this fixture has no attachments")
    }
}

impl FixtureReader {
    fn listing(&self) -> Listing {
        Listing {
            object_id: "note-1".to_owned(),
            notebook_id: "notebook-1".to_owned(),
            version: self.version.get().to_string(),
            title: self.title.borrow().clone(),
            disposition: self.disposition.get(),
        }
    }
}

#[derive(Clone, Copy)]
enum ScopeChange {
    MoveAfterStaging,
    RemapAfterStaging,
    RemapBeforeDownload,
}

#[test]
fn a_staged_pull_preserves_the_note_moved_outside_the_mapping() {
    assert_pull_preserves_note_outside_mapping(ScopeChange::MoveAfterStaging);
}

#[test]
fn a_staged_pull_cannot_publish_into_the_old_mapping_directory() {
    assert_pull_preserves_note_outside_mapping(ScopeChange::RemapAfterStaging);
}

#[test]
fn a_newly_downloaded_revision_cannot_publish_into_the_old_mapping_directory() {
    assert_pull_preserves_note_outside_mapping(ScopeChange::RemapBeforeDownload);
}

#[test]
fn a_removed_note_conflict_never_reads_a_different_note_at_its_former_path() {
    use notora_core::scan::scan_workspace;
    use notora_core::{
        move_to_trash, permanently_delete_trashed_note, restore_from_trash_with_renamed_path,
    };
    use notora_sync::engine::{ConflictResolution, ConflictResolutionJob};

    let directory = tempfile::tempdir().expect("创建测试工作区");
    let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
    let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
        .expect("打开笔记目录");
    let store = Store::open(&workspace).expect("打开同步库");
    let source = store.select_source("https://nas.example", "reader").expect("登记合成来源");
    let reader = FixtureReader {
        version: Cell::new(1),
        detail_requests: Cell::new(0),
        title: RefCell::new("纪要".into()),
        body: RefCell::new("<p>原正文</p>".into()),
        disposition: Cell::new(Disposition::Active),
    };
    let mapping = Mapping { notebook_id: reader.listing().notebook_id, directory: "会议".into() };
    store.save_mapping(&source, &mapping).expect("登记初始映射");
    let control = PullControl::default();
    let run = || {
        pull(&workspace, &catalog, &store, &source, &reader, &control, |_| {}).expect("执行拉取")
    };
    assert_eq!(run().items[0].state, ItemState::Applied);
    let original = store.baselines(&source).expect("读取共同基线").remove(0);
    let former_path = workspace.root().join(&original.relative_path);
    let original_edit = "移入回收站前保存的本机正文\n";
    fs::write(&former_path, original_edit).expect("编辑原笔记");
    let trashed = move_to_trash(&workspace, &catalog, original.note_id).expect("本机回收原笔记");
    let replacement = "另一篇笔记的独立正文\n";
    fs::write(&former_path, replacement).expect("旧路径被另一篇笔记使用");
    scan_workspace(&workspace, &catalog).expect("索引另一篇笔记");
    let other_note = catalog.active_notes().expect("读取当前活动笔记").remove(0);
    assert_eq!(other_note.relative_path, original.relative_path);
    assert_ne!(other_note.note_id, original.note_id);

    let pull_conflict = || {
        assert_eq!(run().items[0].state, ItemState::Conflict);
        store
            .conflict_snapshot(&source, &original.object_id)
            .expect("读取冲突快照")
            .expect("保留本机删除与远端修改的冲突")
    };
    let resolve = ConflictResolutionJob {
        workspace: &workspace,
        catalog: &catalog,
        store: &store,
        source: &source,
        reader: &reader,
        control: &control,
    };
    for version in [2, 3] {
        reader.version.set(version);
        reader.body.replace(format!("<p>远端第 {version} 版正文</p>"));
        let conflict = pull_conflict();
        assert_eq!(conflict.local, None, "旧路径的另一篇笔记不可作为已回收笔记的本机版本");
        assert!(conflict.remote.markdown.contains(&format!("远端第 {version} 版正文")));
        let before = reader.detail_requests.get();
        let reason = resolve
            .resolve(&conflict.version, ConflictResolution::AdoptRemote)
            .expect_err("本机笔记仍在回收站");
        assert!(reason.to_string().contains("从本机回收站恢复"), "实际失败原因为 {reason}");
        assert_eq!(reader.detail_requests.get(), before, "本机回收条件应在联网核对前发现");
    }
    let trash_path = workspace.root().join(trashed.trash_relative_path);
    assert_eq!(fs::read_to_string(trash_path).expect("已回收正文仍可读取"), original_edit);
    assert_eq!(fs::read_to_string(&former_path).expect("另一篇笔记未被改动"), replacement);
    assert_eq!(store.baselines(&source).expect("共同基线仍保留"), std::slice::from_ref(&original));

    restore_from_trash_with_renamed_path(&workspace, &catalog, original.note_id)
        .expect("从回收站恢复原笔记到不同路径");
    let restored = pull_conflict();
    let restored_path =
        workspace.root().join(restored.remote.relative_path.expect("远端版本映射到恢复后的路径"));
    assert_ne!(restored_path, former_path);
    assert_eq!(restored.local.expect("恢复后可读取原 note_id 的正文").markdown, original_edit);
    assert_eq!(fs::read_to_string(&former_path).expect("另一篇笔记仍在原路径"), replacement);

    move_to_trash(&workspace, &catalog, original.note_id).expect("再次回收原笔记");
    permanently_delete_trashed_note(&workspace, &catalog, original.note_id)
        .expect("永久删除原笔记及其回收记录");
    fs::write(&restored_path, replacement).expect("另一篇笔记复用冲突所指向的恢复路径");
    scan_workspace(&workspace, &catalog).expect("索引占用恢复路径的笔记");
    reader.version.set(4);
    reader.body.replace("<p>永久删除之后的远端版本</p>".into());
    let after_deletion = pull_conflict();
    assert_eq!(after_deletion.local, None, "其他 NoteId 占用的旧路径不能当作原笔记的正文");
    assert!(after_deletion.remote.markdown.contains("永久删除之后的远端版本"));
    let before = reader.detail_requests.get();
    let reason = resolve
        .resolve(&after_deletion.version, ConflictResolution::AdoptRemote)
        .expect_err("目标路径仍被另一篇笔记占用");
    assert!(reason.to_string().contains("原位置已有另一篇笔记"), "实际失败原因为 {reason}");
    assert_eq!(reader.detail_requests.get(), before, "应在联网核对前发现路径冲突");
    assert_eq!(fs::read_to_string(former_path).expect("另一篇笔记未被改动"), replacement);
    assert_eq!(fs::read_to_string(restored_path).expect("恢复路径上的笔记未被改动"), replacement);
}

fn assert_pull_preserves_note_outside_mapping(change: ScopeChange) {
    use notora_core::note_command::{MoveNoteRequest, NoteCommand, execute_note_command};

    let directory = tempfile::tempdir().expect("创建测试工作区");
    let workspace = Workspace::open_or_initialize(directory.path()).expect("打开测试工作区");
    let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
        .expect("打开笔记目录");
    let store = Store::open(&workspace).expect("打开同步库");
    let source = store.select_source("https://nas.example", "reader").expect("使用合成来源");
    let original_mapping = Mapping { notebook_id: "notebook-1".into(), directory: "会议".into() };
    store.save_mapping(&source, &original_mapping).expect("登记初始映射");
    let reader = FixtureReader {
        version: Cell::new(1),
        detail_requests: Cell::new(0),
        body: RefCell::new("<p>原正文</p>".into()),
        title: RefCell::new("纪要".into()),
        disposition: Cell::new(Disposition::Active),
    };
    let control = PullControl::default();
    let run = || {
        pull(&workspace, &catalog, &store, &source, &reader, &control, |_| {}).expect("执行拉取")
    };
    assert_eq!(run().items[0].state, ItemState::Applied);
    let original = store.baselines(&source).expect("读取共同基线").remove(0);
    reader.version.set(2);
    reader.body.replace("<p>远端新版</p>".into());
    if !matches!(change, ScopeChange::RemapBeforeDownload) {
        control.protect([original.note_id]);
        assert_eq!(run().items[0].state, ItemState::Deferred);
        control.protect([]);
    }

    let outside_path = match change {
        ScopeChange::MoveAfterStaging => {
            fs::create_dir(workspace.root().join("归档")).expect("创建映射外目录");
            execute_note_command(
                &workspace,
                &catalog,
                NoteCommand::Move(MoveNoteRequest {
                    note_id: original.note_id,
                    target_directory: "归档".into(),
                }),
            )
            .expect("将同一笔记移出映射")
            .note
            .relative_path
        }
        ScopeChange::RemapAfterStaging | ScopeChange::RemapBeforeDownload => {
            let remapped = Mapping { directory: "新会议".into(), ..original_mapping };
            store.save_mapping(&source, &remapped).expect("将映射改到新目录");
            original.relative_path.clone()
        }
    };
    let outside = workspace.root().join(outside_path);
    let original_bytes = fs::read(&outside).expect("记录映射外正文");

    if matches!(change, ScopeChange::RemapBeforeDownload) {
        reader.version.set(1);
        reader.body.replace("<p>原正文</p>".into());
        assert_eq!(run().items[0].state, ItemState::LocalOnly);
        assert_eq!(reader.detail_requests.get(), 1, "原版本无需重新请求详情");
        reader.version.set(2);
        reader.body.replace("<p>远端新版</p>".into());
    }
    assert_eq!(run().items[0].state, ItemState::Conflict);
    assert_eq!(fs::read(outside).expect("读取未被覆盖的正文"), original_bytes);
    assert_eq!(store.baselines(&source).expect("保留共同基线"), std::slice::from_ref(&original));
    let conflict = store.conflicts(&source).expect("保留远端新版").remove(0);
    assert_eq!(
        store
            .object(conflict.local.as_deref().expect("归档移动后的本机原文"))
            .expect("读取本机版本"),
        original_bytes
    );
    assert_eq!(conflict.remote.version, "2");
    assert_eq!(conflict.remote.note_id, original.note_id);
    assert_eq!(reader.detail_requests.get(), 2, "同一暂存版本无需再次读取详情");
}

const ATTACHED_NOTE: &str = "with-attachment";
const TEXT_NOTE: &str = "plain-text";
const ORIGINAL_BYTES: &[u8] = b"previous attachment";
const UPDATED_BYTES: &[u8] = b"complete replacement attachment";
const SAME_SIZE_REPLACEMENT: &[u8; UPDATED_BYTES.len()] = b"modified replacement attachment";
const SHARED_IMAGE_NAME: &str = "原件.png";
const SHARED_FILE_NAME: &str = "材料.pdf";
const SHARED_FILE_BYTES: &[u8] = b"%PDF-1.7\nindependent local attachment\n%%EOF";
const REPLACED_FILE_BYTES: &[u8; SHARED_FILE_BYTES.len()] =
    b"%PDF-1.7\nindependent fresh attachment\n%%EOF";

struct StoragePressureReader {
    revision: StoragePressureRevision,
    details: RefCell<Vec<String>>,
    inline_image: bool,
}

#[derive(Clone, Copy)]
enum StoragePressureRevision {
    Original,
    BeforeSimultaneousAddition,
    SimultaneousAddition,
    AmbiguousSimultaneousAddition,
    SimultaneousImageReplacement,
    SimultaneousFileReplacement,
    MatchingAttachment,
    Replacement,
    InterruptedReplacement,
    SameRevisionChangedBytes,
    RemovedAttachment,
}

impl Reader for StoragePressureReader {
    fn list(&self) -> io::Result<Vec<Listing>> {
        let version = match self.revision {
            StoragePressureRevision::Original
            | StoragePressureRevision::BeforeSimultaneousAddition => "1",
            StoragePressureRevision::SimultaneousImageReplacement
            | StoragePressureRevision::SimultaneousFileReplacement => "3",
            _ => "2",
        };
        Ok([(ATTACHED_NOTE, "图片笔记"), (TEXT_NOTE, "纯文本笔记")]
            .into_iter()
            .map(|(object_id, title)| Listing {
                object_id: object_id.into(),
                notebook_id: "book".into(),
                version: version.into(),
                title: title.into(),
                disposition: Disposition::Active,
            })
            .collect())
    }

    fn detail(&self, listing: &Listing) -> io::Result<Detail> {
        self.details.borrow_mut().push(listing.object_id.clone());
        let mut attachments = if listing.object_id == ATTACHED_NOTE
            && !matches!(
                self.revision,
                StoragePressureRevision::RemovedAttachment
                    | StoragePressureRevision::BeforeSimultaneousAddition
            ) {
            vec![Attachment {
                file_id: "original-image".into(),
                reference: "picture".into(),
                name: SHARED_IMAGE_NAME.into(),
                size: Some(self.bytes().len() as u64),
                content_type: Some("image/png".into()),
                sha256: None,
                md5: None,
            }]
        } else {
            Vec::new()
        };
        let mut image =
            if self.inline_image && !attachments.is_empty() { "<img ref='picture'>" } else { "" };
        let shared = matches!(
            self.revision,
            StoragePressureRevision::SimultaneousAddition
                | StoragePressureRevision::AmbiguousSimultaneousAddition
                | StoragePressureRevision::SimultaneousImageReplacement
                | StoragePressureRevision::SimultaneousFileReplacement
        );
        let html = if shared && listing.object_id == ATTACHED_NOTE {
            let ordinary_file = |id: &str| Attachment {
                file_id: id.into(),
                reference: String::new(),
                name: SHARED_FILE_NAME.into(),
                size: Some(SHARED_FILE_BYTES.len() as u64),
                content_type: Some("application/pdf".into()),
                sha256: None,
                md5: None,
            };
            attachments.push(ordinary_file("shared-pdf"));
            if matches!(self.revision, StoragePressureRevision::AmbiguousSimultaneousAddition) {
                attachments.push(ordinary_file("other-shared-pdf"));
            }
            if matches!(self.revision, StoragePressureRevision::SimultaneousImageReplacement) {
                attachments.push(Attachment {
                    file_id: "replacement-image".into(),
                    reference: "replacement-picture".into(),
                    ..attachments[0].clone()
                });
                image = "<img ref='replacement-picture'>";
            }
            if matches!(self.revision, StoragePressureRevision::SimultaneousFileReplacement) {
                attachments.push(ordinary_file("replacement-pdf"));
            }
            format!("<p><strong>第2版</strong> {image} {image}</p><p>材料</p>")
        } else if matches!(self.revision, StoragePressureRevision::MatchingAttachment) {
            format!("<p><strong>第{}版</strong> {image} {image}</p>", listing.version)
        } else {
            format!("<p>第{}版{image}</p>", listing.version)
        };
        let metadata = serde_json::json!({
            "object_id": listing.object_id,
            "parent_id": listing.notebook_id,
            "ver": listing.version,
            "title": listing.title,
            "content": html,
            "attachment": attachments.iter().map(|asset| serde_json::json!({
                "file_id": asset.file_id,
                "ref": asset.reference,
                "name": asset.name,
                "size": asset.size,
                "type": asset.content_type,
            })).collect::<Vec<_>>(),
        });
        Ok(Detail { listing: listing.clone(), html, metadata, attachments })
    }

    fn download(
        &self,
        note: &Detail,
        attachment: &Attachment,
        output: &mut dyn Write,
    ) -> io::Result<()> {
        assert_eq!(note.listing.object_id, ATTACHED_NOTE);
        if attachment.file_id == "replacement-image" {
            return output.write_all(SAME_SIZE_REPLACEMENT);
        }
        if attachment.file_id == "replacement-pdf" {
            return output.write_all(REPLACED_FILE_BYTES);
        }
        if attachment.name == SHARED_FILE_NAME {
            return output.write_all(SHARED_FILE_BYTES);
        }
        if matches!(self.revision, StoragePressureRevision::InterruptedReplacement) {
            output.write_all(&self.bytes()[..self.bytes().len() / 2])?;
            return Err(io::ErrorKind::StorageFull.into());
        }
        output.write_all(self.bytes())
    }
}

impl StoragePressureReader {
    fn new(revision: StoragePressureRevision) -> Self {
        Self { revision, details: RefCell::new(Vec::new()), inline_image: true }
    }

    fn bytes(&self) -> &'static [u8] {
        match self.revision {
            StoragePressureRevision::Original | StoragePressureRevision::MatchingAttachment => {
                ORIGINAL_BYTES
            }
            StoragePressureRevision::SameRevisionChangedBytes => SAME_SIZE_REPLACEMENT,
            StoragePressureRevision::RemovedAttachment => &[],
            _ => UPDATED_BYTES,
        }
    }
}

struct AttachmentFixture {
    workspace: Workspace,
    catalog: Catalog,
    store: Store,
    source: Source,
    control: PullControl,
    _directory: tempfile::TempDir,
}

impl AttachmentFixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().expect("创建临时工作区");
        let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
        let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
            .expect("打开笔记目录");
        let store = Store::open(&workspace).expect("打开同步库");
        let source = store.select_source("https://nas.example", "tester").expect("设置测试来源");
        store
            .save_mapping(
                &source,
                &Mapping { notebook_id: "book".into(), directory: "会议".into() },
            )
            .expect("建立测试映射");
        let control = PullControl::default();

        Self { workspace, catalog, store, source, control, _directory: directory }
    }

    fn job<'a>(&'a self, reader: &'a StoragePressureReader) -> PullJob<'a, StoragePressureReader> {
        let Self { workspace, catalog, store, source, control, .. } = self;
        PullJob { workspace, catalog, store, source, reader, control }
    }

    fn resolution<'a>(
        &'a self,
        reader: &'a StoragePressureReader,
    ) -> notora_sync::engine::ConflictResolutionJob<'a, StoragePressureReader> {
        let Self { workspace, catalog, store, source, control, .. } = self;
        notora_sync::engine::ConflictResolutionJob {
            workspace,
            catalog,
            store,
            source,
            reader,
            control,
        }
    }

    fn pull_note(&self, reader: &StoragePressureReader) -> ItemState {
        self.job(reader).retry(ATTACHED_NOTE, |_| {}).expect("核对带附件的笔记").items[0]
            .state
            .clone()
    }

    fn pull_revision(&self, revision: StoragePressureRevision) -> ItemState {
        self.pull_note(&StoragePressureReader::new(revision))
    }
}

#[test]
fn full_attachment_staging_keeps_the_old_revision_and_retries_only_that_note() {
    let fixture = AttachmentFixture::new();
    let AttachmentFixture { workspace, catalog, store, source, .. } = &fixture;

    let first = StoragePressureReader::new(StoragePressureRevision::Original);
    let mut note_progress = Vec::new();
    let initial = fixture
        .job(&first)
        .run(|progress| {
            if let Progress::Note { notebook_id, title, stage } = progress {
                assert_eq!(notebook_id, "book");
                note_progress.push((title.to_owned(), stage));
            }
        })
        .expect("导入两份基线");
    let size = ORIGINAL_BYTES.len() as u64;
    assert_eq!(
        note_progress,
        [
            ("图片笔记".into(), NoteStage::Reading),
            ("图片笔记".into(), NoteStage::Attachment { received: 0, size: Some(size) }),
            ("图片笔记".into(), NoteStage::Attachment { received: size, size: Some(size) }),
            ("图片笔记".into(), NoteStage::Reading),
            ("图片笔记".into(), NoteStage::Applying),
            ("纯文本笔记".into(), NoteStage::Reading),
            ("纯文本笔记".into(), NoteStage::Applying),
        ]
    );
    assert!(initial.items.iter().all(|item| item.state == ItemState::Applied));
    let baseline = || {
        store
            .baselines(source)
            .expect("读取基线")
            .into_iter()
            .find(|base| base.object_id == ATTACHED_NOTE)
            .expect("图片笔记存在")
    };
    let previous = baseline();
    let path = workspace.root().join(&previous.relative_path);
    let original = fs::read(&path).expect("记录完整的旧正文");

    let next = StoragePressureReader::new(StoragePressureRevision::InterruptedReplacement);
    let failed = fixture.job(&next).run(|_| {}).expect("按笔记报告暂存失败");
    assert_eq!(failed.items[0].state, ItemState::Failed("本地存储空间不足".into()));
    assert_eq!(failed.items[1].state, ItemState::Applied);
    assert_eq!(baseline(), previous);
    assert_eq!(fs::read(&path).expect("旧正文保持可读"), original);
    let original_resource = workspace.root().join(&previous.resources[0].relative_path);
    assert_eq!(fs::read(&original_resource).expect("旧原件保持可读"), ORIGINAL_BYTES);
    let partial = blake3::hash(&UPDATED_BYTES[..UPDATED_BYTES.len() / 2]).to_hex().to_string();
    assert!(store.object(&partial).is_err(), "半个附件没有进入不可变存储");

    let recovered = StoragePressureReader::new(StoragePressureRevision::Replacement);
    let retry = fixture.job(&recovered).retry(ATTACHED_NOTE, |_| {}).expect("释放空间后重试该笔记");
    assert_eq!(retry.items.len(), 1);
    assert_eq!(retry.items[0].state, ItemState::Applied);
    assert_eq!(recovered.details.into_inner(), [ATTACHED_NOTE, ATTACHED_NOTE]);
    let latest = baseline();
    assert_eq!((latest.note_id, latest.version.as_str()), (previous.note_id, "2"));
    assert_eq!(
        fs::read(workspace.root().join(&latest.resources[0].relative_path)).expect("读新原件"),
        UPDATED_BYTES
    );
    assert_eq!(fs::read(original_resource).expect("旧原件仍作归档"), ORIGINAL_BYTES);
    assert_eq!(catalog.active_notes().expect("读取目录").len(), 2);
}

#[test]
fn retrying_a_missing_attachment_keeps_a_local_only_body_edit() {
    let fixture = AttachmentFixture::new();
    let AttachmentFixture { workspace, store, source, .. } = &fixture;
    let reader = StoragePressureReader::new(StoragePressureRevision::Original);
    let job = fixture.job(&reader);
    job.run(|_| {}).expect("导入含附件的笔记");
    let bound_attachment_note = || {
        store
            .baselines(source)
            .expect("读取同步基线")
            .into_iter()
            .find(|baseline| baseline.object_id == ATTACHED_NOTE)
            .expect("已有图片笔记的基线")
    };
    let baseline = bound_attachment_note();
    let note_path = workspace.root().join(&baseline.relative_path);
    let resource_path = workspace.root().join(&baseline.resources[0].relative_path);
    let mut edited = fs::read_to_string(&note_path).expect("读取笔记正文");
    edited.push_str("\n\n只有本地的会议记录\n");
    fs::write(&note_path, &edited).expect("保存本地改动和原有图片链接");
    fs::remove_file(&resource_path).expect("模拟原件缺失");
    reader.details.borrow_mut().clear();

    let mut attachment_publications = Vec::new();
    let mut record_attachment = |progress: Progress<'_>| {
        if let Progress::AttachmentPublished { note_id } = progress {
            attachment_publications.push(note_id);
        }
    };
    let report = job.retry(ATTACHED_NOTE, &mut record_attachment).expect("单独重试此笔记");
    job.run(&mut record_attachment).expect("图片已恢复，下一轮检查无需重新发布");
    assert_eq!(attachment_publications, [baseline.note_id]);
    assert_eq!(report.items.len(), 1);
    assert_eq!(report.items[0].state, ItemState::LocalOnly);
    assert_eq!(report.items[0].note_id, Some(baseline.note_id));
    assert_eq!(fs::read_to_string(note_path).expect("本地正文仍可读"), edited);
    assert_eq!(fs::read(resource_path).expect("补取的原件可读"), ORIGINAL_BYTES);
    assert!(store.conflicts(source).expect("读取冲突").is_empty());
    assert_eq!(bound_attachment_note(), baseline);
    assert_eq!(reader.details.into_inner(), [ATTACHED_NOTE, ATTACHED_NOTE]);
}

#[test]
fn changing_only_remote_timestamps_preserves_local_edits_and_refreshes_metadata() {
    struct ActivatedNote(StoragePressureReader);
    impl Reader for ActivatedNote {
        fn list(&self) -> io::Result<Vec<Listing>> {
            self.0.list()
        }

        fn detail(&self, listing: &Listing) -> io::Result<Detail> {
            let mut detail = self.0.detail(listing)?;
            detail.metadata["mtime"] = serde_json::json!(1767000123);
            detail.metadata["last_access_time"] = serde_json::json!(1767011111);
            Ok(detail)
        }

        fn download(
            &self,
            note: &Detail,
            attachment: &Attachment,
            output: &mut dyn Write,
        ) -> io::Result<()> {
            self.0.download(note, attachment, output)
        }
    }
    let fixture = AttachmentFixture::new();
    let AttachmentFixture { workspace, catalog, store, source, control, .. } = &fixture;
    let original = StoragePressureReader::new(StoragePressureRevision::Original);
    assert_eq!(fixture.pull_note(&original), ItemState::Applied);
    let baseline = || store.baselines(source).expect("读取共同基线").remove(0);
    let before = baseline();
    let path = workspace.root().join(&before.relative_path);
    let edit = "本地保存的正文\n";
    fs::write(&path, edit).expect("保存本机编辑");
    let reader = ActivatedNote(original);
    let job = PullJob { workspace, catalog, store, source, reader: &reader, control };
    let report = job.retry(ATTACHED_NOTE, |_| {}).expect("强制重新读取详情");
    assert_eq!(report.items[0].state, ItemState::LocalOnly);
    let after = baseline();
    assert_ne!(after.metadata, before.metadata);
    assert_eq!(after, Baseline { metadata: after.metadata.clone(), ..before });
    assert!(store.conflicts(source).expect("检查冲突").is_empty());
    assert_eq!(fs::read_to_string(path).expect("读取本机正文"), edit);
}

#[test]
fn resolving_an_attachment_conflict_rejects_a_same_version_replacement() {
    use notora_sync::engine::{ConflictResolution, Error};

    let fixture = AttachmentFixture::new();
    let AttachmentFixture { workspace, store, source, .. } = &fixture;

    let original = StoragePressureReader::new(StoragePressureRevision::Original);
    fixture.job(&original).retry(ATTACHED_NOTE, |_| {}).expect("导入含附件的共同基线");
    let mut baselines = store.baselines(source).expect("读取共同基线");
    let base = baselines.pop().expect("含附件的笔记已经同步");
    let path = workspace.root().join(&base.relative_path);
    let local = "# 本地已移除图片引用\n";
    fs::write(&path, local).expect("保存本地对图片引用的删除");

    let replacement = StoragePressureReader::new(StoragePressureRevision::Replacement);
    let report =
        fixture.job(&replacement).retry(ATTACHED_NOTE, |_| {}).expect("拉取远端替换的附件");
    assert_eq!(report.items[0].state, ItemState::Conflict);
    let snapshot =
        || store.conflict_snapshot(source, ATTACHED_NOTE).expect("读取冲突").expect("冲突仍存在");
    let prior = snapshot();
    let draft = store
        .save_merge_draft(source, &prior.version, None, "# 人工合并稿\n")
        .expect("为原冲突保存合并稿");

    let changed = StoragePressureReader::new(StoragePressureRevision::SameRevisionChangedBytes);
    let resolution = fixture.resolution(&changed);
    assert!(matches!(
        resolution.resolve(&prior.version, ConflictResolution::UseMergeDraft(draft.revision)),
        Err(Error::RemoteChanged)
    ));
    assert_eq!(fs::read_to_string(&path).expect("读取原本地内容"), local);
    assert_eq!(store.baselines(source).expect("读取尚未推进的基线"), std::slice::from_ref(&base));

    let report = fixture.job(&changed).retry(ATTACHED_NOTE, |_| {}).expect("重新核对远端附件");
    assert_eq!(report.items[0].state, ItemState::Conflict);
    let latest = snapshot().version;
    assert_ne!(latest, prior.version);
    assert_eq!(store.merge_draft(source, &prior.version).expect("读取历史合并稿"), Some(draft));
    assert_eq!(
        resolution.resolve(&latest, ConflictResolution::AdoptRemote).expect("采用重新核对的版本"),
        ItemState::Applied,
    );
    let adopted = store.baselines(source).expect("读取确认后的基线").remove(0);
    assert_eq!(adopted.note_id, base.note_id);
    let original = workspace.root().join(&adopted.resources[0].relative_path);
    assert_eq!(fs::read(original).expect("读取确认后的原件"), SAME_SIZE_REPLACEMENT);
}

#[test]
fn applying_a_merge_with_an_archived_image_recovers_it_without_changing_the_remote_manifest() {
    use notora_sync::engine::{ConflictResolution, recover_published, restore_cached_attachment};

    let fixture = AttachmentFixture::new();
    let (workspace, store, source) = (&fixture.workspace, &fixture.store, &fixture.source);

    let original = StoragePressureReader::new(StoragePressureRevision::Original);
    assert_eq!(fixture.pull_note(&original), ItemState::Applied);
    let baseline = store.baselines(source).expect("读取原共同基线").remove(0);
    let original_path = workspace.root().join(&baseline.resources[0].relative_path);
    let note_path = workspace.root().join(&baseline.relative_path);
    fs::write(&note_path, "本地另有正文修改\n").expect("制造并发编辑");
    fs::remove_file(&original_path).expect("模拟本机旧原件缓存已经清理");
    let replacement = StoragePressureReader::new(StoragePressureRevision::Replacement);
    assert_eq!(fixture.pull_note(&replacement), ItemState::Conflict);

    let conflict =
        store.conflict_snapshot(source, ATTACHED_NOTE).expect("读取冲突").expect("保留原附件快照");
    let merged = format!("人工合并保留旧图\n\n{}", conflict.base.expect("共同基线存在").markdown);
    let draft = store
        .save_merge_draft(source, &conflict.version, None, &merged)
        .expect("选择用共同基线中的旧图");
    let sqlite =
        rusqlite::Connection::open(workspace.metadata_directory().join("sync/state.sqlite3"))
            .expect("打开测试数据库连接");
    sqlite
        .execute_batch(
            "CREATE TRIGGER interrupt_merge BEFORE UPDATE ON bindings
         BEGIN SELECT RAISE(ABORT, 'interrupted merge'); END;",
        )
        .expect("模拟正文发布后基线落库失败");
    let resolution = fixture.resolution(&replacement);
    assert!(
        resolution
            .resolve(&draft.version, ConflictResolution::UseMergeDraft(draft.revision))
            .is_err()
    );
    assert_eq!(fs::read_to_string(&note_path).expect("正文已应用，仍待提交索引"), merged);
    assert_eq!(fs::read(&original_path).expect("所选旧图在正文发布前恢复"), ORIGINAL_BYTES);
    assert_eq!(store.baselines(source).expect("旧基线仍有效"), std::slice::from_ref(&baseline));
    sqlite.execute_batch("DROP TRIGGER interrupt_merge;").expect("恢复 SQLite 写入");
    drop(sqlite);
    drop(fixture.store);
    drop(fixture.catalog);

    fs::remove_file(&original_path).expect("模拟重开前丢失旧图缓存");
    let reopened = Store::open(workspace).expect("重开同步库");
    let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
        .expect("重开笔记目录");
    assert_eq!(recover_published(workspace, &catalog).expect("恢复已发布的合并稿"), 1);
    let confirmed = reopened.baselines(source).expect("读取更新后的远端基线").remove(0);
    assert_eq!(confirmed.note_id, baseline.note_id);
    assert_eq!(confirmed.resources, conflict.remote.resources);
    assert_eq!(fs::read(&original_path).expect("回放检查点时再次恢复旧图"), ORIGINAL_BYTES);
    assert_eq!(fs::read_to_string(&note_path).expect("合并稿保留原相对链接"), merged);
    let archived_path = &baseline.resources[0].relative_path;
    fs::remove_file(&original_path).expect("清理已应用合并稿的旧图副本");
    restore_cached_attachment(&reopened, source, archived_path)
        .expect("离线按合并稿的归属恢复原件");
    assert_eq!(fs::read(&original_path).expect("检查按需恢复的原件"), ORIGINAL_BYTES);
    fs::write(&original_path, SAME_SIZE_REPLACEMENT).expect("模拟恢复前用户另存的原件");
    assert!(restore_cached_attachment(&reopened, source, archived_path).is_err());
    assert_eq!(fs::read(&original_path).expect("原件恢复不得覆盖现有文件"), SAME_SIZE_REPLACEMENT);
    fs::write(&original_path, ORIGINAL_BYTES).expect("恢复正确字节以核对审批");
    assert_merge_image_writeback(
        workspace,
        &reopened,
        &catalog,
        source,
        &confirmed,
        &baseline.resources[0],
    );
}

fn assert_merge_image_writeback(
    workspace: &Workspace,
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    confirmed: &Baseline,
    archived: &Resource,
) {
    use notora_sync::outbound_projection::prepare_bound_edit;
    use notora_sync::outbox::{ChangeKind, Outbox};
    use notora_sync::writeback_review::{
        ReviewChange, ReviewState, SavedObservation, SkipReason, capture_observed,
        enqueue_selection, preview,
    };

    let root = workspace.root();
    let note_path = root.join(&confirmed.relative_path);
    let original_path = root.join(&archived.relative_path);
    let merged = fs::read_to_string(&note_path).expect("读取已恢复的合并稿");
    let mapping = store.mappings(source).expect("读取写回映射").remove(0);
    store.set_writeback_enabled(source, &mapping, true).expect("为测试映射开启自动捕获");
    let saved = SavedObservation::Editor {
        note_id: confirmed.note_id,
        relative_path: confirmed.relative_path.clone(),
        digest: blake3::hash(merged.as_bytes()).to_hex().to_string(),
    };
    assert!(capture_observed(store, catalog, source, &[saved]).expect("捕获本机保存").is_empty());

    let outbox = Outbox::open(store).expect("打开待写回队列");
    let inspect = || preview(store, catalog, source, "book").expect("预览合并稿");
    let review = inspect();
    let entry = review
        .entries()
        .iter()
        .find(|entry| entry.note_id == confirmed.note_id)
        .expect("当前笔记列入审批预览");
    let ReviewState::Changed(change) = &entry.state else {
        panic!("归档旧图应列入显式写回审批，实际为 {:?}", entry.state);
    };
    assert_eq!(change.kind, ReviewChange::Edit);
    let [attachment] = change.attachments.as_slice() else {
        panic!("仅需补传共同基线中已移除的图片");
    };
    assert_eq!(attachment.name, archived.name);
    assert_eq!(attachment.relative_path, archived.relative_path);
    assert_eq!(attachment.size, archived.size);
    assert!(attachment.is_inline_image());
    assert!(outbox.operations(source).expect("读取未审批的队列").is_empty());

    fs::write(&original_path, SAME_SIZE_REPLACEMENT).expect("替换为同大小的文件");
    assert_eq!(inspect().entries()[0].state, ReviewState::Skipped(SkipReason::AttachmentReview));
    assert!(enqueue_selection(store, catalog, source, &review, &[confirmed.note_id]).is_err());
    fs::write(&original_path, ORIGINAL_BYTES).expect("恢复归档原件");

    let unofficial_path = "Note Station 资源/另一篇笔记/同一原件.png";
    let unofficial_file = root.join(unofficial_path);
    fs::create_dir_all(unofficial_file.parent().expect("测试原件拥有父目录"))
        .expect("建立其他笔记的资源目录");
    fs::write(&unofficial_file, ORIGINAL_BYTES).expect("模拟其他笔记的归档原件");
    fs::write(&note_path, format!("![其他图片](<../{unofficial_path}>)\n"))
        .expect("尝试从同一工作区引用未获准的归档");
    assert_eq!(inspect().entries()[0].state, ReviewState::Skipped(SkipReason::UnsafePath));
    fs::write(&note_path, &merged).expect("恢复合并稿");

    let queued = enqueue_selection(store, catalog, source, &review, &[confirmed.note_id])
        .expect("仅显式批准所选笔记");
    assert_eq!(queued.len(), 1);
    let operations = outbox.operations(source).expect("读取审批后的写回队列");
    let [operation] = operations.as_slice() else { panic!("只应生成一条编辑操作") };
    assert_eq!(operation.note_id, confirmed.note_id);
    assert_eq!(operation.change.kind, ChangeKind::Edit);
    let [approved] = operation.change.revision.attachments.as_slice() else {
        panic!("审批后的修订须带原件上传计划");
    };
    assert_eq!(approved.name, archived.name);
    assert_eq!(approved.digest, archived.digest);
    assert_eq!(store.object(&approved.digest).expect("核对批准的原件"), ORIGINAL_BYTES);
    let prepared = prepare_bound_edit(store, confirmed, operation)
        .expect("构建条件编辑请求")
        .expect("合并稿需要更新 NAS 正文");
    assert_eq!(prepared.file_digests, [archived.digest.as_str()]);
    assert_eq!(prepared.request.files()[0].filename, archived.name);
    let fields = prepared.request.parameters();
    let reference = fields["attachment"][0]["ref"].as_str().expect("旧图生成新的引用标识");
    let html = fields["content"].as_str().expect("条件编辑包含新正文");
    assert!(html.contains(&format!("ref=\"{reference}\"")));
    assert_eq!(prepared.expected.attachments[0].digest, confirmed.resources[0].digest);
}

#[test]
fn a_later_conflict_keeps_and_can_reapply_an_image_from_an_earlier_merge() {
    use notora_sync::conflict::ConflictSide;
    use notora_sync::engine::{ConflictResolution, preserve_local_conflict_copy};

    let fixture = AttachmentFixture::new();
    let AttachmentFixture { workspace, catalog, store, source, .. } = &fixture;

    let read_conflict = || {
        store.conflict_snapshot(source, ATTACHED_NOTE).expect("读取冲突快照").expect("已记录冲突")
    };
    let use_draft = |reader: &StoragePressureReader,
                     version: &notora_sync::conflict::ConflictVersion,
                     markdown: &str| {
        let draft =
            store.save_merge_draft(source, version, None, markdown).expect("保存人工合并稿");
        fixture
            .resolution(reader)
            .resolve(version, ConflictResolution::UseMergeDraft(draft.revision))
            .expect("应用当前冲突的合并稿")
    };

    assert_eq!(
        fixture.pull_note(&StoragePressureReader::new(StoragePressureRevision::Original)),
        ItemState::Applied
    );
    let first = store.baselines(source).expect("读取最早基线").remove(0);
    let image = first.resources.first().expect("第一版包含原图");
    let image_path = workspace.root().join(&image.relative_path);
    let note_path = workspace.root().join(&first.relative_path);
    let first_markdown = fs::read_to_string(&note_path).expect("读取最早的图片链接");
    fs::write(&note_path, "本地编辑与远端替换发生冲突\n").expect("保存本地修改");
    let replacement = StoragePressureReader::new(StoragePressureRevision::Replacement);
    assert_eq!(fixture.pull_note(&replacement), ItemState::Conflict);
    let merged = format!("第一次合并保留旧图\n\n{first_markdown}");
    assert_eq!(use_draft(&replacement, &read_conflict().version, &merged), ItemState::Applied);

    fs::remove_file(&image_path).expect("合并后清掉旧图缓存");
    let next = StoragePressureReader::new(StoragePressureRevision::SimultaneousImageReplacement);
    assert_eq!(fixture.pull_note(&next), ItemState::Conflict);
    let conflict = read_conflict();
    let local = conflict.local.as_ref().expect("第二次冲突保留本机版本");
    assert_eq!(local.markdown, merged);
    assert_eq!(local.resources, std::slice::from_ref(image));
    assert!(!conflict.base.as_ref().expect("有共同基线").resources.contains(image));
    assert!(!conflict.remote.resources.contains(image));
    assert_eq!(fixture.pull_note(&next), ItemState::Conflict);
    assert_eq!(read_conflict().version, conflict.version);

    let local_doc = store
        .materialize_conflict_document(source, &conflict.version, ConflictSide::Local)
        .expect("离线打开第二次冲突的本机快照");
    let mirror = local_doc.ancestors().nth(2).expect("快照保留一个映射目录");
    assert_eq!(
        fs::read(mirror.join(&image.relative_path)).expect("读取快照中的旧图"),
        ORIGINAL_BYTES
    );
    let copy = preserve_local_conflict_copy(store, catalog, source, &conflict.version)
        .expect("离线将第二次冲突的本机版本另存为副本");
    assert_ne!(copy.note_id, first.note_id);
    let copy_markdown = fs::read_to_string(workspace.root().join(&copy.relative_path))
        .expect("读取保留本机修改的副本");
    let references =
        notora_core::extract_markdown_path_references(&copy.relative_path, &copy_markdown);
    let [reference] = references.as_slice() else { panic!("副本应引用唯一的原件") };
    assert_ne!(reference.target_relative_path, image.relative_path);
    assert_eq!(
        fs::read(workspace.root().join(&reference.target_relative_path))
            .expect("副本拥有独立的原件"),
        ORIGINAL_BYTES
    );
    assert!(!image_path.exists());
    let final_draft = format!("第二次合并仍保留旧图\n\n{merged}");
    assert_eq!(use_draft(&next, &conflict.version, &final_draft), ItemState::Applied);
    assert_eq!(fs::read(image_path).expect("第二次合并在原路径恢复旧图"), ORIGINAL_BYTES);
    assert_eq!(fs::read_to_string(note_path).expect("保持第二次合并原文"), final_draft);
    let confirmed = store.baselines(source).expect("读取最后的 NAS 基线").remove(0);
    assert_eq!(confirmed.note_id, first.note_id);
    assert_eq!(confirmed.resources, conflict.remote.resources);
}

#[test]
fn remote_attachment_removal_preserves_a_local_replacement_and_rejects_a_stale_choice() {
    use notora_sync::engine::{ConflictResolution, Error};

    let fixture = AttachmentFixture::new();
    let AttachmentFixture { workspace, store, source, .. } = &fixture;

    let original = StoragePressureReader::new(StoragePressureRevision::Original);
    fixture.job(&original).retry(ATTACHED_NOTE, |_| {}).expect("导入原附件和正文");
    let base = store.baselines(source).expect("读取共同基线").remove(0);
    let path = workspace.root().join(&base.relative_path);
    let replacement_path = path.with_file_name("本地替换.png");
    fs::write(&replacement_path, UPDATED_BYTES).expect("保存新的本地附件文件");
    let local = "![本机已替换图片](本地替换.png)\n";
    fs::write(&path, local).expect("改用本地的新附件");

    let removed = StoragePressureReader::new(StoragePressureRevision::RemovedAttachment);
    let report =
        fixture.job(&removed).retry(ATTACHED_NOTE, |_| {}).expect("拉取 NAS 删除附件的版本");
    assert_eq!(report.items[0].state, ItemState::Conflict);
    let snapshot =
        || store.conflict_snapshot(source, ATTACHED_NOTE).expect("读取冲突").expect("仍有冲突");
    let prior = snapshot();
    assert!(prior.remote.resources.is_empty());
    let first = prior.local.as_ref().expect("保留本地编辑").resources[0].digest.clone();
    assert_eq!(store.object(&first).expect("归档本地替换后的原件"), UPDATED_BYTES);
    assert_eq!(store.object(&base.resources[0].digest).expect("归档共同基线"), ORIGINAL_BYTES);

    fs::write(&replacement_path, SAME_SIZE_REPLACEMENT).expect("确认前再次替换同大小的文件");
    let resolution = fixture.resolution(&removed);
    assert!(matches!(
        resolution.resolve(&prior.version, ConflictResolution::AdoptRemote),
        Err(Error::ConflictLocalChanged)
    ));
    assert_eq!(fs::read_to_string(&path).expect("旧确认不覆盖本机正文"), local);

    fixture.job(&removed).retry(ATTACHED_NOTE, |_| {}).expect("核对当前附件字节");
    let current = snapshot();
    assert_ne!(prior.version, current.version);
    assert_eq!(
        resolution
            .resolve(&current.version, ConflictResolution::AdoptRemote)
            .expect("采用新核对的 NAS 版本"),
        ItemState::Applied
    );
    assert_eq!(store.baselines(source).expect("读取采用后的基线")[0].note_id, base.note_id);
    let archived = store
        .conflict_snapshot_at(source, &prior.version)
        .expect("读取历史记录")
        .expect("保留旧本地附件版本");
    assert_eq!(archived.local.expect("历史本地正文").resources[0].digest, first);
    assert_eq!(fs::read(replacement_path).expect("保留用户另存的本地原件"), SAME_SIZE_REPLACEMENT);
}

#[test]
fn simultaneous_attachment_additions_require_a_unique_match_to_the_saved_files() {
    use notora_sync::outbox::Outbox;
    use notora_sync::writeback_review::{ReviewState, enqueue_selection, preview};

    for (revision, image_bytes, replacement, state) in [
        (StoragePressureRevision::SimultaneousAddition, UPDATED_BYTES, None, ItemState::Applied),
        (
            StoragePressureRevision::SimultaneousAddition,
            SAME_SIZE_REPLACEMENT.as_slice(),
            None,
            ItemState::Conflict,
        ),
        (
            StoragePressureRevision::AmbiguousSimultaneousAddition,
            UPDATED_BYTES,
            None,
            ItemState::Conflict,
        ),
        (
            StoragePressureRevision::SimultaneousAddition,
            UPDATED_BYTES,
            Some(SAME_SIZE_REPLACEMENT.as_slice()),
            ItemState::Conflict,
        ),
    ] {
        let fixture = AttachmentFixture::new();
        let AttachmentFixture { workspace, catalog, store, source, control, .. } = &fixture;

        assert_eq!(
            fixture.pull_revision(StoragePressureRevision::BeforeSimultaneousAddition),
            ItemState::Applied
        );
        let base = store.baselines(source).expect("读取基线").remove(0);
        let path = workspace.root().join(&base.relative_path);
        let image_path = path.with_file_name(SHARED_IMAGE_NAME);
        fs::write(&image_path, image_bytes).expect("本机独立添加图片");
        fs::write(path.with_file_name(SHARED_FILE_NAME), SHARED_FILE_BYTES)
            .expect("本机独立添加 PDF");
        let saved = format!(
            "__第2版__ ![图片]({SHARED_IMAGE_NAME}) ![图片]({SHARED_IMAGE_NAME})\n\n[材料]({SHARED_FILE_NAME})\n"
        );
        fs::write(&path, &saved).expect("保存图片的重复引用和普通附件链接");
        let queued = Outbox::open(store).expect("打开本机发送队列");
        let review = preview(store, catalog, source, "book").expect("预览已保存修订");
        let selection = enqueue_selection(store, catalog, source, &review, &[base.note_id])
            .expect("批准附件保存");
        assert!(selection[0].operation.is_ok());

        if state == ItemState::Applied || replacement.is_some() {
            control.protect([base.note_id]);
            assert_eq!(fixture.pull_revision(revision), ItemState::Deferred);
            assert_eq!(queued.operations(source).expect("暂存后队列仍在").len(), 1);
            if let Some(replacement) = replacement {
                fs::write(&image_path, replacement).expect("暂存后更换同大小附件");
            }
            control.protect([]);
        }
        assert_eq!(fixture.pull_revision(revision), state);
        assert_eq!(fs::read_to_string(&path).expect("核对本机原始路径和 Markdown"), saved);
        assert_eq!(
            fs::read(&image_path).expect("核对原件的新旧字节"),
            replacement.unwrap_or(image_bytes)
        );
        let confirmed = store.baselines(source).expect("读取本轮基线").remove(0);
        if state == ItemState::Conflict {
            assert_eq!(confirmed, base);
            assert_eq!(store.conflicts(source).expect("读取冲突").len(), 1);
            assert_eq!(queued.operations(source).expect("存在冲突时队列仍在").len(), 1);
            continue;
        }

        assert_eq!(confirmed.note_id, base.note_id);
        assert_eq!(confirmed.version, "2");
        assert_eq!(confirmed.local_attachment_aliases.len(), 2);
        let aliases: std::collections::BTreeSet<_> = confirmed
            .local_attachment_aliases
            .iter()
            .map(|alias| (alias.remote_file_id.as_str(), alias.remote_reference.as_str()))
            .collect();
        assert_eq!(aliases, [("original-image", "picture"), ("shared-pdf", "")].into());
        assert!(store.conflicts(source).expect("读取冲突").is_empty());
        assert!(queued.operations(source).expect("已确认附件无需再发送").is_empty());
        let review = preview(store, catalog, source, "book").expect("预览后续写回");
        assert_eq!(review.entries()[0].state, ReviewState::Unchanged);
    }
}

#[test]
fn simultaneous_attachment_replacement_rebinds_the_existing_local_path() {
    use notora_sync::outbox::Outbox;
    use notora_sync::writeback_review::{ReviewState, enqueue_selection, preview};

    for (revision, name, replacement, file_id, matches_remote) in [
        (
            StoragePressureRevision::SimultaneousImageReplacement,
            SHARED_IMAGE_NAME,
            SAME_SIZE_REPLACEMENT.as_slice(),
            "replacement-image",
            true,
        ),
        (
            StoragePressureRevision::SimultaneousFileReplacement,
            SHARED_FILE_NAME,
            REPLACED_FILE_BYTES.as_slice(),
            "replacement-pdf",
            true,
        ),
        (
            StoragePressureRevision::SimultaneousImageReplacement,
            SHARED_IMAGE_NAME,
            SAME_SIZE_REPLACEMENT.as_slice(),
            "replacement-image",
            false,
        ),
    ] {
        let fixture = AttachmentFixture::new();
        let AttachmentFixture { workspace, catalog, store, source, .. } = &fixture;

        assert_eq!(
            fixture.pull_revision(StoragePressureRevision::BeforeSimultaneousAddition),
            ItemState::Applied
        );
        let initial = store.baselines(source).expect("读取无附件基线").remove(0);
        let path = workspace.root().join(&initial.relative_path);
        fs::write(path.with_file_name(SHARED_IMAGE_NAME), UPDATED_BYTES).expect("添加原图片");
        fs::write(path.with_file_name(SHARED_FILE_NAME), SHARED_FILE_BYTES).expect("添加普通原件");
        let saved = format!(
            "__第2版__ ![图片]({SHARED_IMAGE_NAME}) ![图片]({SHARED_IMAGE_NAME})\n\n[材料]({SHARED_FILE_NAME})\n"
        );
        fs::write(&path, &saved).expect("保留两处图像及普通附件链接");
        assert_eq!(
            fixture.pull_revision(StoragePressureRevision::SimultaneousAddition),
            ItemState::Applied
        );
        let base = store.baselines(source).expect("读取有附件基线").remove(0);
        assert_eq!(base.local_attachment_aliases.len(), 2);
        let local_path = path.with_file_name(name);
        let different = vec![b'X'; replacement.len()];
        let local_bytes = if matches_remote { replacement } else { &different };
        fs::write(&local_path, local_bytes).expect("仅替换本地附件字节");
        let review = preview(store, catalog, source, "book").expect("预览仅附件变化");
        let selections = enqueue_selection(store, catalog, source, &review, &[base.note_id])
            .expect("批准附件替换");
        let [selection] = selections.as_slice() else {
            panic!("队列包含单一附件替换项")
        };
        assert!(selection.operation.is_ok());
        let outbox = Outbox::open(store).expect("打开待发送队列");
        let expected_state = if matches_remote { ItemState::Applied } else { ItemState::Conflict };
        assert_eq!(fixture.pull_revision(revision), expected_state);
        assert_eq!(fs::read_to_string(&path).expect("本机正文原样保留"), saved);
        assert_eq!(fs::read(&local_path).expect("本机附件原样保留"), local_bytes);
        let current = store.baselines(source).expect("读取结果基线").remove(0);
        if !matches_remote {
            assert_eq!(current, base);
            assert_eq!(outbox.operations(source).expect("保留未发送更改").len(), 1);
            assert_eq!(store.conflicts(source).expect("保留原件分歧").len(), 1);
            continue;
        }
        assert_eq!(current.version, "3");
        assert_eq!(current.note_id, base.note_id);
        assert_eq!(current.local_attachment_aliases.len(), 2);
        let alias = current
            .local_attachment_aliases
            .iter()
            .find(|alias| workspace.root().join(&alias.local_path) == local_path)
            .expect("原路径保存替换后的绑定");
        assert_eq!(alias.remote_file_id, file_id);
        assert_eq!(alias.digest, blake3::hash(replacement).to_hex().as_str());
        assert_eq!(current.resources.len(), 3);
        assert!(base.resources.iter().all(|old| current.resources.contains(old)));
        assert!(outbox.operations(source).expect("已核对替换无需再发送").is_empty());
        assert_eq!(
            preview(store, catalog, source, "book").expect("查看后续写回").entries()[0].state,
            ReviewState::Unchanged
        );
    }
}

#[test]
fn identical_saved_images_keep_repeated_references_and_archived_bytes() {
    let fixture = AttachmentFixture::new();
    let AttachmentFixture { workspace, store, source, .. } = &fixture;

    assert_eq!(fixture.pull_revision(StoragePressureRevision::Original), ItemState::Applied);
    let base = store.baselines(source).expect("读取基线").remove(0);
    let path = workspace.root().join(&base.relative_path);
    let original = fs::read_to_string(&path).expect("读取含图片的正文");
    let references = notora_core::extract_markdown_path_references(&base.relative_path, &original);
    let [reference] = references.as_slice() else { panic!("原文含一处图片") };
    let image = &original[reference.source_byte_range.clone()];
    let edited = format!("__第2版__ {image} {image}\n");
    fs::write(&path, &edited).expect("另写 Markdown 定界符并引用同一图片两次");
    assert_eq!(
        fixture.pull_revision(StoragePressureRevision::MatchingAttachment),
        ItemState::Applied
    );
    let confirmed = store.baselines(source).expect("推进共同基线").remove(0);
    assert_eq!(confirmed.version, "2");
    assert_eq!(confirmed.resources, base.resources);
    assert_eq!(
        fs::read(workspace.root().join(&confirmed.resources[0].relative_path)).expect("读取原件"),
        ORIGINAL_BYTES
    );
    assert_eq!(fs::read_to_string(path).expect("读取本机正文"), edited);
    assert!(store.conflicts(source).expect("检查冲突记录").is_empty());
}

#[test]
fn identical_markdown_does_not_adopt_a_different_standalone_attachment() {
    let fixture = AttachmentFixture::new();
    let AttachmentFixture { workspace, store, source, .. } = &fixture;

    let run = |revision| {
        fixture
            .job(&StoragePressureReader {
                inline_image: false,
                ..StoragePressureReader::new(revision)
            })
            .retry(ATTACHED_NOTE, |_| {})
            .expect("核对合成笔记")
    };
    assert_eq!(run(StoragePressureRevision::Original).items[0].state, ItemState::Applied);
    let base = store.baselines(source).expect("读取基线").remove(0);
    let path = workspace.root().join(&base.relative_path);
    fs::write(&path, "第2版\n").expect("本机保存与远端相同的正文");
    assert_eq!(run(StoragePressureRevision::Replacement).items[0].state, ItemState::Conflict);
    assert_eq!(
        store.baselines(source).expect("附件不同，基线保持旧版"),
        std::slice::from_ref(&base)
    );
    let conflict =
        store.conflict_snapshot(source, ATTACHED_NOTE).expect("读取冲突").expect("留待用户处理");
    assert_eq!(conflict.base.expect("保留原附件").resources[0], base.resources[0]);
    assert_eq!(
        store.object(&conflict.remote.resources[0].digest).expect("保留新版附件"),
        UPDATED_BYTES
    );
}

#[test]
fn identical_saved_content_advances_the_baseline_without_rewriting_local_markdown() {
    exercise_saved_content(false);
}

#[test]
fn activation_only_revision_preserves_the_local_edit_and_advances_its_queue() {
    exercise_saved_content(true);
}

fn exercise_saved_content(activation_only: bool) {
    use notora_sync::outbox::{Change, ChangeKind, Outbox, RemoteRevision, SavedRevision};
    let directory = tempfile::tempdir().expect("创建临时工作区");
    let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
    let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
        .expect("打开笔记目录");
    let store = Store::open(&workspace).expect("打开同步库");
    let source = store.select_source("https://nas.example", "tester").expect("保存测试来源");
    store
        .save_mapping(
            &source,
            &Mapping { notebook_id: "notebook-1".into(), directory: "会议".into() },
        )
        .expect("建立映射");
    let reader = FixtureReader {
        version: Cell::new(1),
        detail_requests: Cell::new(0),
        title: RefCell::new("周会".into()),
        disposition: Cell::new(Disposition::Active),
        body: RefCell::new("<p>旧正文</p>".into()),
    };
    let control = PullControl::default();
    let run = || {
        pull(&workspace, &catalog, &store, &source, &reader, &control, |_| {}).expect("完成拉取")
    };
    assert_eq!(run().items[0].state, ItemState::Applied);
    let base = store.baselines(&source).expect("读取基线").remove(0);
    let path = workspace.root().join(&base.relative_path);
    let local_markdown = "两端都保存的 __加粗__ 正文\n";
    fs::write(&path, local_markdown).expect("保存带下划线定界符的 Markdown");
    let outbox = Outbox::open(&store).expect("打开本机发送队列");
    let queue = |binding: &notora_sync::engine::Baseline, markdown: &str| {
        outbox
            .enqueue(
                &source,
                binding.note_id,
                Change {
                    kind: ChangeKind::Edit,
                    notebook_id: binding.notebook_id.clone(),
                    base: Some(RemoteRevision {
                        notebook_id: binding.notebook_id.clone(),
                        object_id: binding.object_id.clone(),
                        version: binding.version.clone(),
                    }),
                    revision: SavedRevision {
                        title: binding.title.clone(),
                        markdown_digest: store
                            .put_object(markdown.as_bytes())
                            .expect("保存批准正文"),
                        attachments: Vec::new(),
                    },
                },
            )
            .expect("登记待发送保存")
    };
    let queued = queue(&base, local_markdown);
    reader.version.set(2);
    if activation_only {
        assert_eq!(run().items[0].state, ItemState::LocalOnly);
        assert!(store.conflicts(&source).expect("读取冲突").is_empty());
        let refreshed = store.baselines(&source).expect("刷新远端版本").remove(0);
        assert_eq!(refreshed.version, "2");
        assert_eq!(refreshed.markdown, base.markdown);
        let pending = outbox.operations(&source).expect("保留本地保存").remove(0);
        assert_eq!(pending.id, queued.id);
        assert_eq!(pending.change.base.expect("新版本").version, "2");
        assert_eq!(fs::read_to_string(&path).expect("本机正文"), local_markdown);
        reader.version.set(3);
        reader.body.replace("<p>真正的远端编辑</p>".into());
        assert_eq!(run().items[0].state, ItemState::Conflict);
        reader.version.set(4);
        reader.body.replace("<p>旧正文</p>".into());
        assert_eq!(run().items[0].state, ItemState::LocalOnly);
        assert!(store.conflicts(&source).expect("误报不再保留").is_empty());
        reader.version.set(5);
        reader.body.replace("<p>又一处远端编辑</p>".into());
        assert_eq!(run().items[0].state, ItemState::Conflict);
        reader.version.set(6);
        reader.body.replace("<p>两端都保存的 <strong>加粗</strong> 正文</p>".into());
        assert_eq!(run().items[0].state, ItemState::Applied);
        assert!(store.conflicts(&source).expect("内容一致后解除冲突").is_empty());
        assert!(outbox.operations(&source).expect("结清相同内容").is_empty());
        assert_eq!(fs::read_to_string(&path).expect("保留 Markdown 写法"), local_markdown);
        return;
    }
    let remote_html = "<p>两端都保存的 <strong>加粗</strong> 正文</p>";
    reader.body.replace(remote_html.into());
    control.protect([base.note_id]);
    assert_eq!(run().items[0].state, ItemState::Deferred);
    assert_eq!(outbox.operations(&source).expect("暂存不结清队列"), std::slice::from_ref(&queued));
    assert_eq!(store.baselines(&source).expect("保持旧基线"), std::slice::from_ref(&base));
    control.protect([]);

    let database =
        rusqlite::Connection::open(workspace.metadata_directory().join("sync/state.sqlite3"))
            .expect("开启本机故障注入连接");
    database
        .execute_batch(
            "CREATE TRIGGER reject_new_binding BEFORE UPDATE ON bindings
         BEGIN SELECT RAISE(ABORT, 'injected binding persistence failure'); END;",
        )
        .expect("模拟基线提交失败");
    assert!(matches!(run().items[0].state, ItemState::Failed(_)));
    assert_eq!(
        outbox.operations(&source).expect("发布失败回滚队列结清"),
        std::slice::from_ref(&queued)
    );
    assert_eq!(store.baselines(&source).expect("发布失败保持旧基线"), std::slice::from_ref(&base));
    database.execute_batch("DROP TRIGGER reject_new_binding").expect("恢复正常提交");

    assert_eq!(run().items[0].state, ItemState::Applied);
    let confirmed = store.baselines(&source).expect("读取更新后的基线").remove(0);
    assert_eq!(confirmed.version, "2");
    assert_eq!(confirmed.note_id, base.note_id);
    assert_eq!(confirmed.relative_path, base.relative_path);
    assert_eq!(store.object(&confirmed.html).expect("保留远端原始 HTML"), remote_html.as_bytes());
    assert_eq!(
        store.object(confirmed.expected_local_markdown()).expect("保留本机 Markdown"),
        local_markdown.as_bytes()
    );
    assert_eq!(fs::read_to_string(&path).expect("读取活动笔记"), local_markdown);
    assert_eq!(run().items[0].state, ItemState::Unchanged);
    assert!(store.conflicts(&source).expect("检查冲突记录").is_empty());
    assert!(outbox.operations(&source).expect("共同基线发布后结清队列").is_empty());

    let next_markdown = "后来两端都保存的 __加粗__ 正文\n";
    let next = queue(&confirmed, next_markdown);
    fs::write(&path, next_markdown).expect("再保存一次本机正文");
    reader.version.set(3);
    reader.body.replace("<p>后来两端都保存的 <strong>加粗</strong> 正文</p>".into());
    control.protect([base.note_id]);
    assert_eq!(run().items[0].state, ItemState::Deferred);
    let different = queue(&confirmed, "暂存期间获批的另一份本机正文\n");
    assert_eq!(different.id, next.id, "连续保存可复用同一操作 ID");
    control.protect([]);
    assert_eq!(run().items[0].state, ItemState::Applied);
    let confirmed = store.baselines(&source).expect("读取再次推进的基线").remove(0);
    assert_eq!(outbox.operations(&source).expect("另一份批准正文仍保留"), [different]);

    fs::write(&path, "第三次都保存的 __加粗__ 正文\n").expect("保存更新的正文");
    reader.version.set(4);
    reader.title.replace("只在远端修改的标题".into());
    reader.body.replace("<p>第三次都保存的 <strong>加粗</strong> 正文</p>".into());
    assert_eq!(run().items[0].state, ItemState::Conflict);
    assert_eq!(store.baselines(&source).expect("标题有分歧时保持旧基线"), [confirmed]);
}

#[test]
fn pulls_incrementally_preserve_note_identity_and_both_sides_of_conflict() {
    let directory = tempfile::tempdir().expect("workspace fixture should exist");
    let workspace = Workspace::open_or_initialize(directory.path()).expect("workspace opens");
    let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
        .expect("catalog opens");
    let store = Store::open(&workspace).expect("store opens");
    let source = store.select_source("https://nas.example:5001", "reader").expect("source selects");
    store
        .save_mapping(
            &source,
            &Mapping { notebook_id: "notebook-1".to_owned(), directory: PathBuf::from("会议") },
        )
        .expect("mapping is saved");
    let reader = FixtureReader {
        version: Cell::new(1),
        detail_requests: Cell::new(0),
        title: RefCell::new("周会".to_owned()),
        disposition: Cell::new(Disposition::Active),
        body: RefCell::new("<h1>议程</h1><p>第一版</p>".to_owned()),
    };
    let control = PullControl::default();
    let run = || {
        pull(&workspace, &catalog, &store, &source, &reader, &control, |_| {})
            .expect("pull completes")
    };

    assert_eq!(run().items[0].state, ItemState::Applied);
    let notes = catalog.active_notes().expect("catalog loads");
    assert_eq!(notes.len(), 1);
    let note = &notes[0];
    let path = workspace.root().join(&note.relative_path);
    assert_eq!(note.title, "周会");
    assert!(fs::read_to_string(&path).expect("note is present").starts_with("# 议程"));
    assert_eq!(run().items[0].state, ItemState::Unchanged);
    assert_eq!(reader.detail_requests.get(), 1);

    reader.title.replace("新标题".to_owned());
    reader.version.set(2);
    control.protect([note.note_id]);
    assert_eq!(run().items[0].state, ItemState::Deferred);
    assert_eq!(
        notora_sync::engine::recover_published(&workspace, &catalog)
            .expect("recovery finds no applied body"),
        0
    );
    assert_eq!(
        catalog.active_note(note.note_id).expect("catalog loads").expect("note exists").title,
        "周会"
    );

    reader.title.replace("周会".to_owned());
    reader.version.set(3);
    reader.body.replace("<p>第二版</p>".to_owned());
    control.protect([note.note_id]);
    assert_eq!(run().items[0].state, ItemState::Deferred);
    assert!(fs::read_to_string(&path).expect("note remains present").contains("第一版"));
    control.protect([]);
    assert_eq!(run().items[0].state, ItemState::Applied);
    assert_eq!(catalog.active_notes().expect("catalog loads")[0].note_id, note.note_id);
    assert!(fs::read_to_string(&path).expect("note is present").contains("第二版"));

    fs::write(&path, "本地改过\n").expect("local editing succeeds");
    assert_eq!(run().items[0].state, ItemState::LocalOnly);
    reader.version.set(4);
    reader.body.replace("<p>远端也修改</p>".to_owned());
    assert_eq!(run().items[0].state, ItemState::Conflict);
    assert_eq!(fs::read_to_string(&path).expect("local version remains"), "本地改过\n");
    let conflict = store.conflicts(&source).expect("conflicts load").pop().expect("conflict saved");
    let remote = store.object(&conflict.remote.markdown).expect("remote version preserved");
    let export = store
        .export_conflict(&source, &conflict.remote.object_id)
        .expect("conflict snapshots export");
    assert_eq!(
        fs::read_to_string(export.join("本地.md")).expect("local snapshot exports"),
        "本地改过\n"
    );
    assert_eq!(fs::read(export.join("远端.md")).expect("remote snapshot exports"), remote);
    assert!(export.join("共同基线.md").is_file());
    assert!(std::str::from_utf8(&remote).expect("markdown is UTF-8").contains("远端也修改"));

    reader.version.set(5);
    reader.body.replace("<p>远端第三次修改</p>".to_owned());
    assert_eq!(run().items[0].state, ItemState::Conflict);
    let current = store.conflicts(&source).expect("conflicts load").pop().expect("conflict saved");
    assert_eq!(current.remote.version, "5");
    assert_eq!(current.base, conflict.base);
    assert_eq!(current.local, conflict.local);
    fs::write(&path, "冲突后继续保存\n").expect("可继续编辑本地文件");
    let details_before = reader.detail_requests.get();
    assert_eq!(run().items[0].state, ItemState::Conflict);
    assert_eq!(reader.detail_requests.get(), details_before, "本地新修订无需重新请求相同版本");
    let local_update = store.conflicts(&source).expect("冲突可读取").remove(0);
    let local_digest = local_update.local.as_deref().expect("已存新的本地版本");
    assert_eq!(
        store.object(local_digest).expect("可读取最新本地快照"),
        "冲突后继续保存\n".as_bytes()
    );

    reader.body.replace("<p>同版本号下的新远端正文</p>".to_owned());
    let report = notora_sync::engine::PullJob {
        workspace: &workspace,
        catalog: &catalog,
        store: &store,
        source: &source,
        reader: &reader,
        control: &control,
    }
    .retry("note-1", |_| {})
    .expect("可重新核对相同版本号的冲突");
    assert_eq!(report.items[0].state, ItemState::Conflict);
    let current = store.conflicts(&source).expect("冲突可读取").remove(0);
    assert!(
        String::from_utf8(store.object(&current.remote.markdown).expect("读取当前远端正文"))
            .expect("正文为 UTF-8")
            .contains("同版本号下的新远端正文")
    );
    reader.disposition.set(Disposition::Recycled);
    reader.version.set(6);
    assert_eq!(run().items[0].state, ItemState::Conflict);
    let recycled =
        store.conflicts(&source).expect("conflicts load").pop().expect("recycle conflict retained");
    assert_eq!(recycled.remote_state, ConflictRemoteState::Recycled);
    assert_eq!(recycled.remote.version, "6");
    assert_eq!(recycled.remote.markdown, current.remote.markdown);
    assert_eq!(store.object(&conflict.remote.markdown).expect("previous snapshot remains"), remote);
    assert_eq!(fs::read_to_string(&path).expect("local version remains"), "冲突后继续保存\n");
    assert_eq!(catalog.active_notes().expect("catalog loads").len(), 1);

    use notora_sync::engine::{ConflictResolution, ConflictResolutionJob};
    reader.disposition.set(Disposition::Active);
    reader.version.set(7);
    reader.body.replace("<p>恢复后的正文</p>".to_owned());
    assert_eq!(run().items[0].state, ItemState::Conflict);
    let latest = store
        .conflict_snapshot(&source, "note-1")
        .expect("冲突可读取")
        .expect("存在活动冲突")
        .version;
    let job = ConflictResolutionJob {
        workspace: &workspace,
        catalog: &catalog,
        store: &store,
        source: &source,
        reader: &reader,
        control: &control,
    };
    let draft =
        store.save_merge_draft(&source, &latest, None, "人工合并后的正文\n").expect("可保存草稿");
    reader.version.set(8);
    assert!(job.resolve(&latest, ConflictResolution::UseMergeDraft(draft.revision)).is_err());
    assert_eq!(fs::read_to_string(&path).expect("内容仍在"), "冲突后继续保存\n");
    assert_eq!(run().items[0].state, ItemState::Conflict);
    let latest = store
        .conflict_snapshot(&source, "note-1")
        .expect("冲突可读取")
        .expect("存在活动冲突")
        .version;
    let draft = store
        .save_merge_draft(&source, &latest, None, "人工合并后的正文\n")
        .expect("可保存新版草稿");
    assert_eq!(
        job.resolve(&latest, ConflictResolution::UseMergeDraft(draft.revision))
            .expect("合并稿可应用"),
        ItemState::Applied
    );
    assert_eq!(fs::read_to_string(&path).expect("合并后的正文仍在"), "人工合并后的正文\n");
    assert_eq!(run().items[0].state, ItemState::LocalOnly);
    assert!(store.conflict_history(&source, "note-1").expect("历史可读取").contains(&latest));

    reader.version.set(9);
    reader.body.replace("<p>选择采用的远端正文</p>".to_owned());
    assert_eq!(run().items[0].state, ItemState::Conflict);
    let latest = store
        .conflict_snapshot(&source, "note-1")
        .expect("冲突可读取")
        .expect("存在活动冲突")
        .version;
    control.protect([note.note_id]);
    assert_eq!(
        job.resolve(&latest, ConflictResolution::AdoptRemote).expect("打开时延后"),
        ItemState::Deferred
    );
    control.protect([]);
    assert_eq!(
        job.resolve(&latest, ConflictResolution::AdoptRemote).expect("采用远端"),
        ItemState::Applied
    );
    assert!(fs::read_to_string(&path).expect("正文仍在").contains("选择采用的远端正文"));
    assert_eq!(catalog.active_notes().expect("目录可读取")[0].note_id, note.note_id);
    assert_eq!(store.conflict_history_ids(&source).expect("历史可查到"), ["note-1"]);

    reader.title.replace("同版本号下的新标题".to_owned());
    assert_eq!(run().items[0].state, ItemState::Applied);
    assert_eq!(
        catalog.active_note(note.note_id).expect("目录可读").expect("笔记仍在").title,
        "同版本号下的新标题"
    );

    use notora_core::note_command::{MoveNoteRequest, NoteCommand, execute_note_command};
    use notora_sync::engine::{DetachOutcome, confirm_detach};
    use notora_sync::writeback_lifecycle::{
        Decision, LifecyclePolicy, LifecycleRequest, RemoteEvidence, plan,
    };
    fs::create_dir(workspace.root().join("归档")).expect("创建映射外目录");
    let moved = execute_note_command(
        &workspace,
        &catalog,
        NoteCommand::Move(MoveNoteRequest {
            note_id: note.note_id,
            target_directory: PathBuf::from("归档"),
        }),
    )
    .expect("笔记移出映射");
    reader.version.set(10);
    reader.body.replace("<p>移动后保存的远端正文</p>".to_owned());
    assert_eq!(run().items[0].state, ItemState::Conflict);
    let before_detach = store
        .conflict_snapshot(&source, "note-1")
        .expect("能读取冲突")
        .expect("移动冲突仍有效")
        .version;
    store.remove_mapping(&source, "notebook-1").expect("移除映射");
    assert!(job.resolve(&before_detach, ConflictResolution::AdoptRemote).is_err());
    store
        .save_mapping(
            &source,
            &Mapping { notebook_id: "notebook-1".to_owned(), directory: PathBuf::from("会议") },
        )
        .expect("重新保存映射");
    let baseline = store.baselines(&source).expect("绑定可读取").remove(0);
    let policy = LifecyclePolicy::default();
    let request = || LifecycleRequest {
        store: &store,
        catalog: &catalog,
        source: &source,
        baseline: &baseline,
        policy: &policy,
        remote: RemoteEvidence::NotListed,
    };
    let Decision::Detach(expected) = plan(request()).expect("预览解除绑定") else {
        panic!("移出后应提示解除绑定")
    };
    assert_eq!(
        confirm_detach(request(), &expected).expect("可确认解除绑定"),
        DetachOutcome::Detached
    );
    assert_eq!(
        confirm_detach(request(), &expected).expect("可重复确认"),
        DetachOutcome::AlreadyDetached
    );
    assert!(run().items.is_empty(), "后续拉取不能重新导入已解除的远端对象");
    assert!(store.conflicts(&source).expect("能查询活动冲突").is_empty());
    assert!(
        store.conflict_history(&source, "note-1").expect("能查询历史").contains(&before_detach)
    );
    assert!(job.resolve(&before_detach, ConflictResolution::AdoptRemote).is_err());
    assert!(
        fs::read_to_string(workspace.root().join(moved.note.relative_path))
            .expect("移动后的本地文件保留")
            .contains("选择采用的远端正文")
    );
    assert_eq!(catalog.active_notes().expect("目录可读取").len(), 1);
}

#[test]
fn recovery_finishes_a_published_note_before_indexing_can_assign_a_different_id() {
    let directory = tempfile::tempdir().expect("workspace fixture should exist");
    let workspace = Workspace::open_or_initialize(directory.path()).expect("workspace opens");
    let catalog_path = workspace.metadata_directory().join("catalog.sqlite3");
    let catalog = Catalog::open(&catalog_path).expect("catalog opens");
    let store = Store::open(&workspace).expect("store opens");
    let source = store.select_source("https://nas.example", "reader").expect("source selects");
    store
        .save_mapping(
            &source,
            &Mapping { notebook_id: "notebook-1".to_owned(), directory: PathBuf::from("会议") },
        )
        .expect("mapping is saved");
    let reader = FixtureReader {
        version: Cell::new(1),
        detail_requests: Cell::new(0),
        title: RefCell::new("周会".to_owned()),
        disposition: Cell::new(Disposition::Active),
        body: RefCell::new("<p>正文</p>".to_owned()),
    };
    let database =
        rusqlite::Connection::open(workspace.metadata_directory().join("sync/state.sqlite3"))
            .expect("sync database opens for the interruption fixture");
    database.execute_batch("CREATE TRIGGER interrupt_commit BEFORE INSERT ON bindings BEGIN SELECT RAISE(ABORT, 'fixture interruption'); END;")
        .expect("interruption trigger installs");
    let report =
        pull(&workspace, &catalog, &store, &source, &reader, &PullControl::default(), |_| {})
            .expect("round reports the interrupted item");
    assert!(matches!(report.items[0].state, ItemState::Failed(_)));
    let persisted = catalog.active_notes().expect("published note is indexed").remove(0);
    drop(catalog);
    fs::remove_file(&catalog_path).expect("fixture removes the uncommitted catalog");
    database.execute_batch("DROP TRIGGER interrupt_commit").expect("interruption ends");
    let catalog = Catalog::open(&catalog_path).expect("catalog reopens");

    assert_eq!(
        notora_sync::engine::recover_published(&workspace, &catalog).expect("recovery completes"),
        1
    );
    notora_core::scan_workspace(&workspace, &catalog).expect("index scan succeeds");
    assert_eq!(catalog.active_notes().expect("catalog opens")[0].note_id, persisted.note_id);
    assert_eq!(store.baselines(&source).expect("baseline commits")[0].note_id, persisted.note_id);
}

#[test]
fn retrying_one_object_does_not_download_another_object() {
    struct TwoNotes(FixtureReader);
    impl Reader for TwoNotes {
        fn list(&self) -> io::Result<Vec<Listing>> {
            let first = self.0.listing();
            let second = Listing { object_id: "not-requested".to_owned(), ..first.clone() };
            Ok(vec![first, second])
        }

        fn detail(&self, listing: &Listing) -> io::Result<Detail> {
            assert_eq!(listing.object_id, "note-1", "retry only reads the selected detail");
            self.0.detail(listing)
        }

        fn download(
            &self,
            note: &Detail,
            attachment: &Attachment,
            output: &mut dyn Write,
        ) -> io::Result<()> {
            self.0.download(note, attachment, output)
        }
    }
    let directory = tempfile::tempdir().expect("workspace fixture should exist");
    let workspace = Workspace::open_or_initialize(directory.path()).expect("workspace opens");
    let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
        .expect("catalog opens");
    let store = Store::open(&workspace).expect("store opens");
    let source = store.select_source("https://nas.example", "reader").expect("source selects");
    store
        .save_mapping(
            &source,
            &Mapping { notebook_id: "notebook-1".to_owned(), directory: PathBuf::from("Notes") },
        )
        .expect("mapping is saved");
    let reader = TwoNotes(FixtureReader {
        version: Cell::new(1),
        detail_requests: Cell::new(0),
        title: RefCell::new("周会".to_owned()),
        disposition: Cell::new(Disposition::Active),
        body: RefCell::new("<p>正文</p>".to_owned()),
    });
    let report = notora_sync::engine::PullJob {
        workspace: &workspace,
        catalog: &catalog,
        store: &store,
        source: &source,
        reader: &reader,
        control: &PullControl::default(),
    }
    .retry("note-1", |_| {})
    .expect("one item retries");
    assert_eq!(report.items.len(), 1);
    assert_eq!(report.items[0].state, ItemState::Applied);
    assert_eq!(reader.0.detail_requests.get(), 1);
}

#[test]
fn root_mapping_publishes_into_root_and_updates_a_note_moved_to_a_child_directory() {
    use notora_core::note_command::{MoveNoteRequest, NoteCommand, execute_note_command};
    use notora_sync::engine::{ConflictResolution, ConflictResolutionJob};

    let directory = tempfile::tempdir().expect("创建测试工作区");
    let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
    let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
        .expect("打开笔记目录");
    let store = Store::open(&workspace).expect("打开同步库");
    let source = store.select_source("https://nas.example", "reader").expect("登记合成来源");
    let reader = FixtureReader {
        version: Cell::new(1),
        detail_requests: Cell::new(0),
        body: RefCell::new("<p>初始正文</p>".into()),
        title: RefCell::new("纪要".into()),
        disposition: Cell::new(Disposition::Active),
    };
    store.select_root_mapping(&source, &reader.listing().notebook_id).expect("选择根笔记本");
    let control = PullControl::default();
    let interrupted = pull(&workspace, &catalog, &store, &source, &reader, &control, |progress| {
        if let Progress::Note { stage: NoteStage::Applying, .. } = progress {
            control.pause();
        }
    })
    .expect("暂存根目录笔记后暂停");
    assert_eq!(interrupted.items[0].state, ItemState::Deferred);
    let requests_at_pause = reader.detail_requests.get();
    control.resume();
    let run = || {
        pull(&workspace, &catalog, &store, &source, &reader, &control, |_| {}).expect("执行拉取")
    };
    assert_eq!(run().items[0].state, ItemState::Applied);
    assert_eq!(reader.detail_requests.get(), requests_at_pause, "恢复时应复用根目录的暂存版本");
    let original = store.baselines(&source).expect("读取共同基线").remove(0);
    assert_eq!(original.relative_path, PathBuf::from("纪要.md"));

    let child = PathBuf::from("归档");
    fs::create_dir(workspace.root().join(&child)).expect("创建子目录");
    let moved = execute_note_command(
        &workspace,
        &catalog,
        NoteCommand::Move(MoveNoteRequest { note_id: original.note_id, target_directory: child }),
    )
    .expect("将同一笔记移到子目录")
    .note;
    reader.version.set(2);
    reader.body.replace("<p>更新后的正文</p>".into());
    assert_eq!(run().items[0].state, ItemState::Conflict);
    let conflict = store
        .conflict_snapshot(&source, &original.object_id)
        .expect("读取移动后的冲突")
        .expect("需要核对笔记位置变化");
    let resolution = ConflictResolutionJob {
        workspace: &workspace,
        catalog: &catalog,
        store: &store,
        source: &source,
        reader: &reader,
        control: &control,
    };
    assert_eq!(
        resolution
            .resolve(&conflict.version, ConflictResolution::AdoptRemote)
            .expect("可以在映射内的子目录采纳远端版本"),
        ItemState::Applied
    );
    reader.version.set(3);
    reader.body.replace("<p>随后自动更新的正文</p>".into());
    assert_eq!(run().items[0].state, ItemState::Applied);
    assert!(!workspace.root().join(&original.relative_path).exists());
    assert_eq!(
        fs::read_to_string(workspace.root().join(&moved.relative_path))
            .expect("读取子目录中的笔记"),
        "随后自动更新的正文\n"
    );
    assert_eq!(
        store.baselines(&source).expect("读取更新后的基线")[0].relative_path,
        moved.relative_path
    );
}

struct TaggedNote(FixtureReader);

impl Reader for TaggedNote {
    fn list(&self) -> io::Result<Vec<Listing>> {
        self.0.list()
    }

    fn detail(&self, listing: &Listing) -> io::Result<Detail> {
        let mut detail = self.0.detail(listing)?;
        detail.metadata["tag"] = serde_json::json!(["日常", "Notora:path/项目/会议"]);
        Ok(detail)
    }

    fn download(&self, _: &Detail, _: &Attachment, _: &mut dyn Write) -> io::Result<()> {
        panic!("测试笔记没有附件")
    }
}

#[test]
fn only_workspace_root_binding_restores_tagged_directories_on_first_pull() {
    for (mapped, expected) in [("", "项目/会议/纪要.md"), ("原目录", "原目录/纪要.md")]
    {
        let directory = tempfile::tempdir().expect("创建工作区");
        let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
        let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
            .expect("打开目录索引");
        let store = Store::open(&workspace).expect("打开同步库");
        let source = store.select_source("https://nas.example", "reader").expect("选择来源");
        let reader = TaggedNote(FixtureReader {
            version: Cell::new(1),
            detail_requests: Cell::new(0),
            body: RefCell::new("<p>正文</p>".into()),
            title: RefCell::new("纪要".into()),
            disposition: Cell::new(Disposition::Active),
        });
        let mapping =
            Mapping { notebook_id: reader.0.listing().notebook_id, directory: mapped.into() };
        store.save_mapping(&source, &mapping).expect("保存映射");
        let run = || {
            pull(&workspace, &catalog, &store, &source, &reader, &PullControl::default(), |_| {})
                .expect("拉取带路径标签的笔记")
        };
        assert_eq!(run().items[0].state, ItemState::Applied);
        let binding = store.baselines(&source).expect("读取基线").remove(0);
        assert_eq!(binding.relative_path, PathBuf::from(expected));
        assert_eq!(binding.title, "纪要");
        assert_eq!(run().items[0].state, ItemState::Unchanged);
        assert!(workspace.root().join(expected).is_file());
    }
}
