mod queue_fixture;

use notora_core::{NoteId, Workspace};
use notora_sync::outbox::{
    AttachmentIntent, Change, ChangeKind, ExpectedReadBack, Observation, Operation, Outbox, Phase,
    Reconciliation, ReconciliationReason, RemoteDisposition, RemoteRevision, SavedRevision,
    SubmissionExpectation, UploadedAttachment,
};
use notora_sync::send_engine::{
    AttachmentCapability, Error, Lookup, SendOutcome, Sender, Submission, Transport,
    WriteCapability,
};
use notora_sync::store::{Source, Store};
use queue_fixture::{Fixture, digest};
use uuid::Uuid;

const NOTEBOOK: &str = "board";
const DESTINATION: &str = "archive";

impl Fixture {
    fn new() -> Self {
        Self::for_account("alice")
    }

    fn claim(
        &self,
        queue: &Outbox<'_>,
        base: Option<RemoteRevision>,
        asset: Option<&str>,
    ) -> Operation {
        let kind = if base.is_some() { ChangeKind::Edit } else { ChangeKind::Create };
        let attachments = asset
            .into_iter()
            .map(|text| AttachmentIntent {
                name: "材料.pdf".into(),
                digest: digest(text),
                markdown_targets: vec![],
                local_path: None,
            })
            .collect();
        let change = Change {
            kind,
            notebook_id: NOTEBOOK.into(),
            base,
            revision: SavedRevision {
                title: "会议".into(),
                markdown_digest: digest("本地正文"),
                attachments,
            },
        };
        let entry = queue
            .enqueue(&self.source, NoteId::generate(), change)
            .expect("saved revision enters queue");
        let claimed = queue.claim(&self.source).expect("queue reads").expect("entry is prepared");
        assert_eq!(claimed.id, entry.id);
        claimed
    }
}

fn revision(version: &str) -> RemoteRevision {
    RemoteRevision {
        notebook_id: NOTEBOOK.into(),
        object_id: "note".into(),
        version: version.into(),
    }
}

fn expected() -> ExpectedReadBack {
    ExpectedReadBack {
        notebook_id: NOTEBOOK.into(),
        title: "会议".into(),
        body_digest: digest("<p>正文</p>"),
        attachments: vec![],
        disposition: RemoteDisposition::Active,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Event {
    Preflight(RemoteRevision),
    Submit(Uuid),
    ReadObject(String, String),
    LookupOperation(Uuid),
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
enum Failure {
    #[error("response lost after commit")]
    LostResponse,
    #[error("another client won the version check")]
    StaleBase,
}

enum Behavior {
    StopBeforeSend,
    ReturnReceipt,
    ReturnBaseVersion,
    ReturnForeignReceipt,
    Acknowledge,
    LoseReceipt,
    ChangeDuringWrite,
}

enum Visibility {
    Available,
    Unknown,
}

struct FakeTransport {
    source: Source,
    workspace: Workspace,
    capability: WriteCapability,
    behavior: Behavior,
    visibility: Visibility,
    latest: Option<Observation>,
    accepted_for: Option<Uuid>,
    events: Vec<Event>,
}

impl FakeTransport {
    fn conditional_update(fixture: &Fixture, attachments: AttachmentCapability) -> Self {
        Self::new(fixture, WriteCapability::ConditionalUpdate(attachments))
    }

    fn new(fixture: &Fixture, capability: WriteCapability) -> Self {
        Self {
            source: fixture.source.clone(),
            workspace: fixture.workspace.clone(),
            capability,
            behavior: Behavior::ReturnReceipt,
            visibility: Visibility::Available,
            latest: None,
            accepted_for: None,
            events: vec![],
        }
    }

    fn current(&mut self, version: &str) {
        self.latest = Some(Observation {
            remote: revision(version),
            content: expected(),
            located_by_operation: None,
            attachment_names: Default::default(),
        });
    }

    fn publish(&mut self, operation: &Operation) -> RemoteRevision {
        let Phase::Submitting { expected } = &operation.phase else {
            panic!("only a durably marked submission reaches the fake server");
        };
        let (mut content, attachments) = match expected {
            SubmissionExpectation::Exact(content)
            | SubmissionExpectation::ReceiptCreate(content) => (content.clone(), &[][..]),
            SubmissionExpectation::WithAttachments { retained, new_attachment_digests }
            | SubmissionExpectation::ReceiptCreateWithAttachments {
                retained,
                new_attachment_digests,
            } => (retained.clone(), new_attachment_digests.as_slice()),
        };
        content.attachments.extend(attachments.iter().enumerate().map(|(index, digest)| {
            UploadedAttachment {
                file_id: format!("assigned-{index}"),
                reference: String::new(),
                digest: digest.clone(),
            }
        }));
        let remote = RemoteRevision {
            notebook_id: operation.change.notebook_id.clone(),
            ..revision("server-commit")
        };
        self.accepted_for = Some(operation.id);
        let attachment_names =
            if matches!(expected, SubmissionExpectation::ReceiptCreateWithAttachments { .. }) {
                content
                    .attachments
                    .iter()
                    .filter_map(|uploaded| {
                        let requested = operation
                            .change
                            .revision
                            .attachments
                            .iter()
                            .find(|part| part.digest == uploaded.digest)?;
                        Some((uploaded.file_id.clone(), requested.name.clone()))
                    })
                    .collect()
            } else {
                Default::default()
            };
        self.latest = Some(Observation {
            remote: remote.clone(),
            content,
            located_by_operation: None,
            attachment_names,
        });
        remote
    }
}

impl Transport for FakeTransport {
    type Failure = Failure;

    fn source(&self) -> &Source {
        &self.source
    }

    fn capability(&self, _operation: &Operation) -> WriteCapability {
        self.capability
    }

    fn preflight(
        &mut self,
        baseline: &RemoteRevision,
    ) -> Result<Option<RemoteRevision>, Self::Failure> {
        self.events.push(Event::Preflight(baseline.clone()));
        Ok(self.latest.as_ref().map(|observed| observed.remote.clone()))
    }

    fn submit(&mut self, operation: &Operation) -> Result<Submission, Self::Failure> {
        self.events.push(Event::Submit(operation.id));
        let check_store =
            Store::open(&self.workspace).expect("a second database connection is available");
        let check_queue =
            Outbox::open(&check_store).expect("durable journal can be inspected before submission");
        let persisted = check_queue.operations(&self.source).expect("durable state can be read");
        assert!(persisted.iter().any(|entry| entry == operation));
        if matches!(self.behavior, Behavior::StopBeforeSend) {
            return Ok(Submission::NotSent);
        }
        if matches!(self.behavior, Behavior::ChangeDuringWrite) {
            self.current("other-client");
        }
        if self.latest.as_ref().map(|observed| &observed.remote) != operation.change.base.as_ref() {
            return Err(Failure::StaleBase);
        }
        let accepted = self.publish(operation);
        if matches!(self.behavior, Behavior::LoseReceipt) {
            return Err(Failure::LostResponse);
        }
        if matches!(self.behavior, Behavior::ReturnBaseVersion) {
            let base = operation.change.base.clone().expect("the update has a base version");
            return Ok(Submission::Revision(base));
        }
        if matches!(self.behavior, Behavior::ReturnForeignReceipt) {
            return Ok(Submission::Revision(RemoteRevision {
                notebook_id: DESTINATION.into(),
                ..accepted
            }));
        }
        if matches!(self.behavior, Behavior::Acknowledge) {
            return Ok(Submission::Acknowledged);
        }
        Ok(Submission::Revision(accepted))
    }

    fn read_back(&mut self, lookup: Lookup<'_>) -> Result<Option<Observation>, Self::Failure> {
        let candidate = match lookup {
            Lookup::Object { notebook_id, object_id } => {
                self.events.push(Event::ReadObject(notebook_id.into(), object_id.into()));
                self.latest.clone().filter(|note| {
                    note.remote.notebook_id == notebook_id && note.remote.object_id == object_id
                })
            }
            Lookup::Operation(id) => {
                self.events.push(Event::LookupOperation(id));
                self.latest.clone().filter(|_| self.accepted_for == Some(id)).map(|mut note| {
                    note.located_by_operation = Some(id);
                    note
                })
            }
        };
        Ok(candidate.filter(|_| matches!(self.visibility, Visibility::Available)))
    }
}

#[test]
fn a_locally_stopped_submission_can_resume_without_claiming_its_first_attempt_was_sent() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    let mut transport =
        FakeTransport::conditional_update(&fixture, AttachmentCapability::Unavailable);
    transport.current("base");
    transport.behavior = Behavior::StopBeforeSend;
    let operation = fixture.claim(&queue, Some(revision("base")), None);
    let sender = Sender::new(&queue);
    assert!(matches!(
        sender.dispatch(&fixture.source, operation.id, Some(expected()), &mut transport)
            .expect("known-unsent attempt can return to preparation"),
        SendOutcome::Waiting(waiting) if waiting.phase == Phase::Preparing
    ));
    assert!(transport.accepted_for.is_none());
    transport.behavior = Behavior::ReturnReceipt;
    assert!(matches!(
        sender
            .dispatch(&fixture.source, operation.id, Some(expected()), &mut transport)
            .expect("the paused operation can resume"),
        SendOutcome::Confirmed(_)
    ));
    assert_eq!(transport.accepted_for, Some(operation.id));
}

#[test]
fn unverified_capability_or_incorrect_source_prevents_submission() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    let entry = fixture.claim(&queue, Some(revision("base")), Some("PDF"));
    let sender = Sender::new(&queue);
    let mut transport = FakeTransport::new(&fixture, WriteCapability::Unavailable);
    assert!(matches!(
        sender
            .send(&fixture.source, entry.id, expected(), &mut transport)
            .expect("unsupported result"),
        SendOutcome::Unsupported(_)
    ));
    transport.capability = WriteCapability::ConditionalUpdate(AttachmentCapability::Unavailable);
    assert!(matches!(
        sender
            .send(&fixture.source, entry.id, expected(), &mut transport)
            .expect("attachments unavailable"),
        SendOutcome::Unsupported(_)
    ));
    transport.source.account = "another-account".into();
    assert!(matches!(
        sender.send(&fixture.source, entry.id, expected(), &mut transport),
        Err(Error::WrongSource)
    ));
    assert!(transport.events.is_empty());
    assert_eq!(queue.operations(&fixture.source).expect("journal reads"), [entry]);
}

#[test]
fn preflight_change_blocks_the_write_before_transport() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    let entry = fixture.claim(&queue, Some(revision("base")), None);
    let sender = Sender::new(&queue);
    let mut transport =
        FakeTransport::conditional_update(&fixture, AttachmentCapability::Unavailable);
    transport.current("different-version");
    let outcome = sender
        .send(&fixture.source, entry.id, expected(), &mut transport)
        .expect("base change is recorded");

    assert!(matches!(outcome, SendOutcome::BaseChanged(_)));
    assert_eq!(transport.events, [Event::Preflight(revision("base"))]);
}

#[test]
fn conditional_server_check_protects_an_edit_that_arrives_after_preflight() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    let entry = fixture.claim(&queue, Some(revision("base")), None);
    let sender = Sender::new(&queue);
    let mut transport =
        FakeTransport::conditional_update(&fixture, AttachmentCapability::Unavailable);
    transport.current("base");
    transport.behavior = Behavior::ChangeDuringWrite;
    assert!(matches!(
        sender.send(&fixture.source, entry.id, expected(), &mut transport),
        Err(Error::SubmissionUncertain(Failure::StaleBase))
    ));
    assert_eq!(transport.latest.expect("external edit remains").remote, revision("other-client"));
    assert!(matches!(
        queue.operations(&fixture.source).expect("journal reads")[0].phase,
        Phase::NeedsReconciliation { .. }
    ));
}

#[test]
fn confirmed_atomic_transfer_follows_preflight_and_durable_submission() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    let entry = fixture.claim(&queue, Some(revision("base")), Some("PDF"));
    let sender = Sender::new(&queue);
    let mut transport = FakeTransport::conditional_update(&fixture, AttachmentCapability::Atomic);
    transport.current("base");
    let confirmed = sender
        .send(&fixture.source, entry.id, expected(), &mut transport)
        .expect("operation confirms");
    let SendOutcome::Confirmed(operation) = confirmed else {
        panic!("expected a confirmed write");
    };
    let Phase::Confirmed { content, .. } = operation.phase else {
        panic!("confirmed phase is durable");
    };

    assert_eq!(content.attachments[0].digest, digest("PDF"));
    assert_eq!(
        transport.events,
        [
            Event::Preflight(revision("base")),
            Event::Submit(entry.id),
            Event::ReadObject(NOTEBOOK.into(), "note".into()),
        ]
    );
}

#[test]
fn acknowledged_update_can_confirm_without_trusting_the_base_version_as_receipt() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    let entry = fixture.claim(&queue, Some(revision("base")), None);
    let sender = Sender::new(&queue);
    let mut transport =
        FakeTransport::conditional_update(&fixture, AttachmentCapability::Unavailable);
    transport.current("base");
    transport.behavior = Behavior::ReturnBaseVersion;

    let outcome = sender
        .send(&fixture.source, entry.id, expected(), &mut transport)
        .expect("successful acknowledgement can be verified by read-back");

    assert!(matches!(
        outcome,
        SendOutcome::Confirmed(Operation { phase: Phase::Confirmed { remote, .. }, .. })
            if remote == revision("server-commit")
    ));
    assert_eq!(
        transport.events,
        [
            Event::Preflight(revision("base")),
            Event::Submit(entry.id),
            Event::ReadObject(NOTEBOOK.into(), "note".into()),
        ]
    );
}

#[test]
fn versionless_ack_survives_restart_and_never_resubmits_or_confirms_the_old_version() {
    let fixture = Fixture::new();
    let mut transport =
        FakeTransport::conditional_update(&fixture, AttachmentCapability::Unavailable);
    transport.current("base");
    transport.behavior = Behavior::Acknowledge;
    transport.visibility = Visibility::Unknown;
    let id = {
        let queue = fixture.queue();
        let entry = fixture.claim(&queue, Some(revision("base")), None);
        let sender = Sender::new(&queue);
        assert_eq!(
            sender
                .dispatch(&fixture.source, entry.id, None, &mut transport)
                .expect("read-only dispatch leaves a prepared edit untouched"),
            SendOutcome::Waiting(entry.clone())
        );
        assert!(transport.events.is_empty());
        let resolved = sender
            .dispatch(&fixture.source, entry.id, Some(expected()), &mut transport)
            .expect("acknowledgement without a version is a successful submission");
        assert!(matches!(resolved, SendOutcome::NeedsReconciliation(_)));
        entry.id
    };

    let reopened = Store::open(&fixture.workspace).expect("restart succeeds");
    let queue = Outbox::open(&reopened).expect("outbox opens");
    let sender = Sender::new(&queue);
    let operations = queue.operations(&fixture.source).expect("journal reads");
    assert!(matches!(
        &operations[0].phase,
        Phase::NeedsReconciliation {
            pending: Reconciliation::Submission {
                expected: SubmissionExpectation::Exact(snapshot),
                response: None,
            }, ..
        } if *snapshot == expected()
    ));
    let committed = transport.latest.clone();
    transport.visibility = Visibility::Available;
    transport.current("base");
    assert!(matches!(
        sender
            .dispatch(&fixture.source, id, None, &mut transport)
            .expect("old version cannot confirm a versionless acknowledgement"),
        SendOutcome::NeedsReconciliation(_)
    ));
    transport.latest = committed;
    let unrelated = ExpectedReadBack { body_digest: digest("per-dispatch body"), ..expected() };
    let outcome = sender
        .dispatch(&fixture.source, id, Some(unrelated), &mut transport)
        .expect("the original expectation confirms the read-back");
    assert!(matches!(outcome, SendOutcome::Confirmed(_)));
    assert_eq!(
        sender
            .dispatch(&fixture.source, id, None, &mut transport)
            .expect("confirmed operation returns directly"),
        outcome
    );
    assert_eq!(
        transport.events,
        [
            Event::Preflight(revision("base")),
            Event::Submit(id),
            Event::ReadObject(NOTEBOOK.into(), "note".into()),
            Event::ReadObject(NOTEBOOK.into(), "note".into()),
            Event::ReadObject(NOTEBOOK.into(), "note".into()),
        ]
    );
}

#[test]
fn versionless_create_acknowledgement_uses_its_verified_correlation() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    let entry = fixture.claim(&queue, None, None);
    let sender = Sender::new(&queue);
    let mut transport = FakeTransport::new(
        &fixture,
        WriteCapability::CorrelatedCreate(AttachmentCapability::Unavailable),
    );
    transport.behavior = Behavior::Acknowledge;

    assert!(matches!(
        sender
            .dispatch(&fixture.source, entry.id, Some(expected()), &mut transport)
            .expect("unique lookup confirms the versionless create"),
        SendOutcome::Confirmed(_)
    ));
    assert_eq!(transport.events, [Event::Submit(entry.id), Event::LookupOperation(entry.id)]);
}

#[test]
fn acknowledged_create_reads_only_the_receipt_target_and_verifies_the_original_snapshot() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    let entry = fixture.claim(&queue, None, None);
    let mut transport = FakeTransport::new(&fixture, WriteCapability::AcknowledgedCreate);
    transport.visibility = Visibility::Unknown;

    let pending = Sender::new(&queue)
        .send(&fixture.source, entry.id, expected(), &mut transport)
        .expect("create submits once and retains a usable receipt");
    let receipt = revision("server-commit");
    assert!(matches!(
        pending,
        SendOutcome::NeedsReconciliation(Operation {
            phase: Phase::NeedsReconciliation { pending: Reconciliation::Submission { response: Some(ref response), .. }, .. }, ..
        }) if *response == receipt
    ));

    let reopened = Store::open(&fixture.workspace).expect("restart succeeds");
    let queue = Outbox::open(&reopened).expect("outbox opens");
    let sender = Sender::new(&queue);
    transport.visibility = Visibility::Available;
    let observed = transport.latest.as_mut().expect("the fixture created a note");
    let wrong_title = "别的笔记";
    observed.content.title = wrong_title.into();
    let different_expectation = ExpectedReadBack { title: wrong_title.into(), ..expected() };
    assert!(matches!(
        sender
            .dispatch(&fixture.source, entry.id, Some(different_expectation), &mut transport)
            .expect("the persisted title still needs to match"),
        SendOutcome::NeedsReconciliation(_)
    ));
    transport.latest.as_mut().expect("the fixture still has the note").content = expected();
    assert!(matches!(
        sender.reconcile(&fixture.source, entry.id, &mut transport).expect("verified read-back"),
        SendOutcome::Confirmed(Operation { phase: Phase::Confirmed { remote, content }, .. })
            if remote == receipt && content == expected()
    ));
    assert_eq!(
        transport.events,
        [
            Event::Submit(entry.id),
            Event::ReadObject(NOTEBOOK.into(), "note".into()),
            Event::ReadObject(NOTEBOOK.into(), "note".into()),
            Event::ReadObject(NOTEBOOK.into(), "note".into()),
        ]
    );
}

#[test]
fn create_without_trustworthy_receipt_stays_pending_after_restart_and_capability_change() {
    for behavior in [Behavior::Acknowledge, Behavior::LoseReceipt, Behavior::ReturnForeignReceipt] {
        let fixture = Fixture::new();
        let loses_response = matches!(behavior, Behavior::LoseReceipt);
        let mut transport = FakeTransport::new(&fixture, WriteCapability::AcknowledgedCreate);
        transport.behavior = behavior;
        let id = {
            let queue = fixture.queue();
            let entry = fixture.claim(&queue, None, None);
            let outcome =
                Sender::new(&queue).send(&fixture.source, entry.id, expected(), &mut transport);
            if loses_response {
                assert!(matches!(outcome, Err(Error::SubmissionUncertain(Failure::LostResponse))));
            } else {
                assert!(matches!(outcome, Ok(SendOutcome::NeedsReconciliation(_))));
            }
            entry.id
        };

        let reopened = Store::open(&fixture.workspace).expect("restart succeeds");
        let queue = Outbox::open(&reopened).expect("outbox opens");
        let sender = Sender::new(&queue);
        // Even an upgraded connection with correlation cannot retroactively correlate this POST.
        transport.capability = WriteCapability::CorrelatedCreate(AttachmentCapability::Unavailable);
        assert!(matches!(
            sender
                .dispatch(&fixture.source, id, Some(expected()), &mut transport)
                .expect("unverified create remains isolated from new dispatch"),
            SendOutcome::NeedsReconciliation(Operation {
                phase: Phase::NeedsReconciliation {
                    pending: Reconciliation::Submission {
                        expected: SubmissionExpectation::ReceiptCreate(snapshot), response: None,
                    },
                    reason: ReconciliationReason::UnverifiedCreate,
                },
                ..
            }) if snapshot == expected()
        ));
        assert!(queue.claim(&fixture.source).expect("queue is readable").is_none());
        assert_eq!(transport.events, [Event::Submit(id)]);
    }
}

#[test]
fn acknowledged_create_refuses_upload_intents_even_after_an_attachment_was_uploaded() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    let entry = fixture.claim(&queue, None, Some("PDF"));
    let mut transport = FakeTransport::new(&fixture, WriteCapability::AcknowledgedCreate);
    let sender = Sender::new(&queue);
    assert!(matches!(
        sender
            .send(&fixture.source, entry.id, expected(), &mut transport)
            .expect("classify create"),
        SendOutcome::Unsupported(_)
    ));

    queue
        .begin_attachment(&fixture.source, entry.id)
        .expect("the prior transport started an upload");
    let asset = UploadedAttachment {
        file_id: "file".into(),
        reference: "ref".into(),
        digest: digest("PDF"),
    };
    queue
        .attachment_sent(&fixture.source, entry.id, asset.clone())
        .expect("the prior upload has a receipt");
    let with_asset = ExpectedReadBack { attachments: vec![asset], ..expected() };
    assert!(matches!(
        sender.send(&fixture.source, entry.id, with_asset, &mut transport).expect("stay local"),
        SendOutcome::Unsupported(_)
    ));
    assert!(transport.events.is_empty());
}

#[test]
fn multipart_create_without_receipt_never_retries_or_adopts_a_correlated_object() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    let entry = fixture.claim(&queue, None, Some("PDF"));
    let mut transport = FakeTransport::new(&fixture, WriteCapability::AcknowledgedMultipartCreate);
    transport.behavior = Behavior::LoseReceipt;
    assert!(matches!(
        Sender::new(&queue).send(&fixture.source, entry.id, expected(), &mut transport),
        Err(Error::SubmissionUncertain(Failure::LostResponse))
    ));

    let reopened = Store::open(&fixture.workspace).expect("重开工作区");
    let queue = Outbox::open(&reopened).expect("重开队列");
    transport.capability = WriteCapability::CorrelatedCreate(AttachmentCapability::Atomic);
    let outcome = Sender::new(&queue)
        .reconcile(&fixture.source, entry.id, &mut transport)
        .expect("重启后仍保留原操作");
    assert!(matches!(
        outcome,
        SendOutcome::NeedsReconciliation(Operation {
            phase: Phase::NeedsReconciliation {
                pending: Reconciliation::Submission {
                    expected: SubmissionExpectation::ReceiptCreateWithAttachments { .. },
                    response: None,
                },
                reason: ReconciliationReason::UnverifiedCreate,
            },
            ..
        })
    ));
    assert_eq!(transport.events, [Event::Submit(entry.id)]);
}

#[test]
fn multipart_create_with_receipt_resumes_readback_without_a_new_write_grant() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    let entry = fixture.claim(&queue, None, Some("PDF"));
    let mut transport = FakeTransport::new(&fixture, WriteCapability::AcknowledgedMultipartCreate);
    transport.visibility = Visibility::Unknown;
    let initial = Sender::new(&queue)
        .send(&fixture.source, entry.id, expected(), &mut transport)
        .expect("回执已持久化，详情暂时不可读");
    assert!(matches!(initial, SendOutcome::NeedsReconciliation(_)));

    let reopened = Store::open(&fixture.workspace).expect("重开工作区");
    let queue = Outbox::open(&reopened).expect("重开队列");
    transport.visibility = Visibility::Available;
    transport.capability = WriteCapability::Unavailable;
    let finished = Sender::new(&queue)
        .reconcile(&fixture.source, entry.id, &mut transport)
        .expect("按原回执回读完整笔记");
    assert!(matches!(finished, SendOutcome::Confirmed(Operation {
        phase: Phase::Confirmed { remote, content }, note_id, ..
    }) if note_id == entry.note_id && remote == revision("server-commit") && content.attachments.len() == 1));
    assert_eq!(
        transport.events,
        [
            Event::Submit(entry.id),
            Event::ReadObject(NOTEBOOK.into(), "note".into()),
            Event::ReadObject(NOTEBOOK.into(), "note".into())
        ]
    );
}

#[test]
fn versionless_move_acknowledgement_checks_the_destination_notebook() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    let base = revision("base");
    let entry = queue
        .enqueue(
            &fixture.source,
            NoteId::generate(),
            Change {
                kind: ChangeKind::Move,
                notebook_id: DESTINATION.into(),
                base: Some(base.clone()),
                revision: SavedRevision {
                    title: expected().title,
                    markdown_digest: digest("本地正文"),
                    attachments: vec![],
                },
            },
        )
        .expect("the move enters the queue");
    queue.claim(&fixture.source).expect("queue reads").expect("the move is prepared");
    let sender = Sender::new(&queue);
    let mut transport =
        FakeTransport::conditional_update(&fixture, AttachmentCapability::Unavailable);
    transport.behavior = Behavior::Acknowledge;
    transport.current(&base.version);
    let destination = ExpectedReadBack { notebook_id: DESTINATION.into(), ..expected() };

    assert!(matches!(
        sender
            .dispatch(&fixture.source, entry.id, Some(destination), &mut transport)
            .expect("the move can be verified at its destination"),
        SendOutcome::Confirmed(_)
    ));
    assert_eq!(
        transport.events,
        [
            Event::Preflight(base),
            Event::Submit(entry.id),
            Event::ReadObject(DESTINATION.into(), "note".into()),
        ]
    );
}

#[test]
fn lost_create_response_is_reconciled_once_without_resending_after_restart() {
    let fixture = Fixture::new();
    let mut transport = FakeTransport::new(
        &fixture,
        WriteCapability::CorrelatedCreate(AttachmentCapability::Unavailable),
    );
    transport.behavior = Behavior::LoseReceipt;
    let id = {
        let queue = fixture.queue();
        let entry = fixture.claim(&queue, None, None);
        let sender = Sender::new(&queue);
        assert!(matches!(
            sender.send(&fixture.source, entry.id, expected(), &mut transport),
            Err(Error::SubmissionUncertain(Failure::LostResponse))
        ));
        entry.id
    };

    let reopened = Store::open(&fixture.workspace).expect("restart succeeds");
    let queue = Outbox::open(&reopened).expect("outbox opens");
    let sender = Sender::new(&queue);
    transport.visibility = Visibility::Unknown;
    assert!(matches!(
        sender
            .send(&fixture.source, id, expected(), &mut transport)
            .expect("uncertain submission stays visible"),
        SendOutcome::NeedsReconciliation(_)
    ));
    transport.visibility = Visibility::Available;
    assert!(matches!(
        sender
            .reconcile(&fixture.source, id, &mut transport)
            .expect("unique lookup resolves original operation"),
        SendOutcome::Confirmed(_)
    ));
    assert_eq!(
        transport.events,
        [Event::Submit(id), Event::LookupOperation(id), Event::LookupOperation(id)]
    );
}

#[test]
fn restart_recovers_an_interrupted_submission_even_without_a_failure_callback() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    let entry = fixture.claim(&queue, Some(revision("base")), None);
    let pending = queue
        .begin_submission(&fixture.source, entry.id, Some(&revision("base")), expected())
        .expect("operation had entered its in-flight phase");

    let mut transport =
        FakeTransport::conditional_update(&fixture, AttachmentCapability::Unavailable);
    transport.publish(&pending);
    let reopened = Store::open(&fixture.workspace).expect("restart succeeds");
    let queue = Outbox::open(&reopened).expect("outbox opens");
    let sender = Sender::new(&queue);
    assert!(matches!(
        sender
            .reconcile(&fixture.source, entry.id, &mut transport)
            .expect("read-back settles the resumed operation"),
        SendOutcome::Confirmed(_)
    ));
    assert_eq!(transport.events, [Event::ReadObject(NOTEBOOK.into(), "note".into())]);
}
