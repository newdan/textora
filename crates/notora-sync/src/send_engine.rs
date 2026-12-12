//! Drives a prepared outbox operation through an explicitly verified transport contract.

use uuid::Uuid;

use crate::outbox::{
    self, ChangeKind, ExpectedReadBack, Observation, Operation, Outbox, Phase, Reconciliation,
    RemoteRevision,
};
use crate::store::Source;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentCapability {
    Unavailable,
    Atomic,
}

/// A transport advertises only the write behavior verified for the particular operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteCapability {
    Unavailable,
    ConditionalUpdate(AttachmentCapability),
    CorrelatedCreate(AttachmentCapability),
    /// Creates a note without attachments, using its acknowledged identity for read-back.
    AcknowledgedCreate,
    /// Creates a note and its attachments together, using the receipt for read-back.
    AcknowledgedMultipartCreate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lookup<'a> {
    /// Fetch the latest available revision of the given object.
    Object { notebook_id: &'a str, object_id: &'a str },
    /// Return an observation only when the operation uniquely identifies a remote object's creation.
    Operation(Uuid),
}

/// Whether the transport sent the request and what it was able to acknowledge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Submission {
    /// The transport stopped locally before making any network write.
    NotSent,
    /// A conditional edit was explicitly rejected because its expected base was stale.
    BaseRejected,
    /// The server reports success without providing a trustworthy new revision.
    Acknowledged,
    /// The server reports the new target revision committed by this request.
    Revision(RemoteRevision),
}

pub trait Transport {
    type Failure: std::error::Error + Send + Sync + 'static;

    fn source(&self) -> &Source;
    fn capability(&self, operation: &Operation) -> WriteCapability;
    fn preflight(
        &mut self,
        baseline: &RemoteRevision,
    ) -> Result<Option<RemoteRevision>, Self::Failure>;

    /// Sends the durable operation once. A conditional transport supplies `change.base` as the
    /// server-side write condition. A correlated create preserves `Operation::id` for lookup.
    /// Successful acknowledgements require read-back even if they carry a revision.
    fn submit(&mut self, operation: &Operation) -> Result<Submission, Self::Failure>;

    /// Returns `None` when the result is unavailable or ambiguous. An operation lookup puts the
    /// verified correlation in `Observation::located_by_operation`.
    fn read_back(&mut self, lookup: Lookup<'_>) -> Result<Option<Observation>, Self::Failure>;
}

#[derive(Debug, thiserror::Error)]
pub enum Error<Failure: std::error::Error + 'static> {
    #[error(transparent)]
    Queue(#[from] outbox::Error),
    #[error("发送连接与队列来源不一致")]
    WrongSource,
    #[error("发送前核对失败：{0}")]
    Preflight(#[source] Failure),
    #[error("远端提交结果待核对：{0}")]
    SubmissionUncertain(#[source] Failure),
    #[error("远端回读暂未完成：{0}")]
    ReadBack(#[source] Failure),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendOutcome {
    Waiting(Operation),
    Unsupported(Operation),
    BaseChanged(Operation),
    /// The server rejected the conditional write after the request was sent.
    BaseRejected(Operation),
    NeedsReconciliation(Operation),
    Confirmed(Operation),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteStage {
    Preflight,
    Submitting,
    UploadingAttachments { sent: u64, size: u64 },
    ReadingBack,
    Applying,
}

impl SendOutcome {
    fn from_operation(operation: Operation) -> Self {
        match operation.phase {
            Phase::Queued | Phase::Preparing => Self::Waiting(operation),
            Phase::BaseChanged => Self::BaseChanged(operation),
            Phase::Confirmed { .. } => Self::Confirmed(operation),
            _ => Self::NeedsReconciliation(operation),
        }
    }
}

pub struct Sender<'queue, 'store> {
    queue: &'queue Outbox<'store>,
    observe: &'queue dyn Fn(WriteStage),
}

impl<'queue, 'store> Sender<'queue, 'store> {
    pub fn new(queue: &'queue Outbox<'store>) -> Self {
        Self { queue, observe: &|_| {} }
    }

    pub(crate) fn with_progress(mut self, observe: &'queue dyn Fn(WriteStage)) -> Self {
        self.observe = observe;
        self
    }

    /// The caller claims a queued entry and prepares its remote-format comparison snapshot.
    /// A resumed submission is always verified through a read operation.
    pub fn send<T: Transport>(
        &self,
        source: &Source,
        id: Uuid,
        expected: ExpectedReadBack,
        transport: &mut T,
    ) -> Result<SendOutcome, Error<T::Failure>> {
        self.dispatch(source, id, Some(expected), transport)
    }

    /// Advances one operation. An expectation permits a first submission for a claimed entry.
    /// A submitted entry uses its stored expectation and may only perform read-back.
    pub fn dispatch<T: Transport>(
        &self,
        source: &Source,
        id: Uuid,
        expected: Option<ExpectedReadBack>,
        transport: &mut T,
    ) -> Result<SendOutcome, Error<T::Failure>> {
        require_source(source, transport)?;
        let operation = self.operation(source, id)?;
        if operation.phase != Phase::Preparing {
            return self.reconcile_operation(source, operation, transport);
        }
        let Some(expected) = expected else {
            return Ok(SendOutcome::Waiting(operation));
        };
        let capability = transport.capability(&operation);
        let Some(mode) = submission_mode(&operation, capability) else {
            return Ok(SendOutcome::Unsupported(operation));
        };
        let observed_base = match operation.change.base.as_ref() {
            Some(base) => {
                (self.observe)(WriteStage::Preflight);
                transport.preflight(base).map_err(Error::Preflight)?
            }
            None => None,
        };
        let attempt = match mode {
            SubmissionMode::Prepared => {
                self.queue.begin_submission(source, id, observed_base.as_ref(), expected)?
            }
            SubmissionMode::Atomic => {
                self.queue.begin_atomic_submission(source, id, observed_base.as_ref(), expected)?
            }
            SubmissionMode::ReceiptCreate => {
                self.queue.begin_acknowledged_create(source, id, expected)?
            }
            SubmissionMode::ReceiptCreateWithAttachments => {
                self.queue.begin_acknowledged_multipart_create(source, id, expected)?
            }
        };
        if attempt.phase == Phase::BaseChanged {
            return Ok(SendOutcome::BaseChanged(attempt));
        }
        self.submit(source, attempt, transport)
    }

    /// Resumes verification with the original operation ID and any previously stored receipt.
    pub fn reconcile<T: Transport>(
        &self,
        source: &Source,
        id: Uuid,
        transport: &mut T,
    ) -> Result<SendOutcome, Error<T::Failure>> {
        self.dispatch(source, id, None, transport)
    }

    fn operation(&self, source: &Source, id: Uuid) -> Result<Operation, outbox::Error> {
        self.queue
            .operations(source)?
            .into_iter()
            .find(|operation| operation.id == id)
            .ok_or(outbox::Error::MissingOperation)
    }

    fn submit<T: Transport>(
        &self,
        source: &Source,
        attempt: Operation,
        transport: &mut T,
    ) -> Result<SendOutcome, Error<T::Failure>> {
        (self.observe)(WriteStage::Submitting);
        let submission = match transport.submit(&attempt) {
            Ok(submission) => submission,
            Err(failure) => {
                self.queue.require_reconciliation(source, attempt.id)?;
                return Err(Error::SubmissionUncertain(failure));
            }
        };
        let id = attempt.id;
        let acknowledged = match submission {
            Submission::NotSent => {
                let waiting = self.queue.return_unsent_submission(source, id)?;
                return Ok(SendOutcome::Waiting(waiting));
            }
            Submission::BaseRejected => {
                let stale = self.queue.record_rejected_edit_base(source, id)?;
                return Ok(SendOutcome::BaseRejected(stale));
            }
            Submission::Revision(receipt) if Some(&receipt) != attempt.change.base.as_ref() => self
                .queue
                .submission_response(source, id, receipt)
                .or_else(|error| match error {
                    outbox::Error::InvalidChange => self.queue.require_reconciliation(source, id),
                    error => Err(error),
                })?,
            _ => self.queue.require_reconciliation(source, id)?,
        };
        self.reconcile_operation(source, acknowledged, transport)
    }

    fn reconcile_operation<T: Transport>(
        &self,
        source: &Source,
        mut operation: Operation,
        transport: &mut T,
    ) -> Result<SendOutcome, Error<T::Failure>> {
        if matches!(operation.phase, Phase::Submitting { .. } | Phase::UploadingAttachment { .. }) {
            operation = self.queue.require_reconciliation(source, operation.id)?;
        }
        let Some(query) = lookup(&operation, transport.capability(&operation)) else {
            return Ok(SendOutcome::from_operation(operation));
        };
        let id = operation.id;
        (self.observe)(WriteStage::ReadingBack);
        match transport.read_back(query) {
            Ok(Some(observation)) => {
                let confirmed = self.queue.confirm(source, id, observation)?;
                Ok(SendOutcome::from_operation(confirmed))
            }
            Ok(None) => {
                let pending = self.queue.require_reconciliation(source, id)?;
                Ok(SendOutcome::NeedsReconciliation(pending))
            }
            Err(failure) => {
                self.queue.require_reconciliation(source, id)?;
                Err(Error::ReadBack(failure))
            }
        }
    }
}

fn require_source<T: Transport>(source: &Source, transport: &T) -> Result<(), Error<T::Failure>> {
    if transport.source() != source {
        return Err(Error::WrongSource);
    }
    Ok(())
}

enum SubmissionMode {
    Prepared,
    Atomic,
    ReceiptCreate,
    ReceiptCreateWithAttachments,
}

fn submission_mode(operation: &Operation, capability: WriteCapability) -> Option<SubmissionMode> {
    let attachments = match (operation.change.kind, capability) {
        (ChangeKind::Create, WriteCapability::AcknowledgedCreate)
            if operation.change.revision.attachments.is_empty()
                && operation.uploaded_attachments.is_empty() =>
        {
            return Some(SubmissionMode::ReceiptCreate);
        }
        (ChangeKind::Create, WriteCapability::AcknowledgedMultipartCreate)
            if !operation.change.revision.attachments.is_empty()
                && operation.uploaded_attachments.is_empty() =>
        {
            return Some(SubmissionMode::ReceiptCreateWithAttachments);
        }
        (ChangeKind::Create, WriteCapability::CorrelatedCreate(attachments)) => attachments,
        (
            ChangeKind::Edit | ChangeKind::Rename | ChangeKind::Move | ChangeKind::Recycle,
            WriteCapability::ConditionalUpdate(attachments),
        ) => attachments,
        _ => return None,
    };
    let required = operation.change.revision.attachments.len();
    let uploaded = operation.uploaded_attachments.len();
    if uploaded == required {
        return Some(SubmissionMode::Prepared);
    }
    (uploaded == 0 && attachments == AttachmentCapability::Atomic).then_some(SubmissionMode::Atomic)
}

fn lookup(operation: &Operation, capability: WriteCapability) -> Option<Lookup<'_>> {
    let (expected, receipt) = match &operation.phase {
        Phase::AwaitingReadBack { expected, response } => (expected, Some(response)),
        Phase::NeedsReconciliation {
            pending: Reconciliation::Submission { expected, response },
            ..
        } => (expected, response.as_ref()),
        _ => return None,
    };
    if receipt.is_none() && expected.requires_create_receipt() {
        return None;
    }
    let revision = receipt.or(operation.change.base.as_ref());
    if let Some(revision) = revision {
        return Some(Lookup::Object {
            notebook_id: &operation.change.notebook_id,
            object_id: &revision.object_id,
        });
    }
    matches!(capability, WriteCapability::CorrelatedCreate(_))
        .then_some(Lookup::Operation(operation.id))
}
