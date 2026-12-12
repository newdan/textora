//! Planning and confirmation for changes to the location or lifecycle of a bound note.

mod recycle_batch;
pub use recycle_batch::{
    RecycleBatchReview, RecycleReviewEntry, RecycleReviewState, RecycleSelection,
    confirm_recycle_batch, preview_recycle_batch,
};

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use notora_core::trash::resolve_trashed_note_path;
use notora_core::{
    Catalog, CatalogNote, DocumentKind, NoteEncryption, NoteId, TrashEntry,
    WORKSPACE_METADATA_DIRECTORY_NAME,
};

use crate::engine::Baseline;
use crate::outbox::{
    self, Change, ChangeKind, Operation, Outbox, RecycleQueueEntry, RemoteRevision, SavedRevision,
};
use crate::store::{Mapping, Source, Store, digest_reader};
use crate::synology::NotebookAccess;

const TRASH_DIRECTORY_NAME: &str = "trash";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Store(#[from] crate::store::Error),
    #[error(transparent)]
    Catalog(#[from] notora_core::CatalogError),
    #[error(transparent)]
    Workspace(#[from] notora_core::WorkspaceError),
    #[error(transparent)]
    Trash(#[from] notora_core::TrashError),
    #[error("无法复核本地笔记路径：{0}")]
    Io(#[from] io::Error),
    #[error("笔记绑定或基线已变更，请重做预览")]
    StaleBinding,
    #[error("笔记路径对应多个同步映射，请检查映射目录")]
    AmbiguousMapping,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfirmationError {
    #[error(transparent)]
    Plan(#[from] Error),
    #[error(transparent)]
    Outbox(#[from] outbox::Error),
    #[error("解除跟踪需要单独确认，远端副本会保留")]
    SeparateDetach,
    #[error("当前预览没有可确认的移动或回收操作")]
    NoAction,
    #[error("确认的笔记与预览笔记不同")]
    WrongNote,
    #[error("同步条件已变化，请重新预览")]
    StaleReview,
    #[error("本地已保存版本与确认时的摘要不同，请重新预览")]
    LocalRevisionChanged,
    #[error("此笔记已有待发送或待核对的同步操作")]
    PendingLifecycleOperation,
    #[error("回收预览需要至少选择一篇笔记，且选项不可重复")]
    InvalidRecycleSelection,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WritebackPolicy {
    #[default]
    ReadOnly,
    Enabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RecyclePolicy {
    #[default]
    LocalOnly,
    Propagate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MoveCapability {
    #[default]
    Unavailable,
    Conditional,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RecycleCapability {
    #[default]
    Unavailable,
    ConditionalRecoverable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LifecycleCapabilities {
    pub move_note: MoveCapability,
    pub recycle: RecycleCapability,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MappingPolicy {
    pub access: NotebookAccess,
    pub writeback: WritebackPolicy,
    pub recycle: RecyclePolicy,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LifecyclePolicy {
    pub mappings: BTreeMap<String, MappingPolicy>,
    pub capabilities: LifecycleCapabilities,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteEvidence<'a> {
    Active(&'a RemoteRevision),
    NotListed,
    AccessRevoked,
    Recycled,
}

pub struct LifecycleRequest<'a> {
    pub store: &'a Store,
    pub catalog: &'a Catalog,
    pub source: &'a Source,
    pub baseline: &'a Baseline,
    pub policy: &'a LifecyclePolicy,
    pub remote: RemoteEvidence<'a>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Unchanged,
    Move(MoveIntent),
    Detach(DetachIntent),
    Recycle(RecycleIntent),
    Deferred(DeferredReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeferredReason {
    LocalMissing,
    LocalPathUnsafe,
    LocalTransition,
    UnsupportedLocalNote,
    UnverifiedTrash,
    OriginMappingChanged,
    ExistingConflict,
    RemoteUnconfirmed,
    AccessRevoked,
    RemoteAlreadyRecycled,
    RemoteChanged,
    PermissionDenied,
    WritebackDisabled,
    RecyclingDisabled,
    CapabilityUnavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveIntent {
    pub source: Source,
    pub note_id: NoteId,
    pub expected: RemoteRevision,
    pub local_path: PathBuf,
    pub destination_notebook_id: String,
    pub origin: Mapping,
    pub destination: Mapping,
    pub approval_epoch: Option<uuid::Uuid>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetachIntent {
    pub source: Source,
    pub note_id: NoteId,
    pub expected: RemoteRevision,
    pub local_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecycleIntent {
    pub source: Source,
    pub expected: RemoteRevision,
    pub entry: TrashEntry,
    pub origin: Mapping,
    pub approval_epoch: Option<uuid::Uuid>,
    baseline_digest: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalConfirmation<'a> {
    pub note_id: NoteId,
    pub markdown_digest: &'a str,
}

/// Recheck the decision after the user confirms it and before recording deferred work.
/// A sender still needs to verify the capability and apply the remote version condition.
pub fn plan(request: LifecycleRequest<'_>) -> Result<Decision, Error> {
    plan_current(&request)
}

/// Confirms a move or a recoverable recycle using fresh permissions and remote evidence
/// supplied in `request`. Lifecycle changes retain the last confirmed remote body and
/// attachment manifest. Local saves remain available for a separate content edit.
pub fn confirm(
    request: LifecycleRequest<'_>,
    reviewed: &Decision,
    saved: LocalConfirmation<'_>,
) -> Result<Operation, ConfirmationError> {
    let (note_id, local_path) = match reviewed {
        Decision::Move(intent) => (intent.note_id, &intent.local_path),
        Decision::Recycle(intent) => (intent.entry.note_id, &intent.entry.trash_relative_path),
        Decision::Detach(_) => return Err(ConfirmationError::SeparateDetach),
        _ => return Err(ConfirmationError::NoAction),
    };
    if saved.note_id != note_id || saved.note_id != request.baseline.note_id {
        return Err(ConfirmationError::WrongNote);
    }
    let _lease = request.store.acquire_writer().map_err(Error::from)?;
    require_current_review(&request, reviewed)?;
    verify_saved_digest(request.store, local_path, saved.markdown_digest)?;
    request.store.copy_object(&request.baseline.markdown, &mut io::sink()).map_err(Error::from)?;
    require_current_review(&request, reviewed)?;

    match reviewed {
        Decision::Move(intent) => {
            let change = build_change(
                request.baseline,
                ChangeKind::Move,
                &intent.expected,
                &intent.destination_notebook_id,
            );
            Outbox::open(request.store)?
                .enqueue_move(
                    request.source,
                    note_id,
                    change,
                    outbox::MoveApproval {
                        origin: intent.origin.clone(),
                        destination: intent.destination.clone(),
                        local_path: intent.local_path.clone(),
                    },
                )
                .map_err(lifecycle_queue_error)
        }
        Decision::Recycle(intent) => Outbox::open(request.store)?
            .enqueue_recycle_batch(
                request.source,
                vec![recycle_queue_entry(request.baseline, intent, saved.markdown_digest)],
            )
            .map_err(lifecycle_queue_error)?
            .into_iter()
            .next()
            .ok_or(ConfirmationError::NoAction),
        _ => Err(ConfirmationError::NoAction),
    }
}

fn plan_current(request: &LifecycleRequest<'_>) -> Result<Decision, Error> {
    request.verify_binding()?;
    let mappings = request.store.mappings(request.source)?;
    let note_id = request.baseline.note_id;
    if request
        .catalog
        .unfinished_note_path_operations()?
        .iter()
        .any(|operation| operation.note_id == note_id)
    {
        return Ok(Decision::Deferred(DeferredReason::LocalTransition));
    }
    let active = request.catalog.active_note(note_id)?;
    let recycled = request.catalog.trash_entry(note_id)?;
    match (active, recycled) {
        (Some(note), None) => request.plan_active(note, &mappings),
        (None, Some(entry)) => request.plan_recycled(entry, &mappings),
        (None, None) => Ok(Decision::Deferred(DeferredReason::LocalMissing)),
        (Some(_), Some(_)) => Ok(Decision::Deferred(DeferredReason::LocalTransition)),
    }
}

fn require_current_review(
    request: &LifecycleRequest<'_>,
    reviewed: &Decision,
) -> Result<(), ConfirmationError> {
    if &plan_current(request)? != reviewed {
        return Err(ConfirmationError::StaleReview);
    }
    Ok(())
}

fn verify_saved_digest(
    store: &Store,
    relative_path: &Path,
    expected: &str,
) -> Result<(), ConfirmationError> {
    if saved_digest(store, relative_path)? != expected {
        return Err(ConfirmationError::LocalRevisionChanged);
    }
    Ok(())
}

fn saved_digest(store: &Store, relative_path: &Path) -> Result<String, ConfirmationError> {
    let path = store.workspace().root().join(relative_path);
    if check_regular_file(&path)?.is_some() {
        return Err(ConfirmationError::LocalRevisionChanged);
    }
    let mut file = match fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(ConfirmationError::LocalRevisionChanged);
        }
        Err(error) => return Err(Error::from(error).into()),
    };
    let (digest, _) = digest_reader(&mut file, &mut io::sink()).map_err(Error::from)?;
    if check_regular_file(&path)?.is_some() {
        return Err(ConfirmationError::LocalRevisionChanged);
    }
    Ok(digest)
}

fn build_change(
    baseline: &Baseline,
    kind: ChangeKind,
    expected: &RemoteRevision,
    notebook_id: &str,
) -> Change {
    Change {
        kind,
        notebook_id: notebook_id.to_owned(),
        base: Some(expected.clone()),
        revision: SavedRevision {
            title: baseline.title.clone(),
            markdown_digest: baseline.markdown.clone(),
            attachments: vec![],
        },
    }
}

fn recycle_queue_entry(
    baseline: &Baseline,
    intent: &RecycleIntent,
    markdown_digest: &str,
) -> RecycleQueueEntry {
    RecycleQueueEntry {
        note_id: intent.entry.note_id,
        change: build_change(
            baseline,
            ChangeKind::Recycle,
            &intent.expected,
            &intent.expected.notebook_id,
        ),
        approval: outbox::RecycleApproval {
            origin: intent.origin.clone(),
            original_relative_path: intent.entry.original_relative_path.clone(),
            trash_relative_path: intent.entry.trash_relative_path.clone(),
            recycled_at: intent.entry.deleted_at,
            trash_markdown_digest: markdown_digest.to_owned(),
            baseline_digest: intent.baseline_digest.clone(),
        },
        approval_epoch: intent.approval_epoch,
    }
}

fn lifecycle_queue_error(error: outbox::Error) -> ConfirmationError {
    match error {
        outbox::Error::Transition => ConfirmationError::PendingLifecycleOperation,
        error => error.into(),
    }
}

impl LifecycleRequest<'_> {
    fn verify_binding(&self) -> Result<(), Error> {
        self.store.require_active(self.source)?;
        let persisted = self.store.baselines(self.source)?;
        if !persisted.iter().any(|binding| binding == self.baseline) {
            return Err(Error::StaleBinding);
        }
        Ok(())
    }

    fn plan_active(&self, note: CatalogNote, mappings: &[Mapping]) -> Result<Decision, Error> {
        if note.kind != DocumentKind::Markdown || !self.is_unencrypted()? {
            return Ok(Decision::Deferred(DeferredReason::UnsupportedLocalNote));
        }
        let workspace = self.store.workspace();
        let absolute = workspace.resolve_relative_path(&note.relative_path)?;
        if absolute != workspace.root().join(&note.relative_path) {
            return Ok(Decision::Deferred(DeferredReason::LocalPathUnsafe));
        }
        if let Some(reason) = check_regular_file(&absolute)? {
            return Ok(Decision::Deferred(reason));
        }

        let origin = self.origin_mapping(mappings);
        match mapping_at(mappings, &note.relative_path)? {
            None if origin.is_some() && note.relative_path == self.baseline.relative_path => {
                Ok(Decision::Unchanged)
            }
            None => Ok(Decision::Detach(DetachIntent {
                source: self.source.clone(),
                note_id: note.note_id,
                expected: self.remote_baseline(),
                local_path: note.relative_path,
            })),
            Some(destination) if destination.notebook_id == self.baseline.notebook_id => {
                Ok(Decision::Unchanged)
            }
            Some(destination) => self.plan_move(note.relative_path, origin, destination),
        }
    }

    fn plan_move(
        &self,
        local_path: PathBuf,
        origin: Option<&Mapping>,
        destination: &Mapping,
    ) -> Result<Decision, Error> {
        let Some(origin) =
            origin.filter(|mapping| self.baseline.relative_path.starts_with(&mapping.directory))
        else {
            return Ok(Decision::Deferred(DeferredReason::OriginMappingChanged));
        };
        self.store.validate_mapping_path(&origin.directory)?;
        self.store.validate_mapping_path(&destination.directory)?;
        if let Some(reason) =
            self.write_blocker(&[&origin.notebook_id, &destination.notebook_id])?
        {
            return Ok(Decision::Deferred(reason));
        }
        if self.policy.capabilities.move_note != MoveCapability::Conditional {
            return Ok(Decision::Deferred(DeferredReason::CapabilityUnavailable));
        }
        let approval_epoch =
            self.store.writeback_state(self.source)?.map(|state| state.approval_epoch);
        if approval_epoch.is_some()
            && (!self.store.writeback_enabled(self.source, origin)?
                || !self.store.writeback_enabled(self.source, destination)?)
        {
            return Ok(Decision::Deferred(DeferredReason::WritebackDisabled));
        }
        Ok(Decision::Move(MoveIntent {
            source: self.source.clone(),
            note_id: self.baseline.note_id,
            expected: self.remote_baseline(),
            destination_notebook_id: destination.notebook_id.clone(),
            local_path,
            origin: origin.clone(),
            destination: destination.clone(),
            approval_epoch,
        }))
    }

    fn plan_recycled(&self, entry: TrashEntry, mappings: &[Mapping]) -> Result<Decision, Error> {
        if !self.is_unencrypted()? {
            return Ok(Decision::Deferred(DeferredReason::UnsupportedLocalNote));
        }
        let Some(origin) = self.origin_mapping(mappings).filter(|mapping| {
            self.baseline.relative_path.starts_with(&mapping.directory)
                && entry.original_relative_path.starts_with(&mapping.directory)
        }) else {
            return Ok(Decision::Deferred(DeferredReason::OriginMappingChanged));
        };
        self.store.validate_mapping_path(&origin.directory)?;
        if self
            .policy
            .mappings
            .get(&origin.notebook_id)
            .is_none_or(|policy| policy.recycle != RecyclePolicy::Propagate)
        {
            return Ok(Decision::Deferred(DeferredReason::RecyclingDisabled));
        }
        if let Some(reason) = self.write_blocker(&[&origin.notebook_id])? {
            return Ok(Decision::Deferred(reason));
        }
        if self.policy.capabilities.recycle != RecycleCapability::ConditionalRecoverable {
            return Ok(Decision::Deferred(DeferredReason::CapabilityUnavailable));
        }
        let approval_epoch =
            self.store.writeback_state(self.source)?.map(|state| state.approval_epoch);
        if approval_epoch.is_some() && !self.store.writeback_enabled(self.source, origin)? {
            return Ok(Decision::Deferred(DeferredReason::WritebackDisabled));
        }
        if !self.verify_trash_artifact(&entry)? {
            return Ok(Decision::Deferred(DeferredReason::UnverifiedTrash));
        }

        Ok(Decision::Recycle(RecycleIntent {
            source: self.source.clone(),
            expected: self.remote_baseline(),
            entry,
            origin: origin.clone(),
            approval_epoch,
            baseline_digest: blake3::hash(
                &serde_json::to_vec(self.baseline).map_err(crate::store::Error::from)?,
            )
            .to_hex()
            .to_string(),
        }))
    }

    fn write_blocker(&self, notebook_ids: &[&str]) -> Result<Option<DeferredReason>, Error> {
        let expected = self.remote_baseline();
        match self.remote {
            RemoteEvidence::NotListed => return Ok(Some(DeferredReason::RemoteUnconfirmed)),
            RemoteEvidence::AccessRevoked => return Ok(Some(DeferredReason::AccessRevoked)),
            RemoteEvidence::Recycled => return Ok(Some(DeferredReason::RemoteAlreadyRecycled)),
            RemoteEvidence::Active(observed) if *observed != expected => {
                return Ok(Some(DeferredReason::RemoteChanged));
            }
            RemoteEvidence::Active(_) => {}
        }
        for notebook_id in notebook_ids {
            let Some(policy) = self.policy.mappings.get(*notebook_id) else {
                return Ok(Some(DeferredReason::WritebackDisabled));
            };
            if policy.access != NotebookAccess::ReadWrite {
                return Ok(Some(DeferredReason::PermissionDenied));
            }
            if policy.writeback != WritebackPolicy::Enabled {
                return Ok(Some(DeferredReason::WritebackDisabled));
            }
        }
        let unresolved = self
            .store
            .conflicts(self.source)?
            .iter()
            .any(|conflict| conflict.remote.object_id == self.baseline.object_id);
        Ok(unresolved.then_some(DeferredReason::ExistingConflict))
    }

    fn origin_mapping<'a>(&self, mappings: &'a [Mapping]) -> Option<&'a Mapping> {
        mappings.iter().find(|mapping| mapping.notebook_id == self.baseline.notebook_id)
    }

    fn remote_baseline(&self) -> RemoteRevision {
        RemoteRevision {
            notebook_id: self.baseline.notebook_id.clone(),
            object_id: self.baseline.object_id.clone(),
            version: self.baseline.version.clone(),
        }
    }

    fn is_unencrypted(&self) -> Result<bool, Error> {
        Ok(self
            .catalog
            .note_editor_metadata(self.baseline.note_id)?
            .is_some_and(|metadata| metadata.encryption == NoteEncryption::Unencrypted))
    }

    fn verify_trash_artifact(&self, entry: &TrashEntry) -> Result<bool, Error> {
        let Some(file_name) = entry.original_relative_path.file_name() else { return Ok(false) };
        let expected = Path::new(WORKSPACE_METADATA_DIRECTORY_NAME)
            .join(TRASH_DIRECTORY_NAME)
            .join(entry.note_id.to_string())
            .join(file_name);
        if entry.trash_relative_path != expected {
            return Ok(false);
        }
        let workspace = self.store.workspace();
        let resolved = match resolve_trashed_note_path(workspace, self.catalog, entry.note_id) {
            Ok(path) => path,
            Err(
                notora_core::TrashError::MissingTrashEntry { .. }
                | notora_core::TrashError::InvalidTrashPath { .. },
            ) => return Ok(false),
            Err(notora_core::TrashError::Io { source, .. })
                if source.kind() == io::ErrorKind::NotFound =>
            {
                return Ok(false);
            }
            Err(error) => return Err(error.into()),
        };
        Ok(resolved == workspace.root().join(expected) && check_regular_file(&resolved)?.is_none())
    }
}

fn mapping_at<'a>(mappings: &'a [Mapping], path: &Path) -> Result<Option<&'a Mapping>, Error> {
    let mut matching = mappings.iter().filter(|mapping| path.starts_with(&mapping.directory));
    let first = matching.next();
    if matching.next().is_some() {
        return Err(Error::AmbiguousMapping);
    }
    Ok(first)
}

fn check_regular_file(path: &Path) -> Result<Option<DeferredReason>, Error> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(None),
        Ok(_) => Ok(Some(DeferredReason::LocalPathUnsafe)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Ok(Some(DeferredReason::LocalMissing))
        }
        Err(error) => Err(error.into()),
    }
}
