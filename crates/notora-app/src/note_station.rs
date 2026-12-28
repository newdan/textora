//! Note Station background jobs and the immutable settings snapshot.

mod conflict_editor;
mod credential_vault;
mod existing_notes;
pub(crate) mod review;
mod worker;

pub(crate) use conflict_editor::image_resource_directory;
#[cfg(test)]
pub(crate) use credential_vault::ReplayCredentialVault;
#[cfg(all(test, target_os = "windows"))]
pub(crate) use credential_vault::remove_native_fixture_credential;
pub(crate) use existing_notes::ExistingNotes;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant, SystemTime};

use notora_core::NoteId;
use notora_sync::conflict::{ConflictResolutionBlock, ConflictVersion};
use notora_sync::engine::{
    Baseline, ConflictRemoteState, DetachedNoteAttachments, Disposition, Item, ItemState, Listing,
    NoteStage, Progress, PullControl, Resource,
};
use notora_sync::legacy_import::{LegacyPreview, ManualLegacyCandidate};
use notora_sync::outbox::ChangeKind;
use notora_sync::store::{LegacyDecision, Mapping};
use notora_sync::synology::{Notebook, NotebookAccess, NotebookKind};
use notora_sync::write_dispatch::{FirstUpload, LocalPendingReason, WriteProgress, WriteStage};
use notora_sync::write_settings::WritebackPreference;
use notora_sync::writeback_lifecycle::{DetachIntent, MoveIntent, RecycleReviewEntry};
use notora_sync::writeback_review::{ReviewEntry, ReviewState, SavedObservation, WritebackReview};
use ui::core::widget::SensitiveText;

use crate::product::NotoraProductEventSender;
use crate::workspace_controller::ActiveWorkspace;

const POLL_INTERVAL: Duration = Duration::from_secs(10 * 60);
const FIRST_RECONNECT_DELAY: Duration = Duration::from_secs(15);
const SAVED_SYNC_DELAY: Duration = Duration::from_secs(2);
const DISCONNECTING_MESSAGE: &str = "正在断开连接，等待同步任务结束。";
pub(crate) const MOVE_LOCAL_CHANGES_REVIEW: &str =
    "未发送的正文和附件会保留。移动完成后，请到目标映射的「本地变更」另行审批。";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirstUploadPreview {
    pub id: uuid::Uuid,
    pub plan: FirstUpload,
    pub downloads: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FirstTransfer {
    Upload,
    Merge,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SyncAction {
    Connect {
        server: String,
        account: String,
        password: SensitiveText,
        otp: SensitiveText,
        remember: RememberLogin,
    },
    Disconnect,
    SelectNotebook(String),
    SwitchNotebook {
        expected_notebook_id: String,
        notebook_id: String,
    },
    RemoveNotebook(String),
    SetWritebackEnabled {
        source_id: uuid::Uuid,
        mapping: Mapping,
        enabled: bool,
    },
    SetAutomatic(bool),
    Preview,
    ConfirmFirst {
        transfer: FirstTransfer,
        preview_id: uuid::Uuid,
        copies: Vec<NoteId>,
    },
    Adopt(LegacyCandidate),
    InspectLegacy {
        object_id: String,
        path: PathBuf,
    },
    AdoptManual(Box<ManualLegacySelection>),
    SetLegacyDecision {
        object_id: String,
        decision: LegacyDecision,
    },
    Pull,
    PullAutomatically,
    Retry(String),
    RetryFailed,
    RetrySaved {
        source_id: uuid::Uuid,
        object_ids: HashSet<String>,
    },
    ResumeScopedPull,
    Pause,
    OpenCenter,
    OpenNote(NoteId),
    CheckLocalAttachments,
    OpenAttachment(PathBuf),
    RestoreAttachment(PathBuf),
    ExportConflict(String),
    InspectConflict(String),
    DismissConflict,
    ApplyReview(Arc<review::Batch>),
    PreserveConflictCopy(ConflictVersion),
    ReviewDetach(String),
    ConfirmDetach(Box<DetachIntent>),
    DismissDetach,
    ReviewMove(String),
    ConfirmMove(Box<MoveReview>),
    DismissMove,
    PreviewRecycleBatch,
    DismissRecycleBatch,
    PreviewLocalChanges(String),
    QueueExistingNotes {
        review: Arc<WritebackReview>,
        selected: Vec<NoteId>,
    },
    QueueLocalChanges {
        review: Arc<WritebackReview>,
        selected: Vec<NoteId>,
    },
    PreserveSimplifiedCopy {
        review: Arc<WritebackReview>,
        note_id: NoteId,
    },
    QueueReviewedCopy {
        review: Arc<WritebackReview>,
        note_id: NoteId,
    },
    DismissLocalChanges,
    QueueConflictWrite {
        version: ConflictVersion,
        choice: notora_sync::writeback_review::ConflictWrite,
    },
    ResolveConflict {
        version: ConflictVersion,
        choice: notora_sync::engine::ConflictResolution,
    },
    ExportDiagnostics,
    OpenConflictDocument {
        version: ConflictVersion,
        document: ConflictDocumentKind,
    },
    SaveMergeDraft {
        version: ConflictVersion,
        expected: Option<uuid::Uuid>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RememberLogin {
    Unchanged,
    Enable,
    Disable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictDocumentKind {
    Local,
    Remote,
    Draft,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictReview {
    pub comparison: Option<Arc<review::Comparison>>,
    pub title: String,
    pub latest: ConflictVersion,
    pub state: ConflictReviewState,
    pub history: Vec<ConflictVersion>,
    pub local_title: Option<String>,
    pub local_resolution_block: Option<ConflictResolutionBlock>,
    pub draft_revision: Option<uuid::Uuid>,
    pub working_file: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MoveReview {
    pub intent: MoveIntent,
    pub previous_path: PathBuf,
    pub markdown_digest: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictReviewState {
    Current(ConflictRemoteState),
    Historical(ConflictRemoteState),
}

impl ConflictReviewState {
    pub fn is_current(self) -> bool {
        matches!(self, Self::Current(_))
    }

    pub fn remote(self) -> ConflictRemoteState {
        match self {
            Self::Current(remote) | Self::Historical(remote) => remote,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SyncPhase {
    #[default]
    Idle,
    Authenticating,
    WaitingWorkspace,
    Disconnecting,
    Listing,
    Transferring {
        completed: usize,
        total: usize,
    },
    Note {
        notebook_id: String,
        title: String,
        activity: NoteActivity,
    },
    Paused,
    WaitingNetwork,
    WaitingServer {
        retry_after: Option<Duration>,
    },
    WaitingLogin,
    WaitingOtp,
}

impl SyncPhase {
    pub(super) fn from_pull_progress(progress: Progress<'_>) -> Option<Self> {
        Some(match progress {
            Progress::Enumerating => Self::Listing,
            Progress::Transferring { completed, total } => Self::Transferring { completed, total },
            Progress::Note { notebook_id, title, stage } => Self::Note {
                notebook_id: notebook_id.to_owned(),
                title: title.to_owned(),
                activity: NoteActivity::Pull(stage),
            },
            Progress::AttachmentPublished { .. } => return None,
        })
    }
}

impl From<WriteProgress<'_>> for SyncPhase {
    fn from(progress: WriteProgress<'_>) -> Self {
        Self::Note {
            notebook_id: progress.notebook_id.to_owned(),
            title: progress.title.to_owned(),
            activity: NoteActivity::Write { kind: progress.kind, stage: progress.stage },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoteActivity {
    Pull(NoteStage),
    Write { kind: ChangeKind, stage: WriteStage },
}

impl NoteActivity {
    pub(crate) fn label(self) -> String {
        match self {
            Self::Pull(NoteStage::Reading) => "正在读取笔记".to_owned(),
            Self::Pull(NoteStage::Attachment { received, size: Some(size) }) => {
                format!("下载附件 {received}/{size} 字节")
            }
            Self::Pull(NoteStage::Attachment { received, size: None }) => {
                format!("已下载 {received} 字节")
            }
            Self::Pull(NoteStage::Applying) => "正在应用笔记".to_owned(),
            Self::Write { stage: WriteStage::Preflight, .. } => "正在核对远端版本".to_owned(),
            Self::Write { stage: WriteStage::UploadingAttachments { sent, size }, .. } => {
                format!("上传附件 {sent}/{size} 字节")
            }
            Self::Write { stage: WriteStage::ReadingBack, .. } => "正在回读写入结果".to_owned(),
            Self::Write { stage: WriteStage::Applying, .. } => "正在更新同步基线".to_owned(),
            Self::Write { stage: WriteStage::Submitting, kind } => {
                let operation = match kind {
                    ChangeKind::Create => "新建",
                    ChangeKind::Edit => "编辑",
                    ChangeKind::Rename => "重命名",
                    ChangeKind::Move => "跨笔记本移动",
                    ChangeKind::Recycle => "回收",
                };
                format!("正在提交{operation}")
            }
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncView {
    pub workspace_open: bool,
    pub workspace_name: String,
    pub workspace_key: Option<(notora_core::WorkspaceId, u64)>,
    pub(crate) source_generation: Option<uuid::Uuid>,
    pub server: String,
    pub account: String,
    pub automatic: bool,
    pub remember_available: bool,
    pub remembered: bool,
    pub connected: bool,
    pub busy: bool,
    pub diagnostics_available: bool,
    pub phase: SyncPhase,
    pub message: String,
    pub notebooks: Arc<Vec<Notebook>>,
    pub(crate) visible_notebooks: Option<Arc<HashSet<String>>>,
    pub mappings: Arc<Vec<Mapping>>,
    pub(crate) editable_notebooks: Arc<HashSet<String>>,
    pub mapping_writeback: Arc<Vec<MappingWriteSetting>>,
    pub items: Arc<Vec<Item>>,
    pub baselines: Arc<Vec<Baseline>>,
    pub(crate) merge_attachments: Arc<HashMap<NoteId, Vec<Resource>>>,
    pub(crate) detached_attachments: Arc<HashMap<NoteId, DetachedNoteAttachments>>,
    pub(crate) detached_note_publications: Arc<HashMap<NoteId, PublishedDetachedNote>>,
    pub attachment_issues: Arc<HashMap<PathBuf, AttachmentIssue>>,
    pub preview: Option<usize>,
    pub first_upload: Option<Arc<FirstUploadPreview>>,
    pub mappings_reviewed: bool,
    pub write_review_required: bool,
    pub legacy_candidates: Arc<Vec<LegacyCandidate>>,
    pub manual_legacy_selection: Option<ManualLegacySelection>,
    pub last_success: Option<SystemTime>,
    pub(crate) full_pull_failure: Option<String>,
    pub conflict_review: Option<ConflictReview>,
    pub(crate) review: review::ReviewState,
    pub(crate) active_conflict_ids: Arc<HashSet<String>>,
    pub conflict_history_ids: Arc<Vec<String>>,
    pub detach_preview: Option<DetachIntent>,
    pub move_candidates: Arc<HashSet<String>>,
    pub move_preview: Option<MoveReview>,
    pub recycle_preview: Option<Arc<[RecycleReviewEntry]>>,
    pub local_changes: Option<Arc<WritebackReview>>,
    pub outbox: OutboxView,
}

#[derive(Default)]
struct PullItemCounts {
    applied: usize,
    failed: usize,
    conflicts: usize,
    pending: usize,
    skipped: SkippedNotes,
}

impl PullItemCounts {
    fn from_items(items: &[Item]) -> Self {
        let mut counts = Self::default();
        for item in items {
            match &item.state {
                ItemState::Applied => counts.applied += 1,
                ItemState::Failed(_) => counts.failed += 1,
                ItemState::Conflict => counts.conflicts += 1,
                ItemState::Skipped(disposition) => counts.skipped.record_disposition(*disposition),
                ItemState::LegacyIgnored => counts.skipped.legacy_ignored += 1,
                state if state.requires_attention() => counts.pending += 1,
                _ => {}
            }
        }
        counts
    }

    fn requiring_attention(&self) -> usize {
        self.failed + self.conflicts + self.pending
    }
}

#[derive(Default)]
struct SkippedNotes {
    encrypted: usize,
    recycled: usize,
    detached: usize,
    legacy_ignored: usize,
    other: usize,
}

impl SkippedNotes {
    fn record_disposition(&mut self, disposition: Disposition) {
        match disposition {
            Disposition::Encrypted => self.encrypted += 1,
            Disposition::Recycled => self.recycled += 1,
            Disposition::Active => self.other += 1,
        }
    }

    fn summary(&self) -> String {
        let reasons = [
            ("加密笔记", self.encrypted),
            ("远端已回收", self.recycled),
            ("已解除关联", self.detached),
            ("原型导入已忽略", self.legacy_ignored),
            ("其他", self.other),
        ];
        let total: usize = reasons.iter().map(|(_, count)| count).sum();
        if total == 0 {
            return "跳过 0 篇".to_owned();
        }
        let breakdown = reasons
            .into_iter()
            .filter(|(_, count)| *count > 0)
            .map(|(reason, count)| format!("{reason} {count} 篇"))
            .collect::<Vec<_>>()
            .join("、");
        format!("跳过 {total} 篇（{breakdown}）")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachmentIssue {
    Missing,
    MissingWithLocalCopy,
    SizeMismatch,
    ContentMismatch,
    Unavailable,
}

impl AttachmentIssue {
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::Missing => "本地附件缺失",
            Self::MissingWithLocalCopy => "本地附件缺失，可从同步库恢复",
            Self::SizeMismatch => "本地附件大小与原件不符",
            Self::ContentMismatch => "本地附件内容与原件不符",
            Self::Unavailable => "无法安全访问本地附件",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MappingWriteSetting {
    pub source_id: uuid::Uuid,
    pub mapping: Mapping,
    pub preference: WritebackPreference,
    pub can_enable: bool,
    pub can_create: bool,
    pub can_create_with_attachments: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutboxView {
    Ready(Arc<Vec<QueuedNote>>),
    Unavailable,
}

impl Default for OutboxView {
    fn default() -> Self {
        Self::Ready(Arc::default())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedNote {
    pub(crate) operation_id: uuid::Uuid,
    pub note_id: NoteId,
    pub notebook_id: String,
    pub(crate) move_origin_notebook_id: Option<String>,
    pub title: String,
    pub state: QueuedNoteState,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueuedNoteState {
    Waiting,
    Blocked(LocalPendingReason),
    NeedsRecoveryApproval,
    NeedsReview,
    UnverifiedCreate,
    AwaitingCreateReadback(CreateReadback),
    AwaitingCreateBinding(CreateReadback),
    AwaitingEditReadback(String),
    AwaitingEditBinding(Option<String>),
    AwaitingMoveReadback(MoveReadback),
    AwaitingMoveBinding(Option<MoveReadback>),
    RemoteChanged,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CreateReadback {
    Ready(String),
    NeedsOriginalMapping(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MoveReadback {
    Ready(String),
    NeedsOriginalMappings(MoveReadbackMappings),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MoveReadbackMappings {
    object_id: String,
    pub(crate) origin_directory: PathBuf,
    pub(crate) destination_directory: PathBuf,
}

impl QueuedNoteState {
    pub(crate) fn readback_object_id(&self) -> Option<&str> {
        match self {
            Self::AwaitingCreateReadback(CreateReadback::Ready(object_id))
            | Self::AwaitingCreateBinding(CreateReadback::Ready(object_id))
            | Self::AwaitingEditReadback(object_id)
            | Self::AwaitingMoveReadback(MoveReadback::Ready(object_id))
            | Self::AwaitingMoveBinding(Some(MoveReadback::Ready(object_id))) => Some(object_id),
            Self::AwaitingEditBinding(object_id) => object_id.as_deref(),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyCandidate {
    pub listing: Listing,
    pub preview: LegacyPreview,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManualLegacySelection {
    pub candidate: LegacyCandidate,
    pub local: ManualLegacyCandidate,
}

impl SyncView {
    fn identify_workspace(&mut self, workspace: &ActiveWorkspace) {
        let key = (workspace.descriptor.workspace_id, workspace.generation);
        if self.workspace_key == Some(key) {
            return;
        }
        self.workspace_key = Some(key);
        let root = &workspace.descriptor.root;
        self.workspace_name =
            root.file_name().unwrap_or(root.as_os_str()).to_string_lossy().into_owned();
    }

    pub(crate) fn local_attachments(&self) -> impl Iterator<Item = &Resource> {
        self.baselines
            .iter()
            .flat_map(|baseline| self.note_attachments(baseline))
            .chain(self.detached_attachments.values().flat_map(|note| &note.resources))
    }

    pub(crate) fn note_attachments<'a>(
        &'a self,
        baseline: &'a Baseline,
    ) -> impl Iterator<Item = &'a Resource> {
        baseline
            .resources
            .iter()
            .chain(self.merge_attachments.get(&baseline.note_id).into_iter().flatten())
    }

    pub(crate) fn source_changed_from(&self, previous: &Self) -> bool {
        !previous.server.is_empty()
            && (previous.source_generation != self.source_generation
                || previous.server != self.server
                || previous.account != self.account)
    }

    pub fn can_queue(&self, notebook_id: &str) -> bool {
        self.connected
            && !self.write_review_required
            && matches!(self.outbox, OutboxView::Ready(_))
            && self.notebook_allows_writes(notebook_id)
    }

    pub(crate) fn can_queue_copy(&self, mapping: &Mapping) -> bool {
        self.mappings_reviewed
            && self.can_queue(&mapping.notebook_id)
            && self.mapping_write_setting(mapping).is_some_and(|setting| {
                setting.can_create && setting.preference == WritebackPreference::Enabled
            })
    }

    pub(crate) fn can_queue_review_entry(&self, mapping: &Mapping, entry: &ReviewEntry) -> bool {
        let ReviewState::Changed(change) = &entry.state else { return false };
        if mapping.directory.as_os_str().is_empty() {
            if !self.can_write_workspace(mapping) {
                return false;
            }
            return match change.kind {
                notora_sync::writeback_review::ReviewChange::Create => {
                    self.can_queue_copy(mapping)
                        && (change.attachments.is_empty()
                            || self
                                .mapping_write_setting(mapping)
                                .is_some_and(|setting| setting.can_create_with_attachments))
                }
                _ => self.editable_notebooks.contains(&mapping.notebook_id),
            };
        }
        if !entry.is_copy_reapproval() {
            return self.can_queue(&mapping.notebook_id);
        }
        self.can_queue_copy(mapping)
            && (change.attachments.is_empty()
                || self
                    .mapping_write_setting(mapping)
                    .is_some_and(|setting| setting.can_create_with_attachments))
    }

    pub(crate) fn can_review_move(&self, object_id: &str) -> bool {
        self.connected
            && !self.busy
            && self.mappings_reviewed
            && !self.write_review_required
            && self.phase != SyncPhase::Paused
            && self.move_candidates.contains(object_id)
    }

    pub(crate) fn can_confirm_move(&self, review: &MoveReview) -> bool {
        review.intent.approval_epoch.is_some()
            && self.can_review_move(&review.intent.expected.object_id)
            && [&review.intent.origin, &review.intent.destination].into_iter().all(|mapping| {
                self.can_queue(&mapping.notebook_id)
                    && self.mapping_write_setting(mapping).is_some_and(|setting| {
                        setting.source_id == review.intent.source.id
                            && setting.preference == WritebackPreference::Enabled
                    })
            })
    }

    fn notebook_allows_writes(&self, notebook_id: &str) -> bool {
        self.notebook_is_available(notebook_id)
            && self.notebooks.iter().any(|book| {
                book.object_id == notebook_id && book.access == NotebookAccess::ReadWrite
            })
    }

    pub(crate) fn notebook_is_available(&self, notebook_id: &str) -> bool {
        self.visible_notebooks.as_ref().map_or_else(
            || {
                self.notebooks.iter().any(|book| {
                    book.object_id == notebook_id && book.kind == NotebookKind::Standard
                })
            },
            |visible| visible.contains(notebook_id),
        )
    }

    fn update_notebooks(&mut self, notebooks: Vec<Notebook>) {
        self.visible_notebooks = Some(Arc::new(
            notebooks
                .iter()
                .filter(|book| book.kind == NotebookKind::Standard)
                .map(|book| book.object_id.clone())
                .collect(),
        ));
        // Keep cached notebook titles available when a shared notebook vanishes.
        let cached = Arc::make_mut(&mut self.notebooks);
        let positions: HashMap<_, _> = cached
            .iter()
            .enumerate()
            .map(|(index, book)| (book.object_id.clone(), index))
            .collect();
        for book in notebooks {
            if let Some(&index) = positions.get(&book.object_id) {
                cached[index] = book;
            } else {
                cached.push(book);
            }
        }
    }

    pub(crate) fn mapping_write_setting(&self, mapping: &Mapping) -> Option<&MappingWriteSetting> {
        self.mapping_writeback.iter().find(|setting| setting.mapping == *mapping)
    }

    pub(crate) fn first_queued_write(&self, note_id: NoteId) -> Option<&QueuedNote> {
        let OutboxView::Ready(operations) = &self.outbox else { return None };
        operations.iter().find(|operation| operation.note_id == note_id)
    }

    pub(crate) fn has_enabled_writeback(&self) -> bool {
        self.connected
            && self.mapping_writeback.iter().any(|setting| {
                setting.can_enable && setting.preference == WritebackPreference::Enabled
            })
    }

    pub(crate) fn failed_pull_ids(&self) -> impl Iterator<Item = &str> {
        self.items.iter().filter_map(|item| {
            (matches!(item.state, ItemState::Failed(_))
                && self.mappings.iter().any(|mapping| mapping.notebook_id == item.notebook_id))
            .then_some(item.object_id.as_str())
        })
    }

    pub(crate) fn has_active_conflict(&self, item: &Item) -> bool {
        item.state == ItemState::Conflict || self.active_conflict_ids.contains(&item.object_id)
    }

    pub(crate) fn create_readback_needs_mapping(&self, object_id: &str) -> bool {
        let OutboxView::Ready(operations) = &self.outbox else { return false };
        operations.iter().any(|operation| {
            matches!(&operation.state,
                QueuedNoteState::AwaitingCreateReadback(CreateReadback::NeedsOriginalMapping(id))
                | QueuedNoteState::AwaitingCreateBinding(CreateReadback::NeedsOriginalMapping(id))
                if id == object_id)
        })
    }

    pub(crate) fn move_readback_mappings(&self, object_id: &str) -> Option<&MoveReadbackMappings> {
        let OutboxView::Ready(operations) = &self.outbox else { return None };
        operations.iter().find_map(|operation| match &operation.state {
            QueuedNoteState::AwaitingMoveReadback(MoveReadback::NeedsOriginalMappings(
                mappings,
            ))
            | QueuedNoteState::AwaitingMoveBinding(Some(MoveReadback::NeedsOriginalMappings(
                mappings,
            ))) if mappings.object_id == object_id => Some(mappings),
            _ => None,
        })
    }

    fn ready_to_send(&self) -> Option<(uuid::Uuid, Vec<uuid::Uuid>)> {
        let OutboxView::Ready(operations) = &self.outbox else { return None };
        let source_id = self.mapping_writeback.first()?.source_id;
        let permits_write = |setting: &MappingWriteSetting| {
            setting.source_id == source_id
                && setting.can_enable
                && setting.preference == WritebackPreference::Enabled
        };
        // An empty set still belongs to this source when all of its mappings stop accepting writes.
        if !self.mapping_writeback.iter().any(permits_write) {
            return Some((source_id, Vec::new()));
        }
        let writable = |notebook_id: &str| {
            self.mapping_writeback
                .iter()
                .any(|setting| setting.mapping.notebook_id == notebook_id && permits_write(setting))
        };
        let mut seen_notes = HashSet::new();
        let ready = operations
            .iter()
            .filter(|operation| seen_notes.insert(operation.note_id))
            .filter(|operation| {
                operation.state == QueuedNoteState::Waiting
                    && writable(&operation.notebook_id)
                    && operation.move_origin_notebook_id.as_deref().is_none_or(writable)
            })
            .map(|operation| operation.operation_id)
            .collect();
        Some((source_id, ready))
    }

    pub fn short_status(&self) -> Option<String> {
        if self.server.is_empty() {
            return None;
        }
        let mut counts = PullItemCounts::from_items(&self.items);
        counts.conflicts = self.items.iter().filter(|item| self.has_active_conflict(item)).count();
        let unavailable = self.visible_notebooks.as_ref().map_or(0, |visible| {
            self.mappings.iter().filter(|mapping| !visible.contains(&mapping.notebook_id)).count()
        });
        let (waiting_to_send, pending_writes) = match &self.outbox {
            OutboxView::Ready(operations) => {
                let waiting = operations
                    .iter()
                    .filter(|operation| operation.state == QueuedNoteState::Waiting)
                    .count();
                (waiting, operations.len() - waiting)
            }
            OutboxView::Unavailable => (0, 0),
        };
        let status = match self.phase {
            SyncPhase::Idle if !self.mappings_reviewed && !self.mappings.is_empty() => {
                if self.preview.is_some() {
                    "待确认首次同步"
                } else {
                    "待预览首次同步"
                }
                .to_owned()
            }
            SyncPhase::Idle if self.full_pull_failure.is_some() => "全量同步失败".to_owned(),
            SyncPhase::Idle
                if counts.requiring_attention() > 0
                    || unavailable > 0
                    || waiting_to_send > 0
                    || pending_writes > 0 =>
            {
                "同步待处理".to_owned()
            }
            SyncPhase::Idle if self.last_success.is_some() => "已同步".to_owned(),
            SyncPhase::Idle => "Note Station".to_owned(),
            SyncPhase::Authenticating => "正在登录".to_owned(),
            SyncPhase::WaitingWorkspace => "等待其他窗口完成同步".to_owned(),
            SyncPhase::Disconnecting => "正在断开连接".to_owned(),
            SyncPhase::Listing => "正在枚举笔记".to_owned(),
            SyncPhase::Transferring { completed, total } => format!("正在同步 {completed}/{total}"),
            SyncPhase::Note { activity, .. } => activity.label(),
            SyncPhase::Paused => "同步已暂停".to_owned(),
            SyncPhase::WaitingNetwork => "离线".to_owned(),
            SyncPhase::WaitingServer { .. } => "NAS 繁忙，等待重试".to_owned(),
            SyncPhase::WaitingLogin | SyncPhase::WaitingOtp => "需要重新登录".to_owned(),
        };
        let mut status = status;
        if counts.conflicts > 0 {
            status.push_str(&format!(" · {} 项冲突", counts.conflicts));
        }
        if counts.failed > 0 {
            status.push_str(&format!(" · {} 项失败", counts.failed));
        }
        if counts.pending > 0 {
            status.push_str(&format!(" · {} 项未完成", counts.pending));
        }
        if unavailable > 0 {
            status.push_str(&format!(" · {unavailable} 个笔记本不可访问"));
        }
        if waiting_to_send > 0 {
            status.push_str(&format!(" · {waiting_to_send} 项待发送"));
        }
        if pending_writes > 0 {
            status.push_str(&format!(" · {pending_writes} 项写入待处理"));
        }
        Some(status)
    }
}

#[derive(Default)]
pub(crate) struct SyncRuntime {
    view: SyncView,
    active: Option<WorkerConnection>,
    deadline: Option<Instant>,
    reconnect: Option<Reconnect>,
    last_reconnect_delay: Option<Duration>,
    saved_deadline: Option<(uuid::Uuid, Instant)>,
    saved_note_review: Option<SavedNoteReview>,
    initializing: bool,
    startup_observations: Vec<SavedObservation>,
    enabling: Option<(uuid::Uuid, Mapping)>,
    busy: bool,
    disconnect_requested: bool,
    pull_pending: bool,
    #[cfg(test)]
    replay: WorkerReplayInputs,
}

#[cfg(test)]
#[derive(Clone, Default)]
struct WorkerReplayInputs {
    client: Option<notora_sync::synology::Client>,
    credential_vault: Option<ReplayCredentialVault>,
}

struct Reconnect {
    phase: SyncPhase,
    started: Instant,
    delay: Duration,
    action: ReconnectAction,
    attempt: ReconnectAttempt,
}

#[derive(PartialEq, Eq)]
enum ReconnectAttempt {
    Waiting,
    Running,
}

struct SavedNoteReview {
    source_id: uuid::Uuid,
    note_ids: HashSet<NoteId>,
    deadline: Instant,
}

impl SavedNoteReview {
    fn deferred<'a>(&'a self, view: &'a SyncView) -> impl Iterator<Item = &'a Item> {
        view.items.iter().filter(|item| {
            item.state == ItemState::Deferred
                && item.note_id.is_some_and(|id| self.note_ids.contains(&id))
                && view.mappings.iter().any(|mapping| mapping.notebook_id == item.notebook_id)
        })
    }
}

#[derive(Clone, Copy)]
pub(super) enum ReconnectAction {
    Poll,
    ResumeScopedPull,
}

impl Reconnect {
    fn deadline(&self) -> Option<Instant> {
        self.started.checked_add(self.delay)
    }

    fn server_waiting_at(&self, now: Instant) -> bool {
        matches!(self.phase, SyncPhase::WaitingServer { .. })
            && now.saturating_duration_since(self.started) < self.delay
    }
}

struct WorkerConnection {
    workspace: ActiveWorkspace,
    commands: mpsc::Sender<WorkerCommand>,
    updates: mpsc::Receiver<WorkerUpdate>,
    control: Arc<PullControl>,
}

pub(super) enum WorkerCommand {
    Action(SyncAction),
    CancelPull,
    Disconnect,
    DisconnectLocal,
    Observe(ObservedSaves),
}

pub(super) struct ObservedSaves {
    source_id: uuid::Uuid,
    generation: uuid::Uuid,
    mapping: Mapping,
    observations: Vec<SavedObservation>,
}

pub(super) enum WorkerUpdate {
    View(SyncView),
    Progress(SyncPhase),
    Ready(SyncView),
    RetryableFailure(SyncPhase, ReconnectAction),
    NetworkRecovered,
    AutomaticPullDeferred,
    Complete(SyncView),
    DisconnectComplete(SyncView),
    Saved { source_id: uuid::Uuid, outbox: OutboxView, queued: bool, message: Option<String> },
    OpenDocument(PathBuf),
    AttachmentsPublished(HashSet<NoteId>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PublishedDetachedNote {
    pub note_id: NoteId,
    pub relative_path: PathBuf,
    pub markdown_digest: String,
}

#[derive(Default)]
pub(crate) struct SyncUpdates {
    pub opened_documents: Vec<PathBuf>,
    pub published_attachment_notes: HashSet<NoteId>,
}

impl SyncRuntime {
    #[cfg(test)]
    pub(crate) fn set_replay_client(&mut self, client: notora_sync::synology::Client) {
        self.replay.client = Some(client);
    }

    #[cfg(test)]
    pub(crate) fn set_replay_credential_vault(&mut self, vault: ReplayCredentialVault) {
        self.replay.credential_vault = Some(vault);
    }

    pub fn set_workspace(
        &mut self,
        workspace: Option<ActiveWorkspace>,
        wake: NotoraProductEventSender,
        device_profile: &std::path::Path,
    ) {
        if self.active.as_ref().map(|active| &active.workspace) == workspace.as_ref() {
            return;
        }
        self.stop();
        self.view = SyncView { workspace_open: workspace.is_some(), ..SyncView::default() };
        let Some(workspace) = workspace else { return };
        self.view.identify_workspace(&workspace);
        let (commands, command_queue) = mpsc::channel();
        let (results, updates) = mpsc::channel();
        let control = Arc::new(PullControl::default());
        let descriptor = workspace.descriptor.clone();
        let worker_control = Arc::clone(&control);
        let device_profile = device_profile.to_path_buf();
        #[cfg(test)]
        let replay = self.replay.clone();
        match std::thread::Builder::new().name("notora-note-station".to_owned()).spawn(move || {
            worker::run(
                descriptor,
                worker_control,
                device_profile,
                command_queue,
                results,
                wake,
                #[cfg(test)]
                replay,
            );
        }) {
            Ok(_) => {
                self.busy = true;
                self.initializing = true;
                self.view.busy = true;
                self.active = Some(WorkerConnection { workspace, commands, updates, control });
            }
            Err(error) => self.view.message = format!("无法启动同步任务：{error}"),
        }
    }

    pub fn protect(&self, notes: impl IntoIterator<Item = NoteId>) {
        if let Some(active) = &self.active {
            active.control.protect(notes);
        }
    }

    pub fn observe_saved_changes(
        &mut self,
        workspace: &ActiveWorkspace,
        observations: Vec<SavedObservation>,
    ) {
        if self.active.as_ref().is_none_or(|active| active.workspace != *workspace) {
            return;
        }
        if self.initializing {
            self.startup_observations.extend(observations);
            return;
        }
        self.remember_saved_note_review(&observations, Instant::now());
        let Some(active) = &self.active else { return };
        let Some(generation) = self.view.source_generation else { return };
        let enabled = self
            .view
            .mapping_writeback
            .iter()
            .filter(|setting| setting.preference == WritebackPreference::Enabled)
            .map(|setting| (setting.source_id, &setting.mapping));
        let enabling = self.enabling.as_ref().map(|(source_id, mapping)| (*source_id, mapping));
        for (source_id, mapping) in enabled.chain(enabling) {
            let mapped = observations
                .iter()
                .filter(|observation| mapping.contains_note_path(observation.relative_path()))
                .cloned()
                .collect::<Vec<_>>();
            if !mapped.is_empty() {
                let _ = active.commands.send(WorkerCommand::Observe(ObservedSaves {
                    source_id,
                    generation,
                    mapping: mapping.clone(),
                    observations: mapped,
                }));
            }
        }
    }

    pub fn send(&mut self, action: SyncAction) {
        self.send_at(action, Instant::now());
    }

    fn send_at(&mut self, action: SyncAction, now: Instant) {
        if self.disconnect_requested {
            return;
        }
        if matches!(action, SyncAction::Disconnect) {
            self.request_disconnect(now);
            return;
        }
        let Some(active) = &self.active else { return };
        if matches!(action, SyncAction::Pause) {
            active.control.pause();
            let _ = active.commands.send(WorkerCommand::CancelPull);
            self.deadline = None;
            self.saved_deadline = None;
            self.saved_note_review = None;
            self.pull_pending = false;
            self.view.phase = SyncPhase::Paused;
            return;
        }
        if requires_server(&action) && self.waiting_for_server(now) {
            self.view.message = "NAS 暂时繁忙，请在冷却结束后重试。".to_owned();
            return;
        }
        if self.busy {
            self.pull_pending |= matches!(action, SyncAction::Pull);
            if !matches!(action, SyncAction::Pull | SyncAction::OpenCenter) {
                self.view.message = "同步任务正在运行，请稍后重试。".to_owned();
            }
            return;
        }
        let resumes_sync = matches!(
            action,
            SyncAction::Pull
                | SyncAction::ConfirmFirst { .. }
                | SyncAction::PullAutomatically
                | SyncAction::Retry(_)
                | SyncAction::RetryFailed
                | SyncAction::ResumeScopedPull
                | SyncAction::Connect { .. }
        );
        if resumes_sync {
            active.control.resume();
        }
        let pulling = matches!(
            action,
            SyncAction::Pull | SyncAction::PullAutomatically | SyncAction::ConfirmFirst { .. }
        );
        let scheduled_pull =
            matches!(action, SyncAction::PullAutomatically | SyncAction::ResumeScopedPull);
        let phase = match action {
            SyncAction::Connect { .. } => SyncPhase::Authenticating,
            SyncAction::Preview
            | SyncAction::ConfirmFirst { .. }
            | SyncAction::ReviewMove(_)
            | SyncAction::Pull
            | SyncAction::PullAutomatically
            | SyncAction::Retry(_)
            | SyncAction::RetryFailed
            | SyncAction::RetrySaved { .. }
            | SyncAction::ResumeScopedPull => SyncPhase::Listing,
            SyncAction::OpenCenter
            | SyncAction::CheckLocalAttachments
            | SyncAction::OpenAttachment(_)
            | SyncAction::RestoreAttachment(_)
            | SyncAction::PreviewRecycleBatch
            | SyncAction::DismissRecycleBatch => self.view.phase.clone(),
            _ => SyncPhase::Idle,
        };
        let enabling = match &action {
            SyncAction::SetWritebackEnabled { source_id, mapping, enabled: true }
                if self
                    .view
                    .mapping_write_setting(mapping)
                    .is_none_or(|setting| setting.preference != WritebackPreference::Enabled) =>
            {
                Some((*source_id, mapping.clone()))
            }
            _ => None,
        };
        if active.commands.send(WorkerCommand::Action(action)).is_ok() {
            if scheduled_pull {
                if let Some(reconnect) = &mut self.reconnect {
                    reconnect.attempt = ReconnectAttempt::Running;
                }
            } else if resumes_sync {
                self.reconnect = None;
            }
            if pulling {
                self.saved_deadline = None;
                self.pull_pending = false;
            }
            self.enabling = enabling;
            self.busy = true;
            self.view.busy = true;
            self.view.phase = phase;
        }
    }

    fn request_disconnect(&mut self, now: Instant) {
        let Some(active) = &self.active else { return };
        let command = if self.waiting_for_server(now) {
            WorkerCommand::DisconnectLocal
        } else {
            WorkerCommand::Disconnect
        };
        active.control.pause();
        if active.commands.send(command).is_err() {
            return;
        }
        self.disconnect_requested = true;
        self.pull_pending = false;
        self.saved_deadline = None;
        self.saved_note_review = None;
        self.reset_reconnect();
        self.busy = true;
        self.view.busy = true;
        self.view.phase = SyncPhase::Disconnecting;
        self.view.message = DISCONNECTING_MESSAGE.to_owned();
    }

    pub fn drain(&mut self, now: Instant) -> SyncUpdates {
        let mut updates = SyncUpdates::default();
        let Some(active) = &self.active else { return updates };
        let earlier_ready = self.view.ready_to_send();
        let mut complete = false;
        let mut disconnect_complete = false;
        let mut source_changed = false;
        let mut startup_pull = false;
        let mut received_view = false;
        let mut queued_source = None;
        let mut reconnect_update = None;
        for update in active.updates.try_iter() {
            match update {
                WorkerUpdate::View(view) => {
                    self.view = view;
                    received_view = true;
                }
                WorkerUpdate::OpenDocument(path) => updates.opened_documents.push(path),
                WorkerUpdate::AttachmentsPublished(notes) => {
                    updates.published_attachment_notes.extend(notes);
                }
                WorkerUpdate::Ready(view) => {
                    startup_pull = view.connected && view.phase == SyncPhase::Idle;
                    if matches!(
                        view.phase,
                        SyncPhase::WaitingNetwork | SyncPhase::WaitingServer { .. }
                    ) {
                        reconnect_update = Some(WorkerUpdate::RetryableFailure(
                            view.phase.clone(),
                            ReconnectAction::Poll,
                        ));
                    }
                    self.view = view;
                    self.busy = self.disconnect_requested;
                    complete = !self.disconnect_requested;
                    received_view = true;
                }
                WorkerUpdate::RetryableFailure(..) | WorkerUpdate::NetworkRecovered => {
                    reconnect_update = Some(update);
                }
                WorkerUpdate::AutomaticPullDeferred => {
                    if let Some(reconnect) = &mut self.reconnect {
                        reconnect.attempt = ReconnectAttempt::Waiting;
                    }
                }
                WorkerUpdate::Complete(view) => {
                    source_changed |= view.source_changed_from(&self.view);
                    self.view = view;
                    self.busy = self.disconnect_requested;
                    self.enabling = None;
                    complete = !self.disconnect_requested;
                    received_view = true;
                }
                WorkerUpdate::DisconnectComplete(view) => {
                    if view.server.is_empty() || view.source_changed_from(&self.view) {
                        active.control.resume();
                    }
                    self.view = view;
                    self.busy = false;
                    self.disconnect_requested = false;
                    self.enabling = None;
                    complete = true;
                    disconnect_complete = true;
                    received_view = true;
                }
                WorkerUpdate::Saved { source_id, outbox, queued, message } => {
                    self.view.outbox = outbox;
                    if queued {
                        queued_source = Some(source_id);
                    }
                    if let Some(message) = message {
                        self.view.message = message;
                    }
                }
                WorkerUpdate::Progress(phase) if !active.control.is_paused() => {
                    self.view.phase = phase;
                }
                WorkerUpdate::Progress(_) => {}
            }
        }
        self.view.identify_workspace(&active.workspace);
        let paused = active.control.is_paused();
        let startup_workspace = received_view.then(|| active.workspace.clone());
        if self.disconnect_requested {
            self.view.phase = SyncPhase::Disconnecting;
            self.view.message = DISCONNECTING_MESSAGE.to_owned();
        } else if paused {
            self.view.phase = SyncPhase::Paused;
        }
        self.view.busy = self.busy;
        match reconnect_update {
            _ if disconnect_complete || source_changed => {
                self.reset_reconnect();
                self.pull_pending = false;
                self.saved_deadline = None;
                self.saved_note_review = None;
            }
            Some(WorkerUpdate::RetryableFailure(phase, action)) => {
                self.defer_reconnect(phase, action, now);
            }
            Some(WorkerUpdate::NetworkRecovered) => self.reset_reconnect(),
            _ if complete
                && self
                    .reconnect
                    .as_ref()
                    .is_some_and(|retry| retry.attempt == ReconnectAttempt::Running) =>
            {
                self.reconnect = None;
            }
            _ => {}
        }
        if complete
            && self.view.phase == SyncPhase::Idle
            && let Some(reconnect) = &self.reconnect
        {
            self.view.phase = reconnect.phase.clone();
        }
        self.schedule_poll(now);
        self.prune_saved_note_review(complete);
        let ready = self.view.ready_to_send();
        let ready_source = ready
            .as_ref()
            .and_then(|(source_id, operations)| (!operations.is_empty()).then_some(*source_id));
        let follow_up_source = earlier_ready.as_ref().zip(ready.as_ref()).and_then(
            |((previous_source, previous), (source_id, current))| {
                (complete && previous_source == source_id && current != previous)
                    .then_some(*source_id)
            },
        );
        let saved_source = queued_source.filter(|source_id| Some(*source_id) == ready_source);
        self.schedule_saved_sync(saved_source.or(follow_up_source), ready_source, now);
        if let Some(workspace) = startup_workspace
            && std::mem::take(&mut self.initializing)
        {
            let observations = std::mem::take(&mut self.startup_observations);
            self.observe_saved_changes(&workspace, observations);
        }
        if complete && !self.waiting_for_server(now) {
            let manual_pull = std::mem::take(&mut self.pull_pending)
                && !matches!(self.view.phase, SyncPhase::WaitingOtp | SyncPhase::WaitingLogin);
            if manual_pull {
                self.send_at(SyncAction::Pull, now);
            } else if startup_pull && self.can_schedule() {
                self.send_at(SyncAction::PullAutomatically, now);
            }
        }
        updates
    }

    pub fn deadline(&self) -> Option<Instant> {
        if self.busy {
            return None;
        }
        if let Some(reconnect) = &self.reconnect {
            return (self.can_schedule()
                || self.pull_pending && self.view.phase != SyncPhase::WaitingOtp)
                .then(|| reconnect.deadline())
                .flatten();
        }
        if !self.can_schedule() {
            return None;
        }
        self.deadline
            .into_iter()
            .chain(self.saved_deadline.map(|(_, time)| time))
            .chain(self.saved_review_deadline())
            .min()
    }

    pub fn tick(&mut self, now: Instant) {
        if self.deadline().is_none_or(|deadline| now < deadline) {
            return;
        }
        if self.reconnect.is_none()
            && self.saved_review_deadline().is_some_and(|deadline| now >= deadline)
            && let Some(review) = self.saved_note_review.take()
        {
            let object_ids =
                review.deferred(&self.view).map(|item| item.object_id.clone()).collect();
            self.send_at(SyncAction::RetrySaved { source_id: review.source_id, object_ids }, now);
            return;
        }
        let action = match (self.pull_pending, self.reconnect.as_ref().map(|retry| retry.action)) {
            (true, _) => SyncAction::Pull,
            (false, Some(ReconnectAction::ResumeScopedPull)) => SyncAction::ResumeScopedPull,
            (false, _) => SyncAction::PullAutomatically,
        };
        self.deadline = None;
        self.send_at(action, now);
    }

    fn defer_reconnect(&mut self, phase: SyncPhase, action: ReconnectAction, now: Instant) {
        let retry_after = match phase {
            SyncPhase::WaitingNetwork => None,
            SyncPhase::WaitingServer { retry_after } => retry_after,
            _ => return,
        };
        let backoff = self.last_reconnect_delay.map_or(FIRST_RECONNECT_DELAY, |previous| {
            previous.saturating_mul(2).min(POLL_INTERVAL)
        });
        self.last_reconnect_delay = Some(backoff);
        self.reconnect = Some(Reconnect {
            phase,
            started: now,
            delay: backoff.max(retry_after.unwrap_or_default()),
            action,
            attempt: ReconnectAttempt::Waiting,
        });
        self.deadline = None;
    }

    fn reset_reconnect(&mut self) {
        self.reconnect = None;
        self.last_reconnect_delay = None;
        self.deadline = None;
    }

    fn waiting_for_server(&self, now: Instant) -> bool {
        self.reconnect.as_ref().is_some_and(|reconnect| reconnect.server_waiting_at(now))
    }

    fn resume_blocked(&self) -> bool {
        matches!(self.view.phase, SyncPhase::Paused | SyncPhase::WaitingOtp)
            || self.active.as_ref().is_some_and(|active| active.control.is_paused())
    }

    fn can_schedule(&self) -> bool {
        self.view.automatic
            && self.view.mappings_reviewed
            && (self.view.connected || self.reconnect.is_some())
            && self.view.phase != SyncPhase::WaitingLogin
            && !self.resume_blocked()
    }

    fn schedule_poll(&mut self, now: Instant) {
        if !self.can_schedule() || self.reconnect.is_some() {
            self.deadline = None;
        } else {
            self.deadline.get_or_insert(now + POLL_INTERVAL);
        }
    }

    fn schedule_saved_sync(
        &mut self,
        source: Option<uuid::Uuid>,
        ready_source: Option<uuid::Uuid>,
        now: Instant,
    ) {
        if !self.can_schedule() || self.view.phase == SyncPhase::WaitingNetwork {
            self.saved_deadline = None;
            return;
        }
        let Some(current_source) = ready_source else {
            self.saved_deadline = None;
            return;
        };
        self.saved_deadline =
            self.saved_deadline.filter(|(source_id, _)| *source_id == current_source);
        if source == Some(current_source) {
            self.saved_deadline.get_or_insert((current_source, now + SAVED_SYNC_DELAY));
        }
    }

    fn remember_saved_note_review(&mut self, observations: &[SavedObservation], now: Instant) {
        if !self.can_schedule() {
            return;
        }
        let Some(source_id) = self.sync_source_id() else { return };
        let saved: HashSet<_> =
            observations
                .iter()
                .filter_map(|observation| match observation {
                    SavedObservation::Editor { note_id, .. }
                    | SavedObservation::Title { note_id, .. } => Some(*note_id),
                    SavedObservation::Watcher(_) => None,
                })
                .filter(|id| {
                    self.busy
                        || self.view.items.iter().any(|item| {
                            item.note_id == Some(*id) && item.state == ItemState::Deferred
                        })
                })
                .collect();
        if saved.is_empty() {
            return;
        }
        if let Some(review) =
            self.saved_note_review.as_mut().filter(|review| review.source_id == source_id)
        {
            review.note_ids.extend(saved);
        } else {
            self.saved_note_review = Some(SavedNoteReview {
                source_id,
                note_ids: saved,
                deadline: now + SAVED_SYNC_DELAY,
            });
        }
    }

    fn prune_saved_note_review(&mut self, complete: bool) {
        let source_id = self.sync_source_id();
        self.saved_note_review = self.saved_note_review.take().filter(|review| {
            self.view.automatic
                && source_id == Some(review.source_id)
                && (!complete || review.deferred(&self.view).next().is_some())
        });
    }

    fn saved_review_deadline(&self) -> Option<Instant> {
        let review = self.saved_note_review.as_ref()?;
        (self.sync_source_id() == Some(review.source_id)
            && review.deferred(&self.view).next().is_some())
        .then_some(review.deadline)
    }

    fn sync_source_id(&self) -> Option<uuid::Uuid> {
        self.view.mapping_writeback.first().map(|setting| setting.source_id)
    }

    pub fn view(&self) -> &SyncView {
        &self.view
    }

    pub fn stop(&mut self) {
        if let Some(active) = self.active.take() {
            active.control.pause();
        }
        self.busy = false;
        self.disconnect_requested = false;
        self.view.busy = false;
        self.pull_pending = false;
        self.reset_reconnect();
        self.saved_deadline = None;
        self.saved_note_review = None;
        self.initializing = false;
        self.startup_observations.clear();
        self.enabling = None;
    }
}

fn requires_server(action: &SyncAction) -> bool {
    if let SyncAction::ApplyReview(batch) = action {
        return batch.entries.iter().any(|entry| !matches!(entry.task, review::Task::Restore(_)));
    }
    matches!(
        action,
        SyncAction::Connect { .. }
            | SyncAction::SetWritebackEnabled { enabled: true, .. }
            | SyncAction::QueueExistingNotes { .. }
            | SyncAction::Preview
            | SyncAction::ConfirmFirst { .. }
            | SyncAction::Adopt(_)
            | SyncAction::AdoptManual(_)
            | SyncAction::Pull
            | SyncAction::PullAutomatically
            | SyncAction::Retry(_)
            | SyncAction::RetryFailed
            | SyncAction::RetrySaved { .. }
            | SyncAction::ResumeScopedPull
            | SyncAction::ReviewMove(_)
            | SyncAction::ConfirmMove(_)
            | SyncAction::QueueConflictWrite { .. }
            | SyncAction::ResolveConflict { .. }
    )
}

impl Drop for SyncRuntime {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use notora_core::Workspace;

    use super::*;

    struct RuntimeFixture {
        runtime: SyncRuntime,
        workspace: ActiveWorkspace,
        enabled: MappingWriteSetting,
        pending: mpsc::Receiver<WorkerCommand>,
        updates: mpsc::Sender<WorkerUpdate>,
    }

    impl RuntimeFixture {
        fn new() -> Self {
            let directory = tempfile::tempdir().expect("临时工作区可用");
            let workspace = ActiveWorkspace {
                descriptor: Workspace::open_or_initialize(directory.path())
                    .expect("工作区可用")
                    .descriptor(),
                generation: 3,
            };
            let (commands, pending) = mpsc::channel();
            let (updates, receiver) = mpsc::channel();
            let enabled = MappingWriteSetting {
                source_id: uuid::Uuid::new_v4(),
                mapping: Mapping { notebook_id: "enabled".into(), directory: "会议".into() },
                preference: WritebackPreference::Enabled,
                can_enable: true,
                can_create: true,
                can_create_with_attachments: false,
            };
            let mut runtime = SyncRuntime::default();
            runtime.active = Some(WorkerConnection {
                workspace: workspace.clone(),
                commands,
                updates: receiver,
                control: Arc::default(),
            });
            Self { runtime, workspace, enabled, pending, updates }
        }

        fn observe_note(&mut self) {
            self.runtime.observe_saved_changes(
                &self.workspace,
                vec![SavedObservation::Watcher("会议/纪要.md".into())],
            );
        }

        fn expect_observation(&self) {
            let Ok(WorkerCommand::Observe(observed)) = self.pending.try_recv() else {
                panic!("保存观察应已转交给后台")
            };
            assert_eq!(observed.source_id, self.enabled.source_id);
            assert_eq!(Some(observed.generation), self.runtime.view.source_generation);
            assert_eq!(observed.mapping, self.enabled.mapping);
        }

        fn automatic() -> Self {
            let mut fixture = Self::new();
            fixture.runtime.view = SyncView {
                server: "https://nas.example.test".into(),
                automatic: true,
                connected: true,
                mappings_reviewed: true,
                ..SyncView::default()
            };
            fixture
        }

        fn complete(&mut self, now: Instant, phase: SyncPhase) {
            self.updates
                .send(WorkerUpdate::Complete(SyncView { phase, ..self.runtime.view.clone() }))
                .expect("应能提交后台完成事件");
            self.runtime.drain(now);
        }

        fn complete_network(&mut self, now: Instant, phase: SyncPhase) {
            let update = match &phase {
                SyncPhase::Idle => WorkerUpdate::NetworkRecovered,
                SyncPhase::WaitingNetwork | SyncPhase::WaitingServer { .. } => {
                    WorkerUpdate::RetryableFailure(phase.clone(), ReconnectAction::Poll)
                }
                _ => panic!("此状态不代表确定的联网结果"),
            };
            self.updates.send(update).expect("应能提交明确的联网结果");
            self.complete(now, phase);
        }

        fn expect_action(&self, expected: SyncAction) {
            let Ok(WorkerCommand::Action(action)) = self.pending.try_recv() else {
                panic!("应收到同步操作 {expected:?}");
            };
            assert_eq!(action, expected);
        }

        fn expect_no_command(&self) {
            assert!(matches!(self.pending.try_recv(), Err(mpsc::TryRecvError::Empty)));
        }
    }

    #[test]
    fn saves_received_during_a_pull_recheck_only_the_notes_that_end_up_deferred() {
        let mut fixture = RuntimeFixture::automatic();
        let now = Instant::now();
        let mapping = &fixture.enabled.mapping;
        let source_id = fixture.enabled.source_id;
        fixture.runtime.view.mappings = Arc::new(vec![mapping.clone()]);
        fixture.runtime.view.mapping_writeback = Arc::new(vec![MappingWriteSetting {
            preference: WritebackPreference::ReadOnly,
            ..fixture.enabled.clone()
        }]);
        fixture.runtime.send_at(SyncAction::Pull, now);
        fixture.expect_action(SyncAction::Pull);
        let saved = NoteId::generate();
        let unchanged = NoteId::generate();
        let observation = |note_id| SavedObservation::Editor {
            note_id,
            relative_path: mapping.directory.join("正文.md"),
            digest: "saved-body".into(),
        };
        fixture
            .runtime
            .remember_saved_note_review(&[observation(saved), observation(unchanged)], now);
        fixture.runtime.remember_saved_note_review(&[observation(saved)], now);
        fixture.runtime.tick(now + SAVED_SYNC_DELAY);
        fixture.expect_no_command();

        let item = |object_id: &str, note_id, state| Item {
            object_id: object_id.into(),
            note_id: Some(note_id),
            notebook_id: mapping.notebook_id.clone(),
            title: object_id.into(),
            state,
        };
        fixture.runtime.view.items = Arc::new(vec![
            item("deferred-saved", saved, ItemState::Deferred),
            item("unchanged-saved", unchanged, ItemState::Unchanged),
            item("deferred-unsaved", NoteId::generate(), ItemState::Deferred),
        ]);
        fixture.complete(now + SAVED_SYNC_DELAY, SyncPhase::Idle);
        fixture.runtime.tick(now + SAVED_SYNC_DELAY);
        fixture.expect_action(SyncAction::RetrySaved {
            source_id,
            object_ids: HashSet::from(["deferred-saved".into()]),
        });
        fixture.complete(now + SAVED_SYNC_DELAY, SyncPhase::Idle);
        fixture.runtime.tick(now + SAVED_SYNC_DELAY);
        fixture.expect_no_command();
    }

    #[test]
    fn failed_network_sync_backs_off_until_success_resets_the_delay() {
        let mut fixture = RuntimeFixture::automatic();
        let mut now = Instant::now();
        fixture.runtime.send_at(SyncAction::Pull, now);
        fixture.expect_action(SyncAction::Pull);

        for seconds in [15, 30, 60, 120, 240, 480, 600, 600] {
            fixture.complete_network(now, SyncPhase::WaitingNetwork);
            let deadline = now + Duration::from_secs(seconds);
            assert_eq!(fixture.runtime.deadline(), Some(deadline));
            fixture.runtime.tick(deadline - Duration::from_millis(1));
            fixture.expect_no_command();
            fixture.runtime.tick(deadline);
            fixture.expect_action(SyncAction::PullAutomatically);
            now = deadline;
        }

        fixture.complete_network(now, SyncPhase::Idle);
        let deadline = now + POLL_INTERVAL;
        assert_eq!(fixture.runtime.deadline(), Some(deadline));
        fixture.runtime.tick(deadline);
        fixture.expect_action(SyncAction::PullAutomatically);
        fixture.complete_network(deadline, SyncPhase::WaitingNetwork);
        assert_eq!(fixture.runtime.deadline(), Some(deadline + Duration::from_secs(15)));
    }

    #[test]
    fn unrelated_completion_does_not_restart_reconnection_deadline_or_count_as_failure() {
        let mut fixture = RuntimeFixture::automatic();
        let now = Instant::now();
        fixture.runtime.send_at(SyncAction::Pull, now);
        fixture.expect_action(SyncAction::Pull);
        fixture.complete_network(now, SyncPhase::WaitingNetwork);
        let retry = fixture.runtime.deadline().expect("断网后应安排重试");

        fixture.runtime.send_at(SyncAction::DismissConflict, now + Duration::from_secs(5));
        fixture.expect_action(SyncAction::DismissConflict);
        fixture.complete(now + Duration::from_secs(5), SyncPhase::Idle);
        assert_eq!(fixture.runtime.view().phase, SyncPhase::WaitingNetwork);
        assert_eq!(fixture.runtime.deadline(), Some(retry));
        fixture.runtime.tick(retry);
        fixture.expect_action(SyncAction::PullAutomatically);
        fixture.complete_network(retry, SyncPhase::WaitingNetwork);
        assert_eq!(fixture.runtime.deadline(), Some(retry + Duration::from_secs(30)));
    }

    #[test]
    fn expired_periodic_check_does_not_queue_another_pull_while_sync_is_running() {
        let mut fixture = RuntimeFixture::automatic();
        let now = Instant::now();
        fixture.runtime.send_at(SyncAction::Pull, now);
        fixture.expect_action(SyncAction::Pull);
        fixture.complete_network(now, SyncPhase::Idle);

        let deadline = now + POLL_INTERVAL;
        fixture.runtime.send_at(SyncAction::Pull, deadline - Duration::from_secs(1));
        fixture.expect_action(SyncAction::Pull);
        fixture.runtime.tick(deadline);
        fixture.runtime.tick(deadline + Duration::from_secs(1));
        fixture.expect_no_command();
        fixture.complete_network(deadline + Duration::from_secs(2), SyncPhase::Idle);
        fixture.expect_no_command();
    }

    #[test]
    fn server_cooldown_blocks_manual_saves_and_polling_until_the_server_deadline() {
        let mut fixture = RuntimeFixture::automatic();
        fixture.runtime.view.mapping_writeback = Arc::new(vec![fixture.enabled.clone()]);
        let now = Instant::now();
        fixture.runtime.send_at(SyncAction::Pull, now);
        fixture.expect_action(SyncAction::Pull);
        let retry_after = Duration::from_secs(12 * 60);
        fixture.complete_network(now, SyncPhase::WaitingServer { retry_after: Some(retry_after) });
        assert_eq!(fixture.runtime.view().short_status().as_deref(), Some("NAS 繁忙，等待重试"));

        let early = now + SAVED_SYNC_DELAY;
        fixture
            .updates
            .send(WorkerUpdate::Saved {
                source_id: fixture.enabled.source_id,
                outbox: OutboxView::default(),
                queued: true,
                message: None,
            })
            .expect("应能提交已保存的出站意图");
        fixture.runtime.drain(early);
        fixture.runtime.send_at(SyncAction::Pull, early);
        fixture.runtime.send_at(SyncAction::Retry("note".into()), early);
        fixture.runtime.send_at(SyncAction::Preview, early);
        fixture.expect_no_command();
        fixture.runtime.send_at(SyncAction::DismissConflict, early);
        fixture.expect_action(SyncAction::DismissConflict);
        fixture.complete(early, SyncPhase::Idle);

        let allowed = now + retry_after;
        assert_eq!(fixture.runtime.deadline(), Some(allowed));
        fixture.runtime.tick(allowed - Duration::from_millis(1));
        fixture.expect_no_command();
        fixture.runtime.tick(allowed);
        fixture.expect_action(SyncAction::PullAutomatically);
        fixture.complete_network(allowed, SyncPhase::Idle);
        fixture.expect_no_command();
        assert_eq!(fixture.runtime.deadline(), Some(allowed + POLL_INTERVAL));
    }

    #[test]
    fn an_explicit_pull_merged_while_busy_waits_out_server_cooldown() {
        let mut fixture = RuntimeFixture::automatic();
        fixture.runtime.view.automatic = false;
        let now = Instant::now();
        fixture.runtime.send_at(SyncAction::Pull, now);
        fixture.expect_action(SyncAction::Pull);
        fixture.runtime.send_at(SyncAction::Pull, now);
        fixture.runtime.send_at(SyncAction::Pull, now);
        fixture.complete_network(now, SyncPhase::WaitingServer { retry_after: None });

        let allowed = now + Duration::from_secs(15);
        assert_eq!(fixture.runtime.deadline(), Some(allowed));
        fixture.expect_no_command();
        fixture.runtime.tick(allowed);
        fixture.expect_action(SyncAction::Pull);
        fixture.complete_network(allowed, SyncPhase::Idle);
        assert_eq!(fixture.runtime.deadline(), None);
        fixture.expect_no_command();
    }

    #[test]
    fn disconnect_drops_a_manual_pull_waiting_for_the_previous_server() {
        let mut fixture = RuntimeFixture::automatic();
        let now = Instant::now();
        fixture.runtime.send_at(SyncAction::Pull, now);
        fixture.expect_action(SyncAction::Pull);
        fixture.runtime.send_at(SyncAction::Pull, now);
        fixture.complete_network(now, SyncPhase::WaitingServer { retry_after: None });

        fixture.runtime.send_at(SyncAction::Disconnect, now);
        assert!(matches!(fixture.pending.try_recv(), Ok(WorkerCommand::DisconnectLocal)));
        fixture
            .updates
            .send(WorkerUpdate::DisconnectComplete(SyncView::default()))
            .expect("应能完成断开连接");
        fixture.runtime.drain(now);
        fixture.expect_no_command();
        assert_eq!(fixture.runtime.deadline(), None);
    }

    #[test]
    fn a_cancelled_pull_does_not_reopen_the_runtime_before_disconnection_finishes() {
        let mut fixture = RuntimeFixture::automatic();
        let now = Instant::now();
        fixture.runtime.send_at(SyncAction::Pull, now);
        fixture.expect_action(SyncAction::Pull);
        fixture.runtime.send_at(SyncAction::Disconnect, now);
        assert!(matches!(fixture.pending.try_recv(), Ok(WorkerCommand::Disconnect)));

        fixture.complete(now, SyncPhase::Paused);
        assert_eq!(fixture.runtime.view().phase, SyncPhase::Disconnecting);
        assert!(fixture.runtime.view().busy);
        fixture.runtime.send_at(SyncAction::Pull, now);
        fixture.expect_no_command();

        fixture
            .updates
            .send(WorkerUpdate::DisconnectComplete(SyncView::default()))
            .expect("接收实际断开结果");
        fixture.runtime.drain(now);
        assert!(!fixture.runtime.view().busy);
        assert!(fixture.runtime.view().server.is_empty());
        fixture.expect_no_command();
    }

    #[test]
    fn pause_cancels_an_old_manual_pull_and_accepts_a_new_explicit_resume() {
        let now = Instant::now();
        for resume in [false, true] {
            let mut fixture = RuntimeFixture::automatic();
            fixture.runtime.send_at(SyncAction::Pull, now);
            fixture.expect_action(SyncAction::Pull);
            fixture.runtime.send_at(SyncAction::Pull, now);
            fixture.runtime.send_at(SyncAction::Pause, now);
            assert!(matches!(fixture.pending.try_recv(), Ok(WorkerCommand::CancelPull)));
            if resume {
                fixture.runtime.send_at(SyncAction::Pull, now);
            }
            fixture.complete(now, SyncPhase::Paused);
            if resume {
                fixture.expect_action(SyncAction::Pull);
            } else {
                fixture.expect_no_command();
                assert_eq!(fixture.runtime.deadline(), None);
            }
        }
    }

    #[test]
    fn offline_manual_pull_can_try_early_without_resetting_the_backoff_on_local_error() {
        let mut fixture = RuntimeFixture::automatic();
        let now = Instant::now();
        fixture.runtime.send_at(SyncAction::Pull, now);
        fixture.expect_action(SyncAction::Pull);
        fixture.complete_network(now, SyncPhase::WaitingNetwork);
        assert_eq!(fixture.runtime.view().short_status().as_deref(), Some("离线"));

        let manual = now + Duration::from_secs(1);
        fixture.runtime.send_at(SyncAction::Pull, manual);
        fixture.expect_action(SyncAction::Pull);
        fixture.complete(manual, SyncPhase::Idle);
        let next_manual = manual + Duration::from_secs(1);
        fixture.runtime.send_at(SyncAction::Pull, next_manual);
        fixture.expect_action(SyncAction::Pull);
        fixture.complete_network(next_manual, SyncPhase::WaitingNetwork);
        assert_eq!(fixture.runtime.deadline(), Some(next_manual + Duration::from_secs(30)));
    }

    #[test]
    fn startup_reconnect_requires_automatic_reviewed_mappings_and_no_otp_or_pause() {
        let now = Instant::now();
        for (automatic, mappings_reviewed, paused, phase, deadline) in [
            (true, true, false, SyncPhase::WaitingNetwork, Some(now + Duration::from_secs(15))),
            (false, true, false, SyncPhase::WaitingNetwork, None),
            (true, false, false, SyncPhase::WaitingNetwork, None),
            (true, true, true, SyncPhase::WaitingNetwork, None),
            (true, true, false, SyncPhase::WaitingOtp, None),
        ] {
            let mut fixture = RuntimeFixture::automatic();
            if paused {
                fixture.runtime.send_at(SyncAction::Pause, now);
                assert!(matches!(fixture.pending.try_recv(), Ok(WorkerCommand::CancelPull)));
            }
            fixture
                .updates
                .send(WorkerUpdate::Ready(SyncView {
                    phase,
                    automatic,
                    mappings_reviewed,
                    connected: false,
                    ..fixture.runtime.view.clone()
                }))
                .expect("应能提交启动恢复结果");
            fixture.runtime.drain(now);
            assert_eq!(fixture.runtime.deadline(), deadline);
            fixture.expect_no_command();
            fixture.runtime.tick(now + Duration::from_secs(15));
            if deadline.is_some() {
                fixture.expect_action(SyncAction::PullAutomatically);
            } else {
                fixture.expect_no_command();
            }
        }
    }

    #[test]
    fn early_saves_survive_workspace_restore_and_mapping_opt_in() {
        let mut fixture = RuntimeFixture::new();
        fixture.runtime.initializing = true;
        fixture.runtime.busy = true;
        fixture.observe_note();
        assert!(matches!(fixture.pending.try_recv(), Err(mpsc::TryRecvError::Empty)));
        fixture
            .updates
            .send(WorkerUpdate::Ready(SyncView {
                connected: true,
                automatic: true,
                mappings_reviewed: true,
                source_generation: Some(uuid::Uuid::new_v4()),
                mapping_writeback: Arc::new(vec![fixture.enabled.clone()]),
                ..SyncView::default()
            }))
            .expect("后台已恢复映射");
        fixture.runtime.drain(Instant::now());
        fixture.expect_observation();
        fixture.expect_action(SyncAction::PullAutomatically);
        fixture
            .updates
            .send(WorkerUpdate::Complete(fixture.runtime.view.clone()))
            .expect("首次自动检查完成");
        fixture.runtime.drain(Instant::now());

        Arc::make_mut(&mut fixture.runtime.view.mapping_writeback)[0].preference =
            WritebackPreference::ReadOnly;
        fixture.runtime.send(SyncAction::SetWritebackEnabled {
            source_id: fixture.enabled.source_id,
            mapping: fixture.enabled.mapping.clone(),
            enabled: true,
        });
        assert!(matches!(
            fixture.pending.try_recv(),
            Ok(WorkerCommand::Action(SyncAction::SetWritebackEnabled { .. }))
        ));
        fixture.observe_note();
        fixture.expect_observation();
    }

    #[test]
    fn an_unqualified_queued_edit_does_not_start_the_early_send_timer() {
        let mut fixture = RuntimeFixture::automatic();
        fixture.runtime.view.mapping_writeback = Arc::new(vec![fixture.enabled.clone()]);
        let source_id = fixture.enabled.source_id;
        let outbox = OutboxView::Ready(Arc::new(vec![QueuedNote {
            operation_id: uuid::Uuid::new_v4(),
            note_id: NoteId::generate(),
            notebook_id: fixture.enabled.mapping.notebook_id.clone(),
            move_origin_notebook_id: None,
            title: "只在本机的编辑".to_owned(),
            state: QueuedNoteState::Blocked(LocalPendingReason::EditCapability),
        }]));
        let now = Instant::now();
        fixture
            .updates
            .send(WorkerUpdate::Saved { source_id, outbox, queued: true, message: None })
            .expect("后台已保留本机修改");
        fixture.runtime.drain(now);
        assert_eq!(fixture.runtime.deadline(), Some(now + POLL_INTERVAL));
        fixture.runtime.tick(now + SAVED_SYNC_DELAY);
        fixture.expect_no_command();
    }

    #[test]
    fn early_send_resumes_when_the_only_mapping_regains_write_access() {
        let start = Instant::now();
        for lost_remote_permission in [false, true] {
            let mut fixture = RuntimeFixture::automatic();
            let source_id = fixture.enabled.source_id;
            let outbox = OutboxView::Ready(Arc::new(vec![QueuedNote {
                operation_id: uuid::Uuid::new_v4(),
                note_id: NoteId::generate(),
                notebook_id: fixture.enabled.mapping.notebook_id.clone(),
                move_origin_notebook_id: None,
                title: "仍在队列中的纪要".into(),
                state: QueuedNoteState::Waiting,
            }]));
            fixture.runtime.view.mapping_writeback = Arc::new(vec![fixture.enabled.clone()]);
            fixture
                .updates
                .send(WorkerUpdate::Saved {
                    source_id,
                    outbox: outbox.clone(),
                    queued: true,
                    message: None,
                })
                .expect("已有本地保存需要发送");
            fixture.runtime.drain(start);
            assert_eq!(fixture.runtime.deadline(), Some(start + SAVED_SYNC_DELAY));

            let mut unavailable = fixture.enabled.clone();
            if lost_remote_permission {
                unavailable.can_enable = false;
            } else {
                unavailable.preference = WritebackPreference::Paused;
            }
            let update_mapping = |fixture: &mut RuntimeFixture, setting, now| {
                fixture
                    .updates
                    .send(WorkerUpdate::Complete(SyncView {
                        mapping_writeback: Arc::new(vec![setting]),
                        ..fixture.runtime.view.clone()
                    }))
                    .expect("后台刷新映射的权限及设置");
                fixture.runtime.drain(now);
                assert_eq!(fixture.runtime.view.outbox, outbox);
            };
            update_mapping(&mut fixture, unavailable, start);
            assert_eq!(fixture.runtime.deadline(), Some(start + POLL_INTERVAL));
            let restored_at = start + SAVED_SYNC_DELAY;
            fixture.runtime.tick(restored_at);
            fixture.expect_no_command();

            let enabled = fixture.enabled.clone();
            update_mapping(&mut fixture, enabled, restored_at);
            let early = restored_at + SAVED_SYNC_DELAY;
            assert_eq!(fixture.runtime.deadline(), Some(early));
            fixture.runtime.tick(early);
            fixture.expect_action(SyncAction::PullAutomatically);
        }
    }

    #[test]
    fn a_saved_successor_starts_the_early_timer_only_after_its_checkpoint_completes() {
        let mut fixture = RuntimeFixture::automatic();
        fixture.runtime.view.mapping_writeback = Arc::new(vec![fixture.enabled.clone()]);
        let successor = QueuedNote {
            operation_id: uuid::Uuid::new_v4(),
            note_id: NoteId::generate(),
            notebook_id: fixture.enabled.mapping.notebook_id.clone(),
            move_origin_notebook_id: None,
            title: "同一篇笔记的后续保存".into(),
            state: QueuedNoteState::Waiting,
        };
        let checkpoint = QueuedNote {
            operation_id: uuid::Uuid::new_v4(),
            state: QueuedNoteState::AwaitingEditBinding(Some("original-object".into())),
            ..successor.clone()
        };
        let source_id = fixture.enabled.source_id;
        let now = Instant::now();
        fixture
            .updates
            .send(WorkerUpdate::Saved {
                source_id,
                outbox: OutboxView::Ready(Arc::new(vec![checkpoint, successor.clone()])),
                queued: true,
                message: None,
            })
            .expect("后台已持久化后续保存");
        fixture.runtime.drain(now);
        assert_eq!(fixture.runtime.deadline(), Some(now + POLL_INTERVAL));
        let resumed_at = now + SAVED_SYNC_DELAY;
        fixture.runtime.tick(resumed_at);
        fixture.expect_no_command();

        fixture.runtime.send_at(SyncAction::Retry("original-object".into()), resumed_at);
        fixture.expect_action(SyncAction::Retry("original-object".into()));
        fixture
            .updates
            .send(WorkerUpdate::Complete(SyncView {
                phase: SyncPhase::Idle,
                outbox: OutboxView::Ready(Arc::new(vec![successor])),
                ..fixture.runtime.view.clone()
            }))
            .expect("后台已经更新共同基线");
        fixture.runtime.drain(resumed_at);

        let early = resumed_at + SAVED_SYNC_DELAY;
        assert_eq!(fixture.runtime.deadline(), Some(early));
        fixture.runtime.tick(early);
        fixture.expect_action(SyncAction::PullAutomatically);
        fixture.complete(early, SyncPhase::Idle);
        assert_eq!(fixture.runtime.deadline(), Some(early + POLL_INTERVAL));
    }

    #[test]
    fn early_sync_continues_when_the_ready_operation_changes_without_changing_the_count() {
        let mut fixture = RuntimeFixture::automatic();
        fixture.runtime.view.mapping_writeback = Arc::new(vec![fixture.enabled.clone()]);
        let waiting_note = || QueuedNote {
            operation_id: uuid::Uuid::new_v4(),
            note_id: NoteId::generate(),
            notebook_id: fixture.enabled.mapping.notebook_id.clone(),
            move_origin_notebook_id: None,
            title: "待同步的本地笔记".into(),
            state: QueuedNoteState::Waiting,
        };
        let first = waiting_note();
        let successor = waiting_note();
        let checkpoint = QueuedNote {
            operation_id: uuid::Uuid::new_v4(),
            state: QueuedNoteState::AwaitingEditBinding(Some("second-object".into())),
            ..successor.clone()
        };
        fixture.runtime.view.outbox =
            OutboxView::Ready(Arc::new(vec![first, checkpoint, successor.clone()]));
        let now = Instant::now();
        fixture.runtime.send_at(SyncAction::Pull, now);
        fixture.expect_action(SyncAction::Pull);

        fixture
            .updates
            .send(WorkerUpdate::Complete(SyncView {
                phase: SyncPhase::Idle,
                outbox: OutboxView::Ready(Arc::new(vec![successor])),
                ..fixture.runtime.view.clone()
            }))
            .expect("本轮已发送第一篇，并通过拉取完成另一篇的基线");
        fixture.runtime.drain(now);

        let early = now + SAVED_SYNC_DELAY;
        assert_eq!(fixture.runtime.deadline(), Some(early));
        fixture.runtime.tick(early);
        fixture.expect_action(SyncAction::PullAutomatically);
    }

    #[test]
    fn early_sync_deadline_survives_an_unrelated_result_and_follows_queue_progress() {
        let mut fixture = RuntimeFixture::new();
        let note = || QueuedNote {
            operation_id: uuid::Uuid::new_v4(),
            note_id: NoteId::generate(),
            notebook_id: fixture.enabled.mapping.notebook_id.clone(),
            move_origin_notebook_id: None,
            title: "纪要".into(),
            state: QueuedNoteState::Waiting,
        };
        fixture.runtime.view = SyncView {
            automatic: true,
            connected: true,
            mappings_reviewed: true,
            mapping_writeback: Arc::new(vec![fixture.enabled.clone()]),
            outbox: OutboxView::Ready(Arc::new(vec![note(), note()])),
            ..SyncView::default()
        };
        let source_id = fixture.enabled.source_id;
        let now = Instant::now();
        fixture
            .updates
            .send(WorkerUpdate::Saved {
                source_id,
                outbox: fixture.runtime.view.outbox.clone(),
                queued: true,
                message: None,
            })
            .expect("后台已保存出站意图");
        fixture.runtime.drain(now);
        let early = now + SAVED_SYNC_DELAY;
        assert_eq!(fixture.runtime.deadline(), Some(early));
        fixture
            .updates
            .send(WorkerUpdate::Complete(fixture.runtime.view.clone()))
            .expect("刷新设置成功");
        fixture.runtime.drain(now);
        assert_eq!(fixture.runtime.deadline(), Some(early));

        fixture.runtime.tick(early);
        fixture.expect_action(SyncAction::PullAutomatically);
        fixture
            .updates
            .send(WorkerUpdate::Complete(SyncView {
                outbox: OutboxView::Ready(Arc::new(vec![note()])),
                ..fixture.runtime.view.clone()
            }))
            .expect("同步确认了一篇笔记");
        fixture.runtime.drain(early);
        assert_eq!(fixture.runtime.deadline(), Some(early + SAVED_SYNC_DELAY));
        fixture.runtime.send(SyncAction::Pause);
        assert_eq!(fixture.runtime.deadline(), None);
    }

    #[test]
    fn status_bar_distinguishes_writes_waiting_to_send_from_writes_waiting_for_readback() {
        let operation = |state| QueuedNote {
            operation_id: uuid::Uuid::new_v4(),
            note_id: NoteId::generate(),
            notebook_id: "meeting-notes".into(),
            move_origin_notebook_id: None,
            title: "合成纪要".into(),
            state,
        };
        let mut view = SyncView {
            server: "https://nas.example".into(),
            last_success: Some(SystemTime::UNIX_EPOCH),
            mappings_reviewed: true,
            outbox: OutboxView::Ready(Arc::new(vec![
                operation(QueuedNoteState::Waiting),
                operation(QueuedNoteState::AwaitingEditReadback("minutes".into())),
            ])),
            ..SyncView::default()
        };
        assert_eq!(
            view.short_status().as_deref(),
            Some("同步待处理 · 1 项待发送 · 1 项写入待处理")
        );
        view.phase = SyncPhase::WaitingNetwork;
        assert_eq!(view.short_status().as_deref(), Some("离线 · 1 项待发送 · 1 项写入待处理"));
    }

    #[test]
    fn saved_observations_reach_the_worker_while_busy_and_disconnected() {
        let RuntimeFixture { mut runtime, workspace, enabled, pending, .. } = RuntimeFixture::new();
        let offline = MappingWriteSetting { can_enable: false, ..enabled };
        let generation = uuid::Uuid::new_v4();
        runtime.busy = true;
        runtime.view.phase = SyncPhase::WaitingLogin;
        runtime.view.source_generation = Some(generation);
        runtime.view.mapping_writeback = Arc::new(vec![
            offline.clone(),
            MappingWriteSetting {
                mapping: Mapping { notebook_id: "readonly".into(), directory: "资料".into() },
                preference: WritebackPreference::ReadOnly,
                ..offline.clone()
            },
        ]);
        let observed = SavedObservation::Watcher("会议/纪要.md".into());
        let stale = ActiveWorkspace { generation: 2, ..workspace.clone() };
        runtime.observe_saved_changes(&stale, vec![observed.clone()]);
        assert!(matches!(pending.try_recv(), Err(mpsc::TryRecvError::Empty)));

        runtime.observe_saved_changes(
            &workspace,
            vec![observed.clone(), SavedObservation::Watcher("资料/已发布.md".into())],
        );
        let WorkerCommand::Observe(batch) = pending.try_recv().expect("忙碌时保存仍应交给后台")
        else {
            panic!("应收到保存观察")
        };
        assert_eq!(batch.source_id, offline.source_id);
        assert_eq!(batch.generation, generation);
        assert_eq!(batch.mapping, offline.mapping);
        assert_eq!(batch.observations, [observed]);
        assert!(matches!(pending.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }
}
