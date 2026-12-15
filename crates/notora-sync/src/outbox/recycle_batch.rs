use std::path::PathBuf;
use std::time::SystemTime;

use notora_core::NoteId;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    Change, ChangeKind, Error, Journal, Mapping, Operation, Outbox, Phase, Source, SourceScope,
    valid_digest,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecycleApproval {
    pub origin: Mapping,
    pub original_relative_path: PathBuf,
    pub trash_relative_path: PathBuf,
    pub recycled_at: SystemTime,
    pub trash_markdown_digest: String,
    pub baseline_digest: String,
}

pub(crate) struct RecycleQueueEntry {
    pub note_id: NoteId,
    pub change: Change,
    pub approval: RecycleApproval,
    pub approval_epoch: Option<Uuid>,
}

impl Outbox<'_> {
    /// Either persist every approved recycle in this selection or leave the queue unchanged.
    pub(crate) fn enqueue_recycle_batch(
        &self,
        source: &Source,
        entries: Vec<RecycleQueueEntry>,
    ) -> Result<Vec<Operation>, Error> {
        let journal = Journal::begin(self.store, source, SourceScope::Active)?;
        let mappings = self.store.mappings(source)?;
        let epoch = self.store.writeback_state(source)?.map(|state| state.approval_epoch);
        let mut operations = Vec::with_capacity(entries.len());
        for entry in entries {
            entry.change.validate()?;
            if entry.change.kind != ChangeKind::Recycle
                || !entry.change.revision.attachments.is_empty()
                || entry.approval.origin.notebook_id != entry.change.notebook_id
                || !entry.approval.origin.contains_note_path(&entry.approval.original_relative_path)
                || !mappings.contains(&entry.approval.origin)
                || !valid_digest(&entry.approval.trash_markdown_digest)
                || !valid_digest(&entry.approval.baseline_digest)
                || entry.approval_epoch != epoch
            {
                return Err(Error::InvalidChange);
            }
            operations.push(record_recycle(&journal, entry)?);
        }
        journal.commit()?;
        Ok(operations)
    }
}

fn record_recycle(journal: &Journal<'_>, entry: RecycleQueueEntry) -> Result<Operation, Error> {
    let pending = journal.pending_for_note(entry.note_id)?;
    match pending.as_slice() {
        [operation] if operation.change == entry.change => {
            if operation.recycle_approval.as_ref() == Some(&entry.approval)
                && operation.reviewed_epoch == entry.approval_epoch
            {
                return Ok(operation.clone());
            }
            if !operation.is_unsent() || !operation.uploaded_attachments.is_empty() {
                return Err(Error::Transition);
            }
            let mut refreshed = operation.clone();
            refreshed.reviewed_epoch = entry.approval_epoch;
            refreshed.recycle_approval = Some(entry.approval);
            journal.update(&refreshed)?;
            Ok(refreshed)
        }
        [] => {
            let operation = Operation {
                id: Uuid::new_v4(),
                note_id: entry.note_id,
                change: entry.change,
                phase: Phase::Queued,
                uploaded_attachments: Vec::new(),
                confirmed_atomic_uploads: Vec::new(),
                create_directory: None,
                edit_path: None,
                move_approval: None,
                recycle_approval: Some(entry.approval),
                reviewed_epoch: entry.approval_epoch,
                modified_seconds: None,
            };
            journal.insert(&operation)?;
            Ok(operation)
        }
        _ => Err(Error::Transition),
    }
}
