use std::cell::RefCell;
use std::fs;
use std::io::{self, Write};

use notora_core::{Catalog, Workspace};
use notora_sync::engine::{
    Attachment, ConfirmedWrite, ConfirmedWriteOutcome, Detail, Disposition, ItemState, Listing,
    PullControl, PullJob, Reader, Report, advance_confirmed_write,
};
use notora_sync::outbound_projection::prepare_create;
use notora_sync::outbox::{
    Change, ChangeKind, ExpectedReadBack, Observation, Operation, Outbox, Phase, RemoteRevision,
    SavedRevision,
};
use notora_sync::store::{Mapping, Source, Store};
use serde_json::json;

const BOOK: &str = "mapped-book";
const CREATED: &str = "confirmed-create-id";
const OTHER: &str = "unrelated-note-id";
const LOCAL_MARKDOWN: &str = "本地已保存正文\n";

struct Remote {
    notes: Vec<Detail>,
    fetched: RefCell<Vec<String>>,
}

impl Remote {
    fn note(object_id: &str, title: &str, html: &str) -> Detail {
        Detail {
            listing: Listing {
                object_id: object_id.into(),
                notebook_id: BOOK.into(),
                version: "1".into(),
                title: title.into(),
                disposition: Disposition::Active,
            },
            html: html.into(),
            metadata: json!({
                "object_id": object_id, "parent_id": BOOK, "ver": 1,
                "title": title, "content": html, "encrypt": false, "recycle": false,
            }),
            attachments: Vec::new(),
        }
    }
}

impl Reader for Remote {
    fn list(&self) -> io::Result<Vec<Listing>> {
        Ok(self.notes.iter().map(|note| note.listing.clone()).collect())
    }

    fn detail(&self, listing: &Listing) -> io::Result<Detail> {
        self.fetched.borrow_mut().push(listing.object_id.clone());
        self.notes
            .iter()
            .find(|note| note.listing == *listing)
            .cloned()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "没有该测试笔记"))
    }

    fn download(&self, _: &Detail, _: &Attachment, _: &mut dyn Write) -> io::Result<()> {
        panic!("测试笔记没有附件");
    }
}

struct Fixture {
    _directory: tempfile::TempDir,
    workspace: Workspace,
    catalog: Catalog,
    store: Store,
    source: Source,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().expect("创建测试目录");
        let workspace = Workspace::open_or_initialize(directory.path()).expect("打开测试工作区");
        let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
            .expect("打开本地索引");
        let store = Store::open(&workspace).expect("打开同步存储");
        let source = store.select_source("https://nas.example", "reader").expect("选择来源");
        store.save_mapping(&source, &Self::mapping()).expect("保存映射");
        Self { _directory: directory, workspace, catalog, store, source }
    }

    fn mapping() -> Mapping {
        Mapping { notebook_id: BOOK.into(), directory: "会议".into() }
    }

    fn start_create(&self, outbox: &Outbox) -> (Operation, ExpectedReadBack, Remote) {
        let relative = Self::mapping().directory.join("同名笔记.md");
        fs::create_dir_all(self.workspace.root().join(Self::mapping().directory))
            .expect("创建映射目录");
        fs::write(self.workspace.root().join(&relative), LOCAL_MARKDOWN).expect("保存本地笔记");
        notora_core::scan_workspace_paths(&self.workspace, &self.catalog, &[relative])
            .expect("为本地文件建立身份");
        let note = self.catalog.active_notes().expect("读取索引").remove(0);
        outbox
            .enqueue(
                &self.source,
                note.note_id,
                Change {
                    kind: ChangeKind::Create,
                    notebook_id: BOOK.into(),
                    base: None,
                    revision: SavedRevision {
                        title: note.title,
                        markdown_digest: self
                            .store
                            .put_object(LOCAL_MARKDOWN.as_bytes())
                            .expect("存储已保存版本"),
                        attachments: Vec::new(),
                    },
                },
            )
            .expect("将本地新建操作入队");
        let operation = outbox.claim(&self.source).expect("读取队列").expect("取出新建操作");
        let prepared = prepare_create(&self.store, &operation).expect("转换发送候选");
        let expected = prepared.expected;
        let html = prepared.request.parameters()["content"].as_str().expect("准备远端正文");
        let remote = Remote {
            notes: vec![
                Remote::note(CREATED, &expected.title, html),
                Remote::note(OTHER, &expected.title, html),
            ],
            fetched: RefCell::new(Vec::new()),
        };
        outbox
            .begin_acknowledged_create(&self.source, operation.id, expected.clone())
            .expect("记录提交检查点");
        (operation, expected, remote)
    }

    fn pull(&self, source: &Source, remote: &Remote, retry: Option<&str>) -> Report {
        let job = PullJob {
            workspace: &self.workspace,
            catalog: &self.catalog,
            store: &self.store,
            source,
            reader: remote,
            control: &PullControl::default(),
        };
        match retry {
            Some(object_id) => job.retry(object_id, |_| {}),
            None => job.run(|_| {}),
        }
        .expect("拉取完成")
    }
}

#[test]
fn pulls_defer_known_create_receipts_until_the_original_note_is_bound() {
    let fixture = Fixture::new();
    let outbox = Outbox::open(&fixture.store).expect("打开持久队列");
    let (operation, expected, remote) = fixture.start_create(&outbox);
    let receipt =
        RemoteRevision { notebook_id: BOOK.into(), object_id: CREATED.into(), version: "1".into() };
    outbox
        .submission_response(&fixture.source, operation.id, receipt.clone())
        .expect("保留带远端对象 ID 的新建回执");

    let pending = fixture.pull(&fixture.source, &remote, None);
    assert_eq!(pending.items[0].object_id, CREATED);
    assert_eq!(pending.items[0].state, ItemState::Deferred);
    assert_eq!(pending.items[0].note_id, Some(operation.note_id));
    assert_eq!(pending.items[1].object_id, OTHER);
    assert_eq!(pending.items[1].state, ItemState::Applied);
    assert_eq!(*remote.fetched.borrow(), [OTHER]);

    outbox.recover_interrupted(&fixture.source).expect("恢复中断队列并保留回执");
    let retry = fixture.pull(&fixture.source, &remote, Some(CREATED));
    assert_eq!(retry.items.len(), 1);
    assert_eq!(retry.items[0].state, ItemState::Deferred);
    assert_eq!(retry.items[0].note_id, Some(operation.note_id));

    outbox
        .confirm(
            &fixture.source,
            operation.id,
            Observation {
                remote: receipt,
                content: expected,
                located_by_operation: None,
                attachment_names: Default::default(),
            },
        )
        .expect("回读验证通过");
    let confirmed = fixture.pull(&fixture.source, &remote, None);
    assert_eq!(confirmed.items[0].state, ItemState::Deferred);
    assert_eq!(confirmed.items[0].note_id, Some(operation.note_id));
    assert_eq!(*remote.fetched.borrow(), [OTHER]);
    assert_eq!(fixture.catalog.active_notes().expect("读取本地索引").len(), 2);

    assert_eq!(
        advance_confirmed_write(&ConfirmedWrite {
            workspace: &fixture.workspace,
            catalog: &fixture.catalog,
            store: &fixture.store,
            source: &fixture.source,
            operation_id: operation.id,
            reader: &remote,
            detail: &remote.notes[0],
        })
        .expect("用真实检查点绑定原本的本地笔记"),
        ConfirmedWriteOutcome::Advanced,
    );
    let bound = fixture.pull(&fixture.source, &remote, None);
    assert_eq!(bound.items[0].state, ItemState::Unchanged);
    assert_eq!(bound.items[0].note_id, Some(operation.note_id));
    assert_eq!(fixture.catalog.active_notes().expect("读取本地索引").len(), 2);
}

#[test]
fn pulls_update_the_established_binding_when_a_stale_create_receipt_claims_its_object() {
    let fixture = Fixture::new();
    let outbox = Outbox::open(&fixture.store).expect("打开持久队列");
    let (operation, expected, mut remote) = fixture.start_create(&outbox);
    let receipt =
        RemoteRevision { notebook_id: BOOK.into(), object_id: CREATED.into(), version: "1".into() };
    outbox
        .submission_response(&fixture.source, operation.id, receipt.clone())
        .expect("先保留新建操作的回执");
    let historical = outbox
        .confirm(
            &fixture.source,
            operation.id,
            Observation {
                remote: receipt,
                content: expected,
                located_by_operation: None,
                attachment_names: Default::default(),
            },
        )
        .expect("保留该操作已确认的历史状态");
    assert!(matches!(historical.phase, Phase::Confirmed { .. }));

    // Simulate a binding established when the receipt was absent from the visible journal.
    let database = fixture.workspace.metadata_directory().join("sync/state.sqlite3");
    let connection = rusqlite::Connection::open(database).expect("打开历史恢复夹具的数据库");
    let set_receipt_source = |source_id: String| {
        let updated = connection
            .execute(
                "UPDATE outbox_operations SET source_id = ?1 WHERE operation_id = ?2",
                [source_id, operation.id.to_string()],
            )
            .expect("更新夹具的回执来源");
        assert_eq!(updated, 1);
    };
    set_receipt_source(uuid::Uuid::new_v4().to_string());
    let imported = fixture.pull(&fixture.source, &remote, Some(CREATED));
    assert_eq!(imported.items[0].state, ItemState::Applied);
    let bound = fixture.store.baselines(&fixture.source).expect("读取合法绑定").remove(0);
    assert_ne!(bound.note_id, operation.note_id);
    set_receipt_source(fixture.source.id.to_string());

    let updated_html = "<p>远端合法绑定更新</p>";
    let updated = &mut remote.notes[0];
    updated.listing.version = "2".into();
    updated.html = updated_html.into();
    updated.metadata["ver"] = json!(2);
    updated.metadata["content"] = json!(updated_html);
    let report = fixture.pull(&fixture.source, &remote, None);
    assert_eq!(report.items[0].state, ItemState::Applied);
    assert_eq!(report.items[0].note_id, Some(bound.note_id));
    let actual = fs::read_to_string(fixture.workspace.root().join(bound.relative_path))
        .expect("读取已更新的绑定文件");
    assert!(actual.contains("远端合法绑定更新"));
    assert_eq!(
        fs::read_to_string(
            fixture.workspace.root().join(Fixture::mapping().directory).join("同名笔记.md")
        )
        .expect("读取历史回执指向的未绑定本地文件"),
        LOCAL_MARKDOWN,
    );
}

#[test]
fn pulls_do_not_guess_object_id_from_an_unidentified_submission() {
    let fixture = Fixture::new();
    let outbox = Outbox::open(&fixture.store).expect("打开持久队列");
    let (operation, _, remote) = fixture.start_create(&outbox);
    outbox.recover_interrupted(&fixture.source).expect("进程在回执前中断");
    let report = fixture.pull(&fixture.source, &remote, None);
    assert_eq!(report.items[0].state, ItemState::Applied);
    assert_ne!(report.items[0].note_id, Some(operation.note_id));
    assert_eq!(report.items[1].state, ItemState::Applied);
    assert_eq!(*remote.fetched.borrow(), [CREATED, OTHER]);
}

#[test]
fn pulls_do_not_borrow_create_receipts_from_another_source() {
    let fixture = Fixture::new();
    let outbox = Outbox::open(&fixture.store).expect("打开持久队列");
    let (operation, _, remote) = fixture.start_create(&outbox);
    outbox
        .submission_response(
            &fixture.source,
            operation.id,
            RemoteRevision {
                notebook_id: BOOK.into(),
                object_id: CREATED.into(),
                version: "1".into(),
            },
        )
        .expect("原来源已收到回执");
    let other = fixture.store.select_source("https://other.example", "reader").expect("切换来源");
    fixture.store.save_mapping(&other, &Fixture::mapping()).expect("当前来源有独立映射");

    let report = fixture.pull(&other, &remote, None);
    assert_eq!(report.items[0].state, ItemState::Applied);
    assert_ne!(report.items[0].note_id, Some(operation.note_id));
    assert_eq!(*remote.fetched.borrow(), [CREATED, OTHER]);
}

#[test]
fn repeated_receipts_reserve_the_remote_id_only_for_a_unique_owner() {
    for same_owner in [true, false] {
        let fixture = Fixture::new();
        let queue = Outbox::open(&fixture.store).expect("打开发送队列");
        let (operation, content, remote) = fixture.start_create(&queue);
        let receipt = RemoteRevision {
            notebook_id: BOOK.into(),
            object_id: CREATED.into(),
            version: "1".into(),
        };
        queue
            .submission_response(&fixture.source, operation.id, receipt.clone())
            .expect("保存第一条回执");
        let mut prior = operation.clone();
        prior.id = uuid::Uuid::new_v4();
        if !same_owner {
            prior.note_id = notora_core::NoteId::generate();
        }
        prior.phase = Phase::Confirmed { remote: receipt, content };
        let db = rusqlite::Connection::open(
            fixture.workspace.metadata_directory().join("sync/state.sqlite3"),
        )
        .expect("打开历史库");
        let record = serde_json::to_string(&prior).expect("编码历史回执");
        db.execute(
            "INSERT INTO outbox_operations (operation_id, source_id, note_id, state, record)
             VALUES (?1, ?2, ?3, 'confirmed', ?4)",
            rusqlite::params![
                prior.id.to_string(),
                fixture.source.id.to_string(),
                prior.note_id.to_string(),
                record,
            ],
        )
        .expect("模拟历史回执重复");
        for retry in [Some(CREATED), None] {
            let report = fixture.pull(&fixture.source, &remote, retry);
            assert_eq!(report.items[0].state, ItemState::Deferred);
            assert_eq!(report.items[0].note_id, same_owner.then_some(operation.note_id));
            assert!(!remote.fetched.borrow().iter().any(|id| id == CREATED));
        }
    }
}
