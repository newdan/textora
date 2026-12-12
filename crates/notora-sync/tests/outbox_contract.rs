mod queue_fixture;

use queue_fixture::{Fixture, digest};
use std::collections::BTreeMap;
use std::path::PathBuf;

use base64::Engine;
use notora_core::NoteId;
use notora_sync::outbox::{
    AttachmentIntent, Change, ChangeKind, ExpectedReadBack, Observation, Operation, Outbox, Phase,
    Reconciliation, ReconciliationReason, RemoteDisposition, RemoteRevision, SavedRevision,
    SubmissionExpectation, UploadedAttachment,
};
use notora_sync::store::{Mapping, Source, Store};
use uuid::Uuid;

const NOTEBOOK: &str = "test-notebook";

impl Fixture {
    fn new() -> Self {
        Self::for_account("researcher")
    }

    fn mapping(&self, directory: &str) -> Mapping {
        let mapping = Mapping { notebook_id: NOTEBOOK.into(), directory: directory.into() };
        self.store.save_mapping(&self.source, &mapping).expect("fixture mapping is persisted");
        mapping
    }
}

fn remote(version: &str) -> RemoteRevision {
    RemoteRevision {
        notebook_id: NOTEBOOK.into(),
        object_id: "server-object".into(),
        version: version.into(),
    }
}

fn change(kind: ChangeKind, base: Option<RemoteRevision>, title: &str, text: &str) -> Change {
    Change {
        kind,
        notebook_id: NOTEBOOK.into(),
        base,
        revision: SavedRevision {
            title: title.into(),
            markdown_digest: digest(text),
            attachments: vec![],
        },
    }
}

fn readback(title: &str, html: &str) -> ExpectedReadBack {
    ExpectedReadBack {
        notebook_id: NOTEBOOK.into(),
        title: title.into(),
        body_digest: digest(html),
        attachments: vec![],
        disposition: RemoteDisposition::Active,
    }
}

fn observe(receipt: RemoteRevision, content: ExpectedReadBack) -> Observation {
    Observation {
        remote: receipt,
        content,
        attachment_names: BTreeMap::new(),
        located_by_operation: None,
    }
}

fn claim_create(queue: &Outbox<'_>, source: &Source, markdown: &str) -> Operation {
    let operation = queue
        .enqueue(source, NoteId::generate(), change(ChangeKind::Create, None, "周会", markdown))
        .expect("create is queued");
    assert_eq!(
        queue.claim(source).expect("queue reads").expect("create is claimed").id,
        operation.id
    );
    operation
}

#[test]
fn create_receipt_cannot_take_an_object_already_bound_to_another_note() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    let binding_owner = NoteId::generate();
    let receipt = remote("committed");
    persist_attachment_binding(&fixture, binding_owner, &receipt.version, None);
    let operation = claim_create(&queue, &fixture.source, "共同正文");
    let contents = readback("周会", "<p>共同正文</p>");
    queue
        .begin_acknowledged_create(&fixture.source, operation.id, contents.clone())
        .expect("create is in flight");

    assert!(matches!(
        queue.submission_response(&fixture.source, operation.id, receipt.clone()),
        Err(notora_sync::outbox::Error::InvalidChange)
    ));
    let pending = queue
        .require_reconciliation(&fixture.source, operation.id)
        .expect("create stays unverified");
    assert!(matches!(
        pending.phase,
        Phase::NeedsReconciliation {
            pending: Reconciliation::Submission { response: None, .. },
            reason: ReconciliationReason::UnverifiedCreate,
        }
    ));

    let edit = queue
        .enqueue(
            &fixture.source,
            binding_owner,
            change(ChangeKind::Edit, Some(receipt.clone()), "周会", "后续正文"),
        )
        .expect("the binding owner can still send an edit");
    assert_eq!(
        queue.claim(&fixture.source).expect("queue reads").expect("the edit is claimed").id,
        edit.id
    );
    queue
        .begin_submission(&fixture.source, edit.id, Some(&receipt), contents)
        .expect("edit is in flight");
    queue
        .submission_response(&fixture.source, edit.id, remote("edit-version"))
        .expect("the original owner is unaffected");
}

#[test]
fn each_durable_create_receipt_reserves_the_object_for_its_original_note() {
    for confirm_first in [false, true] {
        let fixture = Fixture::new();
        let queue = fixture.queue();
        let receipt = remote("created");
        let contents = readback("周会", "<p>共同正文</p>");
        let owner = claim_create(&queue, &fixture.source, "共同正文");
        queue
            .begin_acknowledged_create(&fixture.source, owner.id, contents.clone())
            .expect("owner starts creation");
        queue
            .submission_response(&fixture.source, owner.id, receipt.clone())
            .expect("owner records the first receipt");
        if confirm_first {
            queue
                .confirm(&fixture.source, owner.id, observe(receipt.clone(), contents.clone()))
                .expect("owner is confirmed without a binding");
        } else {
            queue
                .require_reconciliation(&fixture.source, owner.id)
                .expect("owner keeps the receipt while awaiting verification");
        }
        let contender = claim_create(&queue, &fixture.source, "共同正文");
        queue
            .begin_acknowledged_create(&fixture.source, contender.id, contents.clone())
            .expect("different note starts creation");
        let reopened = Store::open(&fixture.workspace).expect("journal reopens");
        let queue = Outbox::open(&reopened).expect("open queue after restart");

        assert!(matches!(
            queue.submission_response(&fixture.source, contender.id, remote("different-version")),
            Err(notora_sync::outbox::Error::InvalidChange)
        ));
        let other_source = reopened
            .select_source("https://nas.example:5001", "another-researcher")
            .expect("switch source without discarding journal history");
        let other = claim_create(&queue, &other_source, "共同正文");
        queue
            .begin_acknowledged_create(&other_source, other.id, contents.clone())
            .expect("other source starts its own create");
        queue
            .submission_response(&other_source, other.id, receipt)
            .expect("receipt identity is scoped to its own source");
    }
}

#[test]
fn conflict_during_create_readback_stays_unverified_with_no_claim_to_the_other_object() {
    for had_receipt in [false, true] {
        let fixture = Fixture::new();
        let queue = fixture.queue();
        let receipt = remote("created");
        let contents = readback("周会", "<p>共同正文</p>");
        let operation = claim_create(&queue, &fixture.source, "共同正文");
        queue
            .begin_submission(&fixture.source, operation.id, None, contents.clone())
            .expect("legacy correlated create starts");
        if had_receipt {
            queue
                .submission_response(&fixture.source, operation.id, receipt.clone())
                .expect("receipt was valid before another binding existed");
        } else {
            queue
                .require_reconciliation(&fixture.source, operation.id)
                .expect("response was not available");
        }
        persist_attachment_binding(&fixture, NoteId::generate(), &receipt.version, None);
        let observation = Observation {
            located_by_operation: Some(operation.id),
            ..observe(receipt, contents.clone())
        };

        let pending = queue
            .confirm(&fixture.source, operation.id, observation)
            .expect("identity conflict remains recoverable");
        assert!(matches!(pending.phase, Phase::NeedsReconciliation {
            pending: Reconciliation::Submission { expected: SubmissionExpectation::Exact(ref snapshot), response: None },
            reason: ReconciliationReason::UnverifiedCreate,
        } if *snapshot == contents));
        let valid = RemoteRevision { object_id: "distinct-object".into(), ..remote("created") };
        let corrected = Observation {
            located_by_operation: Some(operation.id),
            ..observe(valid.clone(), contents.clone())
        };
        let confirmed = queue
            .confirm(&fixture.source, operation.id, corrected)
            .expect("unambiguous correlation can still recover the operation");
        assert_eq!(confirmed.phase, Phase::Confirmed { remote: valid, content: contents });
    }
}

fn creation_directory(operation: &Operation) -> Option<PathBuf> {
    serde_json::to_value(operation).expect("operation record serializes")["create_directory"]
        .as_str()
        .map(PathBuf::from)
}

#[test]
fn mapped_create_keeps_its_original_directory_after_reopen_and_can_be_reapproved() {
    let fixture = Fixture::new();
    let original = fixture.mapping("会议");
    let queue = fixture.queue();
    let note = NoteId::generate();
    let original_change = change(ChangeKind::Create, None, "周会", "早期正文");
    let entry = queue
        .enqueue_for_mapping(&fixture.source, note, original_change.clone(), &original)
        .expect("initial approval is recorded");
    let moved = fixture.mapping("会议/子目录");
    let reopened = Store::open(&fixture.workspace).expect("workspace reopens");
    let queue = Outbox::open(&reopened).expect("outbox reopens");
    let saved = queue.operations(&fixture.source).expect("read original approval");
    assert_eq!(creation_directory(&saved[0]), Some(original.directory.clone()));
    assert!(queue.enqueue_for_mapping(&fixture.source, note, original_change, &original).is_err());
    let replacement = change(ChangeKind::Create, None, "周会", "确认后正文");

    let reapproved = queue
        .enqueue_for_mapping(&fixture.source, note, replacement.clone(), &moved)
        .expect("explicit approval now follows the replacement mapping");
    assert_eq!(reapproved.id, entry.id);
    assert_eq!(creation_directory(&reapproved), Some(moved.directory));
    assert_eq!(reapproved.change, replacement);
    assert_eq!(queue.operations(&fixture.source).expect("read replaced approval"), [reapproved]);
}

fn install_previous_queue(
    fixture: &Fixture,
    note: NoteId,
    rows: &[(Uuid, &str, serde_json::Value, Phase)],
) {
    let database = rusqlite::Connection::open(
        fixture.workspace.metadata_directory().join("sync/state.sqlite3"),
    )
    .expect("打开用于构造旧版记录的同步库");
    database
        .execute_batch(
            "UPDATE sync_workspace SET schema_version = 1;
             CREATE TABLE outbox_operations (
                sequence INTEGER PRIMARY KEY, operation_id TEXT NOT NULL UNIQUE,
                source_id TEXT NOT NULL, note_id TEXT NOT NULL,
                state TEXT NOT NULL CHECK (state IN ('queued', 'active', 'confirmed')),
                record TEXT NOT NULL
             );",
        )
        .expect("创建只有早期出站表的测试数据库");
    for (operation, state, change, phase) in rows {
        let record = serde_json::json!({
            "id": operation, "note_id": note,
            "change": change, "phase": phase, "uploaded_attachments": [],
        });
        database
            .execute(
                "INSERT INTO outbox_operations (operation_id, source_id, note_id, state, record)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![
                    operation.to_string(),
                    fixture.source.id.to_string(),
                    note.to_string(),
                    state,
                    record.to_string()
                ],
            )
            .expect("保存缺少新增字段的旧格式记录");
    }
}

#[test]
fn migrating_a_previous_queue_keeps_in_flight_edits_ahead_of_later_saves() {
    let fixture = Fixture::new();
    let note = NoteId::generate();
    let submitted = Uuid::new_v4();
    let pending = Uuid::new_v4();
    let base = remote("original");
    let expected = readback("周会", "<p>提交中的正文</p>");
    let first = change(ChangeKind::Edit, Some(base.clone()), "周会", "提交中的正文");
    let later_body = "随后保存的正文";
    let mut later = serde_json::to_value(change(ChangeKind::Edit, Some(base), "周会", later_body))
        .expect("构造旧格式的后继保存");
    let later_digest = fixture.store.put_object(later_body.as_bytes()).expect("归档后继正文");
    let original = "旧版队列中的原件".as_bytes();
    let original_digest = fixture.store.put_object(original).expect("归档旧版附件");
    later["revision"]["attachments"] =
        serde_json::json!([{ "name": "附件.pdf", "digest": original_digest }]);
    install_previous_queue(
        &fixture,
        note,
        &[
            (
                submitted,
                "active",
                serde_json::to_value(first).expect("构造旧格式的在途编辑"),
                Phase::Submitting { expected: SubmissionExpectation::Exact(expected.clone()) },
            ),
            (pending, "queued", later, Phase::Queued),
        ],
    );

    let reopened = Store::open(&fixture.workspace).expect("升级并重开同步库");
    let lease = reopened.acquire_writer().expect("取得升级后工作区租约");
    let approval =
        reopened.hold_writeback_locked(&fixture.source, &lease).expect("生成当前写入审核代际");
    drop(lease);
    let queue = Outbox::open(&reopened).expect("升级后可打开旧队列");
    assert_eq!(queue.recover_interrupted(&fixture.source).expect("恢复在途编辑"), 1);
    assert_eq!(queue.recover_interrupted(&fixture.source).expect("重复恢复保持幂等"), 0);
    assert!(queue.claim(&fixture.source).expect("检查待发送项").is_none());
    let records = queue.operations(&fixture.source).expect("按原顺序读取迁移后的记录");
    assert_eq!(records.iter().map(|record| record.id).collect::<Vec<_>>(), [submitted, pending]);
    assert!(records.iter().all(|record| record.note_id == note));
    assert!(matches!(
        records[0].phase,
        Phase::NeedsReconciliation {
            pending: Reconciliation::Submission { response: None, .. },
            reason: ReconciliationReason::Interrupted,
        }
    ));
    assert_eq!(records[1].phase, Phase::Queued);
    assert!(!records[1].can_submit_in_epoch(approval.approval_epoch));
    let [attachment] = records[1].change.revision.attachments.as_slice() else {
        panic!("后继保存仍引用一份旧格式原件");
    };
    assert_eq!(attachment.digest, original_digest);
    assert!(attachment.markdown_targets.is_empty() && attachment.local_path.is_none());
    assert_eq!(reopened.object(&attachment.digest).expect("可读原件"), original);

    let confirmed = remote("committed");
    queue
        .confirm(&fixture.source, submitted, observe(confirmed.clone(), expected))
        .expect("先按原对象核对提交结果");
    let following = queue.operations(&fixture.source).expect("读取已更新基线的后继保存");
    assert_eq!(following[1].id, pending);
    assert_eq!(following[1].change.base, Some(confirmed));
    assert_eq!(following[1].change.revision.markdown_digest, later_digest);
    assert_eq!(reopened.object(&later_digest).expect("可读后继正文"), later_body.as_bytes());
    assert_eq!(following[1].change.revision.attachments, std::slice::from_ref(attachment));
}

#[test]
fn mapped_approval_can_replace_a_claimed_legacy_create_before_any_request() {
    let fixture = Fixture::new();
    let mapping = fixture.mapping("会议");
    let queue = fixture.queue();
    let note = NoteId::generate();
    let initial = change(ChangeKind::Create, None, "周会", "旧正文");
    let legacy = queue.enqueue(&fixture.source, note, initial).expect("legacy create is queued");
    let serialized = serde_json::to_value(&legacy).expect("legacy format is read");
    assert!(serialized.get("create_directory").is_none());
    assert_eq!(
        serde_json::from_value::<Operation>(serialized).expect("legacy JSON parses"),
        legacy
    );
    assert_eq!(
        queue.claim(&fixture.source).expect("queue reads").expect("operation is claimed").phase,
        Phase::Preparing
    );

    let approved = queue
        .enqueue_for_mapping(
            &fixture.source,
            note,
            change(ChangeKind::Create, None, "周会", "新正文"),
            &mapping,
        )
        .expect("review approves a still-unsent create");
    assert_eq!(approved.id, legacy.id);
    assert_eq!(approved.phase, Phase::Queued);
    assert_eq!(creation_directory(&approved), Some(mapping.directory));
    assert!(
        queue
            .begin_acknowledged_create(
                &fixture.source,
                legacy.id,
                readback("周会", "<p>旧正文</p>")
            )
            .is_err()
    );
    assert_eq!(queue.operations(&fixture.source).expect("queue reads").len(), 1);
}

#[test]
fn a_sent_create_keeps_its_scope_and_a_new_approval_becomes_only_an_edit() {
    let fixture = Fixture::new();
    let original = fixture.mapping("会议");
    let queue = fixture.queue();
    let note = NoteId::generate();
    let first = queue
        .enqueue_for_mapping(
            &fixture.source,
            note,
            change(ChangeKind::Create, None, "周会", "原正文"),
            &original,
        )
        .expect("initial approval is recorded");
    queue.claim(&fixture.source).expect("queue reads").expect("operation is claimed");
    let contents = readback("周会", "<p>原正文</p>");
    let sent = queue
        .begin_acknowledged_create(&fixture.source, first.id, contents.clone())
        .expect("the write can now reach the remote");
    let replacement = fixture.mapping("归档");
    let later = queue
        .enqueue_for_mapping(
            &fixture.source,
            note,
            change(ChangeKind::Create, None, "周会", "后续正文"),
            &replacement,
        )
        .expect("a later save is recorded under the replacement mapping");
    assert_ne!(later.id, first.id);
    assert_eq!(queue.operations(&fixture.source).expect("queue reads")[0], sent);
    assert_eq!(creation_directory(&sent), Some(original.directory));
    assert_eq!(creation_directory(&later), Some(replacement.directory));
    assert!(queue.claim(&fixture.source).expect("queue reads").is_none());

    let receipt = remote("server-create");
    queue
        .submission_response(&fixture.source, first.id, receipt.clone())
        .expect("receipt is recorded");
    queue
        .confirm(&fixture.source, first.id, observe(receipt.clone(), contents))
        .expect("the first object is confirmed");
    let successor = queue.operations(&fixture.source).expect("queue reads").remove(1);
    assert_eq!(successor.change.kind, ChangeKind::Edit);
    assert_eq!(successor.change.base, Some(receipt));
    assert_eq!(creation_directory(&successor), None);
}

#[test]
fn interrupted_receipt_only_create_cannot_be_confirmed_by_operation_correlation() {
    let fixture = Fixture::new();
    let snapshot = readback("周会", "<p>会议正文</p>");
    let id = {
        let queue = fixture.queue();
        let entry = claim_create(&queue, &fixture.source, "会议正文");
        queue
            .begin_acknowledged_create(&fixture.source, entry.id, snapshot.clone())
            .expect("the receipt-only attempt is marked before transport");
        entry.id
    };

    let reopened = Store::open(&fixture.workspace).expect("workspace reopens");
    let queue = Outbox::open(&reopened).expect("outbox reopens");
    assert_eq!(
        queue.recover_interrupted(&fixture.source).expect("interrupted attempt recovers"),
        1
    );
    let ambiguous = Observation {
        located_by_operation: Some(id),
        ..observe(remote("new-revision"), snapshot.clone())
    };
    let result = queue.confirm(&fixture.source, id, ambiguous).expect("ambiguous state is durable");
    assert!(matches!(
        result.phase,
        Phase::NeedsReconciliation {
            pending: Reconciliation::Submission { response: None, .. },
            reason: ReconciliationReason::UnverifiedCreate,
        }
    ));
    assert!(queue.claim(&fixture.source).expect("queue reads").is_none());

    let receipt = remote("new-revision");
    queue
        .submission_response(&fixture.source, id, receipt.clone())
        .expect("a trustworthy response arrives");
    let confirmed = queue
        .confirm(&fixture.source, id, observe(receipt.clone(), snapshot.clone()))
        .expect("the response anchors an independent object read-back");
    assert_eq!(confirmed.phase, Phase::Confirmed { remote: receipt, content: snapshot });
}

#[test]
fn multipart_create_requires_its_persisted_receipt_and_all_originals_after_restart() {
    let fixture = Fixture::new();
    let originals = [digest("first file"), digest("other file")];
    let title = "会议材料";
    let filename = "材料.pdf";
    let expected = readback(title, "<p>会议正文</p>");
    let mut request = change(ChangeKind::Create, None, title, "会议正文");
    request.revision.attachments = originals
        .iter()
        .map(|digest| AttachmentIntent {
            name: filename.into(),
            digest: digest.clone(),
            markdown_targets: vec![],
            local_path: None,
        })
        .collect();
    let image_digest = digest("image original");
    let image_name = "插图.png";
    request.revision.attachments.push(AttachmentIntent {
        name: image_name.into(),
        digest: image_digest.clone(),
        markdown_targets: vec![image_name.into()],
        local_path: Some(PathBuf::from(image_name)),
    });
    let queue = fixture.queue();
    let entry = queue.enqueue(&fixture.source, NoteId::generate(), request).expect("新建已入队");
    queue.claim(&fixture.source).expect("读取队列").expect("操作已准备");
    queue
        .begin_acknowledged_multipart_create(&fixture.source, entry.id, expected.clone())
        .expect("落盘带附件的新建意图");

    let reopened = Store::open(&fixture.workspace).expect("重新打开工作区同步库");
    let queue = Outbox::open(&reopened).expect("打开已持久化的队列");
    assert_eq!(queue.recover_interrupted(&fixture.source).expect("恢复提交中操作"), 1);
    let receipt = remote("created");
    let mut observed = observe(receipt.clone(), expected);
    for (index, digest) in originals.iter().enumerate() {
        let file_id = format!("file-{index}");
        observed.attachment_names.insert(file_id.clone(), filename.into());
        observed.content.attachments.push(UploadedAttachment {
            file_id,
            reference: String::new(),
            digest: digest.clone(),
        });
    }
    let image_reference = base64::engine::general_purpose::STANDARD.encode(format!(
        "ns_attach_image_{}_{}",
        entry.id,
        originals.len()
    ));
    observed.attachment_names.insert("image".into(), image_name.into());
    observed.content.attachments.push(UploadedAttachment {
        file_id: "image".into(),
        reference: image_reference,
        digest: image_digest,
    });
    observed.located_by_operation = Some(entry.id);
    let pending = queue.confirm(&fixture.source, entry.id, observed.clone()).expect("读取相同内容");
    assert!(matches!(
        pending.phase,
        Phase::NeedsReconciliation { reason: ReconciliationReason::UnverifiedCreate, .. }
    ));
    assert!(queue.claim(&fixture.source).expect("恢复队列可读").is_none());

    queue.submission_response(&fixture.source, entry.id, receipt.clone()).expect("记录原新建回执");
    let mut incomplete = observed.clone();
    incomplete.content.attachments.pop();
    let mut wrong_name = observed.clone();
    wrong_name.attachment_names.insert("file-1".into(), "另一份.pdf".into());
    let mut wrong_digest = observed.clone();
    wrong_digest.content.attachments[1].digest = digest("wrong original");
    let mut wrong_reference = observed.clone();
    wrong_reference.content.attachments[originals.len()].reference = "wrong-reference".into();
    let missing_names = Observation { attachment_names: BTreeMap::new(), ..observed.clone() };
    let wrong_object = Observation {
        remote: RemoteRevision { object_id: "different".into(), ..receipt.clone() },
        ..observed.clone()
    };
    for mismatch in
        [incomplete, wrong_name, wrong_digest, wrong_reference, missing_names, wrong_object]
    {
        let pending = queue.confirm(&fixture.source, entry.id, mismatch).expect("保留回读不符项");
        assert!(matches!(
            pending.phase,
            Phase::NeedsReconciliation { reason: ReconciliationReason::ReadBackMismatch, .. }
        ));
    }

    let confirmed =
        queue.confirm(&fixture.source, entry.id, observed.clone()).expect("按回执核对全部原件");
    assert_eq!(confirmed.note_id, entry.note_id);
    assert!(matches!(confirmed.phase, Phase::Confirmed { remote, content }
        if remote == receipt && content.attachments.len() == originals.len() + 1));
}

#[test]
fn receipt_only_create_rejects_an_expected_attachment_that_was_never_in_the_request() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    let entry = claim_create(&queue, &fixture.source, "会议正文");
    let expected = ExpectedReadBack {
        attachments: vec![UploadedAttachment {
            file_id: "file".into(),
            reference: "ref".into(),
            digest: digest("attachment"),
        }],
        ..readback("周会", "<p>会议正文</p>")
    };

    assert!(queue.begin_acknowledged_create(&fixture.source, entry.id, expected).is_err());
    assert_eq!(queue.operations(&fixture.source).expect("queue reads")[0].phase, Phase::Preparing);
}

#[test]
fn merges_unsent_saves_and_keeps_the_later_save_after_the_create_is_confirmed() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    let note = NoteId::generate();
    let first = queue
        .enqueue(&fixture.source, note, change(ChangeKind::Create, None, "标题", "一"))
        .expect("first save is queued");
    let second = queue
        .enqueue(&fixture.source, note, change(ChangeKind::Create, None, "标题", "二"))
        .expect("second save replaces the queued snapshot");
    assert_eq!(first.id, second.id);
    let inflight = queue
        .claim(&fixture.source)
        .expect("queue can be claimed")
        .expect("the prior draft is claimed");
    assert_eq!(inflight.change.revision.markdown_digest, digest("二"));

    let following = queue
        .enqueue(&fixture.source, note, change(ChangeKind::Create, None, "改名", "三"))
        .expect("saving during upload queues another revision");
    assert_ne!(following.id, inflight.id);
    assert!(queue.claim(&fixture.source).expect("queue reads").is_none());
    let intended = readback("标题", "<p>二</p>");
    queue
        .begin_submission(&fixture.source, inflight.id, None, intended.clone())
        .expect("submission is durably marked");
    queue
        .submission_response(&fixture.source, inflight.id, remote("opaque-revision-A"))
        .expect("response is durably recorded");
    queue
        .confirm(&fixture.source, inflight.id, observe(remote("opaque-revision-A"), intended))
        .expect("read-back confirms both content and identity");
    let saved_before_the_editor_gets_the_receipt = queue
        .enqueue(&fixture.source, note, change(ChangeKind::Create, None, "新名称", "四"))
        .expect("the initial create receipt may still be in transit to the editor");
    assert_eq!(saved_before_the_editor_gets_the_receipt.id, following.id);
    let next = queue
        .claim(&fixture.source)
        .expect("queue reads")
        .expect("the next saved revision is now eligible");

    assert_eq!(next.id, following.id);
    assert_eq!(next.change.kind, ChangeKind::Edit);
    assert_eq!(next.change.base, Some(remote("opaque-revision-A")));
    assert_eq!(next.change.revision.title, "新名称");
    assert_eq!(next.change.revision.markdown_digest, digest("四"));
}

#[test]
fn sequences_individual_attachment_attempts_before_submission() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    let mut request = change(ChangeKind::Edit, Some(remote("base")), "纪要", "修订");
    request.revision.attachments.push(AttachmentIntent {
        name: "材料.pdf".into(),
        digest: digest("attachment bytes"),
        markdown_targets: vec![],
        local_path: None,
    });
    let operation =
        queue.enqueue(&fixture.source, NoteId::generate(), request).expect("queue changes");
    queue.claim(&fixture.source).expect("queue reads").expect("queued operation is claimed");
    let mut intended = readback("纪要", "<p>修订</p>");
    assert!(
        queue
            .begin_submission(
                &fixture.source,
                operation.id,
                Some(&remote("base")),
                intended.clone()
            )
            .is_err()
    );
    let attempt =
        queue.begin_attachment(&fixture.source, operation.id).expect("attachment attempt starts");
    assert_eq!(attempt.phase, Phase::UploadingAttachment { index: 0 });
    queue
        .require_reconciliation(&fixture.source, operation.id)
        .expect("ambiguous upload survives interruption");
    let uploaded = UploadedAttachment {
        file_id: "uploaded-file".into(),
        reference: "image-ref".into(),
        digest: digest("attachment bytes"),
    };
    assert!(queue.attachment_sent(&fixture.source, operation.id, uploaded.clone()).is_err());
    assert!(
        queue
            .confirm_attachment_lookup(
                &fixture.source,
                operation.id,
                operation.id,
                1,
                uploaded.clone()
            )
            .is_err()
    );
    queue
        .confirm_attachment_lookup(&fixture.source, operation.id, operation.id, 0, uploaded.clone())
        .expect("only the verified attempt is recorded");

    assert!(
        queue
            .begin_submission(
                &fixture.source,
                operation.id,
                Some(&remote("base")),
                intended.clone()
            )
            .is_err()
    );
    intended.attachments.push(uploaded);
    assert!(matches!(
        queue
            .begin_submission(&fixture.source, operation.id, Some(&remote("base")), intended)
            .expect("all uploads are recorded")
            .phase,
        Phase::Submitting { .. },
    ));
}

#[test]
fn after_reopen_a_lost_create_response_requires_an_unambiguous_lookup() {
    let fixture = Fixture::new();
    let note = NoteId::generate();
    let intended = readback("周会", "<p>例会</p>");
    let original = {
        let queue = fixture.queue();
        let original = queue
            .enqueue(&fixture.source, note, change(ChangeKind::Create, None, "周会", "例会"))
            .expect("entry exists");
        queue.claim(&fixture.source).expect("queue reads").expect("entry is claimed");
        queue
            .begin_submission(&fixture.source, original.id, None, intended.clone())
            .expect("recorded before sending");
        queue
            .enqueue(
                &fixture.source,
                note,
                change(ChangeKind::Create, None, "后来修改", "后续例会"),
            )
            .expect("successor waits");
        original
    };

    let reopened = Store::open(&fixture.workspace).expect("the queue database reopens");
    let queue = Outbox::open(&reopened).expect("outbox opens");
    assert_eq!(queue.recover_interrupted(&fixture.source).expect("recover pending submission"), 1);
    assert!(queue.claim(&fixture.source).expect("queue reads").is_none());
    let without_proof = queue
        .confirm(&fixture.source, original.id, observe(remote("created"), intended.clone()))
        .expect("identical content without unique identity remains reviewable");
    assert!(matches!(
        without_proof.phase,
        Phase::NeedsReconciliation {
            pending: Reconciliation::Submission { .. },
            reason: ReconciliationReason::UnverifiedCreate,
        }
    ));
    let wrong = Observation {
        located_by_operation: Some(original.id),
        ..observe(remote("created"), readback("周会", "<p>其他</p>"))
    };
    let mismatched = queue
        .confirm(&fixture.source, original.id, wrong)
        .expect("changed remote does not discard the pending record");
    assert!(matches!(
        mismatched.phase,
        Phase::NeedsReconciliation { reason: ReconciliationReason::ReadBackMismatch, .. }
    ));
    assert!(queue.claim(&fixture.source).expect("queue reads").is_none());

    let verified = Observation {
        located_by_operation: Some(original.id),
        ..observe(remote("created"), intended)
    };
    let complete = queue
        .confirm(&fixture.source, original.id, verified)
        .expect("unique lookup verifies the original submission");
    assert!(matches!(complete.phase, Phase::Confirmed { .. }));
    let next = queue.claim(&fixture.source).expect("queue reads").expect("successor now eligible");
    assert_eq!(next.change.base, Some(remote("created")));
    assert_eq!(next.change.kind, ChangeKind::Edit);
}

#[test]
fn confirmation_is_immutable_and_mismatching_acknowledged_versions_are_never_committed() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    let intended = readback("周会", "<p>内容</p>");
    let entry = queue
        .enqueue(
            &fixture.source,
            NoteId::generate(),
            change(ChangeKind::Rename, Some(remote("base")), "周会", "内容"),
        )
        .expect("entry exists");
    queue.claim(&fixture.source).expect("queue reads").expect("entry is claimed");
    queue
        .begin_submission(&fixture.source, entry.id, Some(&remote("base")), intended.clone())
        .expect("request prepared");
    queue
        .submission_response(&fixture.source, entry.id, remote("acknowledged"))
        .expect("acknowledgment saved");

    let mismatch = queue
        .confirm(&fixture.source, entry.id, observe(remote("another-writer"), intended.clone()))
        .expect("mismatch recorded");
    assert!(matches!(
        mismatch.phase,
        Phase::NeedsReconciliation { reason: ReconciliationReason::ReadBackMismatch, .. }
    ));
    let confirmed = queue
        .confirm(&fixture.source, entry.id, observe(remote("acknowledged"), intended.clone()))
        .expect("exact response verifies");
    assert!(matches!(confirmed.phase, Phase::Confirmed { .. }));
    assert!(
        queue
            .confirm(&fixture.source, entry.id, observe(remote("another-writer"), intended))
            .is_err()
    );
    assert_eq!(queue.operations(&fixture.source).expect("queue history loads"), [confirmed]);
}

#[test]
fn independent_notes_can_continue_while_a_changed_remote_base_is_blocked() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    let first = queue
        .enqueue(
            &fixture.source,
            NoteId::generate(),
            change(ChangeKind::Edit, Some(remote("base")), "周会", "修改"),
        )
        .expect("first operation exists");
    let second = queue
        .enqueue(
            &fixture.source,
            NoteId::generate(),
            change(ChangeKind::Create, None, "另一本", "独立条目"),
        )
        .expect("second operation exists");
    assert_eq!(
        queue.claim(&fixture.source).expect("queue reads").expect("first claim").id,
        first.id
    );
    let blocked = queue
        .begin_submission(
            &fixture.source,
            first.id,
            Some(&remote("changed")),
            readback("周会", "<p>修改</p>"),
        )
        .expect("foreign revision is recorded, not sent");
    assert_eq!(blocked.phase, Phase::BaseChanged);
    assert_eq!(
        queue.claim(&fixture.source).expect("queue reads").expect("independent claim").id,
        second.id
    );
}

#[test]
fn a_late_response_stays_with_its_original_source_after_account_switch() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    let entry = claim_create(&queue, &fixture.source, "新笔记");
    let expected = readback("周会", "<p>新笔记</p>");
    queue
        .begin_submission(&fixture.source, entry.id, None, expected.clone())
        .expect("submission starts");
    let another = fixture
        .store
        .select_source("https://other.example:5001", "reader")
        .expect("another account connects");
    assert!(queue.claim(&fixture.source).is_err());
    assert!(queue.submission_response(&another, entry.id, remote("unchanged")).is_err());
    queue
        .submission_response(&fixture.source, entry.id, remote("original-account"))
        .expect("old receipt returns to its own journal");
    let completed = queue
        .confirm(&fixture.source, entry.id, observe(remote("original-account"), expected))
        .expect("old receipt's read-back is stored safely");
    assert!(matches!(completed.phase, Phase::Confirmed { .. }));
    assert!(queue.operations(&another).expect("other account sees only its operations").is_empty());
}

#[test]
fn replays_an_atomic_attachment_submission_after_the_committed_response_is_lost() {
    struct SimulatedNas {
        submissions: Vec<uuid::Uuid>,
        current: Observation,
    }

    #[derive(Debug, PartialEq, Eq)]
    struct ResponseLost;

    impl SimulatedNas {
        fn submit(
            &mut self,
            operation: &Operation,
            attached: UploadedAttachment,
        ) -> Result<(), ResponseLost> {
            let Phase::Submitting {
                expected:
                    SubmissionExpectation::WithAttachments { retained, new_attachment_digests },
            } = &operation.phase
            else {
                panic!("simulate only a durable atomic submission");
            };
            assert_eq!(operation.change.base.as_ref(), Some(&self.current.remote));
            assert_eq!(new_attachment_digests.as_slice(), [attached.digest.as_str()]);
            let mut content = retained.clone();
            content.attachments.push(attached);
            self.submissions.push(operation.id);
            self.current = observe(remote("committed"), content);
            Err(ResponseLost)
        }
    }

    let fixture = Fixture::new();
    let queue = fixture.queue();
    let mut request = change(ChangeKind::Edit, Some(remote("base")), "会前材料", "含新附件");
    let original_attachment = UploadedAttachment {
        file_id: "retained-file".into(),
        reference: "retained-ref".into(),
        digest: digest("old attachment"),
    };
    let new_attachment = UploadedAttachment {
        file_id: "newly-assigned-file".into(),
        reference: String::new(),
        digest: digest("new attachment"),
    };
    request.revision.attachments.push(AttachmentIntent {
        name: "新增.pdf".into(),
        digest: new_attachment.digest.clone(),
        markdown_targets: vec![],
        local_path: None,
    });
    let operation =
        queue.enqueue(&fixture.source, NoteId::generate(), request).expect("note edit is queued");
    queue.claim(&fixture.source).expect("queue reads").expect("operation is claimed");
    let mut expected = readback("会前材料", "<p>含新附件</p>");
    expected.attachments.push(original_attachment);
    let send = queue
        .begin_atomic_submission(
            &fixture.source,
            operation.id,
            Some(&remote("base")),
            expected.clone(),
        )
        .expect("atomic transfer is durably recorded");
    assert!(matches!(send.phase, Phase::Submitting { .. }));

    let mut nas =
        SimulatedNas { submissions: vec![], current: observe(remote("base"), expected.clone()) };
    assert_eq!(nas.submit(&send, new_attachment), Err(ResponseLost));
    let reopened = Store::open(&fixture.workspace).expect("sync database reopens");
    let queue = Outbox::open(&reopened).expect("outbox opens");
    assert_eq!(
        queue.recover_interrupted(&fixture.source).expect("recover uncertain multipart write"),
        1
    );
    assert!(queue.claim(&fixture.source).expect("no blind resend").is_none());
    let missing_attachment = queue
        .confirm(&fixture.source, operation.id, observe(remote("committed"), expected))
        .expect("missing bytes stay unresolved");
    assert!(matches!(
        missing_attachment.phase,
        Phase::NeedsReconciliation { reason: ReconciliationReason::ReadBackMismatch, .. }
    ));
    let confirmed = queue
        .confirm(&fixture.source, operation.id, nas.current)
        .expect("read-back matches the submitted body and attached bytes");
    assert!(matches!(confirmed.phase, Phase::Confirmed { .. }));
    assert_eq!(nas.submissions, [operation.id]);
}

struct MultipartReadBack {
    fixture: Fixture,
    operation_id: uuid::Uuid,
    observed: ExpectedReadBack,
}

impl MultipartReadBack {
    fn new() -> Self {
        Self::with_names(["同名.pdf", "同名.pdf"])
    }

    fn with_names(names: [&str; 2]) -> Self {
        let fixture = Fixture::new();
        let queue = fixture.queue();
        let mut request = change(ChangeKind::Edit, Some(remote("base")), "会议", "含新附件");
        let ordinary = AttachmentIntent {
            name: names[0].into(),
            digest: digest("identical document contents"),
            markdown_targets: vec![],
            local_path: None,
        };
        let inline = inline_image(None, "inline picture contents");
        request.revision.attachments = vec![
            ordinary.clone(),
            inline.clone(),
            AttachmentIntent { name: names[1].into(), ..ordinary.clone() },
        ];
        let request =
            queue.enqueue(&fixture.source, NoteId::generate(), request).expect("登记混合附件编辑");
        queue.claim(&fixture.source).expect("领取队列").expect("有待发送的编辑");
        let mut observed = readback("会议", "<p>含新附件</p>");
        observed.attachments.push(UploadedAttachment {
            file_id: "retained".into(),
            reference: "retained-ref".into(),
            digest: digest("retained original"),
        });
        queue
            .begin_atomic_submission(
                &fixture.source,
                request.id,
                Some(&remote("base")),
                observed.clone(),
            )
            .expect("持久化旧附件和新增部件");
        queue.require_reconciliation(&fixture.source, request.id).expect("回执丢失后等待读回");
        let inline_reference = base64::engine::general_purpose::STANDARD
            .encode(format!("ns_attach_image_{}_1", request.id));
        observed.attachments.extend([
            UploadedAttachment {
                file_id: "ordinary-z".into(),
                reference: String::new(),
                digest: ordinary.digest.clone(),
            },
            UploadedAttachment {
                file_id: "image".into(),
                reference: inline_reference,
                digest: inline.digest,
            },
            UploadedAttachment {
                file_id: "ordinary-a".into(),
                reference: String::new(),
                digest: ordinary.digest,
            },
        ]);
        Self { fixture, operation_id: request.id, observed }
    }

    fn confirm(&self, content: ExpectedReadBack) -> Phase {
        self.confirm_with_names(content, BTreeMap::new())
    }

    fn confirm_with_names(
        &self,
        content: ExpectedReadBack,
        attachment_names: BTreeMap<String, String>,
    ) -> Phase {
        Outbox::open(&self.fixture.store)
            .expect("打开队列")
            .confirm(
                &self.fixture.source,
                self.operation_id,
                Observation { attachment_names, ..observe(remote("committed"), content) },
            )
            .expect("核对已提交附件")
            .phase
    }

    fn stored_uploads(&self) -> serde_json::Value {
        let reopened = Store::open(&self.fixture.workspace).expect("重启后打开数据库");
        let persisted = Outbox::open(&reopened)
            .expect("打开队列")
            .operations(&self.fixture.source)
            .expect("读取已确认记录")
            .remove(0);
        serde_json::to_value(persisted).expect("读取附件配对证据")["confirmed_atomic_uploads"]
            .clone()
    }
}

#[test]
fn an_atomic_readback_cannot_assign_a_nonempty_reference_to_an_ordinary_file() {
    let submission = MultipartReadBack::new();
    let mut observed = submission.observed.clone();
    observed.attachments[1].reference = "unrelated-ref".into();
    assert!(matches!(
        submission.confirm(observed),
        Phase::NeedsReconciliation { reason: ReconciliationReason::ReadBackMismatch, .. }
    ));
}

#[test]
fn an_atomic_readback_cannot_change_retained_bytes_or_reuse_a_file_identity() {
    let submission = MultipartReadBack::new();
    let mut observed = submission.observed.clone();
    observed.attachments[0].digest = digest("different retained bytes");
    assert!(matches!(
        submission.confirm(observed),
        Phase::NeedsReconciliation { reason: ReconciliationReason::ReadBackMismatch, .. }
    ));

    for occupied_id in ["retained", "image", "ordinary-a"] {
        let mut observed = submission.observed.clone();
        observed.attachments[1].file_id = occupied_id.into();
        assert!(
            matches!(
                submission.confirm(observed),
                Phase::NeedsReconciliation { reason: ReconciliationReason::ReadBackMismatch, .. }
            ),
            "should keep waiting when new attachment claims the already occupied {occupied_id}"
        );
    }
}

#[test]
fn identical_ordinary_files_store_separate_remote_ids_in_stable_request_order() {
    let submission = MultipartReadBack::new();
    assert!(matches!(submission.confirm(submission.observed.clone()), Phase::Confirmed { .. }));

    let uploads = submission.stored_uploads();
    assert_eq!(uploads[0]["file_id"], "ordinary-a");
    assert_eq!(uploads[1]["file_id"], "image");
    assert_eq!(uploads[2]["file_id"], "ordinary-z");
}

#[test]
fn equal_digest_files_with_different_names_bind_to_the_read_back_names() {
    let submission = MultipartReadBack::with_names(["A.pdf", "B.pdf"]);
    let names = BTreeMap::from([
        ("ordinary-z".into(), "A.pdf".into()),
        ("ordinary-a".into(), "B.pdf".into()),
    ]);
    assert!(matches!(
        submission.confirm_with_names(submission.observed.clone(), names),
        Phase::Confirmed { .. }
    ));

    let uploads = submission.stored_uploads();
    assert_eq!(uploads[0]["file_id"], "ordinary-z");
    assert_eq!(uploads[1]["file_id"], "image");
    assert_eq!(uploads[2]["file_id"], "ordinary-a");
}

#[test]
fn equal_digest_files_with_different_names_wait_if_the_read_back_names_are_ambiguous() {
    let submission = MultipartReadBack::with_names(["A.pdf", "B.pdf"]);
    for names in [
        BTreeMap::new(),
        BTreeMap::from([("ordinary-z".into(), "WRONG.pdf".into())]),
        BTreeMap::from([
            ("ordinary-z".into(), "A.pdf".into()),
            ("ordinary-a".into(), "A.pdf".into()),
        ]),
    ] {
        assert!(matches!(
            submission.confirm_with_names(submission.observed.clone(), names),
            Phase::NeedsReconciliation { reason: ReconciliationReason::ReadBackMismatch, .. }
        ));
        assert!(submission.stored_uploads().is_null());
    }
}

fn inline_image(path: Option<&str>, bytes: &str) -> AttachmentIntent {
    let target = path.unwrap_or("legacy.png");
    AttachmentIntent {
        name: target.rsplit('/').next().expect("image file name").into(),
        digest: digest(bytes),
        markdown_targets: vec![target.into()],
        local_path: path.map(PathBuf::from),
    }
}

fn commit_confirmed_attachment(
    queue: &Outbox<'_>,
    source: &Source,
    original: &Operation,
    attachment: &AttachmentIntent,
) -> UploadedAttachment {
    let mut expected = readback("会议", "<p>原图</p>");
    queue
        .begin_atomic_submission(source, original.id, Some(&remote("base")), expected.clone())
        .expect("登记原图发送");
    let reference = if attachment.markdown_targets.is_empty() {
        String::new()
    } else {
        base64::engine::general_purpose::STANDARD
            .encode(format!("ns_attach_image_{}_0", original.id))
    };
    let uploaded = UploadedAttachment {
        file_id: "confirmed-image".into(),
        reference,
        digest: attachment.digest.clone(),
    };
    expected.attachments.push(uploaded.clone());
    queue.require_reconciliation(source, original.id).expect("响应中断后等待核对");
    let done = queue
        .confirm(source, original.id, observe(remote("confirmed"), expected))
        .expect("读取已上传原图");
    assert!(matches!(done.phase, Phase::Confirmed { .. }));
    uploaded
}

fn persist_attachment_binding(
    fixture: &Fixture,
    note: NoteId,
    version: &str,
    alias: Option<&UploadedAttachment>,
) {
    let database = fixture.workspace.metadata_directory().join("sync/state.sqlite3");
    let connection = rusqlite::Connection::open(database).expect("打开工作区同步数据库");
    let revision = remote(version);
    let aliases = alias
        .map(|uploaded| {
            serde_json::json!({
                "local_path": "会议/图.png",
                "digest": uploaded.digest,
                "remote_reference": uploaded.reference,
                "remote_file_id": uploaded.file_id,
            })
        })
        .into_iter()
        .collect::<Vec<_>>();
    let baseline = serde_json::json!({
        "object_id": revision.object_id,
        "notebook_id": revision.notebook_id,
        "version": revision.version,
        "note_id": note,
        "relative_path": "会议/纪要.md",
        "title": "会议",
        "html": digest("<p>原图</p>"),
        "markdown": digest("原图"),
        "metadata": digest("metadata"),
        "projection": digest("projection"),
        "converter_version": notora_sync::conversion::CONVERTER_VERSION,
        "resources": [],
        "local_attachment_aliases": aliases,
    });
    connection
        .execute(
            "INSERT INTO bindings VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(source_id, object_id) DO UPDATE SET baseline = excluded.baseline",
            rusqlite::params![
                fixture.source.id.to_string(),
                revision.object_id,
                note.to_string(),
                baseline.to_string()
            ],
        )
        .expect("持久化现有基线");
}

#[test]
fn successor_waits_for_confirmed_binding_and_reuses_only_matching_local_images() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    let note = NoteId::generate();
    let image = inline_image(Some("会议/图.png"), "原始字节");
    let mut first = change(ChangeKind::Edit, Some(remote("base")), "会议", "原图");
    first.revision.attachments = vec![image.clone()];
    let mut first = queue.enqueue(&fixture.source, note, first).expect("提交第一次保存");
    first.phase = Phase::Preparing;
    assert_eq!(queue.claim(&fixture.source).expect("领取第一次保存"), Some(first.clone()));

    let changed = inline_image(Some("会议/图.png"), "不同字节");
    let renamed = inline_image(Some("会议/副本.png"), "原始字节");
    let legacy = inline_image(None, "原始字节");
    let mut next = change(ChangeKind::Edit, Some(remote("base")), "会议", "连续保存");
    next.revision.attachments =
        vec![image.clone(), changed.clone(), renamed.clone(), legacy.clone()];
    let next = queue.enqueue(&fixture.source, note, next).expect("提交连续保存");
    let independent = queue
        .enqueue(
            &fixture.source,
            NoteId::generate(),
            change(ChangeKind::Create, None, "独立", "正文"),
        )
        .expect("提交独立笔记");
    let uploaded = commit_confirmed_attachment(&queue, &fixture.source, &first, &image);
    let before_atomic_pairing = rusqlite::Connection::open(
        fixture.workspace.metadata_directory().join("sync/state.sqlite3"),
    )
    .expect("打开旧格式测试数据库");
    assert_eq!(
        before_atomic_pairing.execute(
            "UPDATE outbox_operations SET record = json_remove(record, '$.confirmed_atomic_uploads')
             WHERE source_id = ?1 AND operation_id = ?2",
            rusqlite::params![fixture.source.id.to_string(), first.id.to_string()],
        ).expect("模拟未记录逐部件配对的旧版确认"),
        1
    );
    persist_attachment_binding(&fixture, note, "base", Some(&uploaded));

    let latest_markdown = digest("基线落盘之前继续编辑");
    let mut later = next.change.clone();
    later.revision.markdown_digest = latest_markdown.clone();
    let merged = queue.enqueue(&fixture.source, note, later).expect("提交又一次连续保存");
    assert_eq!(merged.id, next.id, "基线落盘前新保存仍会合并到同一后继");

    let reopened = Store::open(&fixture.workspace).expect("重启工作区");
    let queue = Outbox::open(&reopened).expect("读取持久队列");
    let claimed = queue.claim(&fixture.source).expect("旧基线时继续领取独立笔记");
    assert_eq!(claimed.expect("独立笔记不受阻塞").id, independent.id);
    assert!(queue.claim(&fixture.source).expect("旧基线时跳过后继").is_none());
    let queued = queue.operations(&fixture.source).expect("核对持久队列");
    assert_eq!(queued[1].phase, Phase::Queued);
    assert_eq!(queued[1].change.revision.attachments, next.change.revision.attachments);

    persist_attachment_binding(&fixture, note, "confirmed", None);
    assert!(queue.claim(&fixture.source).expect("只读拉取未补齐别名时继续等待").is_none());
    let wrong = UploadedAttachment { reference: "其他图片".into(), ..uploaded.clone() };
    persist_attachment_binding(&fixture, note, "confirmed", Some(&wrong));
    assert!(queue.claim(&fixture.source).expect("错误的远端引用不能代替已确认别名").is_none());

    persist_attachment_binding(&fixture, note, "confirmed", Some(&uploaded));
    let claimed = queue.claim(&fixture.source).expect("领取已核对基线的后继");
    let claimed = claimed.expect("现在可以领取连续保存");
    assert_eq!(claimed.id, next.id);
    assert_eq!(claimed.phase, Phase::Preparing);
    assert_eq!(claimed.change.base, Some(remote("confirmed")));
    assert_eq!(claimed.change.revision.markdown_digest, latest_markdown);
    assert_eq!(claimed.change.revision.attachments, [changed, renamed, legacy]);
    assert_eq!(queue.operations(&fixture.source).expect("核对持久领取")[1], claimed);
}

#[test]
fn successor_with_different_image_identities_can_proceed_without_the_old_alias() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    let note = NoteId::generate();
    let image = inline_image(Some("会议/图.png"), "原始字节");
    let mut original = change(ChangeKind::Edit, Some(remote("base")), "会议", "原图");
    original.revision.attachments = vec![image.clone()];
    let original = queue.enqueue(&fixture.source, note, original).expect("提交第一次保存");
    assert_eq!(
        queue.claim(&fixture.source).expect("领取第一次保存").map(|operation| operation.id),
        Some(original.id)
    );

    let changed = inline_image(Some("会议/图.png"), "不同字节");
    let renamed = inline_image(Some("会议/副本.png"), "原始字节");
    let mut newer = change(ChangeKind::Edit, Some(remote("base")), "会议", "图片变化");
    newer.revision.attachments = vec![changed.clone(), renamed.clone()];
    let newer = queue.enqueue(&fixture.source, note, newer).expect("提交新图片");
    commit_confirmed_attachment(&queue, &fixture.source, &original, &image);
    persist_attachment_binding(&fixture, note, "confirmed", None);

    let claimed = queue.claim(&fixture.source).expect("领取新图片").expect("无需等待旧图片别名");
    assert_eq!(claimed.id, newer.id);
    assert_eq!(claimed.change.revision.attachments, [changed, renamed]);
}

fn queue_attachment_successor(
    fixture: &Fixture,
    previous: AttachmentIntent,
    next: AttachmentIntent,
) -> (NoteId, Operation, UploadedAttachment) {
    let queue = fixture.queue();
    let note = NoteId::generate();
    let mut original = change(ChangeKind::Edit, Some(remote("base")), "会议", "原图");
    original.revision.attachments = vec![previous.clone()];
    let original = queue.enqueue(&fixture.source, note, original).expect("提交首次保存");
    queue.claim(&fixture.source).expect("领取首次保存").expect("首次保存已就绪");
    let mut successor = change(ChangeKind::Edit, Some(remote("base")), "会议", "连续保存");
    successor.revision.attachments = vec![next];
    let successor = queue.enqueue(&fixture.source, note, successor).expect("提交后继保存");
    let uploaded = commit_confirmed_attachment(&queue, &fixture.source, &original, &previous);
    (note, successor, uploaded)
}

#[test]
fn a_confirmed_ordinary_file_alias_cannot_consume_an_inline_successor_upload() {
    let fixture = Fixture::new();
    let image = inline_image(Some("会议/图.png"), "同一路径和字节");
    let ordinary = AttachmentIntent { markdown_targets: Vec::new(), ..image.clone() };
    let (note, successor, uploaded) = queue_attachment_successor(&fixture, ordinary, image.clone());
    persist_attachment_binding(&fixture, note, "confirmed", Some(&uploaded));

    let queue = fixture.queue();
    let claimed = queue.claim(&fixture.source).expect("领取后继").expect("新内嵌图可以继续");
    assert_eq!(claimed.id, successor.id);
    assert_eq!(claimed.change.revision.attachments, [image]);
}

#[test]
fn ordinary_successors_wait_for_confirmed_aliases_and_reuse_either_attachment_kind() {
    let image = inline_image(Some("会议/图.png"), "同一路径和字节");
    let ordinary = AttachmentIntent { markdown_targets: Vec::new(), ..image.clone() };
    for previous in [ordinary.clone(), image] {
        let fixture = Fixture::new();
        let (note, successor, uploaded) =
            queue_attachment_successor(&fixture, previous, ordinary.clone());
        let queue = fixture.queue();
        persist_attachment_binding(&fixture, note, "confirmed", None);
        assert!(queue.claim(&fixture.source).expect("先等待已确认别名落盘").is_none());

        persist_attachment_binding(&fixture, note, "confirmed", Some(&uploaded));
        let claimed = queue.claim(&fixture.source).expect("领取后继").expect("可以复用已确认原件");
        assert_eq!(claimed.id, successor.id);
        assert!(claimed.change.revision.attachments.is_empty());
    }
}
