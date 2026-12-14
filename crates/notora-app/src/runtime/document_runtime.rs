use std::collections::{HashMap, HashSet, VecDeque};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;

use appkit_core::tab_set::types::TabId;
use appkit_shell::editor_runtime::{
    CloseConfirmation, DocumentTextEditError, DocumentTextReplacement, EditorDocumentSummary,
    EditorNotification, EditorOutcome, EditorRuntime, OpenDisposition, PreparedDocumentSave,
};
use appkit_shell::prepared_tab::PreparedTab;
use appkit_shell::tab_runtime::DocumentEditingAccess;
use appkit_shell::{ShellEffect, ShellEvent};
use notora_core::note_command::{MoveNoteRequest, NoteCommand};
use notora_core::{
    DocumentIdentity, DocumentKind, ExternalFileId, NoteEditorMetadata, NoteId,
    UpdateNoteTitleRequest, document_title_projection, replace_document_title,
};

use crate::action::MetadataMutation;
use crate::autosave::{AutoSaveRequest, AutoSaveScheduler, SystemAutoSaveClock};
use crate::document_registry::DocumentRegistry;
use crate::editor_adapter::{
    LoadedDocument, prepare_loaded_document_with_access, prepare_untitled_document,
};
use crate::effect_executor::ManualSaveRequest;
use crate::external_files::{CanonicalExternalPath, ExternalFileSession};
use crate::product::{SynchronizedNoteReload, WorkspaceEventScope};
use crate::runtime_lru::{RuntimeLru, RuntimeTabState};
use crate::state::normalize_notora_title;
use winit::event_loop::EventLoopProxy;

const TRASH_SAVE_FAILURE_MESSAGE: &str = "笔记保存失败，因此未移入回收站";
const TRASH_SAVE_STALE_MESSAGE: &str = "笔记在保存完成前发生变化，因此未移入回收站";
const MOVE_SAVE_FAILURE_MESSAGE: &str = "笔记保存失败，因此未移动";
const MOVE_SAVE_STALE_MESSAGE: &str = "笔记在保存完成前发生变化，因此未移动";
const TITLE_SAVE_FAILURE_MESSAGE: &str = "笔记保存失败，因此未更新标题和文件名";
const TAB_WORKFLOW_IN_PROGRESS: &str = "此文档有正在处理的操作，请完成后重试";

#[derive(Clone, Copy)]
pub(super) struct DocumentSelection {
    pub(super) identity: Option<DocumentIdentity>,
    pub(super) generation: u64,
    pub(super) editing_access: DocumentEditingAccess,
}

pub(super) struct TitleCommitContext {
    pub(super) selected_identity: Option<DocumentIdentity>,
    pub(super) editable_workspace_note: bool,
    pub(super) metadata: Option<NoteEditorMetadata>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct WorkspaceNoteSaveCandidate {
    pub(super) tab_id: TabId,
    pub(super) content_revision: u64,
}

pub(super) struct WorkspaceNoteSaved {
    pub(super) note_id: NoteId,
    pub(super) absolute_path: PathBuf,
    pub(super) digest: String,
}

#[derive(Default)]
pub(super) struct DocumentOutcome {
    pub(super) actions: Vec<crate::action::NotoraAction>,
    pub(super) notifications: Vec<EditorNotification>,
    pub(super) shell_effect: ShellEffect,
    pub(super) needs_redraw: bool,
    pub(super) commands: Vec<DocumentCommand>,
    pub(super) workspace_note_saved: Option<WorkspaceNoteSaved>,
}

pub(super) enum DocumentCommand {
    ExecuteNote(NoteCommand),
    ExecuteTrash(crate::action::TrashOperation),
    RetryTitleUpdate(UpdateNoteTitleRequest),
    RequestCatalogReindex {
        tab_id: TabId,
        saved_path: Option<std::path::PathBuf>,
    },
    ChooseExternalSavePath {
        tab_id: TabId,
        external_file_id: ExternalFileId,
    },
    CanonicalizeExternalSaveAs {
        tab_id: TabId,
        external_file_id: ExternalFileId,
        content_revision: u64,
        saved_path: std::path::PathBuf,
    },
    ApplyExternalSaveAs {
        external_file_id: ExternalFileId,
        canonical_path: CanonicalExternalPath,
    },
    ProcessDueAutosaves,
    ExecuteMetadataMutation(crate::action::MetadataMutation),
    CaptureConflictRevision {
        identity: DocumentIdentity,
        tab_id: TabId,
        content_revision: u64,
        path: std::path::PathBuf,
    },
    SaveConflictCopy {
        identity: DocumentIdentity,
        prepared: PreparedDocumentSave,
        transform: Option<appkit_shell::editor_runtime::SavePayloadTransform>,
    },
    ReloadConflict {
        identity: DocumentIdentity,
        tab_id: TabId,
        content_revision: u64,
        path: std::path::PathBuf,
        session: Option<Arc<textora_encryption::UnlockedNoteSession>>,
    },
    ReadExternalFiles(Vec<(std::path::PathBuf, bool)>),
    LoadExternalDocument {
        request: crate::action::DocumentLoadRequest,
        canonical_path: CanonicalExternalPath,
    },
}

impl DocumentOutcome {
    pub(super) fn command(command: DocumentCommand) -> Self {
        Self { commands: vec![command], ..Self::default() }
    }

    fn absorb_editor_outcome(&mut self, outcome: EditorOutcome) {
        self.notifications.extend(outcome.notifications);
        self.shell_effect = self.shell_effect.merge(outcome.shell_effect);
    }

    fn failure(message: String) -> Self {
        Self {
            actions: vec![crate::action::NotoraAction::NoteCommandFailed(message)],
            ..Self::default()
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SaveAsPhase {
    AwaitingDisk,
    AwaitingCanonicalPath,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct PendingExternalSaveAs {
    external_file_id: ExternalFileId,
    content_revision: u64,
    phase: SaveAsPhase,
}

impl PendingExternalSaveAs {
    pub(super) fn new(external_file_id: ExternalFileId, content_revision: u64) -> Self {
        Self { external_file_id, content_revision, phase: SaveAsPhase::AwaitingDisk }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct PendingConflictRetry {
    pub(super) identity: DocumentIdentity,
    pub(super) content_revision: u64,
}

pub(super) struct ConflictRetryRevision {
    pub(super) identity: DocumentIdentity,
    pub(super) tab_id: TabId,
    pub(super) content_revision: u64,
    pub(super) path: std::path::PathBuf,
    pub(super) disk_revision: appkit_core::file_safety::DiskRevision,
}

pub(super) enum AfterSave {
    MoveToTrash(NoteId),
    Move(MoveNoteRequest),
    UpdateTitle(UpdateNoteTitleRequest),
}

impl AfterSave {
    pub(super) fn note_id(&self) -> NoteId {
        match self {
            Self::MoveToTrash(id) => *id,
            Self::Move(request) => request.note_id,
            Self::UpdateTitle(request) => request.note_id,
        }
    }

    fn command(self) -> DocumentCommand {
        match self {
            Self::MoveToTrash(note_id) => {
                DocumentCommand::ExecuteTrash(crate::action::TrashOperation::MoveToTrash {
                    note_id,
                })
            }
            Self::Move(request) => DocumentCommand::ExecuteNote(NoteCommand::Move(request)),
            Self::UpdateTitle(request) => {
                DocumentCommand::ExecuteNote(NoteCommand::UpdateTitle(request))
            }
        }
    }

    fn stale(self, outcome: &mut DocumentOutcome) {
        match self {
            Self::MoveToTrash(_) => {
                outcome.actions.push(trash_save_failure(TRASH_SAVE_STALE_MESSAGE))
            }
            Self::Move(_) => outcome.actions.push(note_save_failure(MOVE_SAVE_STALE_MESSAGE)),
            Self::UpdateTitle(request) => {
                outcome.commands.push(DocumentCommand::RetryTitleUpdate(request))
            }
        }
    }
}

#[derive(Default)]
enum TabEncryption {
    #[default]
    Plaintext,
    Encrypted {
        unlocked_session: Option<Arc<textora_encryption::UnlockedNoteSession>>,
    },
}

#[derive(Default)]
struct TabWorkflowAttachment {
    encryption: TabEncryption,
    save_failure_message: Option<String>,
    operation: PendingTabOperation,
}

#[derive(Default)]
pub(super) enum PendingTabOperation {
    #[default]
    None,
    ExternalSaveAs(PendingExternalSaveAs),
    ConflictRetry(PendingConflictRetry),
    AfterSave {
        action: AfterSave,
        content_revision: u64,
    },
}

impl PendingTabOperation {
    fn content_revision(&self) -> Option<u64> {
        match self {
            Self::None => None,
            Self::ExternalSaveAs(pending) => Some(pending.content_revision),
            Self::ConflictRetry(pending) => Some(pending.content_revision),
            Self::AfterSave { content_revision, .. } => Some(*content_revision),
        }
    }
}

/// editor、文档注册表与全部文档级 pending workflow 的唯一所有者。
pub(super) struct DocumentRuntime {
    #[cfg(not(test))]
    runtime_lru: RuntimeLru,
    #[cfg(test)]
    pub(super) runtime_lru: RuntimeLru,
    #[cfg(not(test))]
    document_registry: DocumentRegistry,
    #[cfg(test)]
    pub(super) document_registry: DocumentRegistry,
    tab_workflows: HashMap<TabId, TabWorkflowAttachment>,
    pending_synchronized_reloads: Vec<(WorkspaceEventScope, SynchronizedNoteReload)>,
    unlocked_workspace_note_sessions: HashMap<NoteId, Arc<textora_encryption::UnlockedNoteSession>>,
    #[cfg(not(test))]
    autosave: AutoSaveScheduler<SystemAutoSaveClock>,
    #[cfg(test)]
    pub(super) autosave: AutoSaveScheduler<SystemAutoSaveClock>,
    pending_external_file_closes: HashSet<ExternalFileId>,
    #[cfg(not(test))]
    pending_title_seeds: HashMap<NoteId, String>,
    #[cfg(test)]
    pub(super) pending_title_seeds: HashMap<NoteId, String>,
    #[cfg(not(test))]
    pending_metadata_generations: HashMap<NoteId, VecDeque<u64>>,
    #[cfg(test)]
    pub(super) pending_metadata_generations: HashMap<NoteId, VecDeque<u64>>,
    #[cfg(not(test))]
    pending_metadata_mutations: Vec<MetadataMutation>,
    #[cfg(test)]
    pub(super) pending_metadata_mutations: Vec<MetadataMutation>,
    #[cfg(not(test))]
    catalog_reconciliation_pending: bool,
    #[cfg(test)]
    pub(super) catalog_reconciliation_pending: bool,
    #[cfg(not(test))]
    editor_runtime: EditorRuntime,
    #[cfg(test)]
    pub(super) editor_runtime: EditorRuntime,
}

impl DocumentRuntime {
    pub(super) fn new(
        runtime_lru: RuntimeLru,
        autosave: AutoSaveScheduler<SystemAutoSaveClock>,
        editor_runtime: EditorRuntime,
    ) -> Self {
        Self {
            runtime_lru,
            document_registry: DocumentRegistry::default(),
            tab_workflows: HashMap::new(),
            pending_synchronized_reloads: Vec::new(),
            unlocked_workspace_note_sessions: HashMap::new(),
            autosave,
            pending_external_file_closes: HashSet::new(),
            pending_title_seeds: HashMap::new(),
            pending_metadata_generations: HashMap::new(),
            pending_metadata_mutations: Vec::new(),
            catalog_reconciliation_pending: false,
            editor_runtime,
        }
    }

    pub(super) fn editor(&self) -> &EditorRuntime {
        &self.editor_runtime
    }

    pub(super) fn editor_mut(&mut self) -> &mut EditorRuntime {
        &mut self.editor_runtime
    }

    pub(super) fn tab_for(&self, identity: DocumentIdentity) -> Option<TabId> {
        self.document_registry.tab_for(identity)
    }

    pub(super) fn identity_for(&self, tab_id: TabId) -> Option<DocumentIdentity> {
        self.document_registry.identity_for(tab_id)
    }

    pub(super) fn activate_registered_document(
        &mut self,
        identity: DocumentIdentity,
    ) -> Option<EditorOutcome> {
        let tab_id = self.document_registry.tab_for(identity)?;
        let auto_close_candidate =
            self.document_registry.preview_tab().filter(|preview_tab_id| *preview_tab_id != tab_id);
        let outcome = self.editor_runtime.activate(tab_id);

        if let Some(preview_tab_id) = auto_close_candidate
            && self.editor_runtime.document_summary(preview_tab_id).is_none()
        {
            self.unregister_tab(preview_tab_id);
        }
        if self.editor_runtime.active_tab_id() != Some(tab_id) {
            self.unregister_tab(tab_id);
            return None;
        }

        self.document_registry.touch_tab(tab_id);
        Some(outcome)
    }

    pub(super) fn touch_tab(&mut self, tab_id: TabId) {
        self.document_registry.touch_tab(tab_id);
    }

    pub(super) fn close_tab_discarding_changes(&mut self, tab_id: TabId) -> EditorOutcome {
        let outcome = self.editor_runtime.confirm_close(tab_id, CloseConfirmation::Discard);
        if self.editor_runtime.tab_index(tab_id).is_none() {
            self.unregister_tab(tab_id);
        }
        outcome
    }

    pub(super) fn unlocked_note_session(
        &self,
        tab_id: TabId,
    ) -> Option<Arc<textora_encryption::UnlockedNoteSession>> {
        match &self.tab_workflows.get(&tab_id)?.encryption {
            TabEncryption::Encrypted { unlocked_session } => unlocked_session.clone(),
            TabEncryption::Plaintext => None,
        }
    }

    pub(super) fn cached_unlocked_workspace_note_session(
        &self,
        note_id: NoteId,
    ) -> Option<Arc<textora_encryption::UnlockedNoteSession>> {
        self.unlocked_workspace_note_sessions.get(&note_id).cloned()
    }

    pub(super) fn discard_cached_unlocked_workspace_note_session(&mut self, note_id: NoteId) {
        self.unlocked_workspace_note_sessions.remove(&note_id);
    }

    fn unregister_tab(&mut self, tab_id: TabId) {
        self.autosave.cancel(tab_id);
        self.tab_workflows.remove(&tab_id);
        if let Some(DocumentIdentity::ExternalFile(external_file_id)) =
            self.document_registry.identity_for(tab_id)
        {
            self.pending_external_file_closes.remove(&external_file_id);
        }
        self.document_registry.remove_tab(tab_id);
    }

    pub(super) fn pending_operation(&self, tab_id: TabId) -> Option<&PendingTabOperation> {
        let operation = &self.tab_workflows.get(&tab_id)?.operation;
        (!matches!(operation, PendingTabOperation::None)).then_some(operation)
    }

    pub(super) fn start_pending_operation(
        &mut self,
        tab_id: TabId,
        operation: PendingTabOperation,
    ) -> Result<(), &'static str> {
        let attachment = self.tab_workflows.entry(tab_id).or_default();
        if !matches!(attachment.operation, PendingTabOperation::None) {
            return Err(TAB_WORKFLOW_IN_PROGRESS);
        }
        attachment.operation = operation;
        Ok(())
    }

    fn take_completed_save_operation(&mut self, request: AutoSaveRequest) -> PendingTabOperation {
        let Some(attachment) = self.tab_workflows.get_mut(&request.tab_id) else {
            return PendingTabOperation::None;
        };
        if matches!(attachment.operation, PendingTabOperation::ExternalSaveAs(_))
            || attachment.operation.content_revision() != Some(request.content_revision)
        {
            return PendingTabOperation::None;
        }
        std::mem::take(&mut attachment.operation)
    }

    fn clear_pending_operation(&mut self, tab_id: TabId) {
        if let Some(attachment) = self.tab_workflows.get_mut(&tab_id) {
            attachment.operation = PendingTabOperation::None;
        }
    }

    pub(super) fn request_external_file_close_after_save(
        &mut self,
        external_file_id: ExternalFileId,
    ) {
        self.pending_external_file_closes.insert(external_file_id);
    }

    pub(super) fn external_file_close_is_pending(&self, external_file_id: ExternalFileId) -> bool {
        self.pending_external_file_closes.contains(&external_file_id)
    }

    pub(super) fn cancel_external_file_close_after_save(
        &mut self,
        external_file_id: ExternalFileId,
    ) {
        self.pending_external_file_closes.remove(&external_file_id);
    }

    pub(super) fn take_external_file_close_after_save(
        &mut self,
        external_file_id: ExternalFileId,
    ) -> bool {
        self.pending_external_file_closes.remove(&external_file_id)
    }

    pub(super) fn take_due_autosaves(&mut self) -> Vec<AutoSaveRequest> {
        self.autosave.take_due_saves()
    }

    pub(super) fn next_autosave_deadline(&self) -> Option<std::time::Instant> {
        self.autosave.next_deadline()
    }

    pub(super) fn autosave_state(&self, tab_id: TabId) -> Option<crate::autosave::AutoSaveState> {
        self.autosave.state(tab_id)
    }

    pub(super) fn save_failure_message(&self, tab_id: TabId) -> Option<&str> {
        self.tab_workflows.get(&tab_id)?.save_failure_message.as_deref()
    }

    pub(super) fn clear_save_failure(&mut self, tab_id: TabId) {
        if let Some(attachment) = self.tab_workflows.get_mut(&tab_id) {
            attachment.save_failure_message = None;
        }
    }

    pub(super) fn workspace_note_save_candidates(&self) -> Vec<WorkspaceNoteSaveCandidate> {
        self.document_registry
            .documents_by_least_recently_used()
            .into_iter()
            .filter(|document| matches!(document.identity, DocumentIdentity::Note(_)))
            .filter_map(|document| {
                let summary = self.editor_runtime.document_summary(document.tab_id)?;
                summary.dirty.then_some(WorkspaceNoteSaveCandidate {
                    tab_id: document.tab_id,
                    content_revision: summary.content_revision,
                })
            })
            .collect()
    }

    pub(super) fn blocks_synchronized_update(&self, summary: &EditorDocumentSummary) -> bool {
        summary.dirty
            || self.pending_operation(summary.tab_id).is_some()
            || matches!(
                self.autosave_state(summary.tab_id),
                Some(crate::autosave::AutoSaveState::Saving { .. })
            )
    }

    pub(super) fn defer_synchronized_reload(
        &mut self,
        scope: WorkspaceEventScope,
        note: SynchronizedNoteReload,
    ) {
        self.pending_synchronized_reloads.push((scope, note));
    }

    pub(super) fn take_synchronized_reloads(
        &mut self,
    ) -> Vec<(WorkspaceEventScope, SynchronizedNoteReload)> {
        std::mem::take(&mut self.pending_synchronized_reloads)
    }

    pub(super) fn install_synchronized_document(
        &mut self,
        note_id: NoteId,
        previous: &EditorDocumentSummary,
        loaded: LoadedDocument,
    ) -> bool {
        let tab_id = previous.tab_id;
        if self.identity_for(tab_id) != Some(DocumentIdentity::Note(note_id))
            || self.tab_is_encrypted(tab_id)
        {
            return false;
        }
        let Some(current) = self.editor_runtime.document_summary(tab_id) else { return false };
        if self.blocks_synchronized_update(&current)
            || current.content_revision != previous.content_revision
            || current.disk_revision != previous.disk_revision
            || current.path.as_ref() != Some(&loaded.path)
        {
            return false;
        }
        let cursor = self.editor_runtime.tab_session(tab_id).map_or(0, |tab| {
            loaded
                .contents
                .floor_char_boundary(tab.document().cursor_offset().0.min(loaded.contents.len()))
        });
        let Ok(mut prepared) =
            crate::editor_adapter::prepare_loaded_document(&self.editor_runtime, loaded)
        else {
            return false;
        };
        prepared.document.set_cursor_offset_synced(cursor);
        prepared.document.content_revision = current.content_revision.saturating_add(1);
        self.editor_runtime.replace_document(tab_id, prepared.document)
    }

    pub(super) fn request_immediate_workspace_note_save(
        &mut self,
        origin: &notora_core::DocumentOrigin,
        candidate: WorkspaceNoteSaveCandidate,
    ) {
        self.autosave.request_immediate_save(origin, candidate.tab_id, candidate.content_revision);
    }

    pub(super) fn workspace_note_is_saved_at(&self, candidate: WorkspaceNoteSaveCandidate) -> bool {
        self.editor_runtime.document_summary(candidate.tab_id).is_some_and(|summary| {
            !summary.dirty && summary.content_revision == candidate.content_revision
        })
    }

    pub(super) fn workspace_note_revision(&self, tab_id: TabId) -> Option<(u64, bool)> {
        self.editor_runtime
            .document_summary(tab_id)
            .map(|summary| (summary.content_revision, summary.dirty))
    }

    /// 成功切换后只清理旧工作区笔记；外部文件及其保存流程必须继续存活。
    pub(super) fn close_workspace_note_tabs(&mut self) {
        let note_tabs = self
            .document_registry
            .documents_by_least_recently_used()
            .into_iter()
            .filter_map(|document| {
                matches!(document.identity, DocumentIdentity::Note(_)).then_some(document.tab_id)
            })
            .collect::<Vec<_>>();
        for tab_id in note_tabs {
            self.close_tab_discarding_changes(tab_id);
        }
        self.pending_title_seeds.clear();
        self.pending_metadata_generations.clear();
        self.pending_metadata_mutations.clear();
        self.pending_synchronized_reloads.clear();
        self.unlocked_workspace_note_sessions.clear();
        self.catalog_reconciliation_pending = false;
    }

    pub(super) fn schedule_autosave(
        &mut self,
        origin: &notora_core::DocumentOrigin,
        tab_id: TabId,
        content_revision: u64,
    ) -> Option<DocumentOutcome> {
        let previous = self.autosave.state(tab_id);
        self.autosave.on_content_changed(origin, tab_id, content_revision);
        let Some(crate::autosave::AutoSaveState::Scheduled {
            content_revision: previous_revision,
            ..
        }) = previous
        else {
            return None;
        };
        if previous_revision == content_revision
            || self.pending_operation(tab_id)?.content_revision() != Some(previous_revision)
        {
            return None;
        }
        let mut outcome = DocumentOutcome::default();
        self.handle_stale_save_operation(
            AutoSaveRequest { tab_id, content_revision: previous_revision },
            &mut outcome,
        );
        Some(outcome)
    }

    pub(super) fn has_in_flight_save(&self) -> bool {
        self.autosave.has_in_flight_save()
    }

    pub(super) fn set_runtime_tab_limit(&mut self, runtime_tab_limit: NonZeroUsize) {
        self.runtime_lru = RuntimeLru::new(runtime_tab_limit);
    }

    pub(super) fn set_autosave_idle_delay(&mut self, idle_delay: std::time::Duration) {
        self.autosave.set_idle_delay(idle_delay);
    }

    pub(super) fn reset_workspace_state(&mut self) {
        self.autosave.clear();
        self.tab_workflows.clear();
        self.pending_synchronized_reloads.clear();
        self.pending_title_seeds.clear();
        self.pending_metadata_generations.clear();
        self.pending_metadata_mutations.clear();
        self.unlocked_workspace_note_sessions.clear();
        self.catalog_reconciliation_pending = false;
    }

    pub(super) fn register_metadata_mutation(
        &mut self,
        mutation: MetadataMutation,
        note_id: NoteId,
        selection_generation: u64,
    ) -> bool {
        if self.pending_metadata_mutations.contains(&mutation) {
            return false;
        }
        self.pending_metadata_mutations.push(mutation);
        self.pending_metadata_generations
            .entry(note_id)
            .or_default()
            .push_back(selection_generation);
        true
    }

    pub(super) fn prepare_after_save(
        &mut self,
        action: AfterSave,
        origin: Option<notora_core::DocumentOrigin>,
    ) -> DocumentOutcome {
        let mut outcome = DocumentOutcome::default();
        let tab = self.document_registry.tab_for(DocumentIdentity::Note(action.note_id()));
        let Some(tab_id) = tab else {
            return DocumentOutcome::command(action.command());
        };
        let (missing, invalid_origin) = match action {
            AfterSave::MoveToTrash(_) => ("已打开的笔记不再可用", "只有工作区笔记可以移入回收站"),
            AfterSave::Move(_) => ("已打开的笔记不再可用，因此未移动", "只有工作区笔记可以移动"),
            AfterSave::UpdateTitle(_) => {
                ("已打开的笔记不再可用，因此未更新标题", "只有工作区笔记可以更新标题")
            }
        };
        let failure = if matches!(action, AfterSave::MoveToTrash(_)) {
            trash_save_failure
        } else {
            note_save_failure
        };
        let Some(summary) = self.editor_runtime.document_summary(tab_id) else {
            outcome.actions.push(failure(missing));
            return outcome;
        };
        if !summary.dirty {
            return DocumentOutcome::command(action.command());
        }
        let Some(origin) = origin else {
            outcome.actions.push(failure(invalid_origin));
            return outcome;
        };
        let content_revision = summary.content_revision;
        let pending = PendingTabOperation::AfterSave { action, content_revision };
        if let Err(message) = self.start_pending_operation(tab_id, pending) {
            outcome.actions.push(failure(message));
            return outcome;
        }
        self.autosave.request_immediate_save(&origin, tab_id, content_revision);
        DocumentOutcome::command(DocumentCommand::ProcessDueAutosaves)
    }

    pub(super) fn complete_metadata_mutation(
        &mut self,
        mutation: &MetadataMutation,
        note_id: NoteId,
    ) -> Option<u64> {
        if let Some(index) =
            self.pending_metadata_mutations.iter().position(|pending| pending == mutation)
        {
            self.pending_metadata_mutations.remove(index);
        }
        let queue = self.pending_metadata_generations.get_mut(&note_id)?;
        let generation = queue.pop_front();
        if queue.is_empty() {
            self.pending_metadata_generations.remove(&note_id);
        }
        generation
    }

    pub(super) fn record_catalog_reconciliation(&mut self, pending: bool) {
        self.catalog_reconciliation_pending = pending;
    }

    pub(super) fn install_loaded_preview(
        &mut self,
        request: crate::action::DocumentLoadRequest,
        document: LoadedDocument,
        selection: DocumentSelection,
    ) -> DocumentOutcome {
        if !Self::selection_matches(request, selection) {
            return DocumentOutcome::default();
        }
        if let Some(editor_outcome) = self.activate_registered_document(request.identity) {
            let mut outcome = DocumentOutcome::default();
            outcome.absorb_editor_outcome(editor_outcome);
            return outcome;
        }
        let prepared = match prepare_loaded_document_with_access(
            &self.editor_runtime,
            document,
            selection.editing_access,
        ) {
            Ok(prepared) => prepared,
            Err(error) => return DocumentOutcome::failure(error.to_string()),
        };
        self.install_prepared_preview(request, prepared, None, selection)
    }

    pub(super) fn install_created_encrypted_note(
        &mut self,
        request: crate::action::DocumentLoadRequest,
        document: LoadedDocument,
        session: Arc<textora_encryption::UnlockedNoteSession>,
        selection: DocumentSelection,
    ) -> DocumentOutcome {
        let outcome = self.install_loaded_preview(request, document, selection);
        if Self::selection_matches(request, selection)
            && let Some(tab_id) = self.document_registry.tab_for(request.identity)
        {
            self.tab_workflows.entry(tab_id).or_default().encryption =
                TabEncryption::Encrypted { unlocked_session: Some(Arc::clone(&session)) };
            if let DocumentIdentity::Note(note_id) = request.identity {
                self.unlocked_workspace_note_sessions.insert(note_id, session);
            }
            debug_assert!(self.unlocked_note_session(tab_id).is_some());
        }
        outcome
    }

    pub(super) fn install_prepared_preview(
        &mut self,
        request: crate::action::DocumentLoadRequest,
        prepared: PreparedTab,
        suggested_file_name: Option<String>,
        selection: DocumentSelection,
    ) -> DocumentOutcome {
        if !Self::selection_matches(request, selection) {
            return DocumentOutcome::default();
        }
        if let Some(editor_outcome) = self.activate_registered_document(request.identity) {
            let mut outcome = DocumentOutcome::default();
            outcome.absorb_editor_outcome(editor_outcome);
            return outcome;
        }
        let replaced_preview = self.document_registry.preview_tab();
        let editor_outcome = self.editor_runtime.install_prepared_tab(
            prepared,
            suggested_file_name,
            OpenDisposition::Preview,
        );
        let Some(tab_id) = self.editor_runtime.active_tab_id() else {
            return DocumentOutcome::failure("编辑器运行时未激活已安装的预览".to_owned());
        };
        if let Some(replaced_preview) = replaced_preview {
            self.unregister_tab(replaced_preview);
        }
        let _ = self.document_registry.register_preview(request.identity, tab_id);
        let mut outcome = DocumentOutcome::default();
        outcome.absorb_editor_outcome(editor_outcome);
        self.evict_excess_runtime_tabs();
        outcome
    }

    pub(super) fn promote_active_preview(&mut self) -> DocumentOutcome {
        let Some(tab_id) = self.editor_runtime.active_tab_id() else {
            return DocumentOutcome::default();
        };
        self.promote_preview_for_tab(tab_id)
    }

    pub(super) fn promote_preview_for_tab(&mut self, tab_id: TabId) -> DocumentOutcome {
        if self.editor_runtime.active_tab_id() != Some(tab_id)
            || self.editor_runtime.upgrade_active_preview()
                == appkit_core::navigator::NavEffect::None
            || !self.document_registry.upgrade_preview(tab_id)
        {
            return DocumentOutcome::default();
        }
        self.editor_runtime.request_redraw();
        DocumentOutcome { needs_redraw: true, ..DocumentOutcome::default() }
    }

    pub(super) fn selection_matches(
        request: crate::action::DocumentLoadRequest,
        selection: DocumentSelection,
    ) -> bool {
        selection.identity == Some(request.identity)
            && selection.generation == request.selection_generation
    }

    pub(super) fn submit_autosave(
        &mut self,
        request: AutoSaveRequest,
        event_loop_proxy: Option<EventLoopProxy<ShellEvent>>,
    ) -> DocumentOutcome {
        let Some(summary) = self.editor_runtime.document_summary(request.tab_id) else {
            let mut outcome = DocumentOutcome::default();
            self.cancel_pending_workflows(request, &mut outcome);
            self.unregister_tab(request.tab_id);
            return outcome;
        };
        if summary.content_revision != request.content_revision {
            self.handle_superseded_autosave(request, summary.content_revision, summary.dirty);
            let mut outcome = DocumentOutcome { needs_redraw: true, ..DocumentOutcome::default() };
            self.handle_stale_save_operation(request, &mut outcome);
            return outcome;
        }
        if !summary.dirty {
            return self.finish_redundant_autosave(request);
        }
        let prepared = match self.editor_runtime.prepare_save(request.tab_id) {
            Ok(prepared) => prepared,
            Err(error) => return self.fail_autosave(request, error.to_string()),
        };
        if let Err(message) = self.submit_prepared_save(prepared, event_loop_proxy) {
            return self.fail_autosave(request, message);
        }
        DocumentOutcome::default()
    }

    pub(super) fn save_manually(
        &mut self,
        request: ManualSaveRequest,
        origin: Option<notora_core::DocumentOrigin>,
        event_loop_proxy: Option<EventLoopProxy<ShellEvent>>,
    ) -> DocumentOutcome {
        match request {
            ManualSaveRequest::Note { tab_id, content_revision } => {
                let Some(origin) = origin else {
                    return DocumentOutcome::default();
                };
                self.autosave.request_immediate_save(&origin, tab_id, content_revision);
                DocumentOutcome {
                    commands: vec![DocumentCommand::ProcessDueAutosaves],
                    ..DocumentOutcome::default()
                }
            }
            ManualSaveRequest::ExistingExternalFile { tab_id } => {
                self.submit_manual_external_save(tab_id, event_loop_proxy).1
            }
            ManualSaveRequest::UntitledExternalFile { tab_id, external_file_id } => {
                DocumentOutcome {
                    commands: vec![DocumentCommand::ChooseExternalSavePath {
                        tab_id,
                        external_file_id,
                    }],
                    ..DocumentOutcome::default()
                }
            }
        }
    }

    pub(super) fn submit_manual_external_save(
        &mut self,
        tab_id: TabId,
        event_loop_proxy: Option<EventLoopProxy<ShellEvent>>,
    ) -> (bool, DocumentOutcome) {
        let prepared = match self.editor_runtime.prepare_save(tab_id) {
            Ok(prepared) => prepared,
            Err(error) => return (false, DocumentOutcome::failure(error.to_string())),
        };
        match self.submit_prepared_save(prepared, event_loop_proxy) {
            Ok(()) => (true, DocumentOutcome::default()),
            Err(message) => (false, DocumentOutcome::failure(message)),
        }
    }

    pub(super) fn save_external_file_as_to_path(
        &mut self,
        tab_id: TabId,
        external_file_id: ExternalFileId,
        path: std::path::PathBuf,
        event_loop_proxy: Option<EventLoopProxy<ShellEvent>>,
    ) -> (bool, DocumentOutcome) {
        let prepared = match self.editor_runtime.prepare_save_as(tab_id, &path) {
            Ok(prepared) => prepared,
            Err(error) => return (false, DocumentOutcome::failure(error.to_string())),
        };
        let pending = PendingExternalSaveAs::new(external_file_id, prepared.content_revision);
        if let Err(message) =
            self.start_pending_operation(tab_id, PendingTabOperation::ExternalSaveAs(pending))
        {
            return (false, DocumentOutcome::failure(message.to_owned()));
        }
        if let Err(message) = self.submit_prepared_save(prepared, event_loop_proxy) {
            self.clear_pending_operation(tab_id);
            return (false, DocumentOutcome::failure(message));
        }
        (true, DocumentOutcome::default())
    }

    fn complete_pending_external_save_as(
        &mut self,
        request: AutoSaveRequest,
        saved_path: Option<std::path::PathBuf>,
    ) -> Option<DocumentCommand> {
        let PendingTabOperation::ExternalSaveAs(pending) =
            &mut self.tab_workflows.get_mut(&request.tab_id)?.operation
        else {
            return None;
        };
        if pending.phase != SaveAsPhase::AwaitingDisk
            || pending.content_revision != request.content_revision
        {
            return None;
        }
        let Some(saved_path) = saved_path else {
            let id = pending.external_file_id;
            self.clear_pending_operation(request.tab_id);
            self.cancel_external_file_close_after_save(id);
            return None;
        };
        pending.phase = SaveAsPhase::AwaitingCanonicalPath;
        Some(DocumentCommand::CanonicalizeExternalSaveAs {
            tab_id: request.tab_id,
            external_file_id: pending.external_file_id,
            content_revision: pending.content_revision,
            saved_path,
        })
    }

    pub(super) fn complete_external_save_as_canonicalization(
        &mut self,
        tab_id: TabId,
        external_file_id: ExternalFileId,
        content_revision: u64,
        result: Result<CanonicalExternalPath, String>,
    ) -> DocumentOutcome {
        let Some(PendingTabOperation::ExternalSaveAs(pending)) = self.pending_operation(tab_id)
        else {
            return DocumentOutcome::default();
        };
        if pending.phase != SaveAsPhase::AwaitingCanonicalPath
            || pending.external_file_id != external_file_id
            || pending.content_revision != content_revision
        {
            return DocumentOutcome::default();
        }
        self.clear_pending_operation(tab_id);
        // 文件路径仍需更新，保存后产生的新编辑必须留在当前标签。
        if result.is_err() || !self.is_saved_revision(tab_id, content_revision) {
            self.cancel_external_file_close_after_save(external_file_id);
        }
        match result {
            Ok(canonical_path) => DocumentOutcome {
                commands: vec![DocumentCommand::ApplyExternalSaveAs {
                    external_file_id,
                    canonical_path,
                }],
                ..DocumentOutcome::default()
            },
            Err(message) => DocumentOutcome::failure(message),
        }
    }

    pub(super) fn open_external_paths(&self, paths: Vec<std::path::PathBuf>) -> DocumentOutcome {
        let requests = paths.into_iter().map(|path| (path, true)).collect::<Vec<_>>();
        if requests.is_empty() {
            return DocumentOutcome::default();
        }
        DocumentOutcome {
            commands: vec![DocumentCommand::ReadExternalFiles(requests)],
            ..DocumentOutcome::default()
        }
    }

    pub(super) fn restore_external_paths(
        &self,
        paths: Vec<std::path::PathBuf>,
        saved_last_path: Option<&std::path::Path>,
    ) -> DocumentOutcome {
        let requests = paths
            .into_iter()
            .map(|path| {
                let activate = saved_last_path.is_some_and(|saved_path| saved_path == path);
                (path, activate)
            })
            .collect::<Vec<_>>();
        if requests.is_empty() {
            return DocumentOutcome::default();
        }
        DocumentOutcome {
            commands: vec![DocumentCommand::ReadExternalFiles(requests)],
            ..DocumentOutcome::default()
        }
    }

    pub(super) fn prepare_external_document(
        &mut self,
        request: crate::action::DocumentLoadRequest,
        session: Option<ExternalFileSession>,
        selection: DocumentSelection,
    ) -> DocumentOutcome {
        let unavailable =
            || DocumentOutcome::failure("外部文档不可用；请重新定位或移除对应会话".to_owned());
        let Some(session) = session else {
            return unavailable();
        };
        match session {
            ExternalFileSession::Existing { canonical_path, .. } => DocumentOutcome {
                commands: vec![DocumentCommand::LoadExternalDocument { request, canonical_path }],
                ..DocumentOutcome::default()
            },
            ExternalFileSession::Untitled { kind, .. } => {
                let (prepared, suggested_file_name) =
                    match prepare_untitled_document(&self.editor_runtime, kind) {
                        Ok(prepared) => prepared,
                        Err(error) => return DocumentOutcome::failure(error.to_string()),
                    };
                self.install_prepared_preview(
                    request,
                    prepared,
                    Some(suggested_file_name),
                    selection,
                )
            }
            ExternalFileSession::Missing { .. } => unavailable(),
        }
    }

    pub(super) fn retry_conflicted_document_save(
        &self,
        identity: DocumentIdentity,
    ) -> DocumentOutcome {
        let Some(tab_id) = self.document_registry.tab_for(identity) else {
            return DocumentOutcome::default();
        };
        let Some(summary) = self.editor_runtime.document_summary(tab_id) else {
            return DocumentOutcome::default();
        };
        let Some(path) = summary.path else {
            return DocumentOutcome::default();
        };
        DocumentOutcome {
            commands: vec![DocumentCommand::CaptureConflictRevision {
                identity,
                tab_id,
                content_revision: summary.content_revision,
                path,
            }],
            ..DocumentOutcome::default()
        }
    }

    pub(super) fn complete_conflict_retry_revision_capture(
        &mut self,
        revision: ConflictRetryRevision,
        origin: Option<notora_core::DocumentOrigin>,
        event_loop_proxy: Option<EventLoopProxy<ShellEvent>>,
    ) -> DocumentOutcome {
        let ConflictRetryRevision { identity, tab_id, content_revision, path, disk_revision } =
            revision;
        if self.document_registry.identity_for(tab_id) != Some(identity)
            || !self.editor_runtime.document_summary(tab_id).is_some_and(|summary| {
                summary.content_revision == content_revision
                    && summary.path.as_deref() == Some(path.as_path())
            })
        {
            return DocumentOutcome::default();
        }
        let request = match origin {
            Some(notora_core::DocumentOrigin::Note { .. }) => {
                ManualSaveRequest::Note { tab_id, content_revision }
            }
            Some(notora_core::DocumentOrigin::ExternalFile { .. }) => {
                ManualSaveRequest::ExistingExternalFile { tab_id }
            }
            Some(notora_core::DocumentOrigin::UntitledExternal { .. }) => {
                return DocumentOutcome::failure("未命名文档没有可重试的磁盘冲突".to_owned());
            }
            None => return DocumentOutcome::default(),
        };
        let pending = PendingConflictRetry { identity, content_revision };
        if let Err(message) =
            self.start_pending_operation(tab_id, PendingTabOperation::ConflictRetry(pending))
        {
            return DocumentOutcome::failure(message.to_owned());
        }
        if !self.editor_runtime.update_document_path(tab_id, path, Some(disk_revision)) {
            self.clear_pending_operation(tab_id);
            return DocumentOutcome::default();
        }
        if matches!(request, ManualSaveRequest::Note { .. }) {
            return self.save_manually(request, origin, event_loop_proxy);
        }
        let (submitted, outcome) = self.submit_manual_external_save(tab_id, event_loop_proxy);
        if !submitted {
            self.clear_pending_operation(tab_id);
        }
        outcome
    }

    pub(super) fn prepare_conflict_copy(
        &mut self,
        identity: DocumentIdentity,
        path: std::path::PathBuf,
    ) -> DocumentOutcome {
        let Some(tab_id) = self.document_registry.tab_for(identity) else {
            return DocumentOutcome::default();
        };
        if self.tab_is_encrypted(tab_id) {
            return DocumentOutcome::failure(
                "加密笔记不能导出明文冲突副本；请重新加载或重试加密保存".to_owned(),
            );
        }
        let prepared = match self.editor_runtime.prepare_save_as(tab_id, &path) {
            Ok(prepared) => prepared,
            Err(error) => return DocumentOutcome::failure(error.to_string()),
        };
        DocumentOutcome {
            commands: vec![DocumentCommand::SaveConflictCopy {
                identity,
                prepared,
                transform: None,
            }],
            ..DocumentOutcome::default()
        }
    }

    pub(super) fn is_encrypted_note(&self, identity: DocumentIdentity) -> bool {
        self.document_registry.tab_for(identity).is_some_and(|tab_id| self.tab_is_encrypted(tab_id))
    }

    pub(super) fn prepare_encrypted_conflict_copy(
        &mut self,
        identity: DocumentIdentity,
        path: std::path::PathBuf,
        password: Arc<textora_encryption::EncryptionPassword>,
    ) -> DocumentOutcome {
        let Some(tab_id) = self.document_registry.tab_for(identity) else {
            return DocumentOutcome::default();
        };
        if !self.tab_is_encrypted(tab_id) {
            return DocumentOutcome::failure("当前文档不是加密笔记".to_owned());
        }
        let prepared = match self.editor_runtime.prepare_save_as(tab_id, &path) {
            Ok(prepared) => prepared,
            Err(error) => return DocumentOutcome::failure(error.to_string()),
        };
        let transform = appkit_shell::editor_runtime::SavePayloadTransform::new(move |plaintext| {
            textora_encryption::create_encrypted_markdown(&password, plaintext)
                .map(|created| created.into_parts().0)
                .map_err(|error| error.to_string())
        });
        DocumentOutcome {
            commands: vec![DocumentCommand::SaveConflictCopy {
                identity,
                prepared,
                transform: Some(transform),
            }],
            ..DocumentOutcome::default()
        }
    }

    pub(super) fn reload_conflicted_document(&self, identity: DocumentIdentity) -> DocumentOutcome {
        let Some(tab_id) = self.document_registry.tab_for(identity) else {
            return DocumentOutcome::default();
        };
        let Some(summary) = self.editor_runtime.document_summary(tab_id) else {
            return DocumentOutcome::default();
        };
        let Some(path) = summary.path else {
            return DocumentOutcome::default();
        };
        DocumentOutcome {
            commands: vec![DocumentCommand::ReloadConflict {
                identity,
                tab_id,
                content_revision: summary.content_revision,
                path,
                session: self.unlocked_note_session(tab_id),
            }],
            ..DocumentOutcome::default()
        }
    }

    pub(super) fn complete_conflict_reload(
        &mut self,
        identity: DocumentIdentity,
        tab_id: TabId,
        content_revision: u64,
        loaded: LoadedDocument,
    ) -> DocumentOutcome {
        if self.document_registry.identity_for(tab_id) != Some(identity) {
            return DocumentOutcome::default();
        }
        let Some(summary) = self.editor_runtime.document_summary(tab_id) else {
            return DocumentOutcome::default();
        };
        if summary.content_revision != content_revision {
            return DocumentOutcome::failure("加载磁盘版本时文档已发生变化".to_owned());
        }
        let prepared =
            match crate::editor_adapter::prepare_loaded_document(&self.editor_runtime, loaded) {
                Ok(prepared) => prepared,
                Err(error) => return DocumentOutcome::failure(error.to_string()),
            };
        if !self.editor_runtime.replace_document(tab_id, prepared.document) {
            return DocumentOutcome::default();
        }
        self.autosave.cancel(tab_id);
        self.clear_save_failure(tab_id);
        DocumentOutcome {
            actions: vec![crate::action::NotoraAction::SaveConflictResolved { identity }],
            ..DocumentOutcome::default()
        }
    }

    pub(super) fn commit_active_note_title(
        &mut self,
        title: String,
        context: TitleCommitContext,
    ) -> DocumentOutcome {
        let Some(tab_id) = self.editor_runtime.active_tab_id() else {
            return DocumentOutcome::failure("当前没有活动笔记".to_owned());
        };
        let Some(identity @ DocumentIdentity::Note(note_id)) =
            self.document_registry.identity_for(tab_id)
        else {
            return DocumentOutcome::failure("标题只能编辑工作区笔记".to_owned());
        };
        if context.selected_identity != Some(identity) || !context.editable_workspace_note {
            return DocumentOutcome::failure("当前活动文档不是可编辑的工作区笔记".to_owned());
        }
        let Some(metadata) = context.metadata else {
            return DocumentOutcome::failure("笔记命名状态尚未加载".to_owned());
        };
        let normalized_title = normalize_notora_title(&title);
        let mutation = match metadata.title_initialization {
            notora_core::TitleInitialization::AwaitingFirstCommit => {
                crate::action::MetadataMutation::CompleteTitleInitializationFromHeader {
                    note_id,
                    title: normalized_title,
                }
            }
            notora_core::TitleInitialization::Independent => {
                return DocumentOutcome {
                    commands: vec![DocumentCommand::RetryTitleUpdate(UpdateNoteTitleRequest {
                        note_id,
                        expected_title_revision: metadata.title_revision,
                        title: normalized_title,
                    })],
                    ..DocumentOutcome::default()
                };
            }
        };
        DocumentOutcome {
            commands: vec![DocumentCommand::ExecuteMetadataMutation(mutation)],
            ..DocumentOutcome::default()
        }
    }

    pub(super) fn initialize_title_after_save(
        &self,
        tab_id: TabId,
        saved_content_revision: u64,
        initialization: Option<notora_core::TitleInitialization>,
    ) -> DocumentOutcome {
        let Some(DocumentIdentity::Note(note_id)) = self.document_registry.identity_for(tab_id)
        else {
            return DocumentOutcome::default();
        };
        if initialization != Some(notora_core::TitleInitialization::AwaitingFirstCommit) {
            return DocumentOutcome::default();
        }
        let Some(summary) = self.editor_runtime.document_summary(tab_id) else {
            return DocumentOutcome::default();
        };
        let Some(path) = summary.path.as_deref() else {
            return DocumentOutcome::default();
        };
        let Some(kind @ (DocumentKind::Markdown | DocumentKind::Mindmap)) =
            DocumentKind::from_path(path)
        else {
            return DocumentOutcome::default();
        };
        let Some(snapshot) = self.editor_runtime.document_text_snapshot(tab_id) else {
            return DocumentOutcome::default();
        };
        if snapshot.content_revision != saved_content_revision {
            return DocumentOutcome::default();
        }
        let mutation = crate::action::MetadataMutation::CompleteTitleInitializationFromDocument {
            note_id,
            title: initial_title_from_document(kind, &snapshot.text),
        };
        DocumentOutcome {
            commands: vec![DocumentCommand::ExecuteMetadataMutation(mutation)],
            ..DocumentOutcome::default()
        }
    }

    pub(super) fn apply_title_initialization_outcome(
        &mut self,
        mutation: &crate::action::MetadataMutation,
        outcome: crate::action::MetadataMutationOutcome,
        note_id: NoteId,
        title_revision: u64,
    ) -> DocumentOutcome {
        let command = match (mutation, outcome) {
            (
                crate::action::MetadataMutation::CompleteTitleInitializationFromHeader {
                    title,
                    ..
                },
                crate::action::MetadataMutationOutcome::TitleInitializationWon,
            ) => {
                self.pending_title_seeds.insert(note_id, title.clone());
                Some(DocumentCommand::ExecuteNote(NoteCommand::UpdateTitle(
                    UpdateNoteTitleRequest {
                        note_id,
                        expected_title_revision: title_revision,
                        title: title.clone(),
                    },
                )))
            }
            (
                crate::action::MetadataMutation::CompleteTitleInitializationFromHeader {
                    title,
                    ..
                },
                crate::action::MetadataMutationOutcome::TitleInitializationLost,
            )
            | (
                crate::action::MetadataMutation::CompleteTitleInitializationFromDocument {
                    title: Some(title),
                    ..
                },
                crate::action::MetadataMutationOutcome::TitleInitializationWon,
            ) => Some(DocumentCommand::RetryTitleUpdate(UpdateNoteTitleRequest {
                note_id,
                expected_title_revision: title_revision,
                title: title.clone(),
            })),
            _ => None,
        };
        DocumentOutcome { commands: command.into_iter().collect(), ..DocumentOutcome::default() }
    }

    pub(super) fn complete_pending_title_seed(
        &mut self,
        result: &notora_core::note_command::NoteCommandResult,
    ) -> DocumentOutcome {
        if result.outcome != notora_core::NoteCommandOutcome::TitleUpdated {
            return DocumentOutcome::default();
        }
        let Some(title) = self.pending_title_seeds.remove(&result.note.note_id) else {
            return DocumentOutcome::default();
        };
        if result.note.kind != DocumentKind::Mindmap {
            return DocumentOutcome::default();
        }
        self.seed_mindmap_root_title(result.note.note_id, &title)
    }

    fn seed_mindmap_root_title(&mut self, note_id: NoteId, title: &str) -> DocumentOutcome {
        let identity = DocumentIdentity::Note(note_id);
        let Some(tab_id) = self.document_registry.tab_for(identity) else {
            return DocumentOutcome::default();
        };
        let Some(snapshot) = self.editor_runtime.document_text_snapshot(tab_id) else {
            return DocumentOutcome::default();
        };
        let Some(path) =
            self.editor_runtime.document_summary(tab_id).and_then(|summary| summary.path)
        else {
            return DocumentOutcome::default();
        };
        if DocumentKind::from_path(&path) != Some(DocumentKind::Mindmap) {
            return DocumentOutcome::default();
        }
        let projected_source = replace_document_title(DocumentKind::Mindmap, &snapshot.text, title);
        let Some((range, replacement)) =
            single_range_replacement(&snapshot.text, &projected_source)
        else {
            return DocumentOutcome::default();
        };
        let request = DocumentTextReplacement {
            tab_id,
            content_revision: snapshot.content_revision,
            range,
            replacement,
        };
        match self.editor_runtime.replace_document_text(request) {
            Ok(editor_outcome) => {
                let mut outcome = DocumentOutcome::default();
                outcome.absorb_editor_outcome(editor_outcome);
                self.move_mindmap_cursor_to_root_end(tab_id);
                outcome
            }
            Err(error) => DocumentOutcome::failure(title_edit_error_message(error)),
        }
    }

    fn move_mindmap_cursor_to_root_end(&mut self, tab_id: TabId) {
        let Some(snapshot) = self.editor_runtime.document_text_snapshot(tab_id) else {
            return;
        };
        let Ok(tree) = textora_mindmap::mmf::parser::parse(&snapshot.text) else {
            return;
        };
        let Some(mut tab) = self.editor_runtime.tab_session_mut(tab_id) else {
            return;
        };
        tab.document_mut().cursor_mut().selection_anchor = None;
        tab.document_mut().cursor_move_to_offset(tree.root().title_byte_range.end);
    }

    pub(super) fn drain_save_completions(&mut self) -> Vec<DocumentOutcome> {
        self.editor_runtime
            .drain_save_completions()
            .into_iter()
            .filter_map(|completion| {
                self.editor_runtime.tab_index(completion.tab_id)?;
                let request = AutoSaveRequest {
                    tab_id: completion.tab_id,
                    content_revision: completion.content_revision,
                };
                let concurrent_modification = matches!(
                    &completion.result,
                    Err(appkit_core::document::DocumentSaveError::ConcurrentModification)
                );
                let failure_message =
                    completion.result.as_ref().err().map(std::string::ToString::to_string);
                let identity = self.document_registry.identity_for(request.tab_id);
                let conflict_identity = if concurrent_modification { identity } else { None };
                let save_succeeded = completion.result.is_ok();
                let revision = completion.result.as_ref().ok();
                let saved_path = revision.map(|revision| revision.path.clone());
                let mut outcome = DocumentOutcome::default();
                if let (Some(DocumentIdentity::Note(note_id)), Some(revision)) =
                    (identity, revision)
                    && revision.path.is_absolute()
                {
                    outcome.workspace_note_saved = Some(WorkspaceNoteSaved {
                        note_id,
                        absolute_path: revision.path.clone(),
                        digest: revision.content_hash.to_hex().to_string(),
                    });
                }
                outcome
                    .absorb_editor_outcome(self.editor_runtime.apply_save_completion(completion));
                outcome
                    .commands
                    .extend(self.complete_pending_external_save_as(request, saved_path.clone()));
                if save_succeeded {
                    self.finish_successful_save(request, saved_path, &mut outcome);
                } else {
                    self.finish_failed_save(
                        request,
                        failure_message,
                        conflict_identity,
                        &mut outcome,
                    );
                }
                Some(outcome)
            })
            .collect()
    }

    pub(super) fn is_saved_revision(&self, tab_id: TabId, content_revision: u64) -> bool {
        self.editor_runtime
            .document_summary(tab_id)
            .is_some_and(|summary| !summary.dirty && summary.content_revision == content_revision)
    }

    pub(super) fn record_autosave_failure(
        &mut self,
        request: AutoSaveRequest,
        message: String,
    ) -> DocumentOutcome {
        self.tab_workflows.entry(request.tab_id).or_default().save_failure_message = Some(message);
        self.autosave.on_save_failed(request);
        self.editor_runtime.request_redraw();
        DocumentOutcome { needs_redraw: true, ..DocumentOutcome::default() }
    }

    fn finish_successful_save(
        &mut self,
        request: AutoSaveRequest,
        saved_path: Option<std::path::PathBuf>,
        outcome: &mut DocumentOutcome,
    ) {
        self.clear_save_failure(request.tab_id);
        self.autosave.on_save_completed(request);
        outcome
            .commands
            .push(DocumentCommand::RequestCatalogReindex { tab_id: request.tab_id, saved_path });
        self.resume_pending_after_save(request, outcome);
    }

    fn resume_pending_after_save(
        &mut self,
        request: AutoSaveRequest,
        outcome: &mut DocumentOutcome,
    ) {
        match self.take_completed_save_operation(request) {
            PendingTabOperation::AfterSave { action, content_revision } => {
                if self.is_saved_revision(request.tab_id, content_revision) {
                    outcome.commands.push(action.command());
                } else {
                    action.stale(outcome);
                }
            }
            PendingTabOperation::ConflictRetry(pending) => {
                outcome.actions.push(crate::action::NotoraAction::SaveConflictResolved {
                    identity: pending.identity,
                });
            }
            PendingTabOperation::ExternalSaveAs(_) | PendingTabOperation::None => {}
        }
    }

    fn finish_failed_save(
        &mut self,
        request: AutoSaveRequest,
        failure_message: Option<String>,
        conflict_identity: Option<DocumentIdentity>,
        outcome: &mut DocumentOutcome,
    ) {
        if let Some(message) = failure_message {
            self.tab_workflows.entry(request.tab_id).or_default().save_failure_message =
                Some(message);
            self.autosave.on_save_failed(request);
            self.editor_runtime.request_redraw();
            outcome.needs_redraw = true;
        } else {
            self.autosave.on_save_failed(request);
        }
        self.cancel_pending_workflows(request, outcome);
        if let Some(identity) = conflict_identity {
            outcome.actions.push(crate::action::NotoraAction::SaveConflictDetected {
                identity,
                content_revision: request.content_revision,
            });
        }
    }

    fn handle_superseded_autosave(
        &mut self,
        request: AutoSaveRequest,
        current_content_revision: u64,
        current_dirty: bool,
    ) {
        self.clear_save_failure(request.tab_id);
        if current_dirty {
            self.autosave.on_save_superseded(request, current_content_revision);
        } else {
            self.autosave.cancel(request.tab_id);
        }
        self.editor_runtime.request_redraw();
    }

    fn finish_redundant_autosave(&mut self, request: AutoSaveRequest) -> DocumentOutcome {
        self.autosave.cancel(request.tab_id);
        self.clear_save_failure(request.tab_id);
        self.editor_runtime.request_redraw();
        let mut outcome = DocumentOutcome { needs_redraw: true, ..DocumentOutcome::default() };
        self.resume_pending_after_save(request, &mut outcome);
        outcome
    }

    fn fail_autosave(&mut self, request: AutoSaveRequest, message: String) -> DocumentOutcome {
        let mut outcome = self.record_autosave_failure(request, message);
        self.cancel_pending_workflows(request, &mut outcome);
        outcome
    }

    fn cancel_pending_workflows(
        &mut self,
        request: AutoSaveRequest,
        outcome: &mut DocumentOutcome,
    ) {
        if let PendingTabOperation::AfterSave { action, .. } =
            self.take_completed_save_operation(request)
        {
            outcome.actions.push(match action {
                AfterSave::MoveToTrash(_) => trash_save_failure(TRASH_SAVE_FAILURE_MESSAGE),
                AfterSave::Move(_) => note_save_failure(MOVE_SAVE_FAILURE_MESSAGE),
                AfterSave::UpdateTitle(_) => note_save_failure(TITLE_SAVE_FAILURE_MESSAGE),
            });
        }
    }

    fn handle_stale_save_operation(
        &mut self,
        request: AutoSaveRequest,
        outcome: &mut DocumentOutcome,
    ) {
        if let PendingTabOperation::AfterSave { action, .. } =
            self.take_completed_save_operation(request)
        {
            action.stale(outcome);
        }
    }

    pub(super) fn submit_prepared_save(
        &mut self,
        prepared: PreparedDocumentSave,
        event_loop_proxy: Option<EventLoopProxy<ShellEvent>>,
    ) -> Result<(), String> {
        let proxy = event_loop_proxy.ok_or_else(|| "事件循环启动前保存线程不可用".to_owned())?;
        let transform = self.save_payload_transform(prepared.tab_id)?;
        let wake = move || {
            let _ = proxy.send_event(ShellEvent::SaveResultsReady);
        };
        match transform {
            Some(transform) => {
                self.editor_runtime.submit_save_with_transform(prepared, transform, wake)
            }
            None => self.editor_runtime.submit_save(prepared, wake),
        }
    }

    pub(super) fn save_payload_transform(
        &self,
        tab_id: TabId,
    ) -> Result<Option<appkit_shell::editor_runtime::SavePayloadTransform>, String> {
        if !self.tab_is_encrypted(tab_id) {
            return Ok(None);
        }
        let session = self
            .unlocked_note_session(tab_id)
            .ok_or_else(|| "加密笔记缺少解锁会话，保存已取消".to_owned())?;
        Ok(Some(appkit_shell::editor_runtime::SavePayloadTransform::new(move |plaintext| {
            textora_encryption::encrypt_markdown_with_session(&session, plaintext)
                .map_err(|error| error.to_string())
        })))
    }

    fn tab_is_encrypted(&self, tab_id: TabId) -> bool {
        self.tab_workflows.get(&tab_id).is_some_and(|attachment| {
            matches!(attachment.encryption, TabEncryption::Encrypted { .. })
        })
    }

    pub(super) fn encrypted_note_tabs(&self) -> HashSet<TabId> {
        self.tab_workflows
            .iter()
            .filter_map(|(&tab_id, attachment)| {
                matches!(attachment.encryption, TabEncryption::Encrypted { .. }).then_some(tab_id)
            })
            .collect()
    }

    #[cfg(test)]
    pub(super) fn remove_unlocked_note_session_for_test(&mut self, tab_id: TabId) {
        if let Some(attachment) = self.tab_workflows.get_mut(&tab_id)
            && let TabEncryption::Encrypted { unlocked_session } = &mut attachment.encryption
        {
            *unlocked_session = None;
        }
    }

    pub(super) fn evict_excess_runtime_tabs(&mut self) {
        let active_tab_id = self.editor_runtime.active_tab_id();
        let runtime_tabs = self
            .editor_runtime
            .tab_ids_in_order()
            .into_iter()
            .filter_map(|tab_id| {
                let summary = self.editor_runtime.document_summary(tab_id)?;
                Some(RuntimeTabState {
                    tab_id,
                    is_dirty: summary.dirty,
                    is_saving: matches!(
                        self.autosave.state(tab_id),
                        Some(crate::autosave::AutoSaveState::Saving { .. })
                    ),
                    is_pinned: self.editor_runtime.is_pinned(tab_id),
                    is_active: active_tab_id == Some(tab_id),
                })
            })
            .collect::<Vec<_>>();
        for candidate in self.runtime_lru.select_evictions(&self.document_registry, &runtime_tabs) {
            self.close_tab_discarding_changes(candidate.tab_id);
        }
    }
}

fn note_save_failure(message: &str) -> crate::action::NotoraAction {
    crate::action::NotoraAction::NoteCommandFailed(message.to_owned())
}

fn trash_save_failure(message: &str) -> crate::action::NotoraAction {
    crate::action::NotoraAction::TrashOperationFailed(
        crate::action::TrashOperationFailure::Message(message.to_owned()),
    )
}

fn single_range_replacement(
    original: &str,
    projected: &str,
) -> Option<(std::ops::Range<usize>, String)> {
    if original == projected {
        return None;
    }
    let original_bytes = original.as_bytes();
    let projected_bytes = projected.as_bytes();
    let mut prefix = 0;
    while prefix < original_bytes.len()
        && prefix < projected_bytes.len()
        && original_bytes[prefix] == projected_bytes[prefix]
    {
        prefix += 1;
    }
    while prefix > 0 && (!original.is_char_boundary(prefix) || !projected.is_char_boundary(prefix))
    {
        prefix -= 1;
    }

    let mut suffix = 0;
    while suffix < original_bytes.len().saturating_sub(prefix)
        && suffix < projected_bytes.len().saturating_sub(prefix)
        && original_bytes[original_bytes.len() - suffix - 1]
            == projected_bytes[projected_bytes.len() - suffix - 1]
    {
        suffix += 1;
    }
    while suffix > 0
        && (!original.is_char_boundary(original.len() - suffix)
            || !projected.is_char_boundary(projected.len() - suffix))
    {
        suffix -= 1;
    }

    let original_end = original.len() - suffix;
    let projected_end = projected.len() - suffix;
    Some((prefix..original_end, projected[prefix..projected_end].to_owned()))
}

fn title_edit_error_message(error: DocumentTextEditError) -> String {
    match error {
        DocumentTextEditError::UnknownTab { .. } => "当前笔记已关闭，请重新选择".to_owned(),
        DocumentTextEditError::StaleRevision { .. } => "笔记已发生变化，请重新提交标题".to_owned(),
        DocumentTextEditError::InvalidByteRange { .. } => "标题范围无效，请重新提交".to_owned(),
        DocumentTextEditError::ReadOnly { .. } => "当前笔记不可编辑".to_owned(),
    }
}

pub(super) fn initial_title_from_document(kind: DocumentKind, source: &str) -> Option<String> {
    let candidate = match kind {
        DocumentKind::Markdown => document_title_projection(kind, source).title,
        DocumentKind::Mindmap => {
            textora_mindmap::mmf::parser::parse(source).ok()?.root().title.clone()
        }
        DocumentKind::Text => return None,
    };
    let trimmed_candidate = candidate.trim();
    (!trimmed_candidate.is_empty()).then(|| trimmed_candidate.to_owned())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;
    use crate::runtime::tests::{app, install_registered_note};

    fn finish_save(runtime: &mut DocumentRuntime, prepared: PreparedDocumentSave) {
        let (finished, receiver) = mpsc::channel();
        runtime
            .editor_mut()
            .submit_save(prepared, move || {
                let _ = finished.send(());
            })
            .expect("提交真实落盘任务");
        receiver.recv_timeout(Duration::from_secs(2)).expect("等待持久化完成");
    }

    #[test]
    fn save_as_promotes_the_path_but_keeps_edits_made_before_completion() {
        let mut app = app();
        let directory = tempfile::tempdir().expect("创建另存为目录");
        let path = directory.path().join("draft.md");
        let (identity, tab_id) =
            crate::runtime::tests::install_registered_untitled_external(&mut app);
        let DocumentIdentity::ExternalFile(external_file_id) = identity else {
            panic!("需要外部文件")
        };
        let documents = &mut app.document_runtime;
        let prepared = documents.editor_mut().prepare_save_as(tab_id, &path).expect("准备另存为");
        let revision = prepared.content_revision;
        documents
            .start_pending_operation(
                tab_id,
                PendingTabOperation::ExternalSaveAs(PendingExternalSaveAs::new(
                    external_file_id,
                    revision,
                )),
            )
            .expect("登记另存为");
        documents.request_external_file_close_after_save(external_file_id);
        finish_save(documents, prepared);
        let _ = documents
            .editor_mut()
            .commit_text(crate::runtime::tests::active_editor_input_context(), "后续输入".into());
        let outcomes = documents.drain_save_completions();
        assert!(
            outcomes[0].commands.iter().any(|command| matches!(command,
            DocumentCommand::CanonicalizeExternalSaveAs { saved_path, .. } if saved_path == &path))
        );
        let canonical = CanonicalExternalPath::canonicalize(&path).expect("新路径存在");
        let outcome = documents.complete_external_save_as_canonicalization(
            tab_id,
            external_file_id,
            revision,
            Ok(canonical),
        );
        assert!(matches!(
            outcome.commands.as_slice(),
            [DocumentCommand::ApplyExternalSaveAs { .. }]
        ));
        assert!(!documents.external_file_close_is_pending(external_file_id));
        app.apply_document_outcome(outcome);
        assert_eq!(app.document_tab_for(identity), Some(tab_id));
        let editor = app.document_runtime.editor();
        assert!(editor.document_summary(tab_id).expect("保留标签").dirty);
        assert_eq!(editor.tab_session(tab_id).expect("标签").document().full_text(), "后续输入");
        assert_eq!(fs::read_to_string(path).expect("读取保存的快照"), "");
    }

    #[test]
    fn stale_save_rejects_trash_and_move_but_retries_title() {
        use crate::action::NotoraAction;
        let mut app = app();
        let (identity, tab_id) = install_registered_note(&mut app, "note.md", "原文");
        let DocumentIdentity::Note(note_id) = identity else { panic!("需要笔记") };
        let documents = &mut app.document_runtime;
        let content_revision =
            documents.editor().document_summary(tab_id).expect("已打开").content_revision;
        assert!(documents.is_saved_revision(tab_id, content_revision));
        let _ = documents
            .editor_mut()
            .commit_text(crate::runtime::tests::active_editor_input_context(), "新".into());
        let mut resume = |action| {
            documents
                .start_pending_operation(
                    tab_id,
                    PendingTabOperation::AfterSave { action, content_revision },
                )
                .expect("登记保存后操作");
            let mut outcome = DocumentOutcome::default();
            documents.resume_pending_after_save(
                AutoSaveRequest { tab_id, content_revision },
                &mut outcome,
            );
            assert!(documents.pending_operation(tab_id).is_none());
            outcome
        };
        let trash = resume(AfterSave::MoveToTrash(note_id));
        assert!(trash.commands.is_empty());
        assert!(matches!(trash.actions.as_slice(), [NotoraAction::TrashOperationFailed(_)]));
        let relocate = resume(AfterSave::Move(MoveNoteRequest {
            note_id,
            target_directory: "archive".into(),
        }));
        assert!(relocate.commands.is_empty());
        assert!(matches!(relocate.actions.as_slice(), [NotoraAction::NoteCommandFailed(_)]));
        let title = resume(AfterSave::UpdateTitle(UpdateNoteTitleRequest {
            note_id,
            expected_title_revision: 0,
            title: "新标题".into(),
        }));
        assert!(matches!(title.commands.as_slice(), [DocumentCommand::RetryTitleUpdate(_)]));
    }

    #[test]
    fn save_as_accepts_one_path_result_and_cancels_close_on_failure() {
        let mut app = app();
        let (identity, tab_id) =
            crate::runtime::tests::install_registered_untitled_external(&mut app);
        let DocumentIdentity::ExternalFile(external_file_id) = identity else {
            panic!("需要外部文件")
        };
        let documents = &mut app.document_runtime;
        let content_revision =
            documents.editor().document_summary(tab_id).expect("已打开").content_revision;
        let request = AutoSaveRequest { tab_id, content_revision };
        documents
            .start_pending_operation(
                tab_id,
                PendingTabOperation::ExternalSaveAs(PendingExternalSaveAs::new(
                    external_file_id,
                    content_revision,
                )),
            )
            .expect("登记另存为");
        documents.request_external_file_close_after_save(external_file_id);
        let saved = Some(PathBuf::from("saved.md"));
        assert!(matches!(
            documents.complete_pending_external_save_as(request, saved.clone()),
            Some(DocumentCommand::CanonicalizeExternalSaveAs { .. })
        ));
        assert!(documents.complete_pending_external_save_as(request, saved).is_none());
        let failure = documents.complete_external_save_as_canonicalization(
            tab_id,
            external_file_id,
            content_revision,
            Err("路径错误".into()),
        );
        assert!(matches!(
            failure.actions.as_slice(),
            [crate::action::NotoraAction::NoteCommandFailed(_)]
        ));
        assert!(!documents.external_file_close_is_pending(external_file_id));
        let duplicate = documents.complete_external_save_as_canonicalization(
            tab_id,
            external_file_id,
            content_revision,
            Err("重复结果".into()),
        );
        assert!(duplicate.actions.is_empty());
        assert!(duplicate.commands.is_empty());
    }

    #[test]
    fn save_completions_capture_only_successful_registered_note_disk_revisions() {
        let mut app = app();
        let directory = tempfile::tempdir().expect("创建落盘测试目录");
        let note_path = directory.path().join("workspace note.md");
        let (identity, tab_id) = install_registered_note(
            &mut app,
            note_path.to_str().expect("测试路径是 UTF-8"),
            "已保存的笔记",
        );
        let DocumentIdentity::Note(note_id) = identity else { panic!("夹具是笔记") };
        let runtime = &mut app.document_runtime;
        let prepared = runtime.editor_mut().prepare_save(tab_id).expect("生成笔记保存快照");
        finish_save(runtime, prepared);
        let disk_revision =
            appkit_core::file_safety::capture_revision(&note_path).expect("读取该次真实落盘修订");
        fs::write(&note_path, "落盘后已有新的字节").expect("修改文件后再消费落盘结果");
        let outcomes = runtime.drain_save_completions();
        let saved = outcomes[0].workspace_note_saved.as_ref().expect("返回成功落盘证据");
        assert_eq!(saved.note_id, note_id);
        assert_eq!(saved.absolute_path, note_path);
        assert_eq!(saved.digest, disk_revision.content_hash.to_hex().to_string());

        let obsolete = runtime.editor_mut().prepare_save(tab_id).expect("生成即将过期的快照");
        fs::write(&note_path, "其他程序已写入").expect("制造底层 CAS 失败");
        finish_save(runtime, obsolete);
        assert!(runtime.drain_save_completions()[0].workspace_note_saved.is_none());

        let external_path = directory.path().join("external file.md");
        let (_, external_tab) = install_registered_note(
            &mut app,
            external_path.to_str().expect("测试路径是 UTF-8"),
            "外部文件",
        );
        let runtime = &mut app.document_runtime;
        runtime
            .document_registry
            .register(DocumentIdentity::ExternalFile(ExternalFileId::generate()), external_tab);
        let prepared = runtime.editor_mut().prepare_save(external_tab).expect("生成外部文件快照");
        finish_save(runtime, prepared);
        assert!(external_path.is_file());
        assert!(runtime.drain_save_completions()[0].workspace_note_saved.is_none());
    }

    #[test]
    fn closing_workspace_tabs_ignores_their_late_save_completion() {
        let mut app = app();
        let directory = tempfile::tempdir().expect("创建旧工作区测试目录");
        let old = directory.path().join("旧工作区.md");
        let (_, tab_id) =
            install_registered_note(&mut app, old.to_str().expect("测试路径是 UTF-8"), "旧正文");
        let runtime = &mut app.document_runtime;
        let prepared = runtime.editor_mut().prepare_save(tab_id).expect("生成旧笔记保存快照");
        finish_save(runtime, prepared);
        runtime.close_workspace_note_tabs();
        assert!(old.is_file());
        assert!(runtime.drain_save_completions().is_empty());
    }
}
