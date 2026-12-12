use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;

use notora_core::{
    Catalog, DocumentKind, NoteId, Workspace, extract_markdown_path_references, scan_workspace,
};
use notora_sync::conflict::{ConflictError, ConflictVersion};
use notora_sync::engine::{
    Attachment, ConflictCopyError, Detail, Disposition, ItemState, Listing, PullControl, Reader,
    preserve_local_conflict_copy, pull,
};
use notora_sync::store::{Mapping, Source, Store};

const NOTEBOOK: &str = "remote-book";
const OBJECT: &str = "remote-note";
const NOTES: &str = "会议";
const COPY_MARKDOWN: &str = "本地修改\n\n![截图](../素材/截图.png)\n";
const SYNCED_ATTACHMENT: &[u8] = b"downloaded Note Station attachment";

struct Fixture {
    workspace: Workspace,
    catalog: Catalog,
    store: Store,
    source: Source,
    remote: Detail,
    saved_local: String,
    _directory: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().expect("创建测试工作区");
        let workspace = Workspace::open_or_initialize(directory.path()).expect("初始化工作区");
        let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
            .expect("打开笔记索引");
        let store = Store::open(&workspace).expect("打开同步数据库");
        let source = store.select_source("https://nas.example", "reader").expect("选择测试连接");
        store
            .save_mapping(
                &source,
                &Mapping { notebook_id: NOTEBOOK.into(), directory: NOTES.into() },
            )
            .expect("设置测试映射");
        let remote = Detail {
            listing: Listing {
                object_id: OBJECT.into(),
                notebook_id: NOTEBOOK.into(),
                version: "1".into(),
                title: "周会".into(),
                disposition: Disposition::Active,
            },
            html: "<p>共同基线<img ref=\"shared-attachment\" alt=\"截图\"></p>".into(),
            metadata: serde_json::Value::Null,
            attachments: vec![Attachment {
                file_id: "shared-file".into(),
                reference: "shared-attachment".into(),
                name: "远端截图.png".into(),
                size: Some(SYNCED_ATTACHMENT.len() as u64),
                content_type: Some("image/png".into()),
                sha256: None,
                md5: None,
            }],
        };
        let mut fixture = Self {
            workspace,
            catalog,
            store,
            source,
            remote,
            saved_local: String::new(),
            _directory: directory,
        };
        assert_eq!(fixture.pull(), ItemState::Applied);
        let local = fixture.store.baselines(&fixture.source).expect("读取共同基线").remove(0);
        let local_path = fixture.workspace.root().join(local.relative_path);
        let projected = fs::read_to_string(&local_path).expect("读取原始投影与离线附件链接");
        fixture.saved_local = format!("{COPY_MARKDOWN}\n{projected}");
        fs::write(&local_path, &fixture.saved_local).expect("保存本地编辑");
        fs::create_dir(fixture.workspace.root().join("素材")).expect("创建素材目录");
        fs::write(fixture.workspace.root().join("素材/截图.png"), "测试图像")
            .expect("保存引用资源");
        fixture.remote.listing.version = "2".into();
        fixture.remote.html = "<p>远端修改</p>".into();
        assert_eq!(fixture.pull(), ItemState::Conflict);
        fixture
    }

    fn pull(&self) -> ItemState {
        pull(
            &self.workspace,
            &self.catalog,
            &self.store,
            &self.source,
            &FixtureReader(&self.remote),
            &PullControl::default(),
            |_| {},
        )
        .expect("执行测试拉取")
        .items
        .remove(0)
        .state
    }

    fn version(&self) -> ConflictVersion {
        self.store
            .conflict_snapshot(&self.source, OBJECT)
            .expect("读取冲突")
            .expect("当前冲突仍保留")
            .version
    }
}

struct FixtureReader<'a>(&'a Detail);

impl Reader for FixtureReader<'_> {
    fn list(&self) -> io::Result<Vec<Listing>> {
        Ok(vec![self.0.listing.clone()])
    }

    fn detail(&self, _: &Listing) -> io::Result<Detail> {
        Ok(self.0.clone())
    }

    fn download(&self, _: &Detail, _: &Attachment, output: &mut dyn Write) -> io::Result<()> {
        output.write_all(SYNCED_ATTACHMENT)
    }
}

#[test]
fn local_copy_is_a_stable_indexed_sibling_and_preserves_both_versions() {
    let fixture = Fixture::new();
    let version = fixture.version();
    let original = fixture.catalog.active_notes().expect("读取原笔记").remove(0);
    let occupied = fixture.workspace.root().join(NOTES).join("周会（本地副本）.md");
    fs::write(&occupied, "另一个文件").expect("创建同名文件");
    let copy =
        preserve_local_conflict_copy(&fixture.store, &fixture.catalog, &fixture.source, &version)
            .expect("保存本地版副本");
    let note = fixture.catalog.active_note(copy.note_id).expect("查找副本").expect("已索引");
    assert_ne!(note.note_id, original.note_id);
    assert_eq!(note.kind, DocumentKind::Markdown);
    assert_eq!(copy.relative_path, PathBuf::from(NOTES).join("周会（本地副本） (2).md"));
    assert_eq!(note.relative_path, copy.relative_path);
    let absolute = fixture.workspace.root().join(&note.relative_path);
    assert_copy_resources(&fixture, note.note_id, &absolute);
    assert_eq!(fs::read_to_string(&occupied).expect("读取同名文件"), "另一个文件");
    assert_eq!(
        fs::read_to_string(fixture.workspace.root().join(original.relative_path))
            .expect("原笔记存在"),
        fixture.saved_local
    );
    assert_eq!(fixture.version(), version);

    fs::write(&absolute, "用户编辑了副本").expect("副本能独立编辑");
    let reopened = Store::open(&fixture.workspace).expect("重开同步数据库");
    assert_eq!(
        preserve_local_conflict_copy(&reopened, &fixture.catalog, &fixture.source, &version)
            .expect("重复确认返回同一副本"),
        copy
    );
    assert_eq!(fs::read_to_string(&absolute).expect("副本仍保留用户编辑"), "用户编辑了副本");
    assert_eq!(fixture.catalog.active_notes().expect("读取笔记列表").len(), 2);
}

#[test]
fn a_conflict_copy_keeps_the_selected_attachment_bytes_after_live_files_change() {
    let fixture = Fixture::new();
    let version = fixture.version();
    let snapshot = fixture
        .store
        .conflict_snapshot(&fixture.source, OBJECT)
        .expect("读取冲突")
        .expect("冲突已归档");
    let original_resources = snapshot.local.expect("本地附件已归档").resources;
    let copy =
        preserve_local_conflict_copy(&fixture.store, &fixture.catalog, &fixture.source, &version)
            .expect("另存带附件的本地版");
    for original in original_resources {
        fs::remove_file(fixture.workspace.root().join(original.relative_path))
            .expect("移走原笔记使用的附件");
    }
    assert_copy_resources(
        &fixture,
        copy.note_id,
        &fixture.workspace.root().join(copy.relative_path),
    );
}

fn assert_copy_resources(fixture: &Fixture, note_id: NoteId, path: &std::path::Path) -> PathBuf {
    let relative = path.strip_prefix(fixture.workspace.root()).expect("副本位于工作区");
    let body = fs::read_to_string(path).expect("读取副本文字");
    assert!(body.starts_with("本地修改\n\n![截图]("));
    let links = extract_markdown_path_references(relative, &body);
    assert_eq!(links.len(), 2);
    let resource_directory = PathBuf::from(notora_core::scan::NOTE_STATION_RESOURCES_DIRECTORY)
        .join(note_id.to_string());
    assert!(links.iter().all(|link| link.target_relative_path.starts_with(&resource_directory)));
    let originals = links
        .iter()
        .map(|link| {
            fs::read(fixture.workspace.root().join(&link.target_relative_path))
                .expect("原文件移走后仍可读副本原件")
        })
        .collect::<Vec<_>>();
    assert_eq!(originals, ["测试图像".as_bytes().to_vec(), SYNCED_ATTACHMENT.to_vec()]);
    fixture.workspace.root().join(&links[0].target_relative_path)
}

#[test]
fn obsolete_selections_and_unsnapshotted_edits_do_not_create_copies() {
    let mut fixture = Fixture::new();
    let selected = fixture.version();
    let original = fixture.catalog.active_notes().expect("读取原笔记").remove(0);
    fs::write(fixture.workspace.root().join(original.relative_path), "冲突后又保存过")
        .expect("保存更晚的本地编辑");
    assert!(matches!(
        preserve_local_conflict_copy(&fixture.store, &fixture.catalog, &fixture.source, &selected),
        Err(ConflictCopyError::LocalChanged)
    ));
    fixture.remote.listing.version = "3".into();
    fixture.remote.html = "<p>远端又修改</p>".into();
    assert_eq!(fixture.pull(), ItemState::Conflict);
    assert!(matches!(
        preserve_local_conflict_copy(&fixture.store, &fixture.catalog, &fixture.source, &selected),
        Err(ConflictCopyError::Conflict(ConflictError::StaleConflict))
    ));
    assert_eq!(fixture.catalog.active_notes().expect("无多余副本").len(), 1);
}

#[test]
fn replacing_local_attachment_bytes_invalidates_the_copy_confirmation() {
    let fixture = Fixture::new();
    let selected = fixture.version();
    let active_attachment = fixture.workspace.root().join("素材/截图.png");
    let replacement = "更新图片";
    assert_eq!(
        fs::metadata(&active_attachment).expect("读取原图大小").len(),
        replacement.len() as u64
    );
    fs::write(&active_attachment, replacement).expect("确认前替换同大小图片");

    assert!(matches!(
        preserve_local_conflict_copy(&fixture.store, &fixture.catalog, &fixture.source, &selected),
        Err(ConflictCopyError::LocalChanged)
    ));
    assert!(fixture.store.local_conflict_copy_note_ids().expect("读取副本记录").is_empty());
    assert_eq!(fixture.catalog.active_notes().expect("读取活动笔记").len(), 1);

    assert_eq!(fixture.pull(), ItemState::Conflict);
    let current = fixture.version();
    assert_ne!(current, selected);
    let copy =
        preserve_local_conflict_copy(&fixture.store, &fixture.catalog, &fixture.source, &current)
            .expect("用重新核对过的版本另存");
    let body = fs::read_to_string(fixture.workspace.root().join(&copy.relative_path))
        .expect("读取副本正文");
    let links = extract_markdown_path_references(&copy.relative_path, &body);
    assert_eq!(
        fs::read(fixture.workspace.root().join(&links[0].target_relative_path))
            .expect("读取新版副本原件"),
        replacement.as_bytes()
    );
}

#[test]
fn copy_stays_local_after_switching_note_station_sources() {
    use notora_sync::writeback_review::{ReviewState, SkipReason, preview};

    let fixture = Fixture::new();
    let copy = preserve_local_conflict_copy(
        &fixture.store,
        &fixture.catalog,
        &fixture.source,
        &fixture.version(),
    )
    .expect("保留本地副本");
    let reopened = Store::open(&fixture.workspace).expect("重开同步数据库");
    let alternate = reopened
        .select_source("https://other.example", "another-user")
        .expect("切换 Note Station 来源");
    reopened
        .save_mapping(
            &alternate,
            &Mapping { notebook_id: NOTEBOOK.into(), directory: NOTES.into() },
        )
        .expect("新来源选择同一目录");
    let review = preview(&reopened, &fixture.catalog, &alternate, NOTEBOOK).expect("预览录入");
    let entry =
        review.entries().iter().find(|entry| entry.note_id == copy.note_id).expect("副本可查看");
    assert_eq!(entry.state, ReviewState::Skipped(SkipReason::LocalConflictCopy));
}

fn interrupt_copy_publication(fixture: &Fixture) -> (ConflictVersion, PathBuf, NoteId) {
    let version = fixture.version();
    let catalog_database =
        rusqlite::Connection::open(fixture.workspace.metadata_directory().join("catalog.sqlite3"))
            .expect("通过第二连接注入提交失败");
    catalog_database
        .execute_batch(
            "CREATE TABLE deferred_copy_failure (
            ghost_note_id TEXT REFERENCES notes(note_id) DEFERRABLE INITIALLY DEFERRED
         );
         CREATE TRIGGER fail_copy_commit AFTER INSERT ON notes BEGIN
            INSERT INTO deferred_copy_failure VALUES ('missing-note-id');
         END;",
        )
        .expect("在文件发布后的 Catalog 提交阶段模拟失败");
    let first =
        preserve_local_conflict_copy(&fixture.store, &fixture.catalog, &fixture.source, &version);
    assert!(first.is_err(), "首次调用必须停在 Catalog 提交");
    let copy_path = fixture.workspace.root().join(NOTES).join("周会（本地副本）.md");
    assert_eq!(fixture.catalog.active_notes().expect("Catalog 尚未提交的副本不存在").len(), 1);
    catalog_database
        .execute_batch("DROP TRIGGER fail_copy_commit;")
        .expect("恢复正常 Catalog 提交");
    let note_id = fixture
        .store
        .local_conflict_copy_note_ids()
        .expect("已保存副本意图")
        .into_iter()
        .next()
        .expect("一个预留的副本 NoteId");
    assert_copy_resources(fixture, note_id, &copy_path);
    (version, copy_path, note_id)
}

#[test]
fn a_copy_written_before_catalog_commit_recovers_without_replacing_later_local_edits() {
    let fixture = Fixture::new();
    let (version, copy_path, note_id) = interrupt_copy_publication(&fixture);
    let original = fixture.catalog.active_notes().expect("读取原笔记").remove(0);
    fs::write(fixture.workspace.root().join(&original.relative_path), "后来又修改了原文")
        .expect("应用故障期间用户仍可更新原文");
    let reopened = Store::open(&fixture.workspace).expect("重开同步数据库");
    let copy = preserve_local_conflict_copy(&reopened, &fixture.catalog, &fixture.source, &version)
        .expect("已发布的副本可恢复索引");
    assert_eq!(copy.note_id, note_id);
    assert_eq!(fixture.workspace.root().join(copy.relative_path), copy_path);
    assert_copy_resources(&fixture, note_id, &copy_path);
    assert_eq!(fixture.catalog.active_notes().expect("恢复索引后仅有两篇笔记").len(), 2);
}

#[test]
fn startup_recovers_a_copy_under_its_reserved_identity_before_workspace_scan() {
    let fixture = Fixture::new();
    let (_, copy_path, note_id) = interrupt_copy_publication(&fixture);
    let missing = assert_copy_resources(&fixture, note_id, &copy_path);
    fs::remove_file(&missing).expect("模拟重启前缺少一份已经计划发布的原件");
    fixture
        .store
        .select_source("https://other.example", "another-user")
        .expect("副本未完成时也能切换来源");
    assert_eq!(
        notora_sync::engine::recover_published(&fixture.workspace, &fixture.catalog)
            .expect("重启恢复已落盘的本地副本"),
        1
    );
    scan_workspace(&fixture.workspace, &fixture.catalog).expect("运行正常工作区扫描");
    let copy =
        fixture.catalog.active_note(note_id).expect("按预留身份读取").expect("预留身份已索引");
    assert_eq!(fixture.workspace.root().join(copy.relative_path), copy_path);
    assert_copy_resources(&fixture, note_id, &copy_path);
}

#[test]
fn startup_leaves_an_occupied_copy_attachment_path_for_the_user() {
    let fixture = Fixture::new();
    let (_, copy_path, note_id) = interrupt_copy_publication(&fixture);
    let occupied = assert_copy_resources(&fixture, note_id, &copy_path);
    fs::write(&occupied, "另一程序保存的文件").expect("模拟恢复期间的外部占用");
    assert_eq!(
        notora_sync::engine::recover_published(&fixture.workspace, &fixture.catalog)
            .expect("占用的副本原件不阻止工作区继续打开"),
        0
    );
    assert_eq!(fs::read_to_string(occupied).expect("外部文件保持可读"), "另一程序保存的文件");
    assert!(fixture.catalog.active_note(note_id).expect("读取副本身份").is_none());
}

#[test]
fn pending_copies_from_a_database_without_a_resource_manifest_still_recover() {
    let fixture = Fixture::new();
    let relative = PathBuf::from(NOTES).join("旧版副本.md");
    let note_id = NoteId::generate();
    let digest = fixture.store.put_object(fixture.saved_local.as_bytes()).expect("保存旧版正文");
    fs::write(fixture.workspace.root().join(&relative), &fixture.saved_local)
        .expect("模拟旧版副本正文已经发布");
    let database = rusqlite::Connection::open(
        fixture.workspace.metadata_directory().join("sync/state.sqlite3"),
    )
    .expect("打开同步数据库");
    database
        .execute_batch(
            "ALTER TABLE local_conflict_copies DROP COLUMN resources;
                        ALTER TABLE local_conflict_copies DROP COLUMN outbound_mapping;",
        )
        .expect("复现旧版数据表");
    database
        .execute(
            "INSERT INTO local_conflict_copies (source_id, object_id, snapshot_digest,
         note_id, relative_path, title, completed, markdown_digest)
         VALUES (?1, ?2, ?3, ?4, ?5, '旧版副本', 0, ?6)",
            rusqlite::params![
                fixture.source.id.to_string(),
                OBJECT,
                fixture.version().snapshot_digest,
                note_id.to_string(),
                relative.to_str().expect("测试路径是 UTF-8"),
                digest
            ],
        )
        .expect("写入旧版待恢复的副本");
    assert_eq!(
        notora_sync::engine::recover_published(&fixture.workspace, &fixture.catalog)
            .expect("以旧记录恢复副本索引"),
        1
    );
    let recovered =
        fixture.catalog.active_note(note_id).expect("读取原身份").expect("旧副本已注册");
    assert_eq!(recovered.relative_path, relative);
    assert_eq!(
        fs::read_to_string(fixture.workspace.root().join(relative)).expect("读取旧副本"),
        fixture.saved_local
    );
}

#[test]
fn startup_does_not_claim_an_existing_note_at_a_pending_copy_path() {
    let fixture = Fixture::new();
    let (_, copy_path, note_id) = interrupt_copy_publication(&fixture);
    let original_copy = fs::read_to_string(&copy_path).expect("记录已发布的副本内容");
    scan_workspace(&fixture.workspace, &fixture.catalog).expect("模拟另一窗口已经索引同路径");
    let before = fixture.catalog.active_notes().expect("读取已归属的文件");
    assert_eq!(before.len(), 2);
    assert!(before.iter().all(|note| note.note_id != note_id));
    assert_eq!(
        notora_sync::engine::recover_published(&fixture.workspace, &fixture.catalog)
            .expect("用户拥有的文件不影响恢复流程"),
        0
    );
    assert_eq!(fixture.catalog.active_notes().expect("保持现有笔记身份"), before);
    assert_eq!(fs::read_to_string(&copy_path).expect("保持已归属文件内容"), original_copy);
}

#[test]
fn startup_does_not_adopt_bytes_that_differ_from_the_recorded_copy() {
    let fixture = Fixture::new();
    let (_, copy_path, note_id) = interrupt_copy_publication(&fixture);
    let external_bytes = "同一路径有不同的文件";
    fs::write(&copy_path, external_bytes).expect("模拟故障后外部程序更改文件");
    assert_eq!(
        notora_sync::engine::recover_published(&fixture.workspace, &fixture.catalog)
            .expect("没有需要恢复的未修改副本"),
        0
    );
    assert!(fixture.catalog.active_note(note_id).expect("检查副本身份").is_none());
    assert_eq!(fs::read_to_string(copy_path).expect("保留外部程序更改"), external_bytes);
}
