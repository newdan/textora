//! Explicit review of existing local saves before enabling a mapping's outbound work.

mod conflict_write;
pub use conflict_write::{ConflictWrite, enqueue_conflict_write, enqueue_reviewed_conflict};
pub(crate) mod files;
mod observed;
pub(crate) use observed::enable_observed_writeback_locked;
mod simplified_copy;

pub use observed::{
    SavedObservation, capture_observed, capture_observed_for_activation,
    capture_observed_in_mapping, enable_observed_writeback,
};
pub use simplified_copy::{enqueue_reviewed_copy, preserve_simplified_copy};

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use notora_core::{Catalog, CatalogNote, DocumentKind, NoteEncryption, NoteId, WorkspaceId};

use crate::conversion::writeback::FormatBlock;
use uuid::Uuid;

use crate::engine::conflict_copy::{ReviewedCopyRevision, publish_copy_resource};
use crate::engine::{Baseline, ConflictCopy, ConflictCopyError, Resource};
use crate::outbox::{
    self, Change, ChangeKind, Operation, Outbox, Phase, RemoteRevision, SavedRevision,
};
use crate::store::{self, Mapping, Source, Store};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Store(#[from] store::Error),
    #[error(transparent)]
    Catalog(#[from] notora_core::CatalogError),
    #[error(transparent)]
    Queue(#[from] outbox::Error),
    #[error(transparent)]
    Copy(#[from] crate::engine::ConflictCopyError),
    #[error("此笔记本当前没有同步映射")]
    MissingMapping,
    #[error("同步范围或审批状态已变化，请重新预览")]
    StaleReview,
    #[error("所选笔记 {0} 重复或无法通过当前预览入队")]
    InvalidSelection(NoteId),
    #[error("所选笔记 {0} 在当前预览中无法另存副本")]
    InvalidCopySelection(NoteId),
    #[error("请先核对工作区并启用此映射的写入，再批准副本新建")]
    CopyWritebackUnavailable,
    #[error("副本已保存在本机，请在原映射的本地变更预览中选择并确认该副本")]
    CopyReviewRequired,
    #[error("此笔记包含附件，当前服务尚未通过带附件的新建验证")]
    CopyAttachmentsUnavailable,
    #[error("所选笔记 {0} 已变化，请重新预览")]
    CandidateChanged(NoteId),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WritebackReview {
    workspace_id: WorkspaceId,
    source_id: Uuid,
    approval_epoch: Option<Uuid>,
    mapping: Mapping,
    entries: Vec<ReviewEntry>,
    copies_with_attachments: HashSet<NoteId>,
}

impl WritebackReview {
    pub fn mapping(&self) -> &Mapping {
        &self.mapping
    }

    pub fn entries(&self) -> &[ReviewEntry] {
        &self.entries
    }

    pub fn copy_requires_attachments(&self, note_id: NoteId) -> bool {
        self.copies_with_attachments.contains(&note_id)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewEntry {
    pub note_id: NoteId,
    pub title: String,
    pub relative_path: PathBuf,
    pub state: ReviewState,
    // A format block is a diagnostic. This also binds the optional copy to the exact saved revision.
    format_edit: Option<ReviewedChange>,
    // Track whether this review will resume a previous operation or add a missing entry.
    copy_reapproval: Option<CopyApproval<Uuid>>,
}

impl ReviewEntry {
    pub fn is_plain_create(&self) -> bool {
        !self.is_copy_reapproval()
            && matches!(&self.state, ReviewState::Changed(change)
            if change.kind == ReviewChange::Create && change.attachments.is_empty()
                && change.format_limitations == 0)
    }

    pub(crate) fn matches_plain_create(&self, operation: &Operation) -> bool {
        self.note_id == operation.note_id
            && self.title == operation.change.revision.title
            && self.is_plain_create()
            && matches!(&self.state, ReviewState::Changed(change) if change.markdown_digest == operation.change.revision.markdown_digest)
    }

    pub fn can_save_as_new_note(&self) -> bool {
        self.copy_change().is_some()
    }

    pub fn is_copy_reapproval(&self) -> bool {
        self.copy_reapproval.is_some()
    }

    pub fn is_unqueued_copy(&self) -> bool {
        self.copy_reapproval == Some(CopyApproval::Unqueued)
    }

    fn copy_change(&self) -> Option<&ReviewedChange> {
        match &self.state {
            ReviewState::Changed(change)
                if matches!(change.kind, ReviewChange::Edit | ReviewChange::Rename) =>
            {
                Some(change)
            }
            _ => self.format_edit.as_ref(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CopyApproval<T> {
    Unqueued,
    Expired(T),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReviewState {
    Changed(ReviewedChange),
    Unchanged,
    Skipped(SkipReason),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewedChange {
    pub kind: ReviewChange,
    pub format_limitations: usize,
    pub attachments: Vec<ReviewedAttachment>,
    markdown_digest: String,
    modified_seconds: Option<u64>,
    title_revision: u64,
    baseline_digest: Option<String>,
    remote: Option<RemoteRevision>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewedAttachment {
    pub name: String,
    pub relative_path: PathBuf,
    pub size: u64,
    digest: String,
    markdown_targets: Vec<String>,
}

impl From<ReviewedAttachment> for outbox::AttachmentIntent {
    fn from(attachment: ReviewedAttachment) -> Self {
        Self {
            name: attachment.name,
            digest: attachment.digest,
            markdown_targets: attachment.markdown_targets,
            local_path: Some(attachment.relative_path),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewChange {
    Create,
    Edit,
    Rename,
}

impl From<ReviewChange> for ChangeKind {
    fn from(kind: ReviewChange) -> Self {
        match kind {
            ReviewChange::Create => Self::Create,
            ReviewChange::Edit => Self::Edit,
            ReviewChange::Rename => Self::Rename,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SkipReason {
    #[error("仅支持普通 Markdown 笔记")]
    UnsupportedKind,
    #[error("加密笔记不可写回")]
    Encrypted,
    #[error("此笔记包含需要单独处理的本地附件引用")]
    AttachmentReview,
    #[error("{0}与无法安全重建的远端区块重叠")]
    FormatOverlap(FormatBlock),
    #[error("此笔记属于其他映射或已经移动")]
    MappingChanged,
    #[error("此笔记已有其他 Note Station 来源的同步记录")]
    DifferentSourceBinding,
    #[error("此笔记已解除同步跟踪，原远端版本仍保留")]
    DetachedBinding,
    #[error("此笔记有待处理的冲突")]
    ExistingConflict,
    #[error("此副本保留在本机工作区")]
    LocalConflictCopy,
    #[error("副本正文、标题或附件已变化，需恢复所选修订后重新预览")]
    CopyRevisionChanged,
    #[error("副本的附件原件无法从本机存档核对")]
    CopyAttachmentArchiveUnavailable,
    #[error("笔记正在移动、改名或更新索引")]
    LocalTransition,
    #[error("笔记已从原路径移除")]
    MissingFile,
    #[error("文件路径超出工作区或经过符号链接")]
    UnsafePath,
    #[error("无法读取有效的 UTF-8 Markdown")]
    UnreadableFile,
    #[error("正文大小超出 Note Station 预览限制")]
    TooLarge,
}

#[derive(Debug)]
pub struct QueuedSelection {
    pub note_id: NoteId,
    pub operation: Result<Uuid, outbox::Error>,
}

pub fn preview(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    notebook_id: &str,
) -> Result<WritebackReview, Error> {
    preview_with_saved_text(store, catalog, source, notebook_id, |_, _| {})
}

pub(crate) fn preview_with_saved_text(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    notebook_id: &str,
    mut inspect: impl FnMut(&ReviewEntry, &str),
) -> Result<WritebackReview, Error> {
    store.require_active(source)?;
    let approval_epoch = store.writeback_state(source)?.map(|state| state.approval_epoch);
    let mapping = resolve_mapping(store, source, notebook_id)?;
    let inspector =
        Inspector::for_explicit_review(store, catalog, source, &mapping, approval_epoch)?;
    let mut entries = Vec::new();
    let mut copies_with_attachments = HashSet::new();
    for note in catalog
        .active_notes()?
        .into_iter()
        .filter(|note| is_mapped_note(&mapping, &note.relative_path))
    {
        let inspected = inspector.inspect(note)?;
        if let Some(markdown) = &inspected.markdown {
            inspect(&inspected.entry, markdown);
        }
        if inspector.copy_requires_attachments(&inspected) {
            copies_with_attachments.insert(inspected.entry.note_id);
        }
        entries.push(inspected.entry);
    }
    Ok(WritebackReview {
        workspace_id: store.workspace().manifest().workspace_id,
        source_id: source.id,
        approval_epoch,
        mapping,
        entries,
        copies_with_attachments,
    })
}

/// Revalidate every selected entry before publishing any outbox work. Each subsequent queue
/// commit reports its own result so a caller can retry just the entries that failed to queue.
pub fn enqueue_selection(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    review: &WritebackReview,
    selected: &[NoteId],
) -> Result<Vec<QueuedSelection>, Error> {
    enqueue_review(store, catalog, source, review, selected, ReviewScope::Individual)
}

/// Enqueue only previously unbound plain notes. Never reapprove a pending operation in bulk.
pub fn enqueue_existing_notes(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    review: &WritebackReview,
    selected: &[NoteId],
) -> Result<Vec<QueuedSelection>, Error> {
    enqueue_review(store, catalog, source, review, selected, ReviewScope::NewPlainNotes)
}

#[derive(PartialEq)]
enum ReviewScope {
    Individual,
    NewPlainNotes,
}

fn enqueue_review(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    review: &WritebackReview,
    selected: &[NoteId],
    scope: ReviewScope,
) -> Result<Vec<QueuedSelection>, Error> {
    let lease = store.acquire_writer()?;
    enqueue_review_locked(store, catalog, source, review, selected, scope, &lease)
}

fn enqueue_review_locked(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    review: &WritebackReview,
    selected: &[NoteId],
    scope: ReviewScope,
    lease: &store::WriterLease,
) -> Result<Vec<QueuedSelection>, Error> {
    store.require_writer_lease(lease)?;
    let candidates = reviewed_entries(review, selected)?;
    store.require_active(source)?;
    let approval_epoch = store.writeback_state(source)?.map(|state| state.approval_epoch);
    if review.workspace_id != store.workspace().manifest().workspace_id
        || review.source_id != source.id
        || review.approval_epoch != approval_epoch
        || resolve_mapping(store, source, &review.mapping.notebook_id).map_err(
            |error| match error {
                Error::MissingMapping => Error::StaleReview,
                other => other,
            },
        )? != review.mapping
    {
        return Err(Error::StaleReview);
    }
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    if scope == ReviewScope::NewPlainNotes
        && (!review.mapping.directory.as_os_str().is_empty()
            || !store.mappings_reviewed(source)?
            || !store.writeback_enabled(source, &review.mapping)?
            || candidates.iter().any(|entry| !entry.is_plain_create()))
    {
        return Err(Error::StaleReview);
    }
    if candidates.iter().any(|candidate| candidate.is_copy_reapproval())
        && !store.writeback_enabled(source, &review.mapping)?
    {
        return Err(Error::CopyWritebackUnavailable);
    }
    let inspector =
        Inspector::for_explicit_review(store, catalog, source, &review.mapping, approval_epoch)?;
    let changes = candidates
        .into_iter()
        .map(|candidate| inspector.stage_reviewed_change(candidate))
        .collect::<Result<Vec<_>, _>>()?;
    let outbox = Outbox::open(store)?;
    let latest = latest_operations(&outbox, source)?;
    if scope == ReviewScope::NewPlainNotes && selected.iter().any(|id| latest.contains_key(id)) {
        return Err(Error::StaleReview);
    }
    Ok(queue_changes(
        &outbox,
        source,
        &review.mapping,
        changes,
        &latest,
        SelectionOrigin::Explicit,
        approval_epoch,
    ))
}

#[derive(Clone, Copy)]
enum SelectionOrigin {
    Explicit,
    ObservedSave,
}

pub(crate) struct StagedSave {
    pub(crate) note_id: NoteId,
    pub(crate) change: Change,
    pub(crate) modified_seconds: Option<u64>,
    edit_path: Option<PathBuf>,
}

fn queue_changes(
    outbox: &Outbox<'_>,
    source: &Source,
    mapping: &Mapping,
    changes: Vec<StagedSave>,
    latest: &HashMap<NoteId, Operation>,
    origin: SelectionOrigin,
    approval_epoch: Option<Uuid>,
) -> Vec<QueuedSelection> {
    changes
        .into_iter()
        .filter_map(|StagedSave { note_id, change, edit_path, modified_seconds }| {
            let previous = latest.get(&note_id);
            let needs_create_review = change.kind == ChangeKind::Create
                && previous.is_some_and(|previous| {
                    previous.change.kind == ChangeKind::Create
                        && previous.create_directory.as_deref() != Some(mapping.directory.as_path())
                });
            let needs_approval = needs_create_review
                || previous
                    .is_some_and(|previous| previous.needs_approval_in_epoch(approval_epoch));
            if needs_approval && matches!(origin, SelectionOrigin::ObservedSave) {
                return None;
            }
            let previous_result = match previous {
                Some(previous)
                    if previous.phase != Phase::BaseChanged
                        && !needs_approval
                        && previous.edit_path == edit_path
                        && previous.change == change
                        && (matches!(origin, SelectionOrigin::ObservedSave)
                            || previous.phase != Phase::Queued) =>
                {
                    Some(Ok(previous.id))
                }
                _ => None,
            };
            if matches!(origin, SelectionOrigin::ObservedSave) && previous_result.is_some() {
                return None;
            }
            let operation = previous_result.unwrap_or_else(|| {
                let approval = match origin {
                    SelectionOrigin::Explicit => outbox::MappingApproval::Review(mapping),
                    SelectionOrigin::ObservedSave => outbox::MappingApproval::Observed(mapping),
                };
                outbox
                    .enqueue_approved(
                        source,
                        note_id,
                        change,
                        Some(approval),
                        edit_path,
                        modified_seconds,
                    )
                    .map(|queued| queued.id)
            });
            if matches!(origin, SelectionOrigin::ObservedSave)
                && matches!(operation, Err(outbox::Error::ApprovalRequired))
            {
                return None;
            }
            Some(QueuedSelection { note_id, operation })
        })
        .collect()
}

fn latest_operations(
    outbox: &Outbox<'_>,
    source: &Source,
) -> Result<HashMap<NoteId, Operation>, outbox::Error> {
    Ok(outbox
        .operations(source)?
        .into_iter()
        .map(|operation| (operation.note_id, operation))
        .collect())
}

fn reviewed_entries<'a>(
    review: &'a WritebackReview,
    selected: &[NoteId],
) -> Result<Vec<&'a ReviewEntry>, Error> {
    let by_id: HashMap<_, _> = review.entries.iter().map(|entry| (entry.note_id, entry)).collect();
    let mut unique = HashSet::with_capacity(selected.len());
    selected
        .iter()
        .map(|note_id| {
            by_id
                .get(note_id)
                .copied()
                .filter(|entry| {
                    unique.insert(*note_id) && matches!(entry.state, ReviewState::Changed(_))
                })
                .ok_or(Error::InvalidSelection(*note_id))
        })
        .collect()
}

pub(crate) fn stage_first_creates(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    review: &WritebackReview,
    selected: &[NoteId],
) -> Result<Vec<StagedSave>, Error> {
    let inspector = Inspector::for_explicit_review(
        store,
        catalog,
        source,
        &review.mapping,
        review.approval_epoch,
    )?;
    reviewed_entries(review, selected)?
        .into_iter()
        .map(|entry| {
            if !entry.is_plain_create() {
                return Err(Error::InvalidSelection(entry.note_id));
            }
            inspector.stage_reviewed_change(entry)
        })
        .collect()
}

struct Inspector<'a> {
    store: &'a Store,
    catalog: &'a Catalog,
    source: &'a Source,
    mapping: &'a Mapping,
    baselines: HashMap<NoteId, Baseline>,
    other_source_bindings: HashSet<NoteId>,
    detached: HashSet<NoteId>,
    conflicts: HashSet<NoteId>,
    conflict_copies: HashSet<NoteId>,
    copies_to_reapprove: HashMap<NoteId, CopyApproval<Box<Operation>>>,
    include_restored_merge_resources: bool,
    transitioning: HashSet<NoteId>,
}

struct InspectedNote {
    entry: ReviewEntry,
    markdown: Option<String>,
}

impl<'a> Inspector<'a> {
    fn new(
        store: &'a Store,
        catalog: &'a Catalog,
        source: &'a Source,
        mapping: &'a Mapping,
    ) -> Result<Self, Error> {
        let baselines = store
            .baselines(source)?
            .into_iter()
            .map(|baseline| (baseline.note_id, baseline))
            .collect();
        let detached = store.detached_note_ids(source)?;
        let conflict_copies = store.local_conflict_copy_note_ids()?;
        let conflicts = store
            .conflicts(source)?
            .into_iter()
            .map(|conflict| {
                conflict.base.map_or(conflict.remote.note_id, |baseline| baseline.note_id)
            })
            .collect();
        let mut transitioning = store.pending_publication_note_ids()?;
        transitioning.extend(
            catalog
                .unfinished_note_path_operations()?
                .into_iter()
                .map(|operation| operation.note_id),
        );
        Ok(Self {
            store,
            catalog,
            source,
            mapping,
            baselines,
            other_source_bindings: store.notes_bound_to_other_sources(source)?,
            detached,
            conflicts,
            conflict_copies,
            copies_to_reapprove: HashMap::new(),
            include_restored_merge_resources: false,
            transitioning,
        })
    }

    fn for_explicit_review(
        store: &'a Store,
        catalog: &'a Catalog,
        source: &'a Source,
        mapping: &'a Mapping,
        approval_epoch: Option<Uuid>,
    ) -> Result<Self, Error> {
        let mut inspector = Self::new(store, catalog, source, mapping)?;
        inspector.include_restored_merge_resources = true;
        if approval_epoch.is_none() || inspector.conflict_copies.is_empty() {
            return Ok(inspector);
        }
        let mut unqueued = store.published_outbound_copy_ids(source, mapping)?;
        for operation in Outbox::existing_operations(store, source)? {
            unqueued.remove(&operation.note_id);
            if inspector.conflict_copies.contains(&operation.note_id)
                && operation.matches_create_mapping(mapping)
                && operation.needs_approval_in_epoch(approval_epoch)
            {
                inspector
                    .copies_to_reapprove
                    .insert(operation.note_id, CopyApproval::Expired(Box::new(operation)));
            }
        }
        inspector
            .copies_to_reapprove
            .extend(unqueued.into_iter().map(|note_id| (note_id, CopyApproval::Unqueued)));
        Ok(inspector)
    }

    fn inspect(&self, note: CatalogNote) -> Result<InspectedNote, Error> {
        let skipped = |reason| Ok(InspectedNote::new(&note, ReviewState::Skipped(reason), None));
        if note.kind != DocumentKind::Markdown
            || DocumentKind::from_path(&note.relative_path) != Some(DocumentKind::Markdown)
        {
            return skipped(SkipReason::UnsupportedKind);
        }
        if self.other_source_bindings.contains(&note.note_id) {
            return skipped(SkipReason::DifferentSourceBinding);
        }
        if self.detached.contains(&note.note_id) {
            return skipped(SkipReason::DetachedBinding);
        }
        if self.conflicts.contains(&note.note_id) {
            return skipped(SkipReason::ExistingConflict);
        }
        let copy_reapproval = self.copies_to_reapprove.get(&note.note_id);
        if self.conflict_copies.contains(&note.note_id) && copy_reapproval.is_none() {
            return skipped(SkipReason::LocalConflictCopy);
        }
        if self.transitioning.contains(&note.note_id) {
            return skipped(SkipReason::LocalTransition);
        }
        let baseline = self.baselines.get(&note.note_id);
        if baseline.is_some_and(|baseline| baseline.notebook_id != self.mapping.notebook_id) {
            return skipped(SkipReason::MappingChanged);
        }
        let Some(metadata) = self.catalog.note_editor_metadata(note.note_id)? else {
            return skipped(SkipReason::LocalTransition);
        };
        if metadata.encryption == NoteEncryption::Encrypted {
            return skipped(SkipReason::Encrypted);
        }
        let snapshot =
            match files::read_markdown_snapshot(self.store.workspace(), &note.relative_path) {
                Ok(snapshot) => snapshot,
                Err(reason) => return skipped(reason),
            };
        if let Some(approval) = copy_reapproval {
            return self.inspect_copy_reapproval(
                &note,
                metadata.title_revision,
                snapshot,
                approval,
            );
        }
        let restored = match baseline.filter(|_| self.include_restored_merge_resources) {
            Some(baseline) => self.store.restored_merge_resources(self.source, baseline)?,
            None => Vec::new(),
        };
        classify(
            self.store,
            &self.mapping.directory,
            note,
            baseline,
            &restored,
            metadata.title_revision,
            snapshot,
        )
    }

    fn inspect_copy_reapproval(
        &self,
        note: &CatalogNote,
        title_revision: u64,
        snapshot: files::MarkdownSnapshot,
        approval: &CopyApproval<Box<Operation>>,
    ) -> Result<InspectedNote, Error> {
        let files::MarkdownSnapshot { markdown, modified_at } = snapshot;
        let copy =
            ConflictCopy { note_id: note.note_id, relative_path: note.relative_path.clone() };
        let changed = || {
            Ok(InspectedNote::new(
                note,
                ReviewState::Skipped(SkipReason::CopyRevisionChanged),
                None,
            ))
        };
        let revision = match self.store.reviewed_copy_revision(self.catalog, self.source, &copy) {
            Ok(revision) => revision,
            Err(ConflictCopyError::CopyUnavailable) => {
                return Ok(InspectedNote::new(
                    note,
                    ReviewState::Skipped(SkipReason::LocalConflictCopy),
                    None,
                ));
            }
            Err(ConflictCopyError::LocalChanged) => return changed(),
            Err(error) => return Err(error.into()),
        };
        let digest = blake3::hash(markdown.as_bytes());
        if matches!(approval, CopyApproval::Expired(operation) if revision.saved != operation.change.revision)
            || digest.to_hex().as_str() != revision.saved.markdown_digest
        {
            return changed();
        }
        let attachments = match review_copy_attachments(self.store, &revision) {
            Ok(attachments) => attachments,
            Err(reason) => return Ok(InspectedNote::new(note, ReviewState::Skipped(reason), None)),
        };
        let change = ReviewedChange {
            kind: ReviewChange::Create,
            format_limitations: 0,
            attachments,
            modified_seconds: revision_modified_seconds(note, digest, modified_at),
            markdown_digest: revision.saved.markdown_digest,
            title_revision,
            baseline_digest: None,
            remote: None,
        };
        let mut inspected = InspectedNote::new(note, ReviewState::Changed(change), Some(markdown));
        inspected.entry.copy_reapproval = Some(match approval {
            CopyApproval::Unqueued => CopyApproval::Unqueued,
            CopyApproval::Expired(operation) => CopyApproval::Expired(operation.id),
        });
        Ok(inspected)
    }

    fn copy_requires_attachments(&self, inspected: &InspectedNote) -> bool {
        let entry = &inspected.entry;
        let (Some(change), Some(markdown), Some(baseline)) = (
            entry.copy_change(),
            inspected.markdown.as_deref(),
            self.baselines.get(&entry.note_id),
        ) else {
            return false;
        };
        // Only offer a plain-text copy if its full projection can be checked.
        simplified_copy::requires_copy_attachments(
            self.store,
            &entry.relative_path,
            baseline,
            markdown,
            change,
        )
        .unwrap_or(true)
    }

    fn stage_reviewed_change(&self, expected: &ReviewEntry) -> Result<StagedSave, Error> {
        let changed = || Error::CandidateChanged(expected.note_id);
        let note = self
            .catalog
            .active_note(expected.note_id)?
            .filter(|note| is_mapped_note(self.mapping, &note.relative_path))
            .ok_or_else(changed)?;
        let captured = self.inspect(note)?;
        if captured.entry != *expected {
            return Err(changed());
        }
        let ReviewState::Changed(change) = captured.entry.state else { return Err(changed()) };
        let markdown = captured.markdown.ok_or_else(changed)?;
        if expected.is_copy_reapproval() {
            restore_missing_copy_attachments(self.store, expected.note_id, &change.attachments)?;
        }
        let attachments =
            files::stage_attachments(self.store, change.attachments)?.ok_or_else(changed)?;
        if !attachments.is_empty() {
            let current =
                files::read_markdown(self.store.workspace(), &captured.entry.relative_path)
                    .map_err(|_| changed())?;
            if blake3::hash(current.as_bytes()).to_hex().as_str() != change.markdown_digest {
                return Err(changed());
            }
        }
        let markdown_digest = self.store.put_object(markdown.as_bytes())?;
        let edit_path = self
            .baselines
            .get(&expected.note_id)
            .filter(|base| {
                moved_within_workspace(&self.mapping.directory, base, &expected.relative_path)
            })
            .map(|_| expected.relative_path.clone());
        Ok(StagedSave {
            note_id: expected.note_id,
            modified_seconds: change.modified_seconds,
            edit_path,
            change: Change {
                kind: change.kind.into(),
                notebook_id: self.mapping.notebook_id.clone(),
                base: change.remote,
                revision: SavedRevision {
                    title: captured.entry.title,
                    markdown_digest,
                    attachments,
                },
            },
        })
    }
}

impl InspectedNote {
    fn new(note: &CatalogNote, state: ReviewState, markdown: Option<String>) -> Self {
        Self {
            entry: ReviewEntry {
                note_id: note.note_id,
                title: note.title.clone(),
                relative_path: note.relative_path.clone(),
                state,
                format_edit: None,
                copy_reapproval: None,
            },
            markdown,
        }
    }
}

fn review_copy_attachments(
    store: &Store,
    revision: &ReviewedCopyRevision,
) -> Result<Vec<ReviewedAttachment>, SkipReason> {
    let archived: HashMap<_, _> =
        revision.resources.iter().map(|file| (&file.relative_path, file)).collect();
    revision
        .saved
        .attachments
        .iter()
        .map(|attachment| {
            let relative_path =
                attachment.local_path.as_ref().ok_or(SkipReason::AttachmentReview)?;
            let size = match files::capture_attachment(
                store.workspace(),
                relative_path,
                &mut std::io::sink(),
            ) {
                Ok((digest, size)) if digest == attachment.digest => size,
                Ok(_) => return Err(SkipReason::CopyRevisionChanged),
                Err(SkipReason::MissingFile) => {
                    let file = archived
                        .get(relative_path)
                        .filter(|file| file.digest == attachment.digest)
                        .ok_or(SkipReason::CopyAttachmentArchiveUnavailable)?;
                    if !store.object_is_cached(&file.digest, file.size)
                        || store.copy_object(&file.digest, &mut std::io::sink()).is_err()
                    {
                        return Err(SkipReason::CopyAttachmentArchiveUnavailable);
                    }
                    file.size
                }
                Err(reason) => return Err(reason),
            };
            Ok(ReviewedAttachment {
                name: attachment.name.clone(),
                relative_path: relative_path.clone(),
                size,
                digest: attachment.digest.clone(),
                markdown_targets: attachment.markdown_targets.clone(),
            })
        })
        .collect()
}

fn restore_missing_copy_attachments(
    store: &Store,
    note_id: NoteId,
    attachments: &[ReviewedAttachment],
) -> Result<(), Error> {
    for file in attachments {
        let path = store.workspace().root().join(&file.relative_path);
        if !path.symlink_metadata().is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            continue;
        }
        let resource = Resource {
            name: file.name.clone(),
            relative_path: file.relative_path.clone(),
            digest: file.digest.clone(),
            size: file.size,
        };
        match publish_copy_resource(store, note_id, &resource) {
            Err(ConflictCopyError::DestinationOccupied) => {
                return Err(Error::CandidateChanged(note_id));
            }
            result => result?,
        }
    }
    Ok(())
}

fn moved_within_workspace(mapped: &Path, baseline: &Baseline, path: &Path) -> bool {
    mapped.as_os_str().is_empty() && baseline.relative_path.parent() != path.parent()
}

fn revision_modified_seconds(
    note: &CatalogNote,
    digest: blake3::Hash,
    file_modified_at: Option<std::time::SystemTime>,
) -> Option<u64> {
    // External edits can reach review before the workspace scanner updates the catalog.
    let modified =
        if note.content_hash == digest.as_bytes() { note.modified_at } else { file_modified_at? };
    let seconds = modified.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    (seconds > 0).then_some(seconds)
}

fn classify(
    store: &Store,
    mapped_directory: &Path,
    note: CatalogNote,
    baseline: Option<&Baseline>,
    restored: &[Resource],
    title_revision: u64,
    snapshot: files::MarkdownSnapshot,
) -> Result<InspectedNote, Error> {
    let files::MarkdownSnapshot { markdown, modified_at } = snapshot;
    let digest = blake3::hash(markdown.as_bytes());
    let markdown_digest = digest.to_hex().to_string();
    let markdown_changed =
        baseline.is_none_or(|baseline| baseline.expected_local_markdown() != markdown_digest);
    let attachments = match files::inspect_attachments(
        store.workspace(),
        mapped_directory,
        &note.relative_path,
        &markdown,
        baseline,
        restored,
        markdown_changed,
    ) {
        Ok(attachments) => attachments,
        Err(reason) => {
            return Ok(InspectedNote::new(&note, ReviewState::Skipped(reason), None));
        }
    };
    let kind = match baseline {
        None => ReviewChange::Create,
        Some(_) if markdown_changed || !attachments.is_empty() => ReviewChange::Edit,
        Some(baseline) if baseline.expected_local_title() != note.title => ReviewChange::Rename,
        Some(base)
            if moved_within_workspace(mapped_directory, base, &note.relative_path)
                && crate::outbound_projection::expected_path_tags(
                    store,
                    base,
                    mapped_directory,
                    &note.relative_path,
                )?
                .is_some() =>
        {
            ReviewChange::Edit
        }
        Some(_) => return Ok(InspectedNote::new(&note, ReviewState::Unchanged, None)),
    };
    let baseline_digest = baseline
        .map(|baseline| {
            serde_json::to_vec(baseline).map(|record| blake3::hash(&record).to_hex().to_string())
        })
        .transpose()
        .map_err(store::Error::from)?;
    let remote = baseline.map(|baseline| RemoteRevision {
        notebook_id: baseline.notebook_id.clone(),
        object_id: baseline.object_id.clone(),
        version: baseline.version.clone(),
    });
    let change = ReviewedChange {
        kind,
        format_limitations: baseline.map_or(0, |baseline| baseline.format_limitations),
        attachments,
        modified_seconds: revision_modified_seconds(&note, digest, modified_at),
        markdown_digest,
        title_revision,
        baseline_digest,
        remote,
    };
    if kind == ReviewChange::Edit
        && let Some(baseline) = baseline.filter(|baseline| baseline.format_limitations > 0)
        && let Some(block) = format_block(store, baseline, &markdown, &change)
    {
        let mut skipped = InspectedNote::new(
            &note,
            ReviewState::Skipped(SkipReason::FormatOverlap(block)),
            Some(markdown),
        );
        skipped.entry.format_edit = Some(change);
        return Ok(skipped);
    }
    Ok(InspectedNote::new(&note, ReviewState::Changed(change), Some(markdown)))
}

fn format_block(
    store: &Store,
    baseline: &Baseline,
    markdown: &str,
    change: &ReviewedChange,
) -> Option<FormatBlock> {
    let intents = change.attachments.iter().cloned().map(Into::into).collect::<Vec<_>>();
    crate::outbound_projection::find_format_block(
        store,
        baseline,
        markdown,
        &change.markdown_digest,
        &intents,
    )
}

fn resolve_mapping(store: &Store, source: &Source, notebook_id: &str) -> Result<Mapping, Error> {
    let mapping = store
        .mappings(source)?
        .into_iter()
        .find(|mapping| mapping.notebook_id == notebook_id)
        .ok_or(Error::MissingMapping)?;
    store.validate_mapping_path(&mapping.directory)?;
    Ok(mapping)
}

fn is_mapped_note(mapping: &Mapping, path: &Path) -> bool {
    mapping.contains_note_path(path)
}

#[cfg(test)]
mod tests;
