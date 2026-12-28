//! Incremental read-only synchronization of a workspace's selected notebooks.

mod adoption;
mod confirmed_write;
pub(crate) mod conflict_copy;
mod detach;
mod local_attachments;
mod publication;
mod records;
mod replace;
mod resolution;
mod session_reader;

pub use adoption::{LegacyAdoption, adopt_legacy, adopt_legacy_manually};
pub use confirmed_write::{
    ConfirmedWrite, ConfirmedWriteError, ConfirmedWriteOutcome, advance_confirmed_write,
};
pub(crate) use confirmed_write::{
    advance_confirmed_write_locked, checked_note_path, create_candidate_path,
};
pub(crate) use conflict_copy::initialize_schema as initialize_conflict_copy_schema;
pub use conflict_copy::{ConflictCopy, ConflictCopyError, preserve_local_conflict_copy};
pub use detach::{DetachError, DetachOutcome, confirm_detach, confirm_detach_with_control};
pub use resolution::{ConflictResolution, ConflictResolutionJob};
pub use session_reader::SessionReader;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use notora_core::{Catalog, NoteId, Workspace};

use crate::conversion::CONVERTER_VERSION;
use crate::outbound_projection::Manifest;
use crate::outbox::{
    ChangeKind, ExpectedReadBack, MoveApproval, Operation, Outbox, Phase, Reconciliation,
    RemoteDisposition, RemoteRevision, SubmissionExpectation, UploadedAttachment,
    matches_named_atomic_readback,
};
use crate::store::{Error as StoreError, Mapping, Source, Store, WriterLease};
use crate::synology::{ArchiveEvidence, AttachmentManifestHint, Notebook, NotebookKind, RetryHint};
pub(crate) use publication::relative_link;
pub use publication::{DetachedNoteAttachments, restore_cached_attachment};
use publication::{Local, apply_intent, capture_conflict, prepare, resources_available};
use records::Intent;
pub use records::{
    AttachmentGuard, Baseline, Conflict, LocalAttachmentAlias, LocalAttachmentSnapshot, Resource,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    Active,
    Encrypted,
    Recycled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    pub object_id: String,
    pub notebook_id: String,
    pub version: String,
    pub title: String,
    pub disposition: Disposition,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    pub file_id: String,
    pub reference: String,
    pub name: String,
    pub size: Option<u64>,
    pub content_type: Option<String>,
    pub sha256: Option<String>,
    pub md5: Option<String>,
}

impl From<crate::synology::Attachment> for Attachment {
    fn from(file: crate::synology::Attachment) -> Self {
        Self {
            file_id: file.file_id,
            reference: file.reference,
            name: file.name,
            size: file.size,
            content_type: file.content_type,
            sha256: file.sha256,
            md5: file.md5,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Detail {
    pub listing: Listing,
    pub html: String,
    pub metadata: serde_json::Value,
    pub attachments: Vec<Attachment>,
}

pub trait Reader {
    fn list(&self) -> io::Result<Vec<Listing>>;
    fn inventory(&self) -> io::Result<Inventory> {
        Ok(Inventory { listings: self.list()?, notebooks: None, attachment_hints: HashMap::new() })
    }
    fn recycled_listing(&self, _object_id: &str) -> io::Result<Option<Listing>> {
        Ok(None)
    }
    fn detail(&self, listing: &Listing) -> io::Result<Detail>;
    fn download(
        &self,
        note: &Detail,
        attachment: &Attachment,
        destination: &mut dyn Write,
    ) -> io::Result<()>;
}

pub struct Inventory {
    pub listings: Vec<Listing>,
    pub notebooks: Option<Vec<Notebook>>,
    pub attachment_hints: HashMap<String, AttachmentManifestHint>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ConflictRemoteState {
    #[default]
    Active,
    Recycled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItemState {
    Applied,
    Unchanged,
    LocalOnly,
    Deferred,
    Conflict,
    MissingRemote,
    NotebookUnavailable,
    LegacyReview,
    LegacyIgnored,
    Skipped(Disposition),
    Failed(String),
}

impl ItemState {
    pub fn requires_attention(&self) -> bool {
        matches!(
            self,
            Self::Failed(_)
                | Self::Conflict
                | Self::Deferred
                | Self::MissingRemote
                | Self::NotebookUnavailable
                | Self::LegacyReview
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub object_id: String,
    pub notebook_id: String,
    pub note_id: Option<NoteId>,
    pub title: String,
    pub state: ItemState,
}

#[derive(Debug, Default, Clone)]
pub struct Report {
    pub items: Vec<Item>,
    pub notebooks: Option<Vec<Notebook>>,
    pub unavailable_mappings: usize,
    pub paused: bool,
    pub retry: Option<RetryHint>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress<'a> {
    Enumerating,
    Transferring { completed: usize, total: usize },
    Note { notebook_id: &'a str, title: &'a str, stage: NoteStage },
    AttachmentPublished { note_id: NoteId },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteStage {
    Reading,
    Attachment { received: u64, size: Option<u64> },
    Applying,
}

#[derive(Debug, Default)]
pub struct PullControl {
    cancelled: AtomicBool,
    protected: RwLock<HashSet<NoteId>>,
}

impl PullControl {
    pub fn pause(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn resume(&self) {
        self.cancelled.store(false, Ordering::Release);
    }

    pub fn protect(&self, notes: impl IntoIterator<Item = NoteId>) {
        *self.protected.write().unwrap_or_else(|error| error.into_inner()) =
            notes.into_iter().collect();
    }

    pub fn is_paused(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Outbox(#[from] crate::outbox::Error),
    #[error(transparent)]
    Legacy(#[from] crate::legacy_import::LegacyError),
    #[error(transparent)]
    Conflict(#[from] crate::conflict::ConflictError),
    #[error(transparent)]
    ConflictCopy(#[from] ConflictCopyError),
    #[error("冲突记录对应的本地笔记已变化，请先刷新冲突")]
    ConflictLocalChanged,
    #[error("冲突对应的远端笔记本已移出同步范围")]
    ConflictOutsideMapping,
    #[error(transparent)]
    Catalog(#[from] notora_core::CatalogError),
    #[error("枚举或下载失败：{0}")]
    Io(#[from] io::Error),
    #[error("{source}")]
    AuthenticationInterrupted {
        #[source]
        source: Box<Error>,
        processed_items: Vec<Item>,
    },
    #[error("远端笔记的范围、版本、正文或附件已变化，请重新核对")]
    RemoteChanged,
    #[error("原件下载期间远端笔记已变化，请重新核对")]
    AttachmentRevisionChanged,
    #[error("同一远端对象出现在多个列表项中")]
    DuplicateListing,
    #[error("另一程序同时保存了此笔记，冲突版本已保留")]
    ConcurrentReplacement { local_path: std::path::PathBuf },
    #[error("本地附件在同步期间发生变化")]
    ConcurrentAttachmentEdit { local_path: std::path::PathBuf },
    #[error("附件不属于当前连接的已确认同步记录")]
    AttachmentOutsideSource,
    #[error("本地同步库没有完整的附件原件")]
    CachedAttachmentUnavailable,
    #[error("找不到可用的笔记文件名")]
    NoFileName,
}

impl Error {
    fn with_partial_pull(self, items: &mut Vec<Item>) -> Self {
        if items.is_empty() || !auth_required(&self) {
            return self;
        }
        Self::AuthenticationInterrupted {
            source: Box::new(self),
            processed_items: std::mem::take(items),
        }
    }

    fn item_failure_message(&self) -> String {
        let full = match self {
            Self::Io(error) | Self::Store(StoreError::Io(error)) => local_storage_full(error),
            Self::Store(StoreError::Database(error))
            | Self::Catalog(notora_core::CatalogError::Sql { source: error, .. }) => {
                sqlite_storage_full(error)
            }
            _ => false,
        };
        if full { "本地存储空间不足".to_owned() } else { self.to_string() }
    }

    pub(crate) fn synology_error(&self) -> Option<&crate::synology::Error> {
        let Self::Io(error) = self else { return None };
        error.get_ref()?.downcast_ref()
    }
}

fn local_storage_full(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::StorageFull {
        return true;
    }
    let source = error.get_ref().map(|source| source as &(dyn std::error::Error + 'static));
    std::iter::successors(source, |source| source.source()).any(|cause| {
        cause.downcast_ref::<rusqlite::Error>().is_some_and(sqlite_storage_full)
            || cause
                .downcast_ref::<crate::synology::Error>()
                .is_some_and(|error| error.kind() == crate::synology::ErrorKind::StorageFull)
    })
}

fn sqlite_storage_full(error: &rusqlite::Error) -> bool {
    error.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull)
}

#[cfg(test)]
#[test]
fn full_catalog_errors_are_reported_after_wrapping_in_an_io_error() {
    let source = notora_core::CatalogError::Sql {
        operation: "publication",
        source: rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL),
            None,
        ),
    };
    let error = Error::Io(io::Error::other(source));
    assert_eq!(error.item_failure_message(), "本地存储空间不足");
}

pub fn pull(
    workspace: &Workspace,
    catalog: &Catalog,
    store: &Store,
    source: &Source,
    reader: &impl Reader,
    control: &PullControl,
    progress: impl FnMut(Progress<'_>),
) -> Result<Report, Error> {
    PullJob { workspace, catalog, store, source, reader, control }.run(progress)
}

pub struct PullJob<'a, R> {
    pub workspace: &'a Workspace,
    pub catalog: &'a Catalog,
    pub store: &'a Store,
    pub source: &'a Source,
    pub reader: &'a R,
    pub control: &'a PullControl,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PullScope {
    Full,
    Notes(HashSet<String>),
}

impl PullScope {
    pub fn is_full(&self) -> bool {
        matches!(self, Self::Full)
    }

    pub fn includes(&self, object_id: &str) -> bool {
        match self {
            Self::Full => true,
            Self::Notes(selected) => selected.contains(object_id),
        }
    }
}

impl<R: Reader> PullJob<'_, R> {
    pub fn run(&self, progress: impl FnMut(Progress<'_>)) -> Result<Report, Error> {
        self.execute(&PullScope::Full, false, progress)
    }

    pub fn retry(
        &self,
        object_id: &str,
        progress: impl FnMut(Progress<'_>),
    ) -> Result<Report, Error> {
        self.execute(&PullScope::Notes(HashSet::from([object_id.to_owned()])), false, progress)
    }

    pub fn run_reviewed(
        &self,
        scope: &PullScope,
        progress: impl FnMut(Progress<'_>),
    ) -> Result<Report, Error> {
        self.execute(scope, true, progress)
    }

    pub fn run_reviewed_locked(
        &self,
        scope: &PullScope,
        lease: &WriterLease,
        progress: impl FnMut(Progress<'_>),
    ) -> Result<Report, Error> {
        self.execute_locked(scope, true, lease, progress)
    }

    fn execute(
        &self,
        scope: &PullScope,
        require_review: bool,
        progress: impl FnMut(Progress<'_>),
    ) -> Result<Report, Error> {
        let lease = self.store.acquire_writer()?;
        self.execute_locked(scope, require_review, &lease, progress)
    }

    fn execute_locked(
        &self,
        scope: &PullScope,
        require_review: bool,
        lease: &WriterLease,
        progress: impl FnMut(Progress<'_>),
    ) -> Result<Report, Error> {
        let Self { workspace, catalog, store, source, reader, control } = *self;
        if workspace.descriptor() != store.workspace().descriptor() {
            return Err(StoreError::ForeignStore.into());
        }
        store.require_writer_lease(lease)?;
        store.require_active(source)?;
        if require_review && !store.mappings_reviewed(source)? {
            return Err(StoreError::StaleMapping.into());
        }
        let mappings = store
            .mappings(source)?
            .into_iter()
            .map(|mapping| (mapping.notebook_id.clone(), mapping))
            .collect::<HashMap<_, _>>();
        let mut baselines = store
            .baselines(source)?
            .into_iter()
            .map(|base| (base.object_id.clone(), base))
            .collect::<HashMap<_, _>>();
        let operations = pull_queue_operations(store, source)?;
        let stale_edit_versions: HashSet<_> = operations
            .iter()
            .filter(|operation| {
                operation.phase == Phase::BaseChanged
                    && matches!(operation.change.kind, ChangeKind::Edit | ChangeKind::Rename)
            })
            .filter_map(|operation| operation.change.base.as_ref())
            .map(|base| (base.object_id.as_str(), base.version.as_str()))
            .collect();
        let pending_edits = pending_bound_edits(&operations, &baselines);
        let initial_pending_moves = pending_moves(&operations, &baselines, &mappings);
        let confirmed_creates = confirmed_multipart_creates(&operations, &baselines);
        let detached = store.detached_ids(source)?;
        let progress = RefCell::new(progress);
        let emit = |update: Progress<'_>| (progress.borrow_mut())(update);
        let legacy = crate::legacy_import::LegacyIndex::open(workspace, source)?;
        let mut conflicts = store
            .conflicts(source)?
            .into_iter()
            .map(|conflict| (conflict.remote.object_id.clone(), conflict))
            .collect::<HashMap<_, _>>();
        emit(Progress::Enumerating);
        let inventory = reader.inventory()?;
        let context = PullContext {
            workspace,
            catalog,
            store,
            source,
            reader,
            control,
            emit: &emit,
            attachment_hints: Some(&inventory.attachment_hints),
        };
        let unavailable_notebooks = unavailable_mappings(&mappings, inventory.notebooks.as_deref());
        let mut seen = HashSet::new();
        let mut matched = Vec::new();
        for listing in inventory.listings {
            if !seen.insert(listing.object_id.clone()) {
                return Err(Error::DuplicateListing);
            }
            let mapping_notebook = if listing.disposition == Disposition::Recycled {
                baselines
                    .get(&listing.object_id)
                    .map_or(listing.notebook_id.as_str(), |baseline| baseline.notebook_id.as_str())
            } else {
                listing.notebook_id.as_str()
            };
            if !detached.contains(&listing.object_id)
                && scope.includes(&listing.object_id)
                && let Some(mapping) = mappings.get(mapping_notebook)
            {
                matched.push((listing, mapping));
            }
        }
        let checkpoints = recover_confirmed_checkpoints(
            &context,
            lease,
            &matched,
            &pending_edits,
            &initial_pending_moves,
            &confirmed_creates,
            &conflicts,
        );
        if !checkpoints.restored.is_empty() {
            baselines = store
                .baselines(source)?
                .into_iter()
                .map(|base| (base.object_id.clone(), base))
                .collect();
        }
        if checkpoints.refresh_conflicts {
            conflicts = store
                .conflicts(source)?
                .into_iter()
                .map(|conflict| (conflict.remote.object_id.clone(), conflict))
                .collect();
        }
        let pending_creates = pending_create_receipts(&operations, &baselines);
        let pending_moves = if checkpoints.restored.is_empty() {
            initial_pending_moves
        } else {
            pending_moves(&operations, &baselines, &mappings)
        };
        let mut report = Report {
            notebooks: inventory.notebooks,
            unavailable_mappings: unavailable_notebooks.len(),
            ..Report::default()
        };
        let total = matched.len();
        emit(Progress::Transferring { completed: 0, total });
        for (listing, mapping) in matched {
            if control.is_paused() {
                report.paused = true;
                return Ok(report);
            }
            let base = baselines.get(&listing.object_id);
            let existing_conflict = conflicts.get(&listing.object_id);
            // The write preflight can detect new content under an unchanged version.
            let force_detail = !scope.is_full()
                || (existing_conflict.is_none()
                    && stale_edit_versions
                        .contains(&(listing.object_id.as_str(), listing.version.as_str())));
            let pending_edit = pending_edits.get(listing.object_id.as_str()).filter(|edit| {
                !checkpoints.restored.contains(&listing.object_id)
                    && (has_atomic_edit_attachments(edit.operation)
                        || matches!(edit.content, PendingEditContent::Exact(_)))
            });
            let pending_move = pending_moves.get(listing.object_id.as_str());
            let deferred = if let Some(failure) = checkpoints.failures.get(&listing.object_id) {
                Some(ItemOutcome::new(
                    base.map(|base| base.note_id),
                    ItemState::Failed(failure.clone()),
                ))
            } else if let Some(movement) =
                pending_move.filter(|movement| movement.waits_for_original_mappings(&listing))
            {
                Some(ItemOutcome::new(
                    Some(movement.pending.operation.note_id),
                    ItemState::Deferred,
                ))
            } else if existing_conflict.is_some() {
                None
            } else if checkpoints.deferred.contains(&listing.object_id) {
                Some(ItemOutcome::new(base.map(|base| base.note_id), ItemState::Deferred))
            } else if let Some((base, moving)) = base.zip(pending_move) {
                pending_item(
                    control,
                    base.note_id,
                    moving.pending.defers(
                        &context,
                        base,
                        &listing,
                        force_detail || !context.attachment_hint_matches(base),
                    ),
                )
                .map_err(|error| error.with_partial_pull(&mut report.items))?
            } else if let Some((base, edit)) = base.zip(pending_edit) {
                pending_item(control, base.note_id, edit.defers(&context, base, &listing, mapping))
                    .map_err(|error| error.with_partial_pull(&mut report.items))?
            } else {
                pending_creates
                    .get(&listing.object_id)
                    .map(|note_id| ItemOutcome::new(*note_id, ItemState::Deferred))
            };
            let outcome = if let Some(outcome) = deferred {
                outcome
            } else {
                let item_source = if base.is_none() && legacy.has_revision(&listing) {
                    PullItemSource::LegacyCandidate
                } else if pending_edit
                    .is_some_and(|edit| has_atomic_edit_attachments(edit.operation))
                {
                    PullItemSource::AwaitingAttachmentConfirmation
                } else if pending_move.is_some() {
                    PullItemSource::AwaitingMoveConfirmation
                } else {
                    PullItemSource::Regular
                };
                context
                    .process(&listing, mapping, base, existing_conflict, item_source, force_detail)
                    .map_err(|error| error.with_partial_pull(&mut report.items))?
            };
            report.items.push(Item {
                object_id: listing.object_id,
                notebook_id: mapping.notebook_id.clone(),
                note_id: outcome.note_id,
                title: listing.title,
                state: outcome.state,
            });
            emit(Progress::Transferring { completed: report.items.len(), total });
            if let Some(retry) = outcome.retry {
                report.retry = Some(retry);
                report.paused = control.is_paused();
                return Ok(report);
            }
        }
        for base in baselines.values().filter(|base| {
            scope.includes(&base.object_id)
                && !seen.contains(&base.object_id)
                && !detached.contains(&base.object_id)
        }) {
            let Some(mapping) = mappings.get(&base.notebook_id) else { continue };
            if control.is_paused() {
                break;
            }
            let outcome = if unavailable_notebooks.contains(base.notebook_id.as_str()) {
                ItemOutcome::new(Some(base.note_id), ItemState::NotebookUnavailable)
            } else {
                context
                    .process_missing(base, mapping, conflicts.get(&base.object_id))
                    .map_err(|error| error.with_partial_pull(&mut report.items))?
            };
            report.items.push(Item {
                object_id: base.object_id.clone(),
                notebook_id: base.notebook_id.clone(),
                note_id: Some(base.note_id),
                title: base.title.clone(),
                state: outcome.state,
            });
            if let Some(retry) = outcome.retry {
                report.retry = Some(retry);
                break;
            }
        }
        report.paused = control.is_paused();
        if require_review
            && scope.is_full()
            && !mappings.is_empty()
            && report.unavailable_mappings == 0
            && !report.paused
            && report.retry.is_none()
            && !report.items.iter().any(|item| item.state.requires_attention())
        {
            store.record_success(lease, source, SystemTime::now())?;
        }
        Ok(report)
    }
}

fn unavailable_mappings<'a>(
    mappings: &'a HashMap<String, Mapping>,
    notebooks: Option<&[Notebook]>,
) -> HashSet<&'a str> {
    let Some(notebooks) = notebooks else { return HashSet::new() };
    let visible = notebooks
        .iter()
        .filter(|book| book.kind == NotebookKind::Standard)
        .map(|book| book.object_id.as_str())
        .collect::<HashSet<_>>();
    mappings.keys().map(String::as_str).filter(|id| !visible.contains(id)).collect()
}

fn pull_queue_operations(store: &Store, source: &Source) -> Result<Vec<Operation>, Error> {
    // A workspace that has never queued writes need not initialize an outbox to pull.
    if Outbox::is_initialized(store)? {
        Ok(Outbox::open(store)?.operations(source)?)
    } else {
        Ok(Vec::new())
    }
}

fn pending_create_receipts(
    operations: &[Operation],
    baselines: &HashMap<String, Baseline>,
) -> HashMap<String, Option<NoteId>> {
    let mut pending = HashMap::new();
    for operation in operations {
        let Some(remote) = operation.create_receipt() else { continue };
        if baselines.contains_key(&remote.object_id) {
            continue;
        }
        pending
            .entry(remote.object_id.clone())
            .and_modify(|note_id| {
                // Conflicting receipts still block import, but identify no unique local note.
                if *note_id != Some(operation.note_id) {
                    *note_id = None;
                }
            })
            .or_insert(Some(operation.note_id));
    }
    pending
}

fn confirmed_multipart_creates<'a>(
    operations: &'a [Operation],
    baselines: &HashMap<String, Baseline>,
) -> HashMap<&'a str, &'a Operation> {
    let owners = pending_create_receipts(operations, baselines);
    operations
        .iter()
        .filter_map(|operation| {
            let Phase::Confirmed { remote, .. } = &operation.phase else { return None };
            (operation.change.kind == ChangeKind::Create
                && !operation.change.revision.attachments.is_empty()
                && owners.get(&remote.object_id) == Some(&Some(operation.note_id)))
            .then_some((remote.object_id.as_str(), operation))
        })
        .collect()
}

pub(crate) struct PendingMove<'a> {
    operation: &'a Operation,
    origin: &'a RemoteRevision,
    target: Option<&'a RemoteRevision>,
    expected: &'a ExpectedReadBack,
    approval: &'a MoveApproval,
}

struct PullMove<'a> {
    pending: PendingMove<'a>,
    approved_mappings_current: bool,
}

impl PullMove<'_> {
    fn waits_for_original_mappings(&self, listing: &Listing) -> bool {
        !self.approved_mappings_current
            && listing.disposition == Disposition::Active
            && (listing.notebook_id == self.pending.approval.origin.notebook_id
                || listing.notebook_id == self.pending.approval.destination.notebook_id)
    }
}

fn pending_moves<'a>(
    operations: &'a [Operation],
    baselines: &HashMap<String, Baseline>,
    mappings: &HashMap<String, Mapping>,
) -> HashMap<&'a str, PullMove<'a>> {
    operations
        .iter()
        .filter_map(|operation| {
            let origin = operation.change.base.as_ref()?;
            let binding = baselines.get(&origin.object_id)?;
            let pending = PendingMove::for_binding(operation, binding)?;
            let approved_mappings_current =
                [&pending.approval.origin, &pending.approval.destination]
                    .into_iter()
                    .all(|approved| mappings.get(&approved.notebook_id) == Some(approved));
            Some((origin.object_id.as_str(), PullMove { pending, approved_mappings_current }))
        })
        .collect()
}

impl<'a> PendingMove<'a> {
    pub(crate) fn for_binding(operation: &'a Operation, binding: &Baseline) -> Option<Self> {
        if operation.change.kind != ChangeKind::Move {
            return None;
        }
        let origin = operation.change.base.as_ref()?;
        let approval = operation.move_approval.as_ref()?;
        if binding.note_id != operation.note_id
            || binding.object_id != origin.object_id
            || binding.notebook_id != origin.notebook_id
            || binding.version != origin.version
            || approval.origin.notebook_id != origin.notebook_id
            || approval.destination.notebook_id != operation.change.notebook_id
            || !approval.origin.contains_note_path(&binding.relative_path)
        {
            return None;
        }
        let (expected, target) = match &operation.phase {
            Phase::Submitting { expected: SubmissionExpectation::Exact(expected) } => {
                (expected, None)
            }
            Phase::AwaitingReadBack {
                expected: SubmissionExpectation::Exact(expected),
                response,
            } => (expected, Some(response)),
            Phase::NeedsReconciliation {
                pending:
                    Reconciliation::Submission {
                        expected: SubmissionExpectation::Exact(expected),
                        response,
                    },
                ..
            } => (expected, response.as_ref()),
            Phase::Confirmed { remote, content } => (content, Some(remote)),
            _ => return None,
        };
        if expected.body_digest != binding.html
            || publication::note_title(&expected.title) != binding.title
            || expected.notebook_id != operation.change.notebook_id
            || expected.notebook_id == origin.notebook_id
            || expected.disposition != RemoteDisposition::Active
            || target.is_some_and(|target| {
                target.object_id != origin.object_id || target.notebook_id != expected.notebook_id
            })
        {
            return None;
        }
        Some(Self { operation, origin, target, expected, approval })
    }

    fn defers(
        &self,
        context: &PullContext<'_, impl Reader>,
        base: &Baseline,
        listing: &Listing,
        force_detail: bool,
    ) -> Result<bool, Error> {
        if listing.disposition != Disposition::Active || listing.title != self.expected.title {
            return Ok(false);
        }
        let origin = listing.notebook_id == self.origin.notebook_id
            && listing.version == self.origin.version;
        if origin && !force_detail {
            return Ok(true);
        }
        let destination = listing.notebook_id == self.expected.notebook_id
            && self.target.is_none_or(|target| target.version == listing.version);
        if !origin && !destination {
            return Ok(false);
        }

        let detail = context.read_detail(listing)?;
        verify_listing(listing, &detail.listing)?;
        if blake3::hash(detail.html.as_bytes()).to_hex().as_str() != self.expected.body_digest {
            return Ok(false);
        }
        Ok(pending_attachment_manifest(context, base, &detail)? == self.expected.attachments)
    }
}

struct PendingBoundEdit<'a> {
    operation: &'a Operation,
    origin: &'a RemoteRevision,
    receipt: Option<&'a RemoteRevision>,
    content: PendingEditContent<'a>,
}

enum PendingEditContent<'a> {
    Atomic(&'a ExpectedReadBack),
    Exact(&'a ExpectedReadBack),
    Confirmed(&'a ExpectedReadBack),
}

#[derive(Default)]
struct CheckpointRecovery {
    restored: HashSet<String>,
    deferred: HashSet<String>,
    failures: HashMap<String, String>,
    refresh_conflicts: bool,
}

enum ConfirmedCheckpoint {
    Restored,
    Deferred,
    RefreshConflicts,
    Unavailable,
}

fn recover_confirmed_checkpoints<R: Reader>(
    context: &PullContext<'_, R>,
    lease: &WriterLease,
    matched: &[(Listing, &Mapping)],
    edits: &HashMap<&str, PendingBoundEdit<'_>>,
    moves: &HashMap<&str, PullMove<'_>>,
    creates: &HashMap<&str, &Operation>,
    conflicts: &HashMap<String, Conflict>,
) -> CheckpointRecovery {
    let mut recovery = CheckpointRecovery::default();
    for (listing, mapping) in matched {
        if context.control.is_paused() {
            break;
        }
        if conflicts.contains_key(&listing.object_id) {
            continue;
        }
        let object_id = listing.object_id.as_str();
        let confirmed = |operation: &&Operation| matches!(operation.phase, Phase::Confirmed { .. });
        let operation = moves
            .get(object_id)
            .filter(|movement| movement.approved_mappings_current)
            .map(|movement| movement.pending.operation)
            .filter(confirmed)
            .or_else(|| edits.get(object_id).map(|pending| pending.operation).filter(confirmed))
            .or_else(|| {
                creates
                    .get(object_id)
                    .copied()
                    .filter(|operation| operation.matches_create_mapping(mapping))
            });
        let Some(operation) = operation else { continue };
        match recover_confirmed_checkpoint(context, lease, operation) {
            Ok(ConfirmedCheckpoint::Restored) => {
                recovery.restored.insert(listing.object_id.clone());
            }
            Ok(ConfirmedCheckpoint::Deferred) => {
                recovery.deferred.insert(listing.object_id.clone());
            }
            Ok(ConfirmedCheckpoint::RefreshConflicts) => recovery.refresh_conflicts = true,
            Ok(ConfirmedCheckpoint::Unavailable) => {}
            Err(error) => {
                recovery.failures.insert(listing.object_id.clone(), error);
            }
        }
    }
    recovery
}

fn recover_confirmed_checkpoint(
    context: &PullContext<'_, impl Reader>,
    lease: &WriterLease,
    operation: &Operation,
) -> Result<ConfirmedCheckpoint, String> {
    let snapshot =
        crate::write_dispatch::load_verified_snapshot(context.store, context.source, operation);
    let Some(detail) = snapshot.map_err(|error| error.to_string())? else {
        return Ok(ConfirmedCheckpoint::Unavailable);
    };
    let request = ConfirmedWrite {
        workspace: context.workspace,
        catalog: context.catalog,
        store: context.store,
        source: context.source,
        operation_id: operation.id,
        reader: context.reader,
        detail: &detail,
    };
    match advance_confirmed_write_locked(&request, lease, true, context.control) {
        Ok(_) => Ok(ConfirmedCheckpoint::Restored),
        Err(ConfirmedWriteError::EditorProtected) => Ok(ConfirmedCheckpoint::Deferred),
        Err(ConfirmedWriteError::PendingPull) if operation.change.kind == ChangeKind::Move => {
            // A competing local save can cause publishing the confirmed move to record a conflict.
            Ok(ConfirmedCheckpoint::RefreshConflicts)
        }
        Err(ConfirmedWriteError::PendingPull | ConfirmedWriteError::BindingChanged) => {
            Ok(ConfirmedCheckpoint::Unavailable)
        }
        Err(error) => Err(error.to_string()),
    }
}

fn pending_bound_edits<'a>(
    operations: &'a [Operation],
    baselines: &HashMap<String, Baseline>,
) -> HashMap<&'a str, PendingBoundEdit<'a>> {
    operations
        .iter()
        .filter_map(|operation| {
            if !matches!(operation.change.kind, ChangeKind::Edit | ChangeKind::Rename) {
                return None;
            }
            let origin = operation.change.base.as_ref()?;
            let binding = baselines.get(&origin.object_id)?;
            if binding.note_id != operation.note_id
                || binding.notebook_id != origin.notebook_id
                || binding.version != origin.version
                || operation.change.notebook_id != origin.notebook_id
            {
                return None;
            }
            let atomic = has_atomic_edit_attachments(operation);
            let (content, receipt) = match &operation.phase {
                Phase::Submitting {
                    expected: SubmissionExpectation::WithAttachments { retained, .. },
                } if atomic => (PendingEditContent::Atomic(retained), None),
                Phase::AwaitingReadBack {
                    expected: SubmissionExpectation::WithAttachments { retained, .. },
                    response,
                } if atomic => (PendingEditContent::Atomic(retained), Some(response)),
                Phase::NeedsReconciliation {
                    pending:
                        Reconciliation::Submission {
                            expected: SubmissionExpectation::WithAttachments { retained, .. },
                            response,
                        },
                    ..
                } if atomic => (PendingEditContent::Atomic(retained), response.as_ref()),
                Phase::Submitting { expected: SubmissionExpectation::Exact(expected) } => {
                    (PendingEditContent::Exact(expected), None)
                }
                Phase::AwaitingReadBack {
                    expected: SubmissionExpectation::Exact(expected),
                    response,
                } => (PendingEditContent::Exact(expected), Some(response)),
                Phase::NeedsReconciliation {
                    pending:
                        Reconciliation::Submission {
                            expected: SubmissionExpectation::Exact(expected),
                            response,
                        },
                    ..
                } => (PendingEditContent::Exact(expected), response.as_ref()),
                Phase::Confirmed { remote, content } => {
                    (PendingEditContent::Confirmed(content), Some(remote))
                }
                _ => return None,
            };
            if receipt.is_some_and(|receipt| {
                receipt.object_id != origin.object_id || receipt.notebook_id != origin.notebook_id
            }) {
                return None;
            }
            Some((
                origin.object_id.as_str(),
                PendingBoundEdit { operation, origin, receipt, content },
            ))
        })
        .collect()
}

fn has_atomic_edit_attachments(operation: &Operation) -> bool {
    operation.change.kind == ChangeKind::Edit
        && !operation.change.revision.attachments.is_empty()
        && operation.uploaded_attachments.is_empty()
}

impl PendingBoundEdit<'_> {
    fn defers(
        &self,
        context: &PullContext<'_, impl Reader>,
        base: &Baseline,
        listing: &Listing,
        mapping: &Mapping,
    ) -> Result<bool, Error> {
        let expected = match self.content {
            PendingEditContent::Atomic(expected)
            | PendingEditContent::Exact(expected)
            | PendingEditContent::Confirmed(expected) => expected,
        };
        let matches_revision = self.receipt.map_or_else(
            || listing.version != self.origin.version,
            |receipt| listing.version == receipt.version,
        );
        if listing.disposition != Disposition::Active
            || listing.notebook_id != expected.notebook_id
            || listing.notebook_id != self.origin.notebook_id
            || listing.title != expected.title
            || !matches_revision
        {
            return Ok(false);
        }
        if matches!(self.content, PendingEditContent::Exact(_))
            && self.operation.expected_path_tags(context.store, base, mapping)?.is_none()
        {
            return Ok(false);
        }
        let detail = context.read_detail(listing)?;
        verify_listing(listing, &detail.listing)?;
        let body_digest = blake3::hash(detail.html.as_bytes()).to_hex().to_string();
        if body_digest != expected.body_digest {
            return Ok(false);
        }
        let mut observed = ExpectedReadBack {
            notebook_id: listing.notebook_id.clone(),
            title: listing.title.clone(),
            body_digest,
            attachments: pending_attachment_manifest(context, base, &detail)?,
            disposition: RemoteDisposition::Active,
        };
        Ok(match self.content {
            PendingEditContent::Atomic(expected) => {
                observed.attachments = atomic_attachment_rows(&detail, observed.attachments)?;
                let names = crate::synology::read_attachment_names(&detail.metadata)
                    .map_err(io::Error::other)?;
                matches_named_atomic_readback(self.operation, expected, &observed, &names)
            }
            PendingEditContent::Exact(expected) | PendingEditContent::Confirmed(expected) => {
                expected == &observed
            }
        })
    }
}

fn atomic_attachment_rows(
    detail: &Detail,
    manifest: Vec<UploadedAttachment>,
) -> Result<Vec<UploadedAttachment>, Error> {
    if detail.attachments.len() == manifest.len() {
        return Ok(manifest);
    }
    // The projected manifest deduplicates rows. Read-back must detect duplicate new IDs.
    let by_identity = manifest
        .iter()
        .map(|entry| ((entry.file_id.as_str(), entry.reference.as_str()), entry))
        .collect::<HashMap<_, _>>();
    detail
        .attachments
        .iter()
        .map(|entry| {
            by_identity
                .get(&(entry.file_id.as_str(), entry.reference.as_str()))
                .copied()
                .cloned()
                .ok_or(Error::RemoteChanged)
        })
        .collect()
}

fn pending_attachment_manifest(
    context: &PullContext<'_, impl Reader>,
    base: &Baseline,
    detail: &Detail,
) -> Result<Vec<UploadedAttachment>, Error> {
    let snapshot =
        publication::prepare_at(context, detail, base.note_id, base.relative_path.clone())?;
    let observed = Manifest::load(&detail.metadata, &snapshot).map_err(|_| Error::RemoteChanged)?;
    Ok(observed.retained)
}

struct ItemOutcome {
    note_id: Option<NoteId>,
    state: ItemState,
    retry: Option<RetryHint>,
}

impl ItemOutcome {
    fn new(note_id: Option<NoteId>, state: ItemState) -> Self {
        Self { note_id, state, retry: None }
    }

    fn failure(note_id: Option<NoteId>, error: &Error) -> Self {
        Self {
            note_id,
            state: ItemState::Failed(error.item_failure_message()),
            retry: error.synology_error().and_then(crate::synology::Error::retry_hint),
        }
    }
}

fn pending_item(
    control: &PullControl,
    note_id: NoteId,
    matching: Result<bool, Error>,
) -> Result<Option<ItemOutcome>, Error> {
    let state = match matching {
        Ok(false) => return Ok(None),
        Ok(true) => ItemState::Deferred,
        Err(error) if auth_required(&error) => return Err(error),
        Err(_) if control.is_paused() => ItemState::Deferred,
        Err(error) => return Ok(Some(ItemOutcome::failure(Some(note_id), &error))),
    };
    Ok(Some(ItemOutcome::new(Some(note_id), state)))
}

/// Finish only already-published intents, before the workspace scanner can assign another ID.
pub fn recover_published(workspace: &Workspace, catalog: &Catalog) -> Result<usize, Error> {
    if !Store::exists(workspace) {
        return Ok(0);
    }
    let store = Store::open(workspace)?;
    let _lease = match store.acquire_writer() {
        Ok(lease) => lease,
        Err(StoreError::WriterBusy) => return Ok(0),
        Err(error) => return Err(error.into()),
    };
    let mut completed = conflict_copy::recover_published_copies(&store, catalog)?;
    completed += detach::recover_detach_link_repairs(&store, catalog)?;
    let control = PullControl::default();
    for (source, intent) in store.pending_intents()? {
        if !publication::publication_started(workspace, catalog, &intent)? {
            continue;
        }
        match apply_intent(workspace, catalog, &store, &source, &control, &intent, &|_| {}) {
            Ok(ItemState::Applied) => completed += 1,
            Err(error) if conflict_path(&error, &intent.target).is_some() => {
                let base = store
                    .baselines(&source)?
                    .into_iter()
                    .find(|base| base.object_id == intent.target.object_id);
                let path =
                    conflict_path(&error, &intent.target).expect("matching error provides a path");
                let local = Local::read_after_conflict(
                    workspace,
                    catalog,
                    &intent,
                    path,
                    base.as_ref(),
                    &error,
                )?;
                capture_conflict(
                    &store,
                    &source,
                    base.as_ref(),
                    &local,
                    intent.target,
                    ConflictRemoteState::Active,
                )?;
            }
            Err(error) => return Err(error),
            Ok(_) => {}
        }
    }
    Ok(completed)
}

struct PullContext<'a, R> {
    workspace: &'a Workspace,
    catalog: &'a Catalog,
    store: &'a Store,
    source: &'a Source,
    reader: &'a R,
    control: &'a PullControl,
    emit: &'a dyn Fn(Progress<'_>),
    attachment_hints: Option<&'a HashMap<String, AttachmentManifestHint>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PullItemSource {
    Regular,
    LegacyCandidate,
    AwaitingAttachmentConfirmation,
    AwaitingMoveConfirmation,
}

impl<R: Reader> PullContext<'_, R> {
    fn attachment_published(&self, note_id: NoteId) {
        (self.emit)(Progress::AttachmentPublished { note_id });
    }

    fn attachment_hint_matches(&self, baseline: &Baseline) -> bool {
        let Some(hint) = self.attachment_hints.and_then(|hints| hints.get(&baseline.object_id))
        else {
            return true;
        };
        self.store
            .object(&baseline.metadata)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .is_some_and(|metadata| {
                hint.matches_confirmed(&metadata, |index, evidence| {
                    self.verify_archived_attachment(&baseline.resources, index, evidence)
                })
            })
    }

    fn verify_archived_attachment(
        &self,
        resources: &[Resource],
        index: usize,
        evidence: ArchiveEvidence<'_>,
    ) -> bool {
        // The publication archives the first occurrence of each remote file ID.
        resources.get(index).is_some_and(|resource| {
            evidence.matches(resource.size, |digests| {
                self.store.copy_object(&resource.digest, digests).is_ok()
            })
        })
    }

    fn process_missing(
        &self,
        base: &Baseline,
        mapping: &Mapping,
        conflict: Option<&Conflict>,
    ) -> Result<ItemOutcome, Error> {
        (self.emit)(Progress::Note {
            notebook_id: &base.notebook_id,
            title: &base.title,
            stage: NoteStage::Reading,
        });
        let note_id = Some(base.note_id);
        match self.reader.recycled_listing(&base.object_id) {
            Ok(None) => Ok(ItemOutcome::new(note_id, ItemState::MissingRemote)),
            Ok(Some(listing))
                if listing.object_id == base.object_id
                    && listing.disposition == Disposition::Recycled =>
            {
                if self.control.is_paused() {
                    return Ok(ItemOutcome::new(note_id, ItemState::Deferred));
                }
                self.process(
                    &listing,
                    mapping,
                    Some(base),
                    conflict,
                    PullItemSource::Regular,
                    false,
                )
            }
            Ok(Some(_)) => Ok(ItemOutcome::failure(note_id, &Error::RemoteChanged)),
            Err(error) => finish_item(self.control, note_id, Err(error.into())),
        }
    }

    fn read_detail(&self, listing: &Listing) -> io::Result<Detail> {
        (self.emit)(Progress::Note {
            notebook_id: &listing.notebook_id,
            title: &listing.title,
            stage: NoteStage::Reading,
        });
        self.reader.detail(listing)
    }

    fn process(
        &self,
        listing: &Listing,
        mapping: &Mapping,
        base: Option<&Baseline>,
        conflict: Option<&Conflict>,
        item_source: PullItemSource,
        force_detail: bool,
    ) -> Result<ItemOutcome, Error> {
        let has_legacy = item_source == PullItemSource::LegacyCandidate;
        let legacy_decision = if has_legacy {
            self.store.legacy_decision(self.source, &listing.object_id)?
        } else {
            None
        };
        if conflict.is_none()
            && has_legacy
            && listing.disposition == Disposition::Active
            && legacy_decision != Some(crate::store::LegacyDecision::ImportSeparately)
        {
            let state = if legacy_decision.is_some() {
                ItemState::LegacyIgnored
            } else {
                ItemState::LegacyReview
            };
            return Ok(ItemOutcome::new(None, state));
        }
        let outcome = match self.process_candidate(
            listing,
            mapping,
            base,
            conflict,
            item_source,
            force_detail,
        ) {
            Err(Error::AttachmentRevisionChanged)
                if !self.control.is_paused()
                    && matches!(
                        item_source,
                        PullItemSource::Regular | PullItemSource::LegacyCandidate
                    ) =>
            {
                self.retry_after_attachment_change(listing, mapping, base, conflict, item_source)
            }
            result => result,
        };
        let note_id = base.map(|base| base.note_id);
        finish_item(self.control, note_id, outcome)
    }

    fn process_candidate(
        &self,
        listing: &Listing,
        mapping: &Mapping,
        base: Option<&Baseline>,
        conflict: Option<&Conflict>,
        item_source: PullItemSource,
        force_detail: bool,
    ) -> Result<(Option<NoteId>, ItemState), Error> {
        if let Some(conflict) = conflict {
            return self
                .process_conflict(listing, mapping, conflict, force_detail)
                .map(|state| (Some(conflict.remote.note_id), state));
        }
        self.process_one(listing, mapping, base, item_source, force_detail)
    }

    fn retry_after_attachment_change(
        &self,
        previous: &Listing,
        mapping: &Mapping,
        base: Option<&Baseline>,
        conflict: Option<&Conflict>,
        item_source: PullItemSource,
    ) -> Result<(Option<NoteId>, ItemState), Error> {
        let inventory = self.reader.inventory()?;
        if self.control.is_paused() {
            return Err(Error::AttachmentRevisionChanged);
        }
        let mut matches =
            inventory.listings.iter().filter(|listing| listing.object_id == previous.object_id);
        let listing = matches.next().ok_or(Error::RemoteChanged)?;
        if matches.next().is_some() {
            return Err(Error::DuplicateListing);
        }
        if listing.notebook_id != previous.notebook_id || listing.disposition != Disposition::Active
        {
            return Err(Error::RemoteChanged);
        }
        let refreshed =
            PullContext { attachment_hints: Some(&inventory.attachment_hints), ..*self };
        refreshed.process_candidate(listing, mapping, base, conflict, item_source, true)
    }

    fn process_conflict(
        &self,
        listing: &Listing,
        mapping: &Mapping,
        conflict: &Conflict,
        force_detail: bool,
    ) -> Result<ItemState, Error> {
        if let Some(intent) = self.store.intent(self.source, &listing.object_id)?
            && publication::publication_started(self.workspace, self.catalog, &intent)?
        {
            return self.apply_staged(&intent, conflict.base.as_ref());
        }
        self.refresh_conflict(listing, mapping, conflict, force_detail)
    }

    fn refresh_conflict(
        &self,
        listing: &Listing,
        mapping: &Mapping,
        conflict: &Conflict,
        force_detail: bool,
    ) -> Result<ItemState, Error> {
        if listing.disposition == Disposition::Encrypted {
            return Ok(ItemState::Conflict);
        }
        let remote = &conflict.remote;
        let same_remote =
            listing.version == remote.version && listing.notebook_id == remote.notebook_id;
        let local =
            Local::read(self.workspace, self.catalog, conflict.base.as_ref().or(Some(remote)))?;
        let same_path = local.path.as_ref().is_none_or(|path| path == &remote.relative_path);
        let same_local = same_path
            && local.digest == conflict.local
            && local.title == conflict.local_title
            && local.matches_attachment_snapshot(conflict.local_attachments.as_ref());
        if listing.disposition == Disposition::Recycled {
            if same_remote && same_local && conflict.remote_state == ConflictRemoteState::Recycled {
                return Ok(ItemState::Conflict);
            }
            self.record_recycled_conflict(listing, conflict.base.as_ref(), remote, &local)?;
            return Ok(ItemState::Conflict);
        }
        let same_active_remote = same_remote
            && conflict.remote_state == ConflictRemoteState::Active
            && remote.converter_version == CONVERTER_VERSION
            && publication::note_title(&listing.title) == remote.title
            && self.attachment_hint_matches(remote);
        let cached = same_active_remote && same_path && !force_detail;
        let mut remote = if cached {
            remote.clone()
        } else {
            let detail = self.read_detail(listing)?;
            verify_listing(listing, &detail.listing)?;
            prepare(self, &detail, mapping, Some(remote), &local)?
        };
        if let Some(base) = &conflict.base
            && local.digest.is_some()
            && local.path.as_ref() == Some(&base.relative_path)
            && mapping.contains_note_path(&base.relative_path)
            && conflict.remote_state == ConflictRemoteState::Active
        {
            if same_remote_content(base, &remote) {
                return self.advance_metadata(base, &remote, &local);
            }
            if publication::adopt_matching_save(
                self.store,
                &mapping.directory,
                base,
                &mut remote,
                &local,
                false,
            )? {
                let proof =
                    crate::outbox::prove_matching_save(self.store, self.source, base, &remote)?;
                return self.publish_download(Some(base), &local, remote, proof);
            }
        }
        if cached && same_local {
            return Ok(ItemState::Conflict);
        }
        capture_conflict(
            self.store,
            self.source,
            conflict.base.as_ref(),
            &local,
            remote,
            ConflictRemoteState::Active,
        )?;
        Ok(ItemState::Conflict)
    }

    fn advance_metadata(
        &self,
        base: &Baseline,
        target: &Baseline,
        local: &Local,
    ) -> Result<ItemState, Error> {
        publication::restore_missing_resources(self.workspace, self.store, target, &|note_id| {
            self.attachment_published(note_id)
        })?;
        // Preserve accepted local Markdown spellings, titles and paths, even during a local edit.
        let mut refreshed = base.clone();
        refreshed.version.clone_from(&target.version);
        refreshed.metadata.clone_from(&target.metadata);
        let transaction =
            self.store.connection().unchecked_transaction().map_err(StoreError::from)?;
        if base.version != target.version && Outbox::is_initialized(self.store)? {
            crate::outbox::advance_unchanged_content(&transaction, self.source, base, target)?;
        }
        Store::publish_baseline(&transaction, self.source, &refreshed)?;
        transaction.commit().map_err(StoreError::from)?;
        Ok(if local.matches(base) { ItemState::Unchanged } else { ItemState::LocalOnly })
    }

    fn record_recycled_conflict(
        &self,
        listing: &Listing,
        base: Option<&Baseline>,
        last_remote: &Baseline,
        local: &Local,
    ) -> Result<(), Error> {
        let mut remote = last_remote.clone();
        remote.version.clone_from(&listing.version);
        remote.notebook_id.clone_from(&listing.notebook_id);
        capture_conflict(
            self.store,
            self.source,
            base,
            local,
            remote,
            ConflictRemoteState::Recycled,
        )
    }

    fn process_one(
        &self,
        listing: &Listing,
        mapping: &Mapping,
        base: Option<&Baseline>,
        item_source: PullItemSource,
        force_detail: bool,
    ) -> Result<(Option<NoteId>, ItemState), Error> {
        let note_id = base.map(|base| base.note_id);
        if listing.disposition == Disposition::Recycled
            && let Some(base) = base
        {
            let local = Local::read(self.workspace, self.catalog, Some(base))?;
            if local.digest.is_some() && !local.matches(base) {
                self.record_recycled_conflict(listing, Some(base), base, &local)?;
                return Ok((note_id, ItemState::Conflict));
            }
        }
        if listing.disposition != Disposition::Active {
            return Ok((note_id, ItemState::Skipped(listing.disposition)));
        }
        let local = Local::read(self.workspace, self.catalog, base)?;
        if let Some((note_id, state)) =
            self.resume_staged_pull(listing, mapping, base, &local, force_detail)?
        {
            return Ok((Some(note_id), state));
        }
        if let Some(base) = base
            && !force_detail
            && base.version == listing.version
            && base.converter_version == CONVERTER_VERSION
            && base.notebook_id == listing.notebook_id
            && base.title == publication::note_title(&listing.title)
            && self.attachment_hint_matches(base)
        {
            let healthy = resources_available(self.workspace, base);
            let repair = || {
                base.resources.iter().try_for_each(|resource| {
                    if publication::publish_resource(
                        self.workspace,
                        self.store,
                        resource,
                        base.note_id,
                    )? {
                        self.attachment_published(base.note_id);
                    }
                    Ok::<(), Error>(())
                })
            };
            if healthy || repair().is_ok() {
                let state =
                    if local.matches(base) && mapping.contains_note_path(&base.relative_path) {
                        if healthy { ItemState::Unchanged } else { ItemState::Applied }
                    } else {
                        ItemState::LocalOnly
                    };
                return Ok((note_id, state));
            }
        }
        self.download_and_apply(listing, mapping, base, &local, item_source)
    }

    fn resume_staged_pull(
        &self,
        listing: &Listing,
        mapping: &Mapping,
        base: Option<&Baseline>,
        local: &Local,
        force_detail: bool,
    ) -> Result<Option<(NoteId, ItemState)>, Error> {
        let Some(intent) = self.store.intent(self.source, &listing.object_id)? else {
            return Ok(None);
        };
        let target = &intent.target;
        let note_id = target.note_id;
        if publication::publication_started(self.workspace, self.catalog, &intent)? {
            return Ok(Some((note_id, self.apply_staged(&intent, base)?)));
        }
        let can_reuse = !force_detail
            && (base.is_some()
                || publication::matches_initial_directory(self.store, mapping, target)?)
            && target.notebook_id == listing.notebook_id
            && target.version == listing.version
            && target.converter_version == CONVERTER_VERSION
            && target.title == publication::note_title(&listing.title)
            && self.attachment_hint_matches(target);
        if !can_reuse {
            self.store.discard_intent(self.source, &listing.object_id)?;
            return Ok(None);
        }
        if base.is_some()
            && (!mapping.contains_note_path(&target.relative_path)
                || local.path.as_ref().is_some_and(|path| path != &target.relative_path))
        {
            capture_conflict(
                self.store,
                self.source,
                base,
                local,
                intent.target,
                ConflictRemoteState::Active,
            )?;
            return Ok(Some((note_id, ItemState::Conflict)));
        }
        Ok(Some((note_id, self.apply_staged(&intent, base)?)))
    }

    fn download_and_apply(
        &self,
        listing: &Listing,
        mapping: &Mapping,
        base: Option<&Baseline>,
        local: &Local,
        item_source: PullItemSource,
    ) -> Result<(Option<NoteId>, ItemState), Error> {
        let detail = self.read_detail(listing)?;
        verify_listing(listing, &detail.listing)?;
        let mut target = prepare(self, &detail, mapping, base, local)?;
        let note_id = Some(target.note_id);
        let target_in_scope = mapping.contains_note_path(&target.relative_path);
        if let Some(base) = base
            && target_in_scope
            && local.path.as_ref() == Some(&base.relative_path)
            && local.digest.is_some()
            && same_remote_content(base, &target)
            && (base.version != target.version || base.metadata != target.metadata)
        {
            return Ok((note_id, self.advance_metadata(base, &target, local)?));
        }
        let matched_queued_save =
            if let Some(base) = base.filter(|base| !target_in_scope || !local.matches(base)) {
                if same_remote_content(base, &target)
                    && base.version == target.version
                    && base.metadata == target.metadata
                {
                    publication::restore_missing_resources(
                        self.workspace,
                        self.store,
                        &target,
                        &|note_id| {
                            self.attachment_published(note_id);
                        },
                    )?;
                    return Ok((note_id, ItemState::LocalOnly));
                }
                if !target_in_scope
                    || !publication::adopt_matching_save(
                        self.store,
                        &mapping.directory,
                        base,
                        &mut target,
                        local,
                        item_source != PullItemSource::AwaitingAttachmentConfirmation,
                    )?
                {
                    capture_conflict(
                        self.store,
                        self.source,
                        Some(base),
                        local,
                        target,
                        ConflictRemoteState::Active,
                    )?;
                    return Ok((note_id, ItemState::Conflict));
                }
                crate::outbox::prove_matching_save(self.store, self.source, base, &target)?
            } else {
                None
            };
        Ok((note_id, self.publish_download(base, local, target, matched_queued_save)?))
    }

    fn publish_download(
        &self,
        base: Option<&Baseline>,
        local: &Local,
        target: Baseline,
        matched_queued_save: Option<crate::outbox::QueuedSaveProof>,
    ) -> Result<ItemState, Error> {
        let intent = Intent {
            expected_body: local.digest.clone(),
            expected_title: local.title.clone(),
            expected_local_attachments: local.attachment_guards().to_vec(),
            target,
            merged: None,
            matched_queued_save,
            discarded_queued_saves: Vec::new(),
        };
        self.store.stage(self.source, &intent)?;
        self.apply_staged(&intent, base)
    }

    fn apply_staged(&self, intent: &Intent, base: Option<&Baseline>) -> Result<ItemState, Error> {
        (self.emit)(Progress::Note {
            notebook_id: &intent.target.notebook_id,
            title: &intent.target.title,
            stage: NoteStage::Applying,
        });
        match apply_intent(
            self.workspace,
            self.catalog,
            self.store,
            self.source,
            self.control,
            intent,
            &|note_id| self.attachment_published(note_id),
        ) {
            Ok(state) => Ok(state),
            Err(error) => {
                let Some(path) = conflict_path(&error, &intent.target) else { return Err(error) };
                let local = Local::read_after_conflict(
                    self.workspace,
                    self.catalog,
                    intent,
                    path,
                    base,
                    &error,
                )?;
                capture_conflict(
                    self.store,
                    self.source,
                    base,
                    &local,
                    intent.target.clone(),
                    ConflictRemoteState::Active,
                )?;
                Ok(ItemState::Conflict)
            }
        }
    }
}

fn same_remote_content(base: &Baseline, target: &Baseline) -> bool {
    base.object_id == target.object_id
        && base.notebook_id == target.notebook_id
        && base.title == target.title
        && base.html == target.html
        && base.markdown == target.markdown
        && base.converter_version == target.converter_version
        && base.resources == target.resources
        && base.local_attachment_aliases == target.local_attachment_aliases
}

fn verify_listing(expected: &Listing, actual: &Listing) -> Result<(), Error> {
    if expected.object_id != actual.object_id
        || expected.notebook_id != actual.notebook_id
        || expected.version != actual.version
        || actual.disposition != Disposition::Active
    {
        return Err(Error::RemoteChanged);
    }
    Ok(())
}

fn finish_item(
    control: &PullControl,
    note_id: Option<NoteId>,
    outcome: Result<(Option<NoteId>, ItemState), Error>,
) -> Result<ItemOutcome, Error> {
    match outcome {
        Ok((note_id, state)) => Ok(ItemOutcome::new(note_id, state)),
        Err(error) if auth_required(&error) => Err(error),
        Err(_) if control.is_paused() => Ok(ItemOutcome::new(note_id, ItemState::Deferred)),
        Err(error) => Ok(ItemOutcome::failure(note_id, &error)),
    }
}

fn auth_required(error: &Error) -> bool {
    error
        .synology_error()
        .is_some_and(|error| error.kind() == crate::synology::ErrorKind::AuthenticationRequired)
}

fn conflict_path<'a>(error: &'a Error, target: &'a Baseline) -> Option<&'a std::path::Path> {
    match error {
        Error::ConcurrentReplacement { local_path }
        | Error::ConcurrentAttachmentEdit { local_path } => Some(local_path),
        Error::Io(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            Some(&target.relative_path)
        }
        _ => None,
    }
}
