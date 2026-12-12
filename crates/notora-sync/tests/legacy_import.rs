use std::fs;
use std::path::PathBuf;

use notora_core::Workspace;
use notora_sync::engine::{Detail, Disposition, Listing};
use notora_sync::legacy_import::{LegacyPreview, ReviewReason, preview, recheck};
use notora_sync::store::Source;
use rusqlite::{Connection, params};
use tempfile::TempDir;
use uuid::Uuid;

const LEGACY_SOURCE: &str = r#"["https://NAS.EXAMPLE:443", "测试员", "book"]"#;
const CURRENT_FILENAME: &str = "周会 [v7-1b2a442c9caaf879].md";
const RECOVERY_FILENAME: &str = "周会 [v7-1b2a442c9caaf879] [格式恢复].md";
const HISTORY_FILENAME: &str = "周会 [v6-78cfb16c88f1331e].md";
const OLD_BODY: &str = "# 周会\n\n确认重点\n";
const RICH_BODY: &str = "# 周会\n\n确认 **重点**\n";

struct Fixture {
    _directory: TempDir,
    workspace: Workspace,
    source: Source,
    detail: Detail,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().expect("创建测试根目录");
        let workspace = Workspace::open_or_initialize(directory.path()).expect("初始化测试工作区");
        fs::create_dir(workspace.root().join("Note Station")).expect("创建原型导入目录");
        Self {
            _directory: directory,
            workspace,
            source: Source {
                id: Uuid::new_v4(),
                server: "https://nas.example".into(),
                account: "测试员".into(),
            },
            detail: Detail {
                listing: Listing {
                    object_id: "remote".into(),
                    notebook_id: "book".into(),
                    version: "7".into(),
                    title: "周会".into(),
                    disposition: Disposition::Active,
                },
                html: "<p>确认 <b>重点</b></p>".into(),
                metadata: serde_json::Value::Null,
                attachments: Vec::new(),
            },
        }
    }

    fn ledger_path(&self) -> PathBuf {
        self.workspace.metadata_directory().join("note-station.sqlite3")
    }

    fn ledger(&self, version: &str, render_version: Option<i64>) {
        let connection = Connection::open(self.ledger_path()).expect("打开测试旧账本");
        if let Some(render_version) = render_version {
            connection
                .execute_batch(
                    "CREATE TABLE imported_revision (
                    source TEXT, object_id TEXT, version TEXT, render_version INTEGER,
                    PRIMARY KEY (source, object_id, version)
                )",
                )
                .expect("创建有版本字段的测试旧账本");
            connection
                .execute(
                    "INSERT INTO imported_revision VALUES (?1, 'remote', ?2, ?3)",
                    params![LEGACY_SOURCE, version, render_version],
                )
                .expect("记录测试原型版本");
        } else {
            connection
                .execute_batch(
                    "CREATE TABLE imported_revision (
                    source TEXT, object_id TEXT, version TEXT,
                    PRIMARY KEY (source, object_id, version)
                )",
                )
                .expect("创建初版测试旧账本");
            connection
                .execute(
                    "INSERT INTO imported_revision VALUES (?1, 'remote', ?2)",
                    params![LEGACY_SOURCE, version],
                )
                .expect("记录初版导入");
        }
    }

    fn write(&self, filename: &str, body: &str) -> PathBuf {
        let relative = PathBuf::from("Note Station").join(filename);
        fs::write(self.workspace.root().join(&relative), body).expect("写入测试 Markdown");
        relative
    }

    fn preview(&self) -> LegacyPreview {
        preview(&self.workspace, &self.source, &self.detail).expect("完成只读接管预览")
    }
}

#[test]
fn finds_unique_early_format_and_rechecks_bytes_without_writing_ledger() {
    let mut fixture = Fixture::new();
    fixture.detail.html = "<p>确认<b>重点</b></p>".into();
    fixture.ledger("7", None);
    let path = fixture.write(CURRENT_FILENAME, OLD_BODY);
    let original_db = fs::read(fixture.ledger_path()).expect("记录旧账本原始字节");

    let preview = fixture.preview();
    let LegacyPreview::Exact { path: candidate, digest, .. } = &preview else {
        panic!("唯一匹配的旧版原件应进入精确接管预览");
    };
    assert_eq!(candidate, &path);
    assert_eq!(*digest, blake3::hash(OLD_BODY.as_bytes()).to_hex().to_string());
    recheck(&fixture.workspace, &preview).expect("内容未改时通过复核");
    fixture.write(CURRENT_FILENAME, "# 用户保存\n");
    assert!(recheck(&fixture.workspace, &preview).is_err());
    assert_eq!(fs::read(fixture.ledger_path()).expect("重新读取旧账本"), original_db);
}

#[test]
fn finds_unique_recovery_copy_using_the_rich_projection() {
    let fixture = Fixture::new();
    fixture.ledger("7", Some(2));
    let path = fixture.write(RECOVERY_FILENAME, RICH_BODY);

    assert!(
        matches!(fixture.preview(), LegacyPreview::Exact { path: actual, .. } if actual == path)
    );
}

#[test]
fn multiple_original_and_recovery_candidates_require_review() {
    let fixture = Fixture::new();
    fixture.ledger("7", Some(2));
    let first = fixture.write(CURRENT_FILENAME, OLD_BODY);
    let second = fixture.write(RECOVERY_FILENAME, RICH_BODY);
    let mut paths = vec![first, second];
    paths.sort();

    assert_eq!(
        fixture.preview(),
        LegacyPreview::Review { reason: ReviewReason::MultipleCandidates, paths }
    );
}

#[test]
fn edited_candidate_requires_review() {
    let fixture = Fixture::new();
    fixture.ledger("7", Some(2));
    let path = fixture.write(CURRENT_FILENAME, "# 工作区中的修改\n");

    assert_eq!(
        fixture.preview(),
        LegacyPreview::Review { reason: ReviewReason::EditedOrUnrecognized, paths: vec![path] }
    );
}

#[test]
fn moved_candidate_requires_review_even_when_bytes_match() {
    let fixture = Fixture::new();
    fixture.ledger("7", Some(2));
    let original = fixture.write(CURRENT_FILENAME, RICH_BODY);
    let moved = PathBuf::from("部门").join(CURRENT_FILENAME);
    fs::create_dir(fixture.workspace.root().join("部门")).expect("创建移动目录");
    fs::rename(fixture.workspace.root().join(original), fixture.workspace.root().join(&moved))
        .expect("模拟已移动笔记");

    assert_eq!(
        fixture.preview(),
        LegacyPreview::Review { reason: ReviewReason::Moved, paths: vec![moved] }
    );
}

#[test]
fn candidate_for_an_older_revision_requires_review() {
    let fixture = Fixture::new();
    fixture.ledger("6", Some(2));
    let path = fixture.write(HISTORY_FILENAME, RICH_BODY);

    assert_eq!(
        fixture.preview(),
        LegacyPreview::Review { reason: ReviewReason::HistoricalVersion, paths: vec![path] }
    );
}

#[test]
fn absent_file_requires_review_and_other_accounts_cannot_replace_it() {
    let mut fixture = Fixture::new();
    fixture.ledger("7", Some(2));
    assert_eq!(
        fixture.preview(),
        LegacyPreview::Review { reason: ReviewReason::Missing, paths: Vec::new() }
    );

    fixture.write(CURRENT_FILENAME, RICH_BODY);
    fixture.source.account = "other".into();
    assert_eq!(fixture.preview(), LegacyPreview::NoLedgerMatch);
}

#[cfg(unix)]
#[test]
fn symlink_is_excluded_from_candidates() {
    let fixture = Fixture::new();
    fixture.ledger("7", Some(2));
    let outside = tempfile::NamedTempFile::new().expect("创建工作区外文件");
    fs::write(outside.path(), RICH_BODY).expect("写入外部文件");
    std::os::unix::fs::symlink(
        outside.path(),
        fixture.workspace.root().join("Note Station").join(CURRENT_FILENAME),
    )
    .expect("建立测试链接");

    assert_eq!(
        fixture.preview(),
        LegacyPreview::Review { reason: ReviewReason::Missing, paths: Vec::new() }
    );
}

mod adoption {
    use std::cell::Cell;
    use std::io::{self, Write};

    use notora_core::{Catalog, NoteId, scan_workspace};
    use notora_sync::engine::{Attachment, LegacyAdoption, PullControl, Reader, adopt_legacy};
    use notora_sync::engine::{ItemState, adopt_legacy_manually, pull};
    use notora_sync::legacy_import::{ManualLegacyCandidate, inspect_manual_candidate};
    use notora_sync::store::{Mapping, Store};

    use super::*;

    struct Remote {
        detail: Detail,
        fail_attachment: Cell<bool>,
    }

    impl Reader for Remote {
        fn list(&self) -> io::Result<Vec<Listing>> {
            Ok(vec![self.detail.listing.clone()])
        }

        fn detail(&self, _: &Listing) -> io::Result<Detail> {
            Ok(self.detail.clone())
        }

        fn download(
            &self,
            _: &Detail,
            _: &Attachment,
            destination: &mut dyn Write,
        ) -> io::Result<()> {
            if self.fail_attachment.get() {
                return Err(io::Error::other("测试附件下载失败"));
            }
            destination.write_all(b"offline attachment")
        }
    }

    struct AdoptionFixture {
        original: Fixture,
        catalog: Catalog,
        store: Store,
        note_id: NoteId,
        path: PathBuf,
        expected: LegacyPreview,
        control: PullControl,
        remote: Remote,
    }

    impl AdoptionFixture {
        fn new() -> Self {
            let mut original = Fixture::new();
            original.detail.html = "<p>确认 <b>重点</b><img ref=\"image\" alt=\"截图\"></p>".into();
            original.detail.attachments = vec![Attachment {
                file_id: "fixture-file".into(),
                reference: "image".into(),
                name: "附件.txt".into(),
                size: Some(b"offline attachment".len() as u64),
                content_type: Some("text/plain".into()),
                sha256: None,
                md5: None,
            }];
            original.ledger("7", Some(2));
            let path = original.write(CURRENT_FILENAME, RICH_BODY);
            let catalog =
                Catalog::open(&original.workspace.metadata_directory().join("catalog.sqlite3"))
                    .expect("打开接管测试索引");
            scan_workspace(&original.workspace, &catalog).expect("登记现有笔记");
            let note_id = catalog.active_notes().expect("读取现有笔记")[0].note_id;
            let store = Store::open(&original.workspace).expect("打开同步数据库");
            original.source =
                store.select_source("https://nas.example", "测试员").expect("设置测试连接");
            store
                .save_mapping(
                    &original.source,
                    &Mapping { notebook_id: "book".into(), directory: PathBuf::from("会议") },
                )
                .expect("设置测试映射");
            let expected = original.preview();
            assert!(matches!(expected, LegacyPreview::Exact { .. }));
            let remote =
                Remote { detail: original.detail.clone(), fail_attachment: Cell::new(false) };
            Self {
                original,
                catalog,
                store,
                note_id,
                path,
                expected,
                control: PullControl::default(),
                remote,
            }
        }

        fn request(&self) -> LegacyAdoption<'_, Remote> {
            LegacyAdoption {
                workspace: &self.original.workspace,
                catalog: &self.catalog,
                store: &self.store,
                source: &self.original.source,
                reader: &self.remote,
                control: &self.control,
                listing: &self.original.detail.listing,
                expected: &self.expected,
            }
        }

        fn adopt(&self) -> Result<NoteId, notora_sync::engine::Error> {
            adopt_legacy(&self.request())
        }

        fn edit_for_manual_adoption(&mut self, body: &str) -> ManualLegacyCandidate {
            self.original.write(CURRENT_FILENAME, body);
            scan_workspace(&self.original.workspace, &self.catalog).expect("索引修改后的旧笔记");
            self.expected = self.original.preview();
            assert!(matches!(self.expected, LegacyPreview::Review { .. }));
            inspect_manual_candidate(&self.original.workspace, &self.catalog, &self.path)
                .expect("读取待确认身份和摘要")
        }
    }

    #[test]
    fn adoption_keeps_note_id_body_and_ledger_and_publishes_attachment_before_baseline() {
        let fixture = AdoptionFixture::new();
        let old_db = fs::read(fixture.original.ledger_path()).expect("记录旧账本");
        let indexed_note = fixture.catalog.active_note(fixture.note_id).expect("读取当前索引");
        assert_eq!(fixture.adopt().expect("精确候选完成接管"), fixture.note_id);
        assert_eq!(fixture.adopt().expect("同一接管可重试"), fixture.note_id);

        let relative = fixture.original.workspace.root().join(&fixture.path);
        assert_eq!(fs::read(relative).expect("读取接管正文"), RICH_BODY.as_bytes());
        assert_eq!(fs::read(fixture.original.ledger_path()).expect("核对原账本"), old_db);
        assert_eq!(fixture.catalog.active_note(fixture.note_id).expect("读取原索引"), indexed_note);
        let bindings = fixture.store.baselines(&fixture.original.source).expect("读取基线");
        let [baseline] = bindings.as_slice() else { panic!("重复接管应只有一条绑定") };
        assert_eq!(baseline.note_id, fixture.note_id);
        assert_eq!(baseline.relative_path, fixture.path);
        assert_eq!(
            fixture.store.object(&baseline.markdown).expect("读取本地基线"),
            RICH_BODY.as_bytes()
        );
        assert_eq!(
            fixture.store.object(&baseline.html).expect("读取远端原文"),
            fixture.remote.detail.html.as_bytes()
        );
        assert_eq!(baseline.resources.len(), 1);
        let attachment_path =
            fixture.original.workspace.root().join(&baseline.resources[0].relative_path);
        assert_eq!(fs::read(attachment_path).expect("读取已发布的附件"), b"offline attachment");
    }

    #[test]
    fn adoption_rejects_changed_local_bytes_and_protected_notes() {
        let fixture = AdoptionFixture::new();
        fixture.control.protect([fixture.note_id]);
        assert!(fixture.adopt().is_err());
        fixture.control.protect([]);
        fixture.original.write(CURRENT_FILENAME, "# 已修改\n");
        assert!(fixture.adopt().is_err());
        assert!(fixture.store.baselines(&fixture.original.source).expect("读取基线").is_empty());
    }

    #[test]
    fn exact_adoption_rejects_an_identical_replacement_before_rescan() {
        use notora_sync::engine::Error;
        use notora_sync::legacy_import::LegacyError;

        let fixture = AdoptionFixture::new();
        let workspace = &fixture.original.workspace;
        let original = workspace.root().join(&fixture.path);
        fs::rename(&original, workspace.root().join("移走的旧原件.md")).expect("预览后移走原文件");
        fs::write(&original, RICH_BODY).expect("写入名称和字节均相同的新文件");
        assert!(matches!(fixture.original.preview(), LegacyPreview::Exact { .. }));

        assert!(matches!(fixture.adopt(), Err(Error::Legacy(LegacyError::StalePreview))));
        assert!(matches!(recheck(workspace, &fixture.expected), Err(LegacyError::StalePreview)));
        assert!(fixture.store.baselines(&fixture.original.source).expect("读取绑定").is_empty());
        assert_eq!(fs::read_to_string(original).expect("读取替换文件"), RICH_BODY);
    }

    #[test]
    fn adoption_rejects_changed_remote_version() {
        let mut fixture = AdoptionFixture::new();
        fixture.remote.detail.listing.version = "8".into();
        assert!(matches!(fixture.adopt(), Err(notora_sync::engine::Error::RemoteChanged)));
        assert!(fixture.store.baselines(&fixture.original.source).expect("读取基线").is_empty());
    }

    #[test]
    fn adoption_never_rebinds_a_detached_remote_or_local_identity() {
        use notora_sync::engine::{DetachOutcome, Error, confirm_detach};
        use notora_sync::legacy_import::LegacyError;
        use notora_sync::writeback_lifecycle::{
            Decision, LifecyclePolicy, LifecycleRequest, RemoteEvidence, plan,
        };

        let mut fixture = AdoptionFixture::new();
        assert_eq!(fixture.adopt().expect("初次接管成功"), fixture.note_id);
        let source = &fixture.original.source;
        let mapping = fixture.store.mappings(source).expect("读取映射").remove(0);
        let baseline = fixture.store.baselines(source).expect("读取接管基线").remove(0);
        fixture.store.remove_mapping(source, &mapping.notebook_id).expect("移除原型笔记的映射");
        let policy = LifecyclePolicy::default();
        let request = || LifecycleRequest {
            store: &fixture.store,
            catalog: &fixture.catalog,
            source,
            baseline: &baseline,
            policy: &policy,
            remote: RemoteEvidence::NotListed,
        };
        let Decision::Detach(expected) = plan(request()).expect("预览解除跟踪") else {
            panic!("未被映射覆盖的笔记可解除跟踪")
        };
        assert_eq!(
            confirm_detach(request(), &expected).expect("解除跟踪"),
            DetachOutcome::Detached
        );
        fixture.store.save_mapping(source, &mapping).expect("恢复原来的笔记本映射");
        assert!(matches!(fixture.adopt(), Err(Error::Legacy(LegacyError::AlreadyBound))));

        let edited = "# 用户继续编辑\n";
        let candidate = fixture.edit_for_manual_adoption(edited);
        let other_listing = Listing {
            object_id: "another-remote".into(),
            ..fixture.original.detail.listing.clone()
        };
        let request = LegacyAdoption { listing: &other_listing, ..fixture.request() };
        assert!(matches!(
            adopt_legacy_manually(&request, &candidate),
            Err(Error::Legacy(LegacyError::AlreadyBound))
        ));
        assert!(fixture.store.baselines(&fixture.original.source).expect("读取绑定").is_empty());
        assert_eq!(
            fs::read_to_string(fixture.original.workspace.root().join(&fixture.path))
                .expect("读取解除跟踪的本地笔记"),
            edited
        );
    }

    #[test]
    fn failed_attachment_leaves_the_note_unbound_and_retry_can_finish() {
        let fixture = AdoptionFixture::new();
        fixture.remote.fail_attachment.set(true);
        assert!(fixture.adopt().is_err());
        assert!(fixture.store.baselines(&fixture.original.source).expect("读取基线").is_empty());
        fixture.remote.fail_attachment.set(false);
        assert_eq!(fixture.adopt().expect("下载恢复后接管"), fixture.note_id);
    }

    #[test]
    fn manual_adoption_preserves_edits_through_another_remote_update() {
        let mut fixture = AdoptionFixture::new();
        let edited = "# 本地编辑\n\n原型导入后新增的段落\n";
        let candidate = fixture.edit_for_manual_adoption(edited);
        assert_eq!(
            adopt_legacy_manually(&fixture.request(), &candidate).expect("确认人工关联"),
            fixture.note_id
        );
        let run = |fixture: &AdoptionFixture| {
            pull(
                &fixture.original.workspace,
                &fixture.catalog,
                &fixture.store,
                &fixture.original.source,
                &fixture.remote,
                &fixture.control,
                |_| {},
            )
            .expect("增量轮次完成")
            .items
            .remove(0)
            .state
        };
        assert_eq!(run(&fixture), ItemState::LocalOnly);
        fixture.remote.detail.listing.version = "8".into();
        fixture.remote.detail.html = "<p>远端新版本</p>".into();
        assert_eq!(run(&fixture), ItemState::Conflict);
        assert_eq!(
            fs::read(fixture.original.workspace.root().join(&fixture.path)).expect("读取原文件"),
            edited.as_bytes(),
        );
    }

    #[test]
    fn manual_adoption_leaves_local_conflict_copies_unbound() {
        use notora_sync::engine::{Error, preserve_local_conflict_copy};
        use notora_sync::legacy_import::LegacyError;

        let mut fixture = AdoptionFixture::new();
        fixture.adopt().expect("初次接管成功");
        fixture.original.write(CURRENT_FILENAME, "# 本地修改\n");
        scan_workspace(&fixture.original.workspace, &fixture.catalog).expect("扫描本地修改");
        fixture.remote.detail.listing.version = "8".into();
        fixture.remote.detail.html = "<p>独立的远端修改</p>".into();
        let report = pull(
            &fixture.original.workspace,
            &fixture.catalog,
            &fixture.store,
            &fixture.original.source,
            &fixture.remote,
            &fixture.control,
            |_| {},
        )
        .expect("拉取冲突版本");
        assert_eq!(report.items[0].state, ItemState::Conflict);
        let snapshot = fixture
            .store
            .conflict_snapshot(&fixture.original.source, "remote")
            .expect("读取冲突")
            .expect("存在冲突快照");
        let copy = preserve_local_conflict_copy(
            &fixture.store,
            &fixture.catalog,
            &fixture.original.source,
            &snapshot.version,
        )
        .expect("保存用户的普通 Markdown 副本");

        let mut second_detail = fixture.original.detail.clone();
        second_detail.listing.object_id = "another-remote".into();
        let ledger =
            Connection::open(fixture.original.ledger_path()).expect("打开第二条旧导入账本记录");
        ledger
            .execute(
                "INSERT INTO imported_revision VALUES (?1, ?2, ?3, 2)",
                params![
                    LEGACY_SOURCE,
                    second_detail.listing.object_id,
                    second_detail.listing.version
                ],
            )
            .expect("登记另一远端对象的旧版本");
        let expected =
            preview(&fixture.original.workspace, &fixture.original.source, &second_detail)
                .expect("从旧账本预览第二个远端对象");
        assert!(matches!(expected, LegacyPreview::Review { .. }));
        let remote = Remote { detail: second_detail, fail_attachment: Cell::new(false) };
        let request = LegacyAdoption {
            reader: &remote,
            listing: &remote.detail.listing,
            expected: &expected,
            ..fixture.request()
        };
        let candidate = inspect_manual_candidate(
            &fixture.original.workspace,
            &fixture.catalog,
            &copy.relative_path,
        )
        .expect("选择工作区中的本地冲突副本");

        assert!(matches!(
            adopt_legacy_manually(&request, &candidate),
            Err(Error::Legacy(LegacyError::LocalConflictCopy))
        ));
        assert_eq!(fixture.store.baselines(&fixture.original.source).expect("读取绑定").len(), 1);
    }

    #[test]
    fn manual_confirmation_rejects_a_file_changed_after_preview() {
        let mut fixture = AdoptionFixture::new();
        let candidate = fixture.edit_for_manual_adoption("# 已修改一次\n");
        fixture.original.write(CURRENT_FILENAME, "# 又修改了\n");
        scan_workspace(&fixture.original.workspace, &fixture.catalog).expect("索引最新文件");

        assert!(adopt_legacy_manually(&fixture.request(), &candidate).is_err());
        assert!(fixture.store.baselines(&fixture.original.source).expect("读取绑定").is_empty());
    }

    #[test]
    fn manual_confirmation_rejects_an_identical_replacement_before_rescan() {
        use notora_sync::engine::Error;
        use notora_sync::legacy_import::LegacyError;

        let mut fixture = AdoptionFixture::new();
        fixture.edit_for_manual_adoption("# 已编辑的旧笔记\n");
        let workspace = &fixture.original.workspace;
        let path = PathBuf::from("手动选中的笔记.md");
        let absolute = workspace.root().join(&path);
        let body = "# 独立笔记\n";
        fs::write(&absolute, body).expect("创建候选笔记");
        scan_workspace(workspace, &fixture.catalog).expect("索引候选笔记");
        let candidate =
            inspect_manual_candidate(workspace, &fixture.catalog, &path).expect("检查候选笔记");

        fs::rename(&absolute, workspace.root().join("移走的原笔记.md")).expect("移走原候选");
        fs::write(&absolute, body).expect("用字节相同的新笔记占用原路径");
        assert_eq!(fixture.original.preview(), fixture.expected);

        assert!(matches!(
            adopt_legacy_manually(&fixture.request(), &candidate),
            Err(Error::Legacy(LegacyError::StalePreview))
        ));
        assert!(fixture.store.baselines(&fixture.original.source).expect("读取绑定").is_empty());
    }

    #[test]
    fn manual_inspection_rejects_absolute_and_resource_paths() {
        let fixture = AdoptionFixture::new();
        let absolute = fixture.original.workspace.root().join(&fixture.path);
        assert!(
            inspect_manual_candidate(&fixture.original.workspace, &fixture.catalog, &absolute)
                .is_err()
        );
        let resource = PathBuf::from("Note Station 资源").join("附件.md");
        let resource_path = fixture.original.workspace.root().join(&resource);
        fs::create_dir_all(resource_path.parent().expect("资源目录")).expect("创建资源目录");
        fs::write(resource_path, "# Markdown 附件\n").expect("保存资源文件");
        assert!(
            inspect_manual_candidate(&fixture.original.workspace, &fixture.catalog, &resource)
                .is_err()
        );
    }
}
