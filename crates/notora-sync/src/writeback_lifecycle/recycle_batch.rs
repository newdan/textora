use std::collections::HashSet;
use std::io;
use std::path::PathBuf;

use notora_core::{Catalog, NoteId, WorkspaceDescriptor};

use super::{
    Baseline, ConfirmationError, Decision, DeferredReason, Error, LifecyclePolicy,
    LifecycleRequest, Operation, Outbox, RecycleIntent, RemoteEvidence, RemoteRevision, Source,
    Store, lifecycle_queue_error, plan_current, recycle_queue_entry, saved_digest,
};

#[derive(Clone, Copy)]
pub struct RecycleSelection<'a> {
    pub baseline: &'a Baseline,
    pub remote: RemoteEvidence<'a>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecycleBatchReview {
    workspace: WorkspaceDescriptor,
    source: Source,
    entries: Vec<RecycleReviewEntry>,
}

impl RecycleBatchReview {
    pub fn entries(&self) -> &[RecycleReviewEntry] {
        &self.entries
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecycleReviewEntry {
    pub note_id: NoteId,
    pub title: String,
    pub remote: RemoteRevision,
    pub local_path: PathBuf,
    pub state: RecycleReviewState,
    approval: Option<RecycleApproval>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecycleReviewState {
    Ready,
    NotRecycled,
    Blocked(DeferredReason),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RecycleApproval {
    intent: RecycleIntent,
    markdown_digest: String,
}

/// List the entire chosen batch, including any object that cannot be recycled.
pub fn preview_recycle_batch(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    policy: &LifecyclePolicy,
    selection: &[RecycleSelection<'_>],
) -> Result<RecycleBatchReview, ConfirmationError> {
    let distinct: HashSet<_> = selection.iter().map(|item| item.baseline.note_id).collect();
    if distinct.is_empty() || distinct.len() != selection.len() {
        return Err(ConfirmationError::InvalidRecycleSelection);
    }
    let entries = selection
        .iter()
        .map(|item| {
            review_entry(&LifecycleRequest {
                store,
                catalog,
                source,
                policy,
                baseline: item.baseline,
                remote: item.remote,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(RecycleBatchReview {
        workspace: store.workspace().descriptor(),
        source: source.clone(),
        entries,
    })
}

/// Recheck the whole preview against fresh evidence before committing one queue transaction.
pub fn confirm_recycle_batch(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    policy: &LifecyclePolicy,
    selection: &[RecycleSelection<'_>],
    reviewed: &RecycleBatchReview,
) -> Result<Vec<Operation>, ConfirmationError> {
    if reviewed.workspace != store.workspace().descriptor() || &reviewed.source != source {
        return Err(ConfirmationError::StaleReview);
    }
    if reviewed.entries.iter().any(|entry| entry.approval.is_none()) {
        return Err(ConfirmationError::NoAction);
    }
    let _lease = store.acquire_writer().map_err(Error::from)?;
    if &preview_recycle_batch(store, catalog, source, policy, selection)? != reviewed {
        return Err(ConfirmationError::StaleReview);
    }
    let queued = selection
        .iter()
        .zip(&reviewed.entries)
        .map(|(item, entry)| {
            let approval = entry.approval.as_ref().ok_or(ConfirmationError::NoAction)?;
            store.copy_object(&item.baseline.markdown, &mut io::sink()).map_err(Error::from)?;
            Ok(recycle_queue_entry(item.baseline, &approval.intent, &approval.markdown_digest))
        })
        .collect::<Result<Vec<_>, ConfirmationError>>()?;
    if &preview_recycle_batch(store, catalog, source, policy, selection)? != reviewed {
        return Err(ConfirmationError::StaleReview);
    }
    Outbox::open(store)?.enqueue_recycle_batch(source, queued).map_err(lifecycle_queue_error)
}

fn review_entry(request: &LifecycleRequest<'_>) -> Result<RecycleReviewEntry, ConfirmationError> {
    let baseline = request.baseline;
    let mut entry = RecycleReviewEntry {
        note_id: baseline.note_id,
        title: baseline.title.clone(),
        remote: request.remote_baseline(),
        local_path: baseline.relative_path.clone(),
        state: RecycleReviewState::NotRecycled,
        approval: None,
    };
    if let Some(trash) = request.catalog.trash_entry(baseline.note_id).map_err(Error::from)? {
        entry.local_path = trash.original_relative_path;
    }
    match plan_current(request)? {
        Decision::Recycle(intent) => {
            match saved_digest(request.store, &intent.entry.trash_relative_path) {
                Ok(markdown_digest) => {
                    entry.state = RecycleReviewState::Ready;
                    entry.approval = Some(RecycleApproval { intent, markdown_digest });
                }
                Err(ConfirmationError::LocalRevisionChanged) => {
                    entry.state = RecycleReviewState::Blocked(DeferredReason::UnverifiedTrash);
                }
                Err(error) => return Err(error),
            }
        }
        Decision::Deferred(reason) => entry.state = RecycleReviewState::Blocked(reason),
        Decision::Unchanged | Decision::Move(_) | Decision::Detach(_) => (),
    }
    Ok(entry)
}
