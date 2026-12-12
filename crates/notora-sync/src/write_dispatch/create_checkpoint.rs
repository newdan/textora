//! Durable evidence from an independently read back plain note creation.

use super::checkpoint::Archive::PlainCreate;
use super::checkpoint::{self, current_operation};
use serde_json::Value;
use uuid::Uuid;

use crate::engine::Detail;
use crate::outbox::{
    ChangeKind, ExpectedReadBack, Observation, Operation, Phase, Reconciliation, RemoteRevision,
    SubmissionExpectation,
};
use crate::store::{Error, Source, Store};

pub(super) fn persist_verified(
    store: &Store,
    source: &Source,
    operation_id: Uuid,
    metadata: &Value,
    observation: &Observation,
) -> Result<(), Error> {
    store.require_active(source)?;
    let Some(operation) = current_operation(store, source, operation_id)? else { return Ok(()) };
    let Some(receipt) = CreateReceipt::pending(&operation) else { return Ok(()) };
    if *receipt.remote != observation.remote || *receipt.content != observation.content {
        return Ok(());
    }
    receipt.checked_html(metadata).ok_or(Error::InvalidObject)?;
    PlainCreate.save(store, source, operation_id, metadata)
}

/// Resume after a crash between persisting the verified GET and promoting the outbox row.
pub(super) fn pending_observation(
    store: &Store,
    source: &Source,
    operation_id: Uuid,
    notebook_id: &str,
    object_id: &str,
) -> Result<Option<Observation>, Error> {
    store.require_active(source)?;
    let Some(metadata) = PlainCreate.read::<Value>(store, source, operation_id)? else {
        return Ok(None);
    };
    let Some(operation) = current_operation(store, source, operation_id)? else { return Ok(None) };
    let Some(receipt) = CreateReceipt::pending(&operation) else { return Ok(None) };
    if receipt.remote.notebook_id != notebook_id
        || receipt.remote.object_id != object_id
        || receipt.checked_html(&metadata).is_none()
    {
        return Ok(None);
    }
    Ok(Some(Observation {
        remote: receipt.remote.clone(),
        content: receipt.content.clone(),
        located_by_operation: None,
        attachment_names: Default::default(),
    }))
}

/// Load only when the exact creation has been confirmed in the durable outbox.
pub(super) fn load(
    store: &Store,
    source: &Source,
    operation: &Operation,
) -> Result<Option<Detail>, Error> {
    let Phase::Confirmed { remote, content } = &operation.phase else { return Ok(None) };
    if !is_plain_create(operation) {
        return Ok(None);
    }
    store.require_active(source)?;
    let Some(metadata) = PlainCreate.read::<Value>(store, source, operation.id)? else {
        return Ok(None);
    };
    if current_operation(store, source, operation.id)?.as_ref() != Some(operation) {
        return Ok(None);
    }
    let receipt = CreateReceipt { remote, content };
    let Some(html) = receipt.checked_html(&metadata) else { return Ok(None) };
    Ok(Some(Detail {
        listing: checkpoint::listing(remote, content),
        html: html.to_owned(),
        metadata,
        attachments: vec![],
    }))
}

struct CreateReceipt<'a> {
    remote: &'a RemoteRevision,
    content: &'a ExpectedReadBack,
}

impl<'a> CreateReceipt<'a> {
    fn pending(operation: &'a Operation) -> Option<Self> {
        if !is_plain_create(operation) {
            return None;
        }
        let (remote, content) = match &operation.phase {
            Phase::AwaitingReadBack {
                expected: SubmissionExpectation::ReceiptCreate(content),
                response,
            }
            | Phase::NeedsReconciliation {
                pending:
                    Reconciliation::Submission {
                        expected: SubmissionExpectation::ReceiptCreate(content),
                        response: Some(response),
                    },
                ..
            } => (response, content),
            _ => return None,
        };
        Some(Self { remote, content })
    }

    fn checked_html<'note>(&self, metadata: &'note Value) -> Option<&'note str> {
        if !self.content.attachments.is_empty()
            || !metadata.get("attachment").is_none_or(empty_manifest)
            || !metadata.get("attachments").is_none_or(empty_manifest)
        {
            return None;
        }
        checkpoint::checked_html(self.remote, self.content, metadata)
    }
}

fn is_plain_create(operation: &Operation) -> bool {
    operation.change.kind == ChangeKind::Create
        && operation.change.base.is_none()
        && operation.change.revision.attachments.is_empty()
        && operation.uploaded_attachments.is_empty()
}

fn empty_manifest(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Object(attachments) => attachments.is_empty(),
        Value::Array(attachments) => attachments.is_empty(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use notora_core::{NoteId, Workspace};
    use serde_json::json;

    use super::*;
    use crate::outbox::{
        Change, ChangeKind, ExpectedReadBack, Outbox, Phase, RemoteDisposition, RemoteRevision,
        SavedRevision,
    };

    const NOTEBOOK: &str = "verified-notebook";
    const OBJECT: &str = "verified-created-note";
    const TITLE: &str = "第一版";
    const HTML: &str = "<p>已核实的第一版</p>";
    const MARKDOWN: &str = "已核实的第一版";

    struct Fixture {
        _directory: tempfile::TempDir,
        workspace: Workspace,
        store: Store,
        source: Source,
        operation_id: Uuid,
        observation: Observation,
    }

    impl Fixture {
        fn new() -> Self {
            let directory = tempfile::tempdir().expect("创建工作区");
            let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
            let store = Store::open(&workspace).expect("打开同步存储");
            let source = store.select_source("https://nas.example", "fixture").expect("选择来源");
            let outbox = Outbox::open(&store).expect("打开队列");
            let change = Change {
                kind: ChangeKind::Create,
                notebook_id: NOTEBOOK.into(),
                base: None,
                revision: SavedRevision {
                    title: TITLE.into(),
                    markdown_digest: store.put_object(MARKDOWN.as_bytes()).expect("保存正文"),
                    attachments: vec![],
                },
            };
            let operation_id =
                outbox.enqueue(&source, NoteId::generate(), change).expect("加入队列").id;
            outbox.claim(&source).expect("领取队列项").expect("待发送项存在");
            let observation = Observation {
                remote: RemoteRevision {
                    notebook_id: NOTEBOOK.into(),
                    object_id: OBJECT.into(),
                    version: "1".into(),
                },
                content: ExpectedReadBack {
                    notebook_id: NOTEBOOK.into(),
                    title: TITLE.into(),
                    body_digest: blake3::hash(HTML.as_bytes()).to_hex().to_string(),
                    attachments: vec![],
                    disposition: RemoteDisposition::Active,
                },
                located_by_operation: None,
                attachment_names: Default::default(),
            };
            outbox
                .begin_acknowledged_create(&source, operation_id, observation.content.clone())
                .expect("持久化创建意图");
            Self { _directory: directory, workspace, store, source, operation_id, observation }
        }

        fn record_reply(&self) {
            Outbox::open(&self.store)
                .expect("打开队列")
                .submission_response(
                    &self.source,
                    self.operation_id,
                    self.observation.remote.clone(),
                )
                .expect("持久化服务器回执");
        }

        fn persist(&self, raw: &Value) {
            persist_verified(&self.store, &self.source, self.operation_id, raw, &self.observation)
                .expect("保存已独立读回的快照");
        }
    }

    fn metadata() -> Value {
        json!({"object_id": OBJECT, "parent_id": NOTEBOOK, "ver": 1, "title": TITLE, "content": HTML})
    }

    #[test]
    fn persists_the_verified_create_before_confirmation_and_loads_it_after_reopening() {
        let fixture = Fixture::new();
        fixture.record_reply();
        fixture.persist(&metadata());
        drop(fixture.store);
        let reopened = Store::open(&fixture.workspace).expect("重启本地同步库");
        let outbox = Outbox::open(&reopened).expect("打开发送队列");
        let observation =
            pending_observation(&reopened, &fixture.source, fixture.operation_id, NOTEBOOK, OBJECT)
                .expect("已核对的服务器回执应可恢复")
                .expect("重启后不依赖再请求远端详情");
        assert_eq!(observation, fixture.observation);
        let confirmed = outbox
            .confirm(&fixture.source, fixture.operation_id, observation)
            .expect("恢复确认创建");
        assert!(matches!(confirmed.phase, Phase::Confirmed { .. }));
        let recovered = load(&reopened, &fixture.source, &confirmed)
            .expect("载入已确认快照")
            .expect("无需从远端重读旧版");
        assert_eq!(recovered.metadata, metadata());
        assert_eq!(recovered.html, HTML);
        assert_eq!(recovered.listing.version, "1");
    }

    #[test]
    fn ignores_an_unacknowledged_or_unmatched_observation() {
        let fixture = Fixture::new();
        fixture.persist(&metadata());
        assert!(
            pending_observation(
                &fixture.store,
                &fixture.source,
                fixture.operation_id,
                NOTEBOOK,
                OBJECT
            )
            .expect("未获得回执")
            .is_none()
        );
        fixture.record_reply();
        for changed in [
            json!({"ver": 2}),
            json!({"content": "改过的正文"}),
            json!({"title": "改过的标题"}),
            json!({"parent_id": "foreign"}),
            json!({"object_id": "foreign"}),
            json!({"attachment": {"new-file":{"name":"unexpected.png"}}}),
            json!({"attachment": {}, "attachments": {"new-file":{"name":"unexpected.png"}}}),
            json!({"encrypt": true}),
            json!({"recycle": true}),
        ] {
            let mut raw = metadata();
            raw.as_object_mut()
                .expect("详情是对象")
                .extend(changed.as_object().expect("更新是对象").clone());
            assert!(matches!(
                persist_verified(
                    &fixture.store,
                    &fixture.source,
                    fixture.operation_id,
                    &raw,
                    &fixture.observation,
                ),
                Err(Error::InvalidObject)
            ));
            assert!(
                pending_observation(
                    &fixture.store,
                    &fixture.source,
                    fixture.operation_id,
                    NOTEBOOK,
                    OBJECT
                )
                .expect("不一致的原始内容不能保存为快照")
                .is_none()
            );
        }
    }

    #[test]
    fn a_legacy_confirmation_without_a_checkpoint_is_left_for_the_existing_path() {
        let fixture = Fixture::new();
        fixture.record_reply();
        let confirmed = Outbox::open(&fixture.store)
            .expect("打开队列")
            .confirm(&fixture.source, fixture.operation_id, fixture.observation)
            .expect("记录旧版确认");
        assert!(
            load(&fixture.store, &fixture.source, &confirmed)
                .expect("没有快照表时可回退")
                .is_none()
        );
    }

    #[test]
    fn a_saved_checkpoint_still_requires_the_same_source_and_confirmed_metadata() {
        let fixture = Fixture::new();
        fixture.record_reply();
        fixture.persist(&metadata());
        let confirmed = Outbox::open(&fixture.store)
            .expect("打开队列")
            .confirm(&fixture.source, fixture.operation_id, fixture.observation)
            .expect("记录已确认写入");

        let other = fixture.store.select_source("https://nas.example", "other").expect("切换账号");
        assert!(load(&fixture.store, &other, &confirmed).expect("来源隔离").is_none());
        assert_eq!(
            fixture.store.select_source("https://nas.example", "fixture").expect("切回原账号"),
            fixture.source
        );

        let mut changed = metadata();
        changed["ver"] = json!(2);
        let digest = fixture
            .store
            .put_object(&serde_json::to_vec(&changed).expect("序列化变化后的详情"))
            .expect("写入有效但与回执不一致的对象");
        fixture
            .store
            .connection()
            .execute("UPDATE create_readback_snapshots SET metadata_digest = ?1", [digest])
            .expect("模拟错误的快照关联");
        assert!(
            load(&fixture.store, &fixture.source, &confirmed).expect("不能用于确认版本").is_none()
        );
    }
}
