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
use crate::legacy_import::LegacyIndex;
use crate::outbound_projection::Manifest;
use crate::outbox::{
    ChangeKind, ExpectedReadBack, Operation, Outbox, Phase, RemoteDisposition, RemoteRevision,
    SubmissionExpectation, UploadedAttachment, matches_named_atomic_readback,
};
use crate::store::{Error as StoreError, Mapping, Source, Store, WriterLease};
use crate::synology::{ArchiveEvidence, AttachmentManifestHint, Notebook, NotebookKind, RetryHint};
use ConflictRemoteState::{Active, Recycled};
pub(crate) use publication::relative_link;
pub use publication::{DetachedNoteAttachments, restore_cached_attachment};
use publication::{
    Local, apply_intent, attachments_match, capture_conflict, prepare, resources_available,
};
use records::Intent;
pub use records::{
    AttachmentGuard, Baseline, Conflict, LocalAttachmentAlias, LocalAttachmentSnapshot, Resource,
};

pub use crate::synology::{Attachment, NoteDisposition as Disposition};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    pub object_id: String,
    pub notebook_id: String,
    pub version: String,
    pub title: String,
    pub disposition: Disposition,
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

    fn publication_guard(
        &self,
        note_id: NoteId,
    ) -> Option<std::sync::RwLockReadGuard<'_, HashSet<NoteId>>> {
        let protected = self.protected.read().unwrap_or_else(|error| error.into_inner());
        (!self.is_paused() && !protected.contains(&note_id)).then_some(protected)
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
        mut progress: impl FnMut(Progress<'_>),
    ) -> Result<Report, Error> {
        self.execute_locked(scope, true, lease, &mut progress)
    }

    fn execute(
        &self,
        scope: &PullScope,
        require_review: bool,
        mut progress: impl FnMut(Progress<'_>),
    ) -> Result<Report, Error> {
        let lease = self.store.acquire_writer()?;
        self.execute_locked(scope, require_review, &lease, &mut progress)
    }

    fn execute_locked(
        &self,
        scope: &PullScope,
        require_review: bool,
        lease: &WriterLease,
        progress: &mut dyn FnMut(Progress<'_>),
    ) -> Result<Report, Error> {
        let Self { workspace, catalog, store, source, reader, control } = *self;
        store.require_workspace(workspace)?;
        store.require_writer_lease(lease)?;
        store.require_active(source)?;
        if require_review && !store.mappings_reviewed(source)? {
            return Err(StoreError::StaleMapping.into());
        }
        let mappings = index_by(store.mappings(source)?, |mapping| &mapping.notebook_id);
        let mut baselines = index_by(store.baselines(source)?, |base| &base.object_id);
        let operations = Outbox::existing_operations(store, source)?;
        let mut pending = Pending::index(&operations, &baselines, &mappings);
        let detached = store.detached_ids(source)?;
        let progress = RefCell::new(progress);
        let emit = |update: Progress<'_>| (progress.borrow_mut())(update);
        let legacy = LegacyIndex::open(workspace, source)?;
        let mut conflicts =
            index_by(store.conflicts(source)?, |conflict| &conflict.remote.object_id);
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
        let restored = self.restore_checkpoints(lease, &matched, &mut pending, &mut conflicts)?;
        if !restored.is_empty() {
            baselines = index_by(store.baselines(source)?, |base| &base.object_id);
            // Re-evaluate moves against the updated binding. A restored edit no longer reserves a revision.
            let mut refreshed = Pending::index(&operations, &baselines, &mappings);
            for id in restored {
                if let Some(entry) = pending.get_mut(id) {
                    entry.movement = refreshed.remove(id).and_then(|write| write.movement);
                    entry.edit = None;
                    entry.receipt = Receipt::Missing;
                }
            }
        }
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
            let object_id = listing.object_id.as_str();
            let base = baselines.get(object_id);
            let entry = pending.remove(object_id).unwrap_or_default();
            let outcome = entry
                .pull(&context, (&listing, mapping), base, conflicts.get(object_id), scope, &legacy)
                .map_err(|error| error.with_partial_pull(&mut report.items))?;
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

    fn restore_checkpoints<'a>(
        &self,
        lease: &WriterLease,
        matched: &'a [(Listing, &Mapping)],
        pending: &mut HashMap<&str, Pending<'_>>,
        conflicts: &mut HashMap<String, Conflict>,
    ) -> Result<HashSet<&'a str>, Error> {
        let mut restored = HashSet::new();
        let mut refresh_conflicts = false;
        for (listing, mapping) in matched {
            if self.control.is_paused() {
                break;
            }
            let id = listing.object_id.as_str();
            if conflicts.contains_key(id) {
                continue;
            }
            let Some(entry) = pending.get_mut(id) else { continue };
            let Some(operation) = entry.checkpoint(mapping) else { continue };
            match self.restore_checkpoint(lease, operation) {
                Ok(true) => {
                    restored.insert(id);
                }
                Ok(false) | Err(ConfirmedWriteError::BindingChanged) => {}
                Err(ConfirmedWriteError::PendingPull) => {
                    refresh_conflicts |= operation.change.kind == ChangeKind::Move;
                }
                Err(ConfirmedWriteError::EditorProtected) => {
                    entry.blocked = Some(ItemState::Deferred)
                }
                Err(error) => entry.blocked = Some(ItemState::Failed(error.to_string())),
            }
        }
        if refresh_conflicts {
            *conflicts = index_by(self.store.conflicts(self.source)?, |c| &c.remote.object_id);
        }
        Ok(restored)
    }

    fn restore_checkpoint(
        &self,
        lease: &WriterLease,
        operation: &Operation,
    ) -> Result<bool, ConfirmedWriteError> {
        let Self { workspace, catalog, store, source, reader, control } = *self;
        let Some(detail) = crate::write_dispatch::load_verified_snapshot(store, source, operation)?
        else {
            return Ok(false);
        };
        let request = ConfirmedWrite {
            workspace,
            catalog,
            store,
            source,
            reader,
            operation_id: operation.id,
            detail: &detail,
        };
        advance_confirmed_write_locked(&request, lease, true, control)?;
        Ok(true)
    }
}

impl Store {
    fn require_workspace(&self, workspace: &Workspace) -> Result<(), StoreError> {
        if workspace.descriptor() != self.workspace().descriptor() {
            return Err(StoreError::ForeignStore);
        }
        Ok(())
    }
}

fn index_by<T>(items: Vec<T>, key: impl Fn(&T) -> &str) -> HashMap<String, T> {
    items.into_iter().map(|item| (key(&item).to_owned(), item)).collect()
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

#[derive(Default)]
struct Pending<'a> {
    movement: Option<BoundWrite<'a>>,
    edit: Option<BoundWrite<'a>>,
    stale_versions: Vec<&'a str>,
    blocked: Option<ItemState>,
    receipt: Receipt<'a>,
}

#[derive(Default)]
enum Receipt<'a> {
    #[default]
    Missing,
    Unique {
        owner: NoteId,
        checkpoint: Option<&'a Operation>,
    },
    Ambiguous,
}

impl<'a> Pending<'a> {
    fn index(
        operations: &'a [Operation],
        baselines: &HashMap<String, Baseline>,
        mappings: &HashMap<String, Mapping>,
    ) -> HashMap<&'a str, Self> {
        let mut pending = HashMap::<&str, Self>::new();
        for op in operations {
            if let Some(remote) = op.create_receipt() {
                if !baselines.contains_key(&remote.object_id) {
                    pending.entry(&remote.object_id).or_default().record_create(op);
                }
                continue;
            }
            let Some(origin) = &op.change.base else { continue };
            if op.phase == Phase::BaseChanged
                && matches!(op.change.kind, ChangeKind::Edit | ChangeKind::Rename)
            {
                pending.entry(&origin.object_id).or_default().stale_versions.push(&origin.version);
            }
            if let Some(base) = baselines.get(&origin.object_id)
                && let Some(write) = BoundWrite::read(op, base, Some(mappings))
            {
                let entry = pending.entry(&origin.object_id).or_default();
                if matches!(write.mode, Readback::Move | Readback::Remapped) {
                    entry.movement = Some(write);
                } else {
                    entry.edit = Some(write);
                }
            }
        }
        pending
    }

    fn record_create(&mut self, op: &'a Operation) {
        let owner = op.note_id;
        let previous = match self.receipt {
            Receipt::Missing => None,
            Receipt::Unique { owner: id, checkpoint } if owner == id => checkpoint,
            _ => {
                // Competing owners reserve the remote ID but cannot establish a binding.
                self.receipt = Receipt::Ambiguous;
                return;
            }
        };
        let confirmed = matches!(op.phase, Phase::Confirmed { .. })
            && !op.change.revision.attachments.is_empty();
        self.receipt = Receipt::Unique { owner, checkpoint: confirmed.then_some(op).or(previous) };
    }

    fn checkpoint(&self, mapping: &Mapping) -> Option<&'a Operation> {
        self.movement
            .iter()
            .chain(&self.edit)
            .find(|write| {
                !matches!(write.mode, Readback::Remapped)
                    && matches!(write.operation.phase, Phase::Confirmed { .. })
            })
            .map(|write| write.operation)
            .or_else(|| match self.receipt {
                Receipt::Unique { checkpoint, .. } => {
                    checkpoint.filter(|op| op.matches_create_mapping(mapping))
                }
                _ => None,
            })
    }

    fn pull(
        self,
        context: &PullContext<'_>,
        (listing, mapping): (&Listing, &Mapping),
        base: Option<&Baseline>,
        conflict: Option<&Conflict>,
        scope: &PullScope,
        legacy: &LegacyIndex,
    ) -> Result<ItemOutcome, Error> {
        let id = base.map(|base| base.note_id);
        if let Some(state) = self.blocked {
            return Ok(ItemOutcome::new(id, state));
        }
        if let Some(write) = &self.movement
            && matches!(write.mode, Readback::Remapped)
            && listing.disposition == Disposition::Active
            && (listing.notebook_id == write.origin.notebook_id
                || listing.notebook_id == write.expected.notebook_id)
        {
            return Ok(ItemOutcome::new(id, ItemState::Deferred));
        }
        let force = !scope.is_full()
            || (conflict.is_none() && self.stale_versions.contains(&listing.version.as_str()));
        let edit = self
            .edit
            .filter(|write| write.atomic_upload() || matches!(write.mode, Readback::Exact));
        if conflict.is_none() {
            if let Some((base, write)) = base.zip(self.movement.as_ref().or(edit.as_ref())) {
                let matched = write.defers(context, base, listing, mapping, force);
                if !matches!(matched, Ok(false)) {
                    return finish_item(
                        context.control,
                        id,
                        matched.map(|_| (id, ItemState::Deferred)),
                    );
                }
            } else if !matches!(self.receipt, Receipt::Missing) {
                let owner = match self.receipt {
                    Receipt::Unique { owner, .. } => Some(owner),
                    _ => None,
                };
                return Ok(ItemOutcome::new(owner, ItemState::Deferred));
            }
        }
        let source = if base.is_none() && legacy.has_revision(listing) {
            PullItemSource::LegacyCandidate
        } else if edit.is_some_and(|write| write.atomic_upload()) {
            PullItemSource::AwaitingAttachmentConfirmation
        } else if self.movement.is_some() {
            PullItemSource::AwaitingMoveConfirmation
        } else {
            PullItemSource::Regular
        };
        context.process(listing, mapping, base, conflict, source, force)
    }
}

enum Readback {
    Move,
    Remapped,
    Atomic,
    Exact,
    Confirmed,
}

struct BoundWrite<'a> {
    operation: &'a Operation,
    origin: &'a RemoteRevision,
    receipt: Option<&'a RemoteRevision>,
    expected: &'a ExpectedReadBack,
    mode: Readback,
}

pub(crate) fn pending_move(op: &Operation, base: &Baseline) -> bool {
    op.change.kind == ChangeKind::Move && BoundWrite::read(op, base, None).is_some()
}

impl<'a> BoundWrite<'a> {
    fn read(
        operation: &'a Operation,
        base: &Baseline,
        mappings: Option<&HashMap<String, Mapping>>,
    ) -> Option<Self> {
        let change = &operation.change;
        let origin = change.base.as_ref()?;
        if base.note_id != operation.note_id
            || base.object_id != origin.object_id
            || base.notebook_id != origin.notebook_id
            || base.version != origin.version
        {
            return None;
        }
        let (expected, receipt, mode) = match &operation.phase {
            Phase::Confirmed { remote, content } => (content, Some(remote), Readback::Confirmed),
            _ => match operation.in_flight_submission()? {
                (SubmissionExpectation::Exact(content), receipt) => {
                    (content, receipt, Readback::Exact)
                }
                (SubmissionExpectation::WithAttachments { retained, .. }, receipt) => {
                    (retained, receipt, Readback::Atomic)
                }
                _ => return None,
            },
        };
        let mut write = Self { operation, origin, receipt, expected, mode };
        if receipt
            .is_some_and(|r| r.object_id != origin.object_id || r.notebook_id != change.notebook_id)
        {
            return None;
        }
        match change.kind {
            ChangeKind::Move => {
                let approval = operation.move_approval.as_ref()?;
                if matches!(write.mode, Readback::Atomic)
                    || approval.origin.notebook_id != origin.notebook_id
                    || approval.destination.notebook_id != change.notebook_id
                    || !approval.origin.contains_note_path(&base.relative_path)
                    || expected.body_digest != base.html
                    || publication::note_title(&expected.title) != base.title
                    || expected.notebook_id != change.notebook_id
                    || expected.notebook_id == origin.notebook_id
                    || expected.disposition != RemoteDisposition::Active
                {
                    return None;
                }
                write.mode = if mappings.is_some_and(|current| {
                    [&approval.origin, &approval.destination]
                        .iter()
                        .any(|m| current.get(&m.notebook_id) != Some(m))
                }) {
                    Readback::Remapped
                } else {
                    Readback::Move
                };
            }
            ChangeKind::Edit | ChangeKind::Rename
                if change.notebook_id == origin.notebook_id
                    && (!matches!(write.mode, Readback::Atomic) || write.atomic_upload()) => {}
            _ => return None,
        }
        Some(write)
    }

    fn atomic_upload(&self) -> bool {
        let op = self.operation;
        op.change.kind == ChangeKind::Edit
            && !op.change.revision.attachments.is_empty()
            && op.uploaded_attachments.is_empty()
    }

    fn defers(
        &self,
        context: &PullContext<'_>,
        base: &Baseline,
        listing: &Listing,
        mapping: &Mapping,
        force: bool,
    ) -> Result<bool, Error> {
        let expected = self.expected;
        let moving = matches!(self.mode, Readback::Move | Readback::Remapped);
        let force = force || (moving && !context.attachment_hint_matches(base));
        if listing.disposition != Disposition::Active || listing.title != expected.title {
            return Ok(false);
        }
        let origin = listing.notebook_id == self.origin.notebook_id
            && listing.version == self.origin.version;
        if moving && origin && !force {
            return Ok(true);
        }
        let target = listing.notebook_id == expected.notebook_id
            && self.receipt.map_or(moving || !origin, |receipt| listing.version == receipt.version);
        if moving {
            if !origin && !target {
                return Ok(false);
            }
        } else if !target
            || listing.notebook_id != self.origin.notebook_id
            || (matches!(self.mode, Readback::Exact)
                && self.operation.expected_path_tags(context.store, base, mapping)?.is_none())
        {
            return Ok(false);
        }
        let detail = context.read_detail(listing)?;
        let body_digest = blake3::hash(detail.html.as_bytes()).to_hex().to_string();
        if body_digest != expected.body_digest {
            return Ok(false);
        }
        let snapshot =
            publication::prepare_at(context, &detail, base.note_id, base.relative_path.clone())?;
        let attachments =
            Manifest::load(&detail.metadata, &snapshot).map_err(|_| Error::RemoteChanged)?.retained;
        if !matches!(self.mode, Readback::Atomic) {
            return Ok(expected.disposition == RemoteDisposition::Active
                && expected.attachments == attachments);
        }
        let observed = ExpectedReadBack {
            notebook_id: listing.notebook_id.clone(),
            title: listing.title.clone(),
            body_digest,
            attachments: atomic_attachment_rows(&detail, attachments)?,
            disposition: RemoteDisposition::Active,
        };
        let names =
            crate::synology::read_attachment_names(&detail.metadata).map_err(io::Error::other)?;
        Ok(matches_named_atomic_readback(self.operation, expected, &observed, &names))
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
        let published =
            apply_intent(catalog, &store, &source, &control, &intent, &|_| {}, attachments_match);
        let state = published.or_else(|error| {
            if conflict_path(&error, &intent.target).is_none() {
                return Err(error);
            }
            let base = store
                .baselines(&source)?
                .into_iter()
                .find(|base| base.object_id == intent.target.object_id);
            intent.capture_failure(&store, catalog, &source, base.as_ref(), error)
        })?;
        completed += usize::from(state == ItemState::Applied);
    }
    Ok(completed)
}

struct PullContext<'a> {
    workspace: &'a Workspace,
    catalog: &'a Catalog,
    store: &'a Store,
    source: &'a Source,
    reader: &'a dyn Reader,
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
    ActiveConflict { unchanged: bool },
}

impl<'a> PullContext<'a> {
    fn silent(
        workspace: &'a Workspace,
        catalog: &'a Catalog,
        store: &'a Store,
        source: &'a Source,
        reader: &'a dyn Reader,
        control: &'a PullControl,
    ) -> Self {
        Self {
            workspace,
            catalog,
            store,
            source,
            reader,
            control,
            emit: &|_| {},
            attachment_hints: None,
        }
    }

    fn report_note(&self, notebook_id: &str, title: &str, stage: NoteStage) {
        (self.emit)(Progress::Note { notebook_id, title, stage });
    }

    fn attachment_published(&self, note_id: NoteId) {
        (self.emit)(Progress::AttachmentPublished { note_id });
    }

    fn attachment_hint_matches(&self, baseline: &Baseline) -> bool {
        let Some(hint) = self.attachment_hints.and_then(|hints| hints.get(&baseline.object_id))
        else {
            return true;
        };
        let Ok(bytes) = self.store.object(&baseline.metadata) else { return false };
        let Ok(metadata) = serde_json::from_slice(&bytes) else { return false };
        hint.matches_confirmed(&metadata, |index, evidence| {
            self.verify_archived_attachment(&baseline.resources, index, evidence)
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
        self.report_note(&base.notebook_id, &base.title, NoteStage::Reading);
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

    fn read_detail(&self, listing: &Listing) -> Result<Detail, Error> {
        self.report_note(&listing.notebook_id, &listing.title, NoteStage::Reading);
        let detail = self.reader.detail(listing)?;
        verify_listing(listing, &detail.listing)?;
        Ok(detail)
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
        if item_source == PullItemSource::LegacyCandidate {
            let decision = self.store.legacy_decision(self.source, &listing.object_id)?;
            if conflict.is_none()
                && listing.disposition == Disposition::Active
                && decision != Some(crate::store::LegacyDecision::ImportSeparately)
            {
                let state = if decision.is_some() {
                    ItemState::LegacyIgnored
                } else {
                    ItemState::LegacyReview
                };
                return Ok(ItemOutcome::new(None, state));
            }
        }
        let process = |context: &PullContext<'_>, listing: &Listing, force_detail| {
            if let Some(conflict) = conflict {
                return context
                    .process_conflict(listing, mapping, conflict, force_detail)
                    .map(|state| (Some(conflict.remote.note_id), state));
            }
            context.process_one(listing, mapping, base, item_source, force_detail)
        };
        let mut outcome = process(self, listing, force_detail);
        if matches!(outcome, Err(Error::AttachmentRevisionChanged))
            && !self.control.is_paused()
            && matches!(item_source, PullItemSource::Regular | PullItemSource::LegacyCandidate)
        {
            outcome = self.retry_after_attachment_change(listing, |context, fresh| {
                process(context, fresh, true)
            });
        }
        finish_item(self.control, base.map(|base| base.note_id), outcome)
    }

    fn retry_after_attachment_change<T>(
        &self,
        previous: &Listing,
        retry: impl FnOnce(&PullContext<'_>, &Listing) -> Result<T, Error>,
    ) -> Result<T, Error> {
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
        retry(&refreshed, listing)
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
        if listing.disposition == Disposition::Encrypted {
            return Ok(ItemState::Conflict);
        }
        let remote = &conflict.remote;
        let same_remote =
            listing.version == remote.version && listing.notebook_id == remote.notebook_id;
        let local =
            Local::read(self.workspace, self.catalog, conflict.base.as_ref().or(Some(remote)))?;
        let same_path = local.path.as_ref().is_none_or(|path| path == &remote.relative_path);
        let same_local = local.matches_conflict(conflict);
        if listing.disposition == Disposition::Recycled {
            if same_remote && same_local && conflict.remote_state == Recycled {
                return Ok(ItemState::Conflict);
            }
            self.record_recycled_conflict(listing, conflict.base.as_ref(), remote, &local)?;
            return Ok(ItemState::Conflict);
        }
        let cached = conflict.remote_state == Active
            && same_path
            && !force_detail
            && self.matches_listing(remote, listing);
        let remote = if cached {
            remote.clone()
        } else {
            let detail = self.read_detail(listing)?;
            prepare(self, &detail, mapping, Some(remote), &local)?
        };
        if let Some(base) = &conflict.base
            && local.digest.is_some()
            && local.path.as_ref() == Some(&base.relative_path)
            && mapping.contains_note_path(&base.relative_path)
            && conflict.remote_state == Active
        {
            let source = PullItemSource::ActiveConflict { unchanged: cached && same_local };
            return self.apply_target(mapping, Some(base), &local, remote, source);
        }
        if cached && same_local {
            return Ok(ItemState::Conflict);
        }
        self.active_conflict(conflict.base.as_ref(), &local, remote)
    }

    fn active_conflict(
        &self,
        base: Option<&Baseline>,
        local: &Local,
        remote: Baseline,
    ) -> Result<ItemState, Error> {
        capture_conflict(self.store, self.source, base, local, remote, Active)?;
        Ok(ItemState::Conflict)
    }

    fn matches_listing(&self, base: &Baseline, listing: &Listing) -> bool {
        base.version == listing.version
            && base.notebook_id == listing.notebook_id
            && base.converter_version == CONVERTER_VERSION
            && base.title == publication::note_title(&listing.title)
            && self.attachment_hint_matches(base)
    }

    fn advance_metadata(
        &self,
        base: &Baseline,
        target: &Baseline,
        local: &Local,
    ) -> Result<ItemState, Error> {
        self.restore_resources(target, publication::Restore::Missing)?;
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
        capture_conflict(self.store, self.source, base, local, remote, Recycled)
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
            && self.matches_listing(base, listing)
        {
            let healthy = resources_available(self.workspace, base);
            if healthy || self.restore_resources(base, publication::Restore::VerifyAll).is_ok() {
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
            && self.matches_listing(target, listing);
        if !can_reuse {
            self.store.discard_intent(self.source, &listing.object_id)?;
            return Ok(None);
        }
        if base.is_some()
            && (!mapping.contains_note_path(&target.relative_path)
                || local.path.as_ref().is_some_and(|path| path != &target.relative_path))
        {
            let state = self.active_conflict(base, local, intent.target)?;
            return Ok(Some((note_id, state)));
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
        let target = prepare(self, &detail, mapping, base, local)?;
        let note_id = Some(target.note_id);
        Ok((note_id, self.apply_target(mapping, base, local, target, item_source)?))
    }

    fn apply_target(
        &self,
        mapping: &Mapping,
        base: Option<&Baseline>,
        local: &Local,
        mut target: Baseline,
        source: PullItemSource,
    ) -> Result<ItemState, Error> {
        let publish = |target, matched_queued_save| {
            let intent = Intent { matched_queued_save, ..local.intent(target) };
            self.store.stage(self.source, &intent)?;
            self.apply_staged(&intent, base)
        };
        let Some(base) = base else { return publish(target, None) };
        let conflict = matches!(source, PullItemSource::ActiveConflict { .. });
        let in_scope = mapping.contains_note_path(&target.relative_path);
        let divergent = conflict || !in_scope || !local.matches(base);
        if same_remote_content(base, &target) {
            let unchanged = base.version == target.version && base.metadata == target.metadata;
            if (conflict || !unchanged)
                && in_scope
                && local.digest.is_some()
                && local.path.as_ref() == Some(&base.relative_path)
            {
                return self.advance_metadata(base, &target, local);
            }
            if divergent && unchanged {
                self.restore_resources(&target, publication::Restore::Missing)?;
                return Ok(ItemState::LocalOnly);
            }
        }
        if !divergent {
            return publish(target, None);
        }
        let allow_new = !conflict && source != PullItemSource::AwaitingAttachmentConfirmation;
        if in_scope
            && publication::adopt_matching_save(
                self.store,
                &mapping.directory,
                base,
                &mut target,
                local,
                allow_new,
            )?
        {
            let proof = crate::outbox::prove_matching_save(self.store, self.source, base, &target)?;
            return publish(target, proof);
        }
        if matches!(source, PullItemSource::ActiveConflict { unchanged: true }) {
            return Ok(ItemState::Conflict);
        }
        self.active_conflict(Some(base), local, target)
    }

    fn apply_staged(&self, intent: &Intent, base: Option<&Baseline>) -> Result<ItemState, Error> {
        self.report_note(&intent.target.notebook_id, &intent.target.title, NoteStage::Applying);
        let Self { catalog, store, source, control, .. } = *self;
        let on_publish = |id| self.attachment_published(id);
        apply_intent(catalog, store, source, control, intent, &on_publish, attachments_match)
            .or_else(|error| intent.capture_failure(store, catalog, source, base, error))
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
