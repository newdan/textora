use std::cell::Cell;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use rusqlite::Connection;

use super::*;
use crate::conflict::{ConflictError, ConflictVersion};
use crate::engine::{
    Attachment, AttachmentGuard, ConflictRemoteState, ConflictResolution, ConflictResolutionJob,
    Disposition, Listing, PullControl, PullItemSource, Reader, pull, recover_published,
};

const LOCAL: &str = "用户原先的正文";
const REMOTE: &str = "远端准备的正文";
const LATER: &str = "随后编辑保存的正文";
const IMAGE: &[u8] = b"original image";
const UPDATED_IMAGE: &[u8] = b"new image";
const RELATIVE_NOTE: &str = "meeting/note.md";
const RELATIVE_IMAGE: &str = "meeting/image.png";
const REMOTE_OBJECT_ID: &str = "remote-note";
const PRESSURE_PAGES: i64 = 64;
const PREVIOUS_CONVERTER_VERSION: u32 = CONVERTER_VERSION - 1;
const CHILD_WORKSPACE: &str = "NOTORA_PUBLICATION_CRASH_TEST_WORKSPACE";
const BODY_EXCHANGED: &str = "notora-fixture-body-exchanged";
const CHECKPOINT_TIMEOUT: Duration = Duration::from_secs(15);

#[test]
fn detachment_archives_a_staged_revision_but_waits_for_an_interrupted_exchange() {
    use crate::engine::{DetachError, DetachOutcome, confirm_detach};
    use crate::writeback_lifecycle::{
        Decision, LifecyclePolicy, LifecycleRequest, RemoteEvidence, plan,
    };
    use notora_core::note_command::{MoveNoteRequest, NoteCommand, execute_note_command};

    let mut fixture = Fixture::new();
    let baseline = fixture.store_previous_baseline();
    let attachment = fixture.stage_remote_attachment();
    fs::create_dir(fixture.workspace.root().join("归档")).expect("创建映射外的目录");
    let moved = execute_note_command(
        &fixture.workspace,
        &fixture.catalog,
        NoteCommand::Move(MoveNoteRequest {
            note_id: baseline.note_id,
            target_directory: "归档".into(),
        }),
    )
    .expect("将绑定笔记移出同步范围");
    let policy = LifecyclePolicy::default();
    let request = || LifecycleRequest {
        store: &fixture.store,
        catalog: &fixture.catalog,
        source: &fixture.source,
        baseline: &baseline,
        policy: &policy,
        remote: RemoteEvidence::NotListed,
    };
    let Decision::Detach(review) = plan(request()).expect("预览解除绑定") else {
        panic!("已移出范围的本机笔记可预览解除");
    };

    let recovery = fixture.workspace.root().join(recovery_path(&fixture.intent).expect("恢复路径"));
    fs::write(&recovery, LOCAL).expect("模拟尚未处理的原正文交换副本");
    assert!(matches!(confirm_detach(request(), &review), Err(DetachError::PendingPublication)));
    assert_eq!(fs::read_to_string(&recovery).expect("交换副本仍然存在"), LOCAL);
    fs::remove_file(&recovery).expect("撤去回归注入的交换副本，回到仅暂存的状态");

    assert_eq!(
        confirm_detach(request(), &review).expect("可以归档尚未发布的版本"),
        DetachOutcome::Detached
    );
    fixture.assert_recovered_count(0);
    fixture.assert_body(&moved.note.relative_path, LOCAL);
    let archived: String = fixture
        .store
        .connection()
        .query_row(
            "SELECT record FROM detached_publications WHERE source_id = ?1 AND object_id = ?2",
            rusqlite::params![fixture.source.id.to_string(), baseline.object_id],
            |row| row.get(0),
        )
        .expect("已暂存版本已归档");
    assert_eq!(serde_json::from_str::<Intent>(&archived).expect("读取归档版本"), fixture.intent);
    assert_eq!(
        fixture.store.object(&attachment.digest).expect("远端附件原件仍可读"),
        UPDATED_IMAGE
    );
}

struct Fixture {
    _directory: tempfile::TempDir,
    workspace: Workspace,
    catalog: Catalog,
    store: Store,
    source: Source,
    intent: Intent,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().expect("创建工作区测试目录");
        let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
        fs::create_dir(workspace.root().join("meeting")).expect("创建笔记目录");
        fs::write(workspace.root().join(RELATIVE_NOTE), LOCAL).expect("写入本地正文");
        fs::write(workspace.root().join(RELATIVE_IMAGE), IMAGE).expect("写入本地附件");
        let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
            .expect("打开 Catalog");
        let store = Store::open(&workspace).expect("打开同步库");
        let source = store.select_source("https://nas.example", "tester").expect("选择测试连接");
        let markdown = store.put_object(REMOTE.as_bytes()).expect("暂存远端正文");
        let note_id = NoteId::generate();
        let intent = Intent {
            expected_body: Some(blake3::hash(LOCAL.as_bytes()).to_hex().to_string()),
            expected_title: Some("旧标题".into()),
            expected_local_attachments: vec![AttachmentGuard {
                relative_path: RELATIVE_IMAGE.into(),
                digest: Some(blake3::hash(IMAGE).to_hex().to_string()),
            }],
            target: Baseline {
                object_id: REMOTE_OBJECT_ID.into(),
                notebook_id: "remote-book".into(),
                version: "updated".into(),
                note_id,
                relative_path: RELATIVE_NOTE.into(),
                title: "新标题".into(),
                html: markdown.clone(),
                markdown: markdown.clone(),
                local_markdown: None,
                local_title: None,
                metadata: markdown.clone(),
                projection: markdown,
                converter_version: CONVERTER_VERSION,
                format_limitations: 0,
                resources: vec![],
                local_attachment_aliases: vec![],
            },
            merged: None,
            matched_queued_save: None,
            discarded_queued_saves: Vec::new(),
        };
        catalog.upsert_active_note(&catalog_note(note_id, "旧标题", LOCAL)).expect("登记原正文");
        store.stage(&source, &intent).expect("写入持久化发布意图");
        Self { _directory: directory, workspace, catalog, store, source, intent }
    }

    fn apply(&self, store: &Store, intent: &Intent) -> Result<ItemState, Error> {
        apply_intent(
            &self.catalog,
            store,
            &self.source,
            &PullControl::default(),
            intent,
            &|_| {},
            attachments_match,
        )
    }

    fn conflict_after_exchange(&self, on_exchange: impl Fn() -> io::Result<()>) -> PathBuf {
        let check_attachments = || {
            if fs::read_to_string(self.workspace.root().join(RELATIVE_NOTE))? == REMOTE {
                on_exchange()?;
            }
            attachments_match(&self.workspace, &self.intent)
        };
        conflict_path(apply_intent(
            &self.catalog,
            &self.store,
            &self.source,
            &PullControl::default(),
            &self.intent,
            &|_| {},
            |_, _| check_attachments(),
        ))
    }

    fn update_image(&self) {
        fs::write(self.workspace.root().join(RELATIVE_IMAGE), UPDATED_IMAGE).expect("另存本地附件");
    }

    fn stage_remote_attachment(&mut self) -> Resource {
        let attachment = Resource {
            name: "published.png".into(),
            relative_path: Path::new(NOTE_STATION_RESOURCES_DIRECTORY)
                .join(self.intent.target.note_id.to_string())
                .join("published.png"),
            digest: self.store.put_object(UPDATED_IMAGE).expect("归档远端附件原件"),
            size: UPDATED_IMAGE.len() as u64,
        };
        self.intent.target.resources.push(attachment.clone());
        self.store.stage(&self.source, &self.intent).expect("持久化带附件的发布意图");
        attachment
    }

    fn simulate_interruption_after_exchange(&self, active: &str) -> PathBuf {
        let recovery = recovery_path(&self.intent).expect("恢复路径可重建");
        fs::write(self.workspace.root().join(&recovery), LOCAL).expect("原文件仍在交换路径");
        fs::write(self.workspace.root().join(RELATIVE_NOTE), active).expect("目标路径已经替换");
        recovery
    }

    fn assert_title(&self, expected: &str) {
        let note = self
            .catalog
            .active_note(self.intent.target.note_id)
            .expect("读取 Catalog")
            .expect("活动笔记存在");
        assert_eq!(note.title, expected);
    }

    fn assert_body(&self, path: impl AsRef<Path>, expected: &str) {
        assert_body(&self.workspace, path, expected);
    }

    fn assert_recovered_count(&self, expected: usize) {
        assert_eq!(
            recover_published(&self.workspace, &self.catalog).expect("重开工作区恢复发布"),
            expected
        );
    }

    fn baselines(&self) -> Vec<Baseline> {
        self.store.baselines(&self.source).expect("读取基线")
    }

    fn store_previous_baseline(&self) -> Baseline {
        let markdown = self.store.put_object(LOCAL.as_bytes()).expect("保存旧版正文");
        let previous = Baseline {
            version: "original".into(),
            title: "旧标题".into(),
            html: markdown.clone(),
            markdown: markdown.clone(),
            metadata: markdown.clone(),
            projection: markdown,
            resources: vec![],
            ..self.intent.target.clone()
        };
        self.store.complete(&self.source, &previous).expect("持久化普通笔记的原基线");
        previous
    }

    fn stage_previous_projection(&self) -> Intent {
        let mut previous = self.store_previous_baseline();
        previous.converter_version = PREVIOUS_CONVERTER_VERSION;
        self.store.complete(&self.source, &previous).expect("记录升级前的基线");
        let mut intent = self.intent.clone();
        intent.target.converter_version = PREVIOUS_CONVERTER_VERSION;
        intent.target.html = self
            .store
            .put_object(FixtureNote::for_target(&intent.target).0.html.as_bytes())
            .expect("归档原始 HTML");
        self.store.stage(&self.source, &intent).expect("记录升级前暂存的投影");
        intent
    }

    fn previous_conflict(&self) -> (Intent, ConflictVersion) {
        let intent = self.stage_previous_projection();
        self.store.discard_intent(&self.source, &intent.target.object_id).expect("清除暂存意图");
        let previous = self.baselines().remove(0);
        fs::write(self.workspace.root().join(RELATIVE_NOTE), LATER).expect("保存本机新正文");
        let local =
            Local::read(&self.workspace, &self.catalog, Some(&previous)).expect("读取本机编辑版本");
        capture_conflict(
            &self.store,
            &self.source,
            Some(&previous),
            &local,
            intent.target.clone(),
            ConflictRemoteState::Active,
        )
        .expect("归档升级前的三方冲突");
        let version = self
            .store
            .conflict_snapshot(&self.source, &intent.target.object_id)
            .expect("读取旧版快照")
            .expect("已归档")
            .version;
        (intent, version)
    }

    fn map_target(&self, store: &Store, target: &Baseline) {
        store
            .save_mapping(
                &self.source,
                &Mapping { notebook_id: target.notebook_id.clone(), directory: "meeting".into() },
            )
            .expect("保存测试映射");
    }

    fn pull_target(&self, store: &Store, target: &Baseline) -> ItemState {
        self.map_target(store, target);
        pull(
            &self.workspace,
            &self.catalog,
            store,
            &self.source,
            &FixtureNote::for_target(target),
            &PullControl::default(),
            |_| {},
        )
        .expect("执行正常拉取")
        .items
        .remove(0)
        .state
    }
}

#[track_caller]
fn assert_body(workspace: &Workspace, path: impl AsRef<Path>, expected: &str) {
    let body = fs::read_to_string(workspace.root().join(path)).expect("正文仍可读取");
    assert_eq!(body, expected);
}

fn catalog_note(note_id: NoteId, title: &str, body: &str) -> CatalogNote {
    CatalogNote {
        note_id,
        relative_path: RELATIVE_NOTE.into(),
        kind: DocumentKind::Markdown,
        title: title.into(),
        excerpt: body.into(),
        modified_at: SystemTime::now(),
        file_size: body.len() as u64,
        content_hash: blake3::hash(body.as_bytes()).as_bytes().to_vec(),
        starred: false,
    }
}

fn conflict_path(result: Result<ItemState, Error>) -> PathBuf {
    let Err(Error::ConcurrentAttachmentEdit { local_path }) = result else {
        panic!("附件改动应返回安全正文路径，得到 {result:?}");
    };
    local_path
}

enum FullAt {
    IntentWrite,
    BindingWrite,
}

fn impose_disk_limit(connection: &Connection, write: FullAt) -> i64 {
    let table = match write {
        FullAt::IntentWrite => "intents",
        FullAt::BindingWrite => "bindings",
    };
    connection
        .execute_batch("CREATE TABLE publication_page_pressure(payload BLOB NOT NULL)")
        .expect("创建只用于测试配额的表");
    let page_value = |name| {
        connection
            .pragma_query_value(None, name, |row| row.get::<_, i64>(0))
            .expect("读取测试数据库页配置")
    };
    let original_limit = page_value("max_page_count");
    let page_count = page_value("page_count");
    let payload_size = page_value("page_size") * PRESSURE_PAGES;
    connection
        .execute_batch(&format!(
            "CREATE TEMP TRIGGER publication_full BEFORE INSERT ON main.{table} BEGIN
           INSERT INTO publication_page_pressure VALUES (zeroblob({payload_size}));
         END;"
        ))
        .expect("仅在指定生产写入时触发 SQLite 的实际页分配");
    connection.pragma_update(None, "max_page_count", page_count).expect("封住此测试连接的最大页数");
    assert_eq!(page_value("max_page_count"), page_count);
    original_limit
}

fn release_disk_limit(connection: &Connection, original_limit: i64) {
    connection.pragma_update(None, "max_page_count", original_limit).expect("恢复默认页数上限");
    connection
        .execute_batch("DROP TRIGGER publication_full; DROP TABLE publication_page_pressure")
        .expect("解除写入压力");
}

fn assert_sqlite_full(error: Error) {
    assert_eq!(error.item_failure_message(), "本地存储空间不足");
    let Error::Store(StoreError::Database(rusqlite::Error::SqliteFailure(code, _))) = error else {
        panic!("应收到实际 SQLite 数据库满错误，得到 {error:?}");
    };
    assert_eq!(code.extended_code, rusqlite::ffi::SQLITE_FULL);
}

fn assert_catalog_identity(catalog: &Catalog, id: NoteId, title: &str, body: &str) {
    let active = catalog.active_notes().expect("读取所有活动笔记");
    assert_eq!(active.len(), 1, "目录不能为同一路径分配重复笔记");
    assert_eq!(active[0].note_id, id);
    assert_eq!(active[0].relative_path, Path::new(RELATIVE_NOTE));
    assert_eq!(active[0].title, title);
    assert_eq!(active[0].content_hash, blake3::hash(body.as_bytes()).as_bytes());
}

#[test]
fn a_process_killed_after_body_exchange_recovers_the_same_note_offline() {
    if let Some(root) = std::env::var_os(CHILD_WORKSPACE) {
        publish_until_body_is_exchanged(Path::new(&root));
    }

    let mut fixture = Fixture::new();
    let previous = fixture.store_previous_baseline();
    let attachment = fixture.stage_remote_attachment();
    let displaced = recovery_path(&fixture.intent).expect("重建交换检查点路径");
    let Fixture { _directory, workspace, catalog, store, source, intent } = fixture;
    drop(catalog);
    drop(store);
    kill_child_at_body_exchange(&workspace);

    let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
        .expect("终止发布进程后重开目录");
    assert_catalog_identity(&catalog, previous.note_id, &previous.title, LOCAL);
    assert_body(&workspace, RELATIVE_NOTE, REMOTE);
    assert_body(&workspace, &displaced, LOCAL);
    let store = Store::open(&workspace).expect("终止发布进程后重开同步库");
    assert_eq!(store.baselines(&source).expect("读取恢复前的旧基线"), [previous]);
    assert_eq!(
        store.intent(&source, REMOTE_OBJECT_ID).expect("读取持久化意图"),
        Some(intent.clone())
    );
    drop(store);

    assert_recovered(&workspace, &catalog, &source, &intent, &attachment, &displaced);
}

fn assert_recovered(
    workspace: &Workspace,
    catalog: &Catalog,
    source: &Source,
    intent: &Intent,
    attachment: &Resource,
    displaced: &Path,
) {
    assert_eq!(recover_published(workspace, catalog).expect("离线恢复已交换正文"), 1);
    assert_eq!(recover_published(workspace, catalog).expect("重复启动验证幂等"), 0);
    assert_catalog_identity(catalog, intent.target.note_id, &intent.target.title, REMOTE);
    assert_body(workspace, RELATIVE_NOTE, REMOTE);
    let store = Store::open(workspace).expect("读取恢复后的基线");
    assert!(store.intent(source, &intent.target.object_id).expect("核对意图已清除").is_none());
    assert_eq!(store.baselines(source).expect("读取新基线"), std::slice::from_ref(&intent.target));
    assert_published_attachments(workspace, &store, attachment);
    assert_body(workspace, displaced, LOCAL);
}

fn assert_published_attachments(workspace: &Workspace, store: &Store, attachment: &Resource) {
    assert_eq!(store.object(&attachment.digest).expect("读取归档原件"), UPDATED_IMAGE);
    assert_eq!(
        fs::read(workspace.root().join(&attachment.relative_path)).expect("读取离线附件"),
        UPDATED_IMAGE
    );
    assert_eq!(fs::read(workspace.root().join(RELATIVE_IMAGE)).expect("读取原有本地附件"), IMAGE);
}

fn kill_child_at_body_exchange(workspace: &Workspace) {
    const TEST_NAME: &str = "engine::publication::tests::a_process_killed_after_body_exchange_recovers_the_same_note_offline";
    let mut child = Command::new(std::env::current_exe().expect("定位本机验收程序"))
        .args(["--exact", TEST_NAME, "--nocapture"])
        .env(CHILD_WORKSPACE, workspace.root())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("启动独立发布进程");
    let output = child.stdout.take().expect("读取发布进程的检查点信号");
    let (sender, checkpoint) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        if BufReader::new(output).lines().map_while(Result::ok).any(|line| line == BODY_EXCHANGED) {
            let _ = sender.send(());
        }
    });
    let reached = checkpoint.recv_timeout(CHECKPOINT_TIMEOUT);
    let killed = child.kill();
    drop(child.stdin.take());
    let status = child.wait().expect("回收发布进程");
    reader.join().expect("退出检查点监听线程");
    reached.expect("发布进程应在终止前完成真实正文交换");
    killed.expect("强制终止本机合成发布进程");
    assert!(!status.success());
}

fn publish_until_body_is_exchanged(root: &Path) -> ! {
    let workspace = Workspace::open_or_initialize(root).expect("在独立进程打开测试工作区");
    let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
        .expect("读取测试目录索引");
    let store = Store::open(&workspace).expect("读取同步库");
    let _lease = store.acquire_writer().expect("获取正常同步使用的写入权");
    let source = store.active_source().expect("读取当前连接").expect("合成连接已保存");
    let intent = store.intent(&source, REMOTE_OBJECT_ID).expect("读取待发布意图").expect("已暂存");
    let outcome = apply_intent(
        &catalog,
        &store,
        &source,
        &PullControl::default(),
        &intent,
        &|_| {},
        |_, _| {
            if fs::read_to_string(workspace.root().join(RELATIVE_NOTE))? == REMOTE {
                wait_for_parent_to_kill();
            }
            attachments_match(&workspace, &intent)
        },
    );
    panic!("未到达进程终止检查点：{outcome:?}");
}

fn wait_for_parent_to_kill() -> ! {
    let mut output = io::stdout().lock();
    writeln!(output, "\n{BODY_EXCHANGED}").expect("通知父进程正文已交换");
    output.flush().expect("发送检查点信号");
    let _ = io::stdin().read_exact(&mut [0]);
    panic!("父进程应在关闭管道前终止此进程");
}

#[test]
fn sqlite_full_at_binding_commit_preserves_the_published_note_and_retries_the_same_id() {
    let mut fixture = Fixture::new();
    let previous = fixture.store_previous_baseline();
    let note_id = previous.note_id;
    let attachment = fixture.stage_remote_attachment();
    let original_limit = impose_disk_limit(fixture.store.connection(), FullAt::BindingWrite);

    assert_sqlite_full(
        fixture.apply(&fixture.store, &fixture.intent).expect_err("基线写入必须耗尽配额"),
    );
    fixture.assert_body(RELATIVE_NOTE, REMOTE);
    let displaced = recovery_path(&fixture.intent).expect("可重建原正文保留路径");
    fixture.assert_body(&displaced, LOCAL);
    assert_catalog_identity(&fixture.catalog, note_id, "新标题", REMOTE);
    assert_eq!(fixture.baselines(), [previous]);
    assert_eq!(
        fixture
            .store
            .intent(&fixture.source, &fixture.intent.target.object_id)
            .expect("读取暂存意图"),
        Some(fixture.intent.clone()),
    );
    assert_eq!(
        fs::read(fixture.workspace.root().join(&attachment.relative_path))
            .expect("磁盘上的附件已发布"),
        UPDATED_IMAGE
    );

    release_disk_limit(fixture.store.connection(), original_limit);
    let Fixture { _directory, workspace, catalog, store, source, intent } = fixture;
    drop(catalog);
    drop(store);
    let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
        .expect("恢复容量后重开目录");
    assert_recovered(&workspace, &catalog, &source, &intent, &attachment, &displaced);
}

struct FixtureNote(Detail);

impl FixtureNote {
    fn for_target(target: &Baseline) -> Self {
        Self(Detail {
            listing: Listing {
                object_id: target.object_id.clone(),
                notebook_id: target.notebook_id.clone(),
                version: target.version.clone(),
                title: target.title.clone(),
                disposition: Disposition::Active,
            },
            html: format!("<p>{REMOTE}</p>"),
            metadata: serde_json::json!({}),
            attachments: vec![],
        })
    }
}

impl Reader for FixtureNote {
    fn list(&self) -> io::Result<Vec<Listing>> {
        Ok(vec![self.0.listing.clone()])
    }

    fn detail(&self, _listing: &Listing) -> io::Result<Detail> {
        Ok(self.0.clone())
    }

    fn download(
        &self,
        _note: &Detail,
        _attachment: &Attachment,
        _output: &mut dyn Write,
    ) -> io::Result<()> {
        Err(io::Error::other("测试笔记不声明任何远端附件"))
    }
}

#[test]
fn archived_checkpoint_checks_the_original_without_falling_back_to_a_download() {
    let mut fixture = Fixture::new();
    let original = fixture.stage_remote_attachment();
    let target = &fixture.intent.target;
    let mut reader = FixtureNote::for_target(target);
    reader.0.attachments.push(Attachment {
        file_id: "original".into(),
        reference: "image".into(),
        name: original.name.clone(),
        size: Some(original.size),
        content_type: None,
        sha256: None,
        md5: None,
    });
    let attachment = &reader.0.attachments[0];
    let archive =
        Archive::from([((&attachment.file_id, &attachment.reference), original.digest.as_str())]);
    let control = PullControl::default();
    let context = PullContext::silent(
        &fixture.workspace,
        &fixture.catalog,
        &fixture.store,
        &fixture.source,
        &reader,
        &control,
    );
    let stage = || {
        stage_resources(
            &context,
            &reader.0,
            target.note_id,
            Path::new("meeting"),
            &[],
            Some(&archive),
        )
    };
    let staged = stage().expect("归档原件可直接用于恢复");
    assert_eq!(staged.resources[0].digest, original.digest);
    assert_eq!(staged.resources[0].size, original.size);

    let object = fixture.workspace.metadata_directory().join("sync/objects").join(&original.digest);
    fs::write(object, vec![0; UPDATED_IMAGE.len()]).expect("模拟同长度的归档损坏");
    assert!(matches!(stage(), Err(Error::Io(cause))
        if matches!(cause.get_ref().and_then(|e| e.downcast_ref::<StoreError>()), Some(StoreError::InvalidObject))));
    fixture.assert_body(RELATIVE_NOTE, LOCAL);
    assert!(fixture.baselines().is_empty());
}

#[test]
fn converter_upgrade_rebuilds_unpublished_projection_before_resuming_the_pull() {
    let fixture = Fixture::new();
    let intent = fixture.stage_previous_projection();
    fixture.assert_recovered_count(0);
    fixture.assert_body(RELATIVE_NOTE, LOCAL);

    let reopened = Store::open(&fixture.workspace).expect("重开同步库");
    assert_eq!(fixture.pull_target(&reopened, &intent.target), ItemState::Applied);
    let updated = reopened.baselines(&fixture.source).expect("读取升级后基线").remove(0);
    assert_eq!(updated.converter_version, CONVERTER_VERSION);
    assert_eq!(updated.note_id, intent.target.note_id);
    assert_eq!(updated.relative_path, intent.target.relative_path);
    assert_eq!(updated.version, intent.target.version);
    let expected = format!("{REMOTE}\n");
    fixture.assert_body(RELATIVE_NOTE, &expected);
    assert_catalog_identity(&fixture.catalog, updated.note_id, &updated.title, &expected);
    assert_eq!(fixture.pull_target(&reopened, &updated), ItemState::Unchanged);
}

#[test]
fn converter_upgrade_preserves_local_edits_made_while_the_old_projection_waited() {
    let fixture = Fixture::new();
    let intent = fixture.stage_previous_projection();
    let previous = fixture.baselines();
    fs::write(fixture.workspace.root().join(RELATIVE_NOTE), LATER).expect("保存暂缓期间的本机编辑");

    assert_eq!(fixture.pull_target(&fixture.store, &intent.target), ItemState::Conflict);
    let conflict = fixture.store.conflicts(&fixture.source).expect("读取冲突").remove(0);
    assert_eq!(conflict.base.as_ref(), previous.first());
    assert_eq!(conflict.remote.converter_version, CONVERTER_VERSION);
    assert_eq!(conflict.remote.note_id, intent.target.note_id);
    assert_eq!(fixture.baselines(), previous);
    fixture.assert_body(RELATIVE_NOTE, LATER);
}

#[test]
fn converter_upgrade_recovers_a_prior_version_that_already_exchanged_the_body() {
    let fixture = Fixture::new();
    let intent = fixture.stage_previous_projection();
    let displaced = fixture.simulate_interruption_after_exchange(REMOTE);
    fixture.assert_recovered_count(1);
    assert_catalog_identity(&fixture.catalog, intent.target.note_id, &intent.target.title, REMOTE);
    fixture.assert_body(&displaced, LOCAL);
    assert_eq!(fixture.baselines(), std::slice::from_ref(&intent.target));

    assert_eq!(fixture.pull_target(&fixture.store, &intent.target), ItemState::Applied);
    let updated = fixture.baselines().remove(0);
    assert_eq!(updated.note_id, intent.target.note_id);
    assert_eq!(updated.converter_version, CONVERTER_VERSION);
    fixture.assert_body(RELATIVE_NOTE, &format!("{REMOTE}\n"));
}

#[test]
fn converter_upgrade_refreshes_an_active_conflict_without_a_new_remote_version() {
    let fixture = Fixture::new();
    let (intent, selected) = fixture.previous_conflict();
    let draft = fixture
        .store
        .save_merge_draft(&fixture.source, &selected, None, "用户保存的草稿")
        .expect("保存旧快照上的人工草稿");
    assert_eq!(fixture.pull_target(&fixture.store, &intent.target), ItemState::Conflict);
    let refreshed = fixture
        .store
        .conflict_snapshot(&fixture.source, &intent.target.object_id)
        .expect("读取冲突")
        .expect("冲突仍待处理");
    assert_eq!(refreshed.version.remote_version, selected.remote_version);
    assert_ne!(refreshed.version.snapshot_digest, selected.snapshot_digest);
    assert_eq!(refreshed.remote.markdown, format!("{REMOTE}\n"));
    assert_eq!(refreshed.local.expect("本机快照仍可读").markdown, LATER);
    fixture.assert_body(RELATIVE_NOTE, LATER);
    let old = fixture
        .store
        .conflict_snapshot_at(&fixture.source, &selected)
        .expect("读取旧版冲突")
        .expect("旧案已归档");
    assert_eq!(old.remote.markdown, REMOTE);
    assert_eq!(
        fixture.store.merge_draft(&fixture.source, &selected).expect("旧草稿仍可读取"),
        Some(draft)
    );
}

#[test]
fn converter_upgrade_rejects_adopting_an_obsolete_projection_before_refresh() {
    let fixture = Fixture::new();
    let (intent, selected) = fixture.previous_conflict();
    fixture.map_target(&fixture.store, &intent.target);
    let job = ConflictResolutionJob {
        workspace: &fixture.workspace,
        catalog: &fixture.catalog,
        store: &fixture.store,
        source: &fixture.source,
        reader: &FixtureNote::for_target(&intent.target),
        control: &PullControl::default(),
    };
    assert!(matches!(
        job.resolve(&selected, ConflictResolution::AdoptRemote),
        Err(Error::Conflict(ConflictError::StaleConflict))
    ));
    fixture.assert_body(RELATIVE_NOTE, LATER);
}

#[test]
fn sqlite_full_at_intent_write_leaves_the_existing_note_unchanged_before_publication() {
    let fixture = Fixture::new();
    let previous = fixture.store_previous_baseline();
    let target = &fixture.intent.target;
    let local = Local::read(&fixture.workspace, &fixture.catalog, Some(&previous))
        .expect("读取未修改的原笔记");
    let reader = FixtureNote::for_target(target);
    let pull = PullContext {
        workspace: &fixture.workspace,
        catalog: &fixture.catalog,
        store: &fixture.store,
        source: &fixture.source,
        reader: &reader,
        control: &PullControl::default(),
        emit: &|_| {},
        attachment_hints: None,
    };
    let mapping =
        Mapping { notebook_id: previous.notebook_id.clone(), directory: "meeting".into() };
    let original_limit = impose_disk_limit(fixture.store.connection(), FullAt::IntentWrite);

    let download = || {
        pull.download_and_apply(
            &reader.0.listing,
            &mapping,
            Some(&previous),
            &local,
            PullItemSource::Regular,
        )
    };
    assert_sqlite_full(download().expect_err("未能写入发布意图时绝不能交换正文"));
    fixture.assert_body(RELATIVE_NOTE, LOCAL);
    assert_catalog_identity(&fixture.catalog, previous.note_id, "旧标题", LOCAL);
    assert!(
        fixture
            .store
            .intent(&fixture.source, &target.object_id)
            .expect("读取未提交的意图")
            .is_none()
    );
    assert_eq!(fixture.baselines().as_slice(), std::slice::from_ref(&previous));

    release_disk_limit(fixture.store.connection(), original_limit);
    fixture.assert_recovered_count(0);
    let (updated, state) = download().expect("恢复容量后正常重试");
    assert_eq!(updated, Some(previous.note_id));
    assert_eq!(state, ItemState::Applied);
    let expected = format!("{REMOTE}\n");
    fixture.assert_body(RELATIVE_NOTE, &expected);
    assert_catalog_identity(&fixture.catalog, previous.note_id, "新标题", &expected);
}

#[test]
fn attachment_changed_after_inspection_leaves_active_body_untouched() {
    let fixture = Fixture::new();
    fixture.update_image();

    let path = conflict_path(fixture.apply(&fixture.store, &fixture.intent));
    assert_eq!(path, Path::new(RELATIVE_NOTE));
    fixture.assert_body(path, LOCAL);
    assert!(fixture.baselines().is_empty());
}

#[test]
fn a_successful_guarded_publish_keeps_an_already_open_original_file_reachable() {
    let fixture = Fixture::new();
    let mut editor = fs::OpenOptions::new()
        .write(true)
        .open(fixture.workspace.root().join(RELATIVE_NOTE))
        .expect("外部编辑器打开原正文");
    assert_eq!(
        fixture.apply(&fixture.store, &fixture.intent).expect("同步发布成功"),
        ItemState::Applied
    );

    editor.set_len(0).expect("外部编辑器截断其打开的原始 inode");
    editor.write_all(LATER.as_bytes()).expect("写入外部编辑");
    editor.sync_all().expect("持久化外部编辑");
    let recovery = recovery_path(&fixture.intent).expect("恢复路径可重建");
    fixture.assert_body(recovery, LATER);
    fixture.assert_body(RELATIVE_NOTE, REMOTE);
    assert_eq!(fixture.baselines(), [fixture.intent.target]);
}

#[test]
fn changing_an_attachment_at_the_live_exchange_aborts_the_catalog_transaction() {
    let fixture = Fixture::new();
    let path = fixture.conflict_after_exchange(|| {
        fixture.update_image();
        Ok(())
    });

    assert_eq!(path, Path::new(RELATIVE_NOTE));
    fixture.assert_body(path, LOCAL);
    let recovery = recovery_path(&fixture.intent).expect("恢复路径可重建");
    fixture.assert_body(recovery, REMOTE);
    fixture.assert_title("旧标题");
    assert!(fixture.baselines().is_empty());
}

#[test]
fn an_unreadable_attachment_after_live_exchange_restores_the_original() {
    let fixture = Fixture::new();
    let path = fixture.conflict_after_exchange(|| Err(io::ErrorKind::PermissionDenied.into()));

    assert_eq!(path, Path::new(RELATIVE_NOTE));
    fixture.assert_body(path, LOCAL);
    assert!(fixture.baselines().is_empty());
}

#[test]
fn changing_an_attachment_after_live_catalog_commit_keeps_the_old_inode_reachable() {
    let fixture = Fixture::new();
    let exchanged = Cell::new(false);
    let path = fixture.conflict_after_exchange(|| {
        if exchanged.replace(true) {
            fixture.update_image();
        }
        Ok(())
    });

    assert_eq!(path, recovery_path(&fixture.intent).expect("恢复路径可重建"));
    fixture.assert_body(path, LOCAL);
    fixture.assert_body(RELATIVE_NOTE, REMOTE);
    fixture.assert_title("新标题");
    assert!(fixture.baselines().is_empty());
}

#[test]
fn reopening_before_catalog_commit_restores_original_after_an_attachment_change() {
    let fixture = Fixture::new();
    let recovery = fixture.simulate_interruption_after_exchange(REMOTE);
    fixture.update_image();
    let reopened = Store::open(&fixture.workspace).expect("重启同步存储");
    let intent = reopened
        .intent(&fixture.source, &fixture.intent.target.object_id)
        .expect("读取已暂存发布意图")
        .expect("中断操作仍在记录中");

    assert!(
        publication_started(&fixture.workspace, &fixture.catalog, &intent).expect("找回交换状态")
    );
    let path = conflict_path(fixture.apply(&reopened, &intent));
    assert_eq!(path, Path::new(RELATIVE_NOTE));
    fixture.assert_body(path, LOCAL);
    fixture.assert_body(recovery, REMOTE);
    assert!(
        publication_started(&fixture.workspace, &fixture.catalog, &intent)
            .expect("回滚后仍可捕获冲突")
    );
}

#[test]
fn an_attachment_change_after_catalog_commit_preserves_the_displaced_body() {
    let fixture = Fixture::new();
    let recovery = fixture.simulate_interruption_after_exchange(REMOTE);
    fixture
        .catalog
        .upsert_active_note(&catalog_note(fixture.intent.target.note_id, "新标题", REMOTE))
        .expect("模拟 Catalog 已提交新正文");
    fixture.update_image();

    let path = conflict_path(fixture.apply(&fixture.store, &fixture.intent));
    assert_eq!(path, recovery);
    fixture.assert_body(path, LOCAL);
    fixture.assert_body(RELATIVE_NOTE, REMOTE);
    assert!(fixture.baselines().is_empty());
}

#[test]
fn attachment_conflict_never_replaces_a_later_writer_at_the_active_path() {
    let fixture = Fixture::new();
    let recovery = fixture.simulate_interruption_after_exchange(LATER);
    fixture.update_image();

    let path = conflict_path(fixture.apply(&fixture.store, &fixture.intent));
    assert_eq!(path, recovery);
    fixture.assert_body(path, LOCAL);
    fixture.assert_body(RELATIVE_NOTE, LATER);
}
