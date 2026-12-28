//! Durable send intentions and read-back verification, independent of the remote transport.

mod journal;
mod matching_pull;
mod recycle_batch;
mod transition;

pub(crate) use matching_pull::{
    QueuedSaveProof, advance_unchanged_content, prove_conflict_adoption, prove_matching_save,
    settle_conflict_adoption, settle_matching_save,
};
pub use recycle_batch::RecycleApproval;
pub(crate) use recycle_batch::RecycleQueueEntry;
pub(crate) use transition::{
    matches_atomic_readback, matches_named_atomic_readback, pending_submission,
    verifies_pending_atomic_readback,
};

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use notora_core::NoteId;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::engine::{Baseline, LocalAttachmentAlias};
use crate::store::{self, Mapping, Source, Store, valid_digest};
use journal::{Journal, SourceScope};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Store(#[from] crate::store::Error),
    #[error("无法访问同步发送队列：{0}")]
    Database(#[from] rusqlite::Error),
    #[error("无法解析同步发送记录：{0}")]
    Record(#[from] serde_json::Error),
    #[error("同步发送操作不存在")]
    MissingOperation,
    #[error("同步发送步骤与持久化状态不匹配")]
    Transition,
    #[error("同步意图与预期远端身份、保存修订或附件不一致")]
    InvalidChange,
    #[error("待发送项需要重新逐项审批")]
    ApprovalRequired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChangeKind {
    Create,
    Edit,
    Rename,
    Move,
    Recycle,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteRevision {
    pub notebook_id: String,
    pub object_id: String,
    pub version: String,
}

impl RemoteRevision {
    fn is_valid(&self) -> bool {
        !self.notebook_id.is_empty() && !self.object_id.is_empty() && !self.version.is_empty()
    }
}

/// The immutable workspace object to upload. The name is display metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentIntent {
    pub name: String,
    pub digest: String,
    /// Markdown destinations that refer to this immutable file; old entries may omit them.
    #[serde(default)]
    pub markdown_targets: Vec<String>,
    /// Workspace-relative path used to recognize an already confirmed local attachment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_path: Option<PathBuf>,
}

pub(crate) fn inline_attachment_reference(operation: Uuid, index: usize) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(format!("ns_attach_image_{operation}_{index}"))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedRevision {
    pub title: String,
    /// BLAKE3 identifier of the Markdown snapshot in the workspace object store.
    pub markdown_digest: String,
    pub attachments: Vec<AttachmentIntent>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub kind: ChangeKind,
    pub notebook_id: String,
    pub base: Option<RemoteRevision>,
    pub revision: SavedRevision,
}

impl Change {
    fn validate(&self) -> Result<(), Error> {
        if self.notebook_id.is_empty()
            || (self.kind == ChangeKind::Create) != self.base.is_none()
            || self.base.as_ref().is_some_and(|base| {
                !base.is_valid()
                    || (self.kind != ChangeKind::Move && base.notebook_id != self.notebook_id)
            })
            || !valid_digest(&self.revision.markdown_digest)
            || self
                .revision
                .attachments
                .iter()
                .any(|asset| asset.name.is_empty() || !valid_digest(&asset.digest))
        {
            return Err(Error::InvalidChange);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct UploadedAttachment {
    pub file_id: String,
    pub reference: String,
    pub digest: String,
}

impl UploadedAttachment {
    fn is_valid(&self) -> bool {
        !self.file_id.is_empty() && valid_digest(&self.digest)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemoteDisposition {
    Active,
    Recycled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpectedReadBack {
    pub notebook_id: String,
    pub title: String,
    /// Digest of the remote-format body, using the same comparison rules as read-back.
    pub body_digest: String,
    pub attachments: Vec<UploadedAttachment>,
    pub disposition: RemoteDisposition,
}

impl ExpectedReadBack {
    fn canonicalize(&mut self) -> Result<(), Error> {
        if self.notebook_id.is_empty()
            || !valid_digest(&self.body_digest)
            || self.attachments.iter().any(|asset| !asset.is_valid())
        {
            return Err(Error::InvalidChange);
        }
        self.attachments.sort();
        self.attachments.dedup();
        Ok(())
    }
}

/// A remote read-back. A transport supplies `located_by_operation` only after an
/// independently verified correlation query uniquely identifies this operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    pub remote: RemoteRevision,
    pub content: ExpectedReadBack,
    /// Verified remote filenames by attachment file ID, when available.
    pub attachment_names: BTreeMap<String, String>,
    pub located_by_operation: Option<Uuid>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubmissionExpectation {
    Exact(ExpectedReadBack),
    ReceiptCreate(ExpectedReadBack),
    WithAttachments { retained: ExpectedReadBack, new_attachment_digests: Vec<String> },
    ReceiptCreateWithAttachments { retained: ExpectedReadBack, new_attachment_digests: Vec<String> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReconciliationReason {
    Interrupted,
    UnverifiedCreate,
    ReadBackMismatch,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reconciliation {
    Attachment { index: usize },
    Submission { expected: SubmissionExpectation, response: Option<RemoteRevision> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    Queued,
    Preparing,
    UploadingAttachment { index: usize },
    Submitting { expected: SubmissionExpectation },
    AwaitingReadBack { expected: SubmissionExpectation, response: RemoteRevision },
    NeedsReconciliation { pending: Reconciliation, reason: ReconciliationReason },
    BaseChanged,
    Confirmed { remote: RemoteRevision, content: ExpectedReadBack },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveApproval {
    pub origin: Mapping,
    pub destination: Mapping,
    pub local_path: PathBuf,
}

impl MoveApproval {
    /// Both approved notebook and directory pairs must still exist.
    pub fn matches_mappings(&self, mappings: &[Mapping]) -> bool {
        mappings.contains(&self.origin) && mappings.contains(&self.destination)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Operation {
    pub id: Uuid,
    pub note_id: NoteId,
    pub change: Change,
    pub phase: Phase,
    pub uploaded_attachments: Vec<UploadedAttachment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    confirmed_atomic_uploads: Vec<UploadedAttachment>,
    /// Exact mapping directory under which the local creation was approved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) create_directory: Option<PathBuf>,
    /// The local destination approved for an edit after a move within a root mapping.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) edit_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub move_approval: Option<MoveApproval>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recycle_approval: Option<RecycleApproval>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reviewed_epoch: Option<Uuid>,
    /// Unix seconds of the approved local revision. Legacy queue entries have no timestamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) modified_seconds: Option<u64>,
}

impl Operation {
    /// A queued creation can use only the notebook and directory recorded during approval.
    pub fn matches_create_mapping(&self, mapping: &Mapping) -> bool {
        self.change.kind == ChangeKind::Create
            && self.change.notebook_id == mapping.notebook_id
            && self.create_directory.as_deref() == Some(mapping.directory.as_path())
    }

    /// Uses the stored acknowledged or confirmed identity of a creation, when available.
    pub fn create_receipt(&self) -> Option<&RemoteRevision> {
        if self.change.kind != ChangeKind::Create {
            return None;
        }
        match &self.phase {
            Phase::AwaitingReadBack { response, .. }
            | Phase::NeedsReconciliation {
                pending: Reconciliation::Submission { response: Some(response), .. },
                ..
            }
            | Phase::Confirmed { remote: response, .. } => Some(response),
            _ => None,
        }
    }

    /// Returns the verified remote identity for a multipart request part.
    pub(crate) fn confirmed_atomic_upload(&self, index: usize) -> Option<&UploadedAttachment> {
        let Phase::Confirmed { content, .. } = &self.phase else { return None };
        let requested = &self.change.revision.attachments;
        let part = requested.get(index)?;
        let reference = if part.markdown_targets.is_empty() {
            String::new()
        } else {
            inline_attachment_reference(self.id, index)
        };
        let matches = |upload: &&UploadedAttachment| {
            upload.digest == part.digest && upload.reference == reference
        };
        if !self.confirmed_atomic_uploads.is_empty() {
            if self.confirmed_atomic_uploads.len() != requested.len() {
                return None;
            }
            return self
                .confirmed_atomic_uploads
                .get(index)
                .filter(matches)
                .filter(|upload| content.attachments.contains(upload));
        }
        if reference.is_empty() {
            return None;
        }
        // Older Confirmed rows only recorded deterministic inline references.
        let mut uploads = content.attachments.iter().filter(matches);
        let upload = uploads.next()?;
        uploads.next().is_none().then_some(upload)
    }

    pub(crate) fn is_preparing_first_create(&self, mapping: &Mapping) -> bool {
        self.phase == Phase::Preparing
            && self.reviewed_epoch.is_none()
            && self.matches_create_mapping(mapping)
            && self.change.base.is_none()
            && self.change.revision.attachments.is_empty()
            && self.uploaded_attachments.is_empty()
            && self.confirmed_atomic_uploads.is_empty()
    }

    /// Only an unsent operation approved in the active recovery epoch may start a write.
    pub fn can_submit_in_epoch(&self, approval_epoch: Uuid) -> bool {
        self.is_unsent() && self.reviewed_epoch == Some(approval_epoch)
    }

    pub(crate) fn needs_approval_in_epoch(&self, epoch: Option<Uuid>) -> bool {
        self.is_unsent() && epoch.is_some_and(|epoch| !self.can_submit_in_epoch(epoch))
    }

    fn is_unsent(&self) -> bool {
        matches!(self.phase, Phase::Queued | Phase::Preparing)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum MappingApproval<'a> {
    FirstCreate(&'a Mapping),
    Review(&'a Mapping),
    Observed(&'a Mapping),
}

impl<'a> MappingApproval<'a> {
    fn mapping(self) -> &'a Mapping {
        match self {
            Self::FirstCreate(mapping) | Self::Review(mapping) | Self::Observed(mapping) => mapping,
        }
    }
}

pub struct Outbox<'a> {
    store: &'a Store,
}

impl<'a> Outbox<'a> {
    pub fn open(store: &'a Store) -> Result<Self, Error> {
        journal::initialize(store.connection())?;
        Ok(Self { store })
    }

    pub(crate) fn is_initialized(store: &Store) -> Result<bool, Error> {
        Ok(store.connection().query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema
             WHERE type = 'table' AND name = 'outbox_operations')",
            [],
            |row| row.get(0),
        )?)
    }

    pub fn operations(&self, source: &Source) -> Result<Vec<Operation>, Error> {
        Journal::read_all(self.store.connection(), source)
    }

    pub(crate) fn existing_operations(
        store: &Store,
        source: &Source,
    ) -> Result<Vec<Operation>, Error> {
        if !Self::is_initialized(store)? {
            return Ok(Vec::new());
        }
        Journal::read_all(store.connection(), source)
    }

    /// Returns preserved, non-dispatchable origin snapshots in their original order.
    pub fn archived_move_edits(
        &self,
        source: &Source,
        move_id: Uuid,
    ) -> Result<Vec<Operation>, Error> {
        Journal::archived_move_edits(self.store.connection(), source, move_id)
    }

    pub(crate) fn archive_detached_writes(
        transaction: &rusqlite::Transaction<'_>,
        source: &Source,
        baseline: &Baseline,
    ) -> Result<bool, Error> {
        let operations = Journal::read_all(transaction, source)?;
        let note_operations =
            operations.iter().filter(|operation| operation.note_id == baseline.note_id);
        if !note_operations.clone().all(|operation| match &operation.phase {
            Phase::Confirmed { remote, .. } => remote.object_id == baseline.object_id,
            Phase::Queued | Phase::Preparing | Phase::BaseChanged => {
                operation.uploaded_attachments.is_empty()
                    && operation
                        .change
                        .base
                        .as_ref()
                        .is_some_and(|remote| remote.object_id == baseline.object_id)
            }
            _ => false,
        }) {
            return Ok(false);
        }
        let source_id = source.id.to_string();
        for operation in note_operations {
            Journal::archive_detached_write(
                transaction,
                &source_id,
                &baseline.object_id,
                operation,
            )?;
        }
        Ok(true)
    }

    pub(crate) fn enqueue_move(
        &self,
        source: &Source,
        note_id: NoteId,
        change: Change,
        approval: MoveApproval,
    ) -> Result<Operation, Error> {
        change.validate()?;
        let journal = Journal::begin(self.store, source, SourceScope::Active)?;
        let mappings = self.store.mappings(source)?;
        if change.kind != ChangeKind::Move
            || change.base.as_ref().map(|base| &base.notebook_id)
                != Some(&approval.origin.notebook_id)
            || change.notebook_id != approval.destination.notebook_id
            || approval.origin == approval.destination
            || !change.revision.attachments.is_empty()
            || !approval.destination.contains_note_path(&approval.local_path)
            || !mappings.contains(&approval.origin)
            || !mappings.contains(&approval.destination)
        {
            return Err(Error::InvalidChange);
        }
        let reviewed_epoch = self.store.writeback_state(source)?.map(|state| state.approval_epoch);
        let (latest, _) = journal.latest_operations(note_id)?;
        let replacing = match latest {
            Some(latest) if can_reapprove_move(&latest) => Some(latest.id),
            Some(latest) if latest.change == change => return Ok(latest),
            _ => None,
        };
        let operation = Operation {
            id: replacing.unwrap_or_else(Uuid::new_v4),
            note_id,
            change,
            phase: Phase::Queued,
            uploaded_attachments: Vec::new(),
            confirmed_atomic_uploads: Vec::new(),
            create_directory: None,
            edit_path: None,
            move_approval: Some(approval),
            recycle_approval: None,
            reviewed_epoch,
            modified_seconds: None,
        };
        archive_move_predecessors(&journal, &operation)?;
        if replacing.is_some() {
            return journal.update_and_commit(operation);
        }
        journal.insert(&operation)?;
        journal.commit()?;
        Ok(operation)
    }

    /// Records an approval in the current mapping. Creates retain their directory of approval.
    pub fn enqueue_for_mapping(
        &self,
        source: &Source,
        note_id: NoteId,
        change: Change,
        mapping: &Mapping,
    ) -> Result<Operation, Error> {
        self.enqueue_approved(
            source,
            note_id,
            change,
            Some(MappingApproval::Review(mapping)),
            None,
            None,
        )
    }

    pub(crate) fn enqueue_observed_for_mapping(
        &self,
        source: &Source,
        note_id: NoteId,
        change: Change,
        mapping: &Mapping,
    ) -> Result<Operation, Error> {
        self.enqueue_approved(
            source,
            note_id,
            change,
            Some(MappingApproval::Observed(mapping)),
            None,
            None,
        )
    }

    /// Called after the editor or file monitor has persisted an immutable saved revision.
    pub fn enqueue(
        &self,
        source: &Source,
        note_id: NoteId,
        change: Change,
    ) -> Result<Operation, Error> {
        self.enqueue_approved(source, note_id, change, None, None, None)
    }

    pub(crate) fn enqueue_approved(
        &self,
        source: &Source,
        note_id: NoteId,
        mut change: Change,
        approval: Option<MappingApproval<'_>>,
        edit_path: Option<PathBuf>,
        modified_seconds: Option<u64>,
    ) -> Result<Operation, Error> {
        change.validate()?;
        if let Some(path) = &edit_path
            && (!matches!(change.kind, ChangeKind::Edit | ChangeKind::Rename)
                || approval.is_none_or(|approval| {
                    let mapping = approval.mapping();
                    !mapping.directory.as_os_str().is_empty() || !mapping.contains_note_path(path)
                }))
        {
            return Err(Error::InvalidChange);
        }
        let journal = Journal::begin(self.store, source, SourceScope::Active)?;
        let mapping = approval.map(MappingApproval::mapping);
        let mut reviewed_epoch = self.approval_epoch(source, mapping, &change.notebook_id)?;
        let (mut latest, previous) = journal.latest_operations(note_id)?;
        if let Some(MappingApproval::FirstCreate(_)) = approval {
            if latest.is_some()
                || change.kind != ChangeKind::Create
                || !change.revision.attachments.is_empty()
            {
                return Err(Error::InvalidChange);
            }
            // The single-use permit lives only in the submitting worker.
            reviewed_epoch = None;
        }
        transition::normalize_new_change(latest.as_ref(), &mut change)?;
        review_moved_content(&journal, note_id, latest.as_ref(), &change, approval)?;
        let create_directory = mapping
            .filter(|_| change.kind == ChangeKind::Create)
            .map(|mapping| mapping.directory.clone());
        if let Some(approval) = approval
            && let Some(mut refreshed) = reapprove_drafts(
                &journal,
                (source, note_id),
                &change,
                create_directory.as_deref(),
                approval,
                reviewed_epoch,
            )?
        {
            refreshed.edit_path = edit_path;
            refreshed.modified_seconds = modified_seconds;
            return journal.update_and_commit(refreshed);
        }
        if let Some(latest) = &mut latest {
            rebase_following_save(latest, previous.as_ref(), &mut change);
            if transition::can_merge(latest, &change, create_directory.as_deref()) {
                transition::merge(latest, change, create_directory);
                latest.edit_path = edit_path;
                latest.modified_seconds = modified_seconds;
                latest.reviewed_epoch = reviewed_epoch;
                return journal.update_and_commit(latest.clone());
            }
        }
        let operation = Operation {
            id: Uuid::new_v4(),
            note_id,
            change,
            phase: Phase::Queued,
            uploaded_attachments: vec![],
            confirmed_atomic_uploads: Vec::new(),
            create_directory,
            edit_path,
            move_approval: None,
            recycle_approval: None,
            reviewed_epoch,
            modified_seconds,
        };
        journal.insert(&operation)?;
        journal.commit()?;
        Ok(operation)
    }

    fn approval_epoch(
        &self,
        source: &Source,
        mapping: Option<&Mapping>,
        notebook_id: &str,
    ) -> Result<Option<Uuid>, Error> {
        let Some(mapping) = mapping else { return Ok(None) };
        if mapping.notebook_id != notebook_id {
            return Err(Error::InvalidChange);
        }
        if !self.store.mappings(source)?.contains(mapping) {
            return Err(store::Error::StaleMapping.into());
        }
        Ok(self.store.writeback_state(source)?.map(|state| state.approval_epoch))
    }

    /// Add the conditional tag edit to the same transaction that establishes the new binding.
    /// A newer queued save already carries the directory through the regular edit projection.
    pub(crate) fn enqueue_created_path_tag(
        transaction: &rusqlite::Transaction<'_>,
        source: &Source,
        creation: &Operation,
    ) -> Result<(), Error> {
        let remote = creation.create_receipt().ok_or(Error::InvalidChange)?;
        let source_id = source.id.to_string();
        let (latest, _) = Journal::latest_for_note(transaction, &source_id, creation.note_id)?;
        if latest.as_ref() != Some(creation) {
            return Ok(());
        }
        let revision = &creation.change.revision;
        let edit = Operation {
            id: Uuid::new_v4(),
            note_id: creation.note_id,
            change: Change {
                kind: ChangeKind::Edit,
                notebook_id: remote.notebook_id.clone(),
                base: Some(remote.clone()),
                revision: SavedRevision {
                    title: revision.title.clone(),
                    markdown_digest: revision.markdown_digest.clone(),
                    attachments: Vec::new(),
                },
            },
            phase: Phase::Queued,
            uploaded_attachments: Vec::new(),
            confirmed_atomic_uploads: Vec::new(),
            create_directory: None,
            edit_path: None,
            move_approval: None,
            recycle_approval: None,
            reviewed_epoch: creation.reviewed_epoch,
            modified_seconds: creation.modified_seconds,
        };
        Journal::insert_in(transaction, &source_id, &edit)
    }

    /// Claims only new work. An interrupted request remains in its own lane until reconciled.
    pub fn claim(&self, source: &Source) -> Result<Option<Operation>, Error> {
        self.claim_matching(source, |_| true)
    }

    pub(crate) fn claim_matching(
        &self,
        source: &Source,
        mut permitted: impl FnMut(&Operation) -> bool,
    ) -> Result<Option<Operation>, Error> {
        let journal = Journal::begin(self.store, source, SourceScope::Active)?;
        let Some(mut operation) = journal.next_queued(|queued, previous| {
            Ok(prepare_queued_successor(&journal, queued, previous)? && permitted(queued))
        })?
        else {
            return Ok(None);
        };
        operation.phase = Phase::Preparing;
        journal.update_and_commit(operation).map(Some)
    }

    pub fn begin_attachment(&self, source: &Source, id: Uuid) -> Result<Operation, Error> {
        self.change_operation(source, id, SourceScope::Active, transition::begin_attachment)
    }

    pub(crate) fn mark_unsent_base_changed(&self, source: &Source, id: Uuid) -> Result<(), Error> {
        self.change_operation(source, id, SourceScope::Active, |operation| {
            if !matches!(operation.phase, Phase::Preparing)
                || !operation.uploaded_attachments.is_empty()
            {
                return Err(Error::Transition);
            }
            operation.phase = Phase::BaseChanged;
            Ok(())
        })?;
        Ok(())
    }

    /// Called only after projecting the entire edit produced no remote changes.
    pub(crate) fn settle_equivalent_edit(
        &self,
        source: &Source,
        operation: &Operation,
        baseline: &Baseline,
    ) -> Result<bool, Error> {
        let Some(base) = &operation.change.base else { return Ok(false) };
        let revision = &operation.change.revision;
        if operation.phase != Phase::Preparing
            || operation.change.kind != ChangeKind::Edit
            || !operation.uploaded_attachments.is_empty()
            || !revision.attachments.is_empty()
            || revision.title != baseline.expected_local_title()
            || operation.edit_path.as_ref().is_some_and(|path| path != &baseline.relative_path)
        {
            return Ok(false);
        }
        let journal = Journal::begin(self.store, source, SourceScope::Active)?;
        let pending = journal.pending_for_note(operation.note_id)?;
        let epoch = self.store.writeback_state(source)?.map(|state| state.approval_epoch);
        if pending.first() != Some(operation)
            || operation.needs_approval_in_epoch(epoch)
            || journal.binding(operation.note_id, base)?.as_ref() != Some(baseline)
            || journal.has_conflict(&base.object_id)?
        {
            return Ok(false);
        }
        // Keep the remote version intact. A queued successor still targets the original baseline.
        if pending.len() == 1 {
            let mut equivalent = baseline.clone();
            equivalent.local_markdown = (revision.markdown_digest != baseline.markdown)
                .then(|| revision.markdown_digest.clone());
            if !self.store.update_binding_metadata(source, &equivalent)? {
                return Ok(false);
            }
        }
        journal.withdraw_unsent(operation)?;
        journal.commit()?;
        Ok(true)
    }

    /// Withdraw an edit restored to its baseline, if no part of the edit has been sent.
    pub(crate) fn withdraw_unsent_edit(
        &self,
        source: &Source,
        id: Uuid,
        expected: &RemoteRevision,
    ) -> Result<Option<Uuid>, Error> {
        let journal = Journal::begin(self.store, source, SourceScope::Active)?;
        let operation = journal.load(id)?;
        let epoch = self.store.writeback_state(source)?.map(|state| state.approval_epoch);
        if operation.needs_approval_in_epoch(epoch) {
            return Err(Error::ApprovalRequired);
        }
        if !matches!(operation.change.kind, ChangeKind::Edit | ChangeKind::Rename)
            || operation.change.base.as_ref() != Some(expected)
            || !matches!(operation.phase, Phase::Queued | Phase::Preparing)
            || !operation.uploaded_attachments.is_empty()
        {
            return Ok(None);
        }
        let (latest, predecessor) = journal.latest_operations(operation.note_id)?;
        if latest.is_none_or(|latest| latest.id != id)
            || predecessor.is_some_and(|prior| !matches!(prior.phase, Phase::Confirmed { .. }))
        {
            return Ok(None);
        }
        journal.withdraw_unsent(&operation)?;
        journal.commit()?;
        Ok(Some(id))
    }

    pub fn attachment_sent(
        &self,
        source: &Source,
        id: Uuid,
        uploaded: UploadedAttachment,
    ) -> Result<Operation, Error> {
        self.change_operation(source, id, SourceScope::Known, |operation| {
            let Phase::UploadingAttachment { index } = operation.phase else {
                return Err(Error::Transition);
            };
            transition::record_attachment(operation, index, uploaded)
        })
    }

    /// Records a positively identified upload after a response was lost.
    pub fn confirm_attachment_lookup(
        &self,
        source: &Source,
        id: Uuid,
        located_by_operation: Uuid,
        index: usize,
        uploaded: UploadedAttachment,
    ) -> Result<Operation, Error> {
        if located_by_operation != id {
            return Err(Error::InvalidChange);
        }
        self.change_operation(source, id, SourceScope::Known, |operation| {
            if !matches!(operation.phase, Phase::NeedsReconciliation {
                pending: Reconciliation::Attachment { index: expected }, ..
            } if expected == index)
            {
                return Err(Error::Transition);
            }
            transition::record_attachment(operation, index, uploaded)
        })
    }

    /// Persists the document submission before transport is called. A verified conditional
    /// remote write still needs to carry the previous revision as its server-side precondition.
    pub fn begin_submission(
        &self,
        source: &Source,
        id: Uuid,
        observed_base: Option<&RemoteRevision>,
        expected: ExpectedReadBack,
    ) -> Result<Operation, Error> {
        self.change_operation(source, id, SourceScope::Active, |operation| {
            transition::begin_submission(
                operation,
                observed_base,
                expected,
                transition::SubmissionMode::Separate,
            )
        })
    }

    /// Persists a create whose server-assigned identity must come from an acknowledged receipt.
    pub fn begin_acknowledged_create(
        &self,
        source: &Source,
        id: Uuid,
        expected: ExpectedReadBack,
    ) -> Result<Operation, Error> {
        self.change_operation(source, id, SourceScope::Active, |operation| {
            transition::begin_submission(
                operation,
                None,
                expected,
                transition::SubmissionMode::ReceiptCreate,
            )
        })
    }

    /// Persists one body-and-attachment submission whose identity must come from its create receipt.
    pub fn begin_acknowledged_multipart_create(
        &self,
        source: &Source,
        id: Uuid,
        expected: ExpectedReadBack,
    ) -> Result<Operation, Error> {
        self.change_operation(source, id, SourceScope::Active, |operation| {
            transition::begin_submission(
                operation,
                None,
                expected,
                transition::SubmissionMode::ReceiptCreateWithAttachments,
            )
        })
    }

    /// Persists a submission that carries new attachments alongside the body.
    /// Read-back checks the retained identities and the multiset of new content digests.
    pub fn begin_atomic_submission(
        &self,
        source: &Source,
        id: Uuid,
        observed_base: Option<&RemoteRevision>,
        retained: ExpectedReadBack,
    ) -> Result<Operation, Error> {
        self.change_operation(source, id, SourceScope::Active, |operation| {
            transition::begin_submission(
                operation,
                observed_base,
                retained,
                transition::SubmissionMode::Atomic,
            )
        })
    }

    pub fn submission_response(
        &self,
        source: &Source,
        id: Uuid,
        remote: RemoteRevision,
    ) -> Result<Operation, Error> {
        let journal = Journal::begin(self.store, source, SourceScope::Known)?;
        let mut operation = journal.load(id)?;
        transition::record_response(&mut operation, remote)?;
        if let Phase::AwaitingReadBack { response, .. } = &operation.phase
            && operation.change.kind == ChangeKind::Create
            && journal.create_owner_conflicts(operation.note_id, &response.object_id)?
        {
            return Err(Error::InvalidChange);
        }
        journal.update_and_commit(operation)
    }

    pub(crate) fn return_unsent_submission(
        &self,
        source: &Source,
        id: Uuid,
    ) -> Result<Operation, Error> {
        self.change_operation(source, id, SourceScope::Active, |operation| {
            if !matches!(operation.phase, Phase::Submitting { .. }) {
                return Err(Error::Transition);
            }
            operation.phase = Phase::Preparing;
            Ok(())
        })
    }

    pub(crate) fn record_rejected_edit_base(
        &self,
        source: &Source,
        id: Uuid,
    ) -> Result<Operation, Error> {
        self.change_operation(source, id, SourceScope::Known, |operation| {
            if !matches!(operation.phase, Phase::Submitting { .. })
                || !matches!(operation.change.kind, ChangeKind::Edit | ChangeKind::Rename)
                || operation.change.base.is_none()
                || !operation.uploaded_attachments.is_empty()
            {
                return Err(Error::Transition);
            }
            operation.phase = Phase::BaseChanged;
            Ok(())
        })
    }

    pub fn require_reconciliation(&self, source: &Source, id: Uuid) -> Result<Operation, Error> {
        self.change_operation(source, id, SourceScope::Known, |operation| {
            if transition::interrupt(operation)
                || matches!(operation.phase, Phase::NeedsReconciliation { .. })
            {
                Ok(())
            } else {
                Err(Error::Transition)
            }
        })
    }

    /// Called once a sender has been stopped. A prepared entry with no request in flight stays
    /// resumable, while requests whose outcome is unknown remain blocked behind verification.
    pub fn recover_interrupted(&self, source: &Source) -> Result<usize, Error> {
        let journal = Journal::begin(self.store, source, SourceScope::Known)?;
        let mut recovered = 0;
        for mut operation in journal.open_operations()? {
            if transition::interrupt(&mut operation) {
                journal.update(&operation)?;
                recovered += 1;
            }
        }
        journal.commit()?;
        Ok(recovered)
    }

    pub fn confirm(
        &self,
        source: &Source,
        id: Uuid,
        observation: Observation,
    ) -> Result<Operation, Error> {
        let journal = Journal::begin(self.store, source, SourceScope::Known)?;
        let mut operation = journal.load(id)?;
        let create_expected = match &operation.phase {
            Phase::AwaitingReadBack { expected, .. }
            | Phase::NeedsReconciliation {
                pending: Reconciliation::Submission { expected, .. },
                ..
            } if operation.change.kind == ChangeKind::Create => Some(expected.clone()),
            _ => None,
        };
        transition::confirm(&mut operation, observation)?;
        if let Phase::Confirmed { remote, .. } = &operation.phase
            && let Some(expected) = create_expected
            && journal.create_owner_conflicts(operation.note_id, &remote.object_id)?
        {
            operation.phase = Phase::NeedsReconciliation {
                pending: Reconciliation::Submission { expected, response: None },
                reason: ReconciliationReason::UnverifiedCreate,
            };
        }
        journal.update(&operation)?;
        if let Phase::Confirmed { remote, .. } = &operation.phase
            && let Some(mut successor) = journal.next_after(&operation)?
        {
            transition::advance_successor(&operation, remote, &mut successor);
            journal.update(&successor)?;
        }
        journal.commit()?;
        Ok(operation)
    }

    fn change_operation(
        &self,
        source: &Source,
        id: Uuid,
        scope: SourceScope,
        change: impl FnOnce(&mut Operation) -> Result<(), Error>,
    ) -> Result<Operation, Error> {
        let journal = Journal::begin(self.store, source, scope)?;
        let mut operation = journal.load(id)?;
        change(&mut operation)?;
        journal.update_and_commit(operation)
    }
}

fn can_reapprove_move(operation: &Operation) -> bool {
    operation.change.kind == ChangeKind::Move
        && (operation.is_unsent() || operation.phase == Phase::BaseChanged)
        && operation.uploaded_attachments.is_empty()
}

fn archive_move_predecessors(journal: &Journal<'_>, movement: &Operation) -> Result<(), Error> {
    let predecessors: Vec<_> = journal
        .pending_for_note(movement.note_id)?
        .into_iter()
        .filter(|operation| operation.id != movement.id)
        .collect();
    if predecessors.is_empty() {
        return Ok(());
    }
    let Some(base) = movement.change.base.as_ref() else { return Err(Error::InvalidChange) };
    let Some(approval) = movement.move_approval.as_ref() else { return Err(Error::InvalidChange) };
    if predecessors.iter().any(|edit| {
        edit.note_id != movement.note_id
            || !matches!(edit.change.kind, ChangeKind::Edit | ChangeKind::Rename)
            || !edit.is_unsent()
            || !edit.uploaded_attachments.is_empty()
            || edit.change.base.as_ref() != Some(base)
            || edit.change.notebook_id != base.notebook_id
    }) || journal.has_conflict(&base.object_id)?
    {
        return Err(Error::Transition);
    }
    let Some(binding) = journal.binding(movement.note_id, base)? else {
        return Err(Error::Transition);
    };
    if !binding_matches(&binding, movement.note_id, base, &approval.origin)
        || movement.change.revision.markdown_digest != binding.markdown
        || movement.change.revision.title != binding.title
    {
        return Err(Error::Transition);
    }
    journal.archive_move_edits(movement.id, movement.note_id, &predecessors)
}

fn review_moved_content(
    journal: &Journal<'_>,
    note_id: NoteId,
    latest: Option<&Operation>,
    change: &Change,
    approval: Option<MappingApproval<'_>>,
) -> Result<(), Error> {
    if !transition::snapshot_save(change.kind) || !journal.move_review_required(note_id)? {
        return Ok(());
    }
    let Some(MappingApproval::Review(mapping)) = approval else {
        return Err(Error::ApprovalRequired);
    };
    let Some(Operation { phase: Phase::Confirmed { remote, .. }, change: movement, .. }) = latest
    else {
        return Err(Error::ApprovalRequired);
    };
    let Some(base) = change.base.as_ref() else { return Err(Error::ApprovalRequired) };
    if movement.kind != ChangeKind::Move
        || base.notebook_id != remote.notebook_id
        || base.object_id != remote.object_id
        || journal.has_conflict(&base.object_id)?
    {
        return Err(Error::ApprovalRequired);
    }
    let Some(binding) = journal.binding(note_id, base)? else {
        return Err(Error::ApprovalRequired);
    };
    if !binding_matches(&binding, note_id, base, mapping) {
        return Err(Error::ApprovalRequired);
    }
    journal.complete_move_review(note_id)
}

fn binding_matches(
    binding: &crate::engine::Baseline,
    note_id: NoteId,
    base: &RemoteRevision,
    mapping: &Mapping,
) -> bool {
    binding.note_id == note_id
        && binding.object_id == base.object_id
        && binding.version == base.version
        && binding.notebook_id == base.notebook_id
        && mapping.notebook_id == base.notebook_id
        && mapping.contains_note_path(&binding.relative_path)
}

fn reapprove_drafts(
    journal: &Journal<'_>,
    (source, note_id): (&Source, NoteId),
    change: &Change,
    create_directory: Option<&Path>,
    approval: MappingApproval<'_>,
    epoch: Option<Uuid>,
) -> Result<Option<Operation>, Error> {
    let mut drafts = journal.pending_for_note(note_id)?;
    if let Some(stale) = drafts.iter().find(|draft| draft.phase == Phase::BaseChanged) {
        let MappingApproval::Review(mapping) = approval else {
            return Err(Error::ApprovalRequired);
        };
        verify_reapproval_base(journal, source, mapping, change, stale, &drafts)?;
    } else {
        drafts.retain(Operation::is_unsent);
        if !drafts.iter().any(|draft| draft.needs_approval_in_epoch(epoch)) {
            return Ok(None);
        }
        if matches!(approval, MappingApproval::Observed(_)) {
            return Err(Error::ApprovalRequired);
        }
        if !transition::snapshot_save(change.kind)
            || drafts.iter().any(|draft| {
                !transition::snapshot_save(draft.change.kind)
                    || draft.change.notebook_id != change.notebook_id
                    || !draft.uploaded_attachments.is_empty()
            })
        {
            return Err(Error::Transition);
        }
    }
    let mut drafts = drafts.into_iter();
    let Some(mut refreshed) = drafts.next() else { return Ok(None) };
    for superseded in drafts {
        journal.delete(superseded.id)?;
    }
    transition::merge(&mut refreshed, change.clone(), create_directory.map(Path::to_path_buf));
    refreshed.reviewed_epoch = epoch;
    Ok(Some(refreshed))
}

fn verify_reapproval_base(
    journal: &Journal<'_>,
    source: &Source,
    mapping: &Mapping,
    change: &Change,
    stale: &Operation,
    drafts: &[Operation],
) -> Result<(), Error> {
    let (Some(previous), Some(current)) = (&stale.change.base, &change.base) else {
        return Err(Error::Transition);
    };
    if !matches!(change.kind, ChangeKind::Edit | ChangeKind::Rename)
        || previous.object_id != current.object_id
        || previous.notebook_id != current.notebook_id
        || journal.has_conflict(&current.object_id)?
        || drafts.iter().any(|draft| {
            !matches!(draft.change.kind, ChangeKind::Edit | ChangeKind::Rename)
                || draft.change.base.as_ref() != Some(previous)
                || draft.change.notebook_id != current.notebook_id
                || !matches!(draft.phase, Phase::Queued | Phase::Preparing | Phase::BaseChanged)
                || !draft.uploaded_attachments.is_empty()
        })
    {
        return Err(Error::Transition);
    }
    let binding = journal.binding(stale.note_id, current)?.ok_or(Error::Transition)?;
    if binding.notebook_id != current.notebook_id
        || binding.version != current.version
        || !mapping.contains_note_path(&binding.relative_path)
        || (previous.version == current.version
            && !journal.has_resolved_remote_change(source, &binding)?)
    {
        return Err(Error::Transition);
    }
    Ok(())
}

fn attachment_confirmation(operation: &Operation) -> Option<(&RemoteRevision, &ExpectedReadBack)> {
    let Phase::Confirmed { remote, content } = &operation.phase else { return None };
    (content.disposition == RemoteDisposition::Active
        && operation.change.revision.attachments.iter().any(|asset| asset.local_path.is_some()))
    .then_some((remote, content))
}

fn rebase_following_save(latest: &Operation, previous: Option<&Operation>, change: &mut Change) {
    if !matches!(change.kind, ChangeKind::Edit | ChangeKind::Rename) {
        return;
    }
    let confirmed = match latest.phase {
        Phase::Confirmed { .. } => latest,
        Phase::Queued if matches!(latest.change.kind, ChangeKind::Edit | ChangeKind::Rename) => {
            let Some(previous) = previous else { return };
            previous
        }
        _ => return,
    };
    let Some((remote, _)) = attachment_confirmation(confirmed) else { return };
    if confirmed.change.base == change.base
        && remote.notebook_id == change.notebook_id
        && (latest.phase != Phase::Queued || latest.change.base.as_ref() == Some(remote))
    {
        change.base = Some(remote.clone());
    }
}

fn prepare_queued_successor(
    journal: &Journal<'_>,
    operation: &mut Operation,
    previous: Option<&Operation>,
) -> Result<bool, Error> {
    let Some(previous) = previous else { return Ok(true) };
    let Some((remote, content)) = attachment_confirmation(previous) else {
        return Ok(true);
    };
    if operation.change.base.as_ref() != Some(remote) {
        return Ok(true);
    }

    let Some(binding) = journal.binding(operation.note_id, remote)? else { return Ok(false) };
    if binding.object_id != remote.object_id
        || binding.note_id != operation.note_id
        || binding.notebook_id != remote.notebook_id
        || binding.version != remote.version
        || binding.html != content.body_digest
    {
        return Ok(false);
    }

    let attachments = &mut operation.change.revision.attachments;
    let aliases = &binding.local_attachment_aliases;
    if missing_confirmed_alias(previous, attachments, aliases) {
        return Ok(false);
    }

    attachments.retain(|asset| {
        !aliases.iter().any(|alias| {
            content.attachments.iter().any(|remote| matches_alias(alias, asset, remote))
        })
    });
    Ok(true)
}

fn missing_confirmed_alias(
    previous: &Operation,
    successor: &[AttachmentIntent],
    aliases: &[LocalAttachmentAlias],
) -> bool {
    previous.change.revision.attachments.iter().enumerate().any(|(index, prior)| {
        let Some(remote) = previous.confirmed_atomic_upload(index) else { return false };
        prior.local_path.is_some()
            && successor.iter().any(|asset| {
                asset.local_path == prior.local_path
                    && asset.digest == prior.digest
                    && compatible_reference(asset, remote)
            })
            && !aliases.iter().any(|alias| matches_alias(alias, prior, remote))
    })
}

fn matches_alias(
    alias: &LocalAttachmentAlias,
    asset: &AttachmentIntent,
    remote: &UploadedAttachment,
) -> bool {
    asset.local_path.as_ref() == Some(&alias.local_path)
        && alias.digest == asset.digest
        && alias.digest == remote.digest
        && alias.remote_reference == remote.reference
        && alias.remote_file_id == remote.file_id
        && compatible_reference(asset, remote)
}

fn compatible_reference(asset: &AttachmentIntent, remote: &UploadedAttachment) -> bool {
    asset.markdown_targets.is_empty() || !remote.reference.is_empty()
}
