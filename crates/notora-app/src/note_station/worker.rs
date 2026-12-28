mod review;
use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use notora_core::{Catalog, DocumentKind, NoteId, Workspace, WorkspaceDescriptor, WorkspaceError};
use notora_sync::engine::{
    self, Item, ItemState, LegacyAdoption, NoteStage, Progress, PullControl, PullScope, Reader,
    Resource, SessionReader,
};
use notora_sync::legacy_import::{
    LegacyIndex, LegacyPreview, ManualLegacyCandidate, inspect_manual_candidate,
};
use notora_sync::outbox::{
    ChangeKind, Operation, Outbox, Phase, ReconciliationReason, RemoteRevision,
};
use notora_sync::store::{
    Error as StoreError, LegacyDecision, Mapping, Source, SourceActivation, Store, WriterLease,
};
use notora_sync::synology::{
    Client, Error as SynologyError, ErrorKind, LoginOutcome, NoteDisposition, Notebook,
    NotebookAccess, NotebookKind, RetryHint, Session,
};
use notora_sync::write_device::{WriteDevice, WriteReview};
use notora_sync::write_dispatch::{
    self, VerifiedWriteCapabilities, WriteDispatchJob, WriteDispatchMode, WriteObserver,
};
use notora_sync::write_settings::WritebackPreference;
use notora_sync::writeback_lifecycle::{
    self, Decision, DetachIntent, LifecycleCapabilities, LifecyclePolicy, LifecycleRequest,
    LocalConfirmation, MappingPolicy, MoveCapability, RecyclePolicy, RecycleSelection,
    RemoteEvidence, WritebackPolicy,
};
use notora_sync::writeback_review::{self, WritebackReview};
use ui::core::widget::SensitiveText;

use crate::product::{NotoraProductEvent, NotoraProductEventSender};

use super::credential_vault::CredentialVault;
use super::{
    AttachmentIssue, CreateReadback, FirstTransfer, LegacyCandidate, MOVE_LOCAL_CHANGES_REVIEW,
    ManualLegacySelection, MappingWriteSetting, MoveReadback, MoveReadbackMappings, MoveReview,
    ObservedSaves, OutboxView, PublishedDetachedNote, PullItemCounts, QueuedNote, QueuedNoteState,
    ReconnectAction, RememberLogin, SkippedNotes, SyncAction, SyncPhase, SyncView, WorkerCommand,
    WorkerUpdate,
};

const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
const WORKSPACE_LEASE_RETRY_INTERVAL: Duration = Duration::from_secs(1);
const CLOSE_SAVE_RETRY_WINDOW: Duration = Duration::from_secs(3);

type Failure = Box<dyn std::error::Error>;

pub(super) fn run(
    descriptor: WorkspaceDescriptor,
    control: Arc<PullControl>,
    device_profile: PathBuf,
    commands: mpsc::Receiver<WorkerCommand>,
    updates: mpsc::Sender<WorkerUpdate>,
    wake: NotoraProductEventSender,
    #[cfg(test)] replay: super::WorkerReplayInputs,
) {
    let emit = move |update| {
        if updates.send(update).is_ok() {
            let _ = wake.send(NotoraProductEvent::NoteStationWake);
        }
    };
    let write_observer = {
        let emit = emit.clone();
        WriteObserver::Shared(Arc::new(move |progress: write_dispatch::WriteProgress<'_>| {
            emit(WorkerUpdate::Progress(progress.into()));
        }))
    };
    let write_device = WriteDevice::new(device_profile.clone());
    #[cfg(not(test))]
    let credential_vault = CredentialVault::new(device_profile);
    #[cfg(test)]
    let credential_vault = CredentialVault::with_replay(device_profile, replay.credential_vault);
    let mut view = SyncView {
        workspace_open: true,
        remember_available: credential_vault.available(),
        ..SyncView::default()
    };
    let workspace = match Workspace::open_or_initialize(&descriptor.root) {
        Ok(workspace) if workspace.descriptor() == descriptor => workspace,
        _ => {
            view.message = "工作区身份已变更，请重新打开工作区".to_owned();
            emit(WorkerUpdate::Ready(view));
            return;
        }
    };
    let mut worker = Worker {
        workspace,
        control,
        write_device,
        write_observer,
        session: None,
        credentials: None,
        credential_vault,
        diagnostic_client: None,
        store: None,
        configured: None,
        preview_mappings: None,
        interrupted_pull: None,
        view,
        #[cfg(test)]
        replay_client: replay.client,
    };
    if let Err(error) = worker.restore(&emit) {
        worker.record_failure(&*error);
    }
    emit(WorkerUpdate::Ready(worker.view.clone()));
    worker.run_commands(commands, PendingCommands::default(), &emit);
}

struct Credentials {
    server: String,
    account: String,
    password: SensitiveText,
    retention: CredentialRetention,
    activation: Activation,
}

struct DiagnosticClient {
    client: Client,
    account: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CredentialRetention {
    SessionOnly,
    Remembered,
    RememberAfterLogin,
    ForgetAfterLogin,
}

impl CredentialRetention {
    fn requested(self, preference: RememberLogin, has_new_password: bool) -> Self {
        match preference {
            RememberLogin::Enable if self == Self::Remembered && !has_new_password => self,
            RememberLogin::Enable => Self::RememberAfterLogin,
            RememberLogin::Disable => Self::ForgetAfterLogin,
            RememberLogin::Unchanged if self == Self::Remembered && has_new_password => {
                Self::RememberAfterLogin
            }
            RememberLogin::Unchanged => self,
        }
    }

    fn after_login(
        self,
        vault: &CredentialVault,
        source: &Source,
        password: &SensitiveText,
        source_changed: bool,
    ) -> (Self, Option<&'static str>) {
        match self {
            Self::RememberAfterLogin if vault.write(source, password) => (Self::Remembered, None),
            Self::RememberAfterLogin => {
                (Self::SessionOnly, Some("无法保存登录凭据，密码仅用于本次会话。"))
            }
            Self::ForgetAfterLogin => (Self::SessionOnly, vault.forget(source).notice()),
            Self::SessionOnly
                if source_changed && vault.read(source).as_ref() == Some(password) =>
            {
                (Self::Remembered, None)
            }
            Self::SessionOnly | Self::Remembered => (self, None),
        }
    }
}

enum Activation {
    Explicit,
    Existing(SourceActivation),
}

enum DisconnectMode {
    LogOut,
    LocalOnly,
}

struct Worker {
    workspace: Workspace,
    control: Arc<PullControl>,
    write_device: WriteDevice,
    write_observer: WriteObserver<'static>,
    session: Option<(Source, Session)>,
    credentials: Option<Credentials>,
    credential_vault: CredentialVault,
    diagnostic_client: Option<DiagnosticClient>,
    store: Option<Store>,
    configured: Option<SourceActivation>,
    preview_mappings: Option<Vec<Mapping>>,
    interrupted_pull: Option<InterruptedPull>,
    view: SyncView,
    #[cfg(test)]
    replay_client: Option<Client>,
}

#[derive(Default)]
struct CapturedSaves {
    queued: usize,
    failed: usize,
}

#[derive(Debug, PartialEq, Eq)]
enum SaveEnqueueOutcome {
    RetryLater,
    Skipped,
    Queued,
    Failed,
    PartiallyQueued,
}

#[derive(Default)]
struct PendingCommands {
    saves: Vec<ObservedSaves>,
    pull: Option<DeferredPull>,
    disconnect: Option<DisconnectMode>,
}

struct DeferredPull {
    generation: Option<uuid::Uuid>,
    request: PullRequest,
    authentication: PullAuthentication,
}

enum PullAuthentication {
    AllowReauthentication,
    AlreadyAuthenticated,
}

struct InterruptedPull {
    generation: uuid::Uuid,
    request: PullRequest,
    stage: InterruptedPullStage,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InterruptedPullStage {
    WaitingToRetry,
    Authenticated,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PullTrigger {
    Regular,
    Automatic,
}

#[derive(Clone)]
struct PullRequest {
    scope: PullScope,
    trigger: PullTrigger,
}

impl PullRequest {
    fn regular(scope: PullScope) -> Self {
        Self { scope, trigger: PullTrigger::Regular }
    }

    fn automatic(scope: PullScope) -> Self {
        Self { scope, trigger: PullTrigger::Automatic }
    }
}

impl Worker {
    fn run_commands(
        &mut self,
        commands: mpsc::Receiver<WorkerCommand>,
        mut pending: PendingCommands,
        emit: &impl Fn(WorkerUpdate),
    ) {
        loop {
            let command = if pending.saves.is_empty()
                && pending.pull.is_none()
                && pending.disconnect.is_none()
            {
                let Ok(command) = commands.recv() else { break };
                Some(command)
            } else {
                match commands.recv_timeout(WORKSPACE_LEASE_RETRY_INTERVAL) {
                    Ok(command) => Some(command),
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            };
            self.process_command(command, &mut pending, emit);
        }
        self.finish_local_saves(pending.saves, emit);
    }

    fn process_command(
        &mut self,
        command: Option<WorkerCommand>,
        pending: &mut PendingCommands,
        emit: &impl Fn(WorkerUpdate),
    ) {
        let cancel_pull = matches!(&command, Some(WorkerCommand::CancelPull));
        match command {
            Some(WorkerCommand::Action(action)) => self.complete_action(action, pending, emit),
            Some(WorkerCommand::CancelPull) => self.interrupted_pull = None,
            Some(WorkerCommand::Disconnect) => pending.disconnect = Some(DisconnectMode::LogOut),
            Some(WorkerCommand::DisconnectLocal) => {
                pending.disconnect = Some(DisconnectMode::LocalOnly)
            }
            Some(WorkerCommand::Observe(observed)) => pending.saves.push(observed),
            None => {}
        }
        self.enqueue_pending_saves(&mut pending.saves, emit);
        if pending.disconnect.is_some() {
            pending.pull = None;
            self.interrupted_pull = None;
            if pending.saves.is_empty() {
                self.run_pending_disconnect(&mut pending.disconnect, emit);
            }
            return;
        }
        let Some(pull) = &pending.pull else { return };
        if cancel_pull
            || self.control.is_paused()
            || self.configured.as_ref().map(|activation| activation.generation) != pull.generation
        {
            pending.pull = None;
            emit(WorkerUpdate::Complete(self.view.clone()));
        } else if pending.saves.is_empty() {
            self.run_pending_pull(&mut pending.pull, emit);
        }
    }

    fn run_pending_disconnect(
        &mut self,
        pending: &mut Option<DisconnectMode>,
        emit: &impl Fn(WorkerUpdate),
    ) {
        let Some(mode) = pending.take() else { return };
        let mode = if matches!(self.view.phase, SyncPhase::WaitingServer { .. }) {
            DisconnectMode::LocalOnly
        } else {
            mode
        };
        if let Err(error) = self.disconnect(&mode) {
            if workspace_writer_busy(&*error) {
                *pending = Some(mode);
                return;
            }
            self.record_failure(&*error);
        }
        emit(WorkerUpdate::DisconnectComplete(self.view.clone()));
    }

    fn run_pending_pull(
        &mut self,
        pending: &mut Option<DeferredPull>,
        emit: &impl Fn(WorkerUpdate),
    ) {
        let Some(mut pull) = pending.take() else { return };
        let result = match pull.authentication {
            PullAuthentication::AllowReauthentication => {
                self.pull_with_reauthentication(emit, &mut pull.request)
            }
            PullAuthentication::AlreadyAuthenticated => {
                self.pull_after_authentication(emit, &pull.request)
            }
        };
        if result.as_ref().is_err_and(|error| workspace_writer_busy(&**error)) {
            *pending = Some(pull);
            if self.view.phase != SyncPhase::WaitingWorkspace {
                self.view.phase = SyncPhase::WaitingWorkspace;
                self.view.message = "等待其他窗口完成同步，随后继续本次请求。".to_owned();
                emit(WorkerUpdate::View(self.view.clone()));
            }
            return;
        }
        self.finish_action(result, emit);
    }

    fn complete_action(
        &mut self,
        action: SyncAction,
        pending: &mut PendingCommands,
        emit: &impl Fn(WorkerUpdate),
    ) {
        match self.execute(action, emit) {
            Ok(Some(pull)) => pending.pull = Some(pull),
            result => self.finish_action(result.map(|_| ()), emit),
        }
    }

    fn defer_pull(&self, request: PullRequest, authentication: PullAuthentication) -> DeferredPull {
        DeferredPull {
            generation: self.configured.as_ref().map(|activation| activation.generation),
            request,
            authentication,
        }
    }

    fn finish_action(&mut self, result: Result<(), Failure>, emit: &impl Fn(WorkerUpdate)) {
        if let Err(error) = result {
            self.record_failure(&*error);
            if matches!(
                self.view.phase,
                SyncPhase::WaitingNetwork | SyncPhase::WaitingServer { .. }
            ) {
                self.emit_retryable_failure(self.view.phase.clone(), emit);
            }
        }
        emit(WorkerUpdate::Complete(self.view.clone()));
    }

    fn emit_retryable_failure(&self, phase: SyncPhase, emit: &impl Fn(WorkerUpdate)) {
        let action = self
            .interrupted_pull
            .as_ref()
            .filter(|pull| !pull.request.scope.is_full())
            .map_or(ReconnectAction::Poll, |_| ReconnectAction::ResumeScopedPull);
        emit(WorkerUpdate::RetryableFailure(phase, action));
    }

    fn finish_local_saves(&mut self, mut saves: Vec<ObservedSaves>, emit: &impl Fn(WorkerUpdate)) {
        let deadline = Instant::now() + CLOSE_SAVE_RETRY_WINDOW;
        while !saves.is_empty() {
            self.enqueue_pending_saves(&mut saves, emit);
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || saves.is_empty() {
                break;
            }
            std::thread::sleep(remaining.min(WORKSPACE_LEASE_RETRY_INTERVAL));
        }
    }

    fn capture_startup_changes(
        &self,
        store: &Store,
        activation: &SourceActivation,
    ) -> Result<(), Failure> {
        let source = &activation.source;
        if self.view.write_review_required || !store.mappings_reviewed(source)? {
            return Ok(());
        }
        let mappings = store.mappings(source)?;
        let [mapping] = mappings.as_slice() else { return Ok(()) };
        if !mapping.directory.as_os_str().is_empty() || !store.writeback_enabled(source, mapping)? {
            return Ok(());
        }
        let catalog = Catalog::open(&self.workspace.metadata_directory().join("catalog.sqlite3"))?;
        let observations = catalog
            .active_notes()?
            .into_iter()
            .filter(|note| note.kind == DocumentKind::Markdown)
            .map(|note| writeback_review::SavedObservation::Watcher(note.relative_path))
            .collect::<Vec<_>>();
        let queued = writeback_review::capture_observed_for_activation(
            store,
            &catalog,
            activation,
            mapping,
            &observations,
        )?;
        for item in queued {
            item.operation?;
        }
        Ok(())
    }

    fn restore(&mut self, emit: &impl Fn(WorkerUpdate)) -> Result<(), Failure> {
        if !Store::exists(&self.workspace) {
            return Ok(());
        }
        let store = Store::open(&self.workspace)?;
        let activation = store.active_source_activation()?;
        self.view.write_review_required = activation.as_ref().is_some_and(|activation| {
            !matches!(
                self.write_device.prepare_review(&store, &activation.source),
                Ok(WriteReview::Verified)
            )
        });
        let capture =
            activation.as_ref().map(|active| self.capture_startup_changes(&store, active));
        self.store = Some(store);
        self.configured.clone_from(&activation);
        self.refresh()?;
        let Some(activation) = activation else { return Ok(()) };
        self.view.phase = SyncPhase::WaitingLogin;
        self.view.message = match capture {
            Some(Err(error)) => format!("启动时未能核对本地变更，请在同步中心查看预览。{error}"),
            _ => "请登录以继续同步".to_owned(),
        };
        emit(WorkerUpdate::View(self.view.clone()));
        if self.view.automatic && self.view.mappings_reviewed && !self.control.is_paused() {
            self.remember_interrupted_pull(
                PullRequest::automatic(PullScope::Full),
                InterruptedPullStage::WaitingToRetry,
            );
        }
        let Some(credentials) = self.remembered_login(&activation) else { return Ok(()) };
        self.view.remembered = true;
        self.credentials = Some(credentials);
        self.authenticate_cached(emit)?;
        if self.view.connected {
            // The Ready snapshot schedules the initial pull when startup login succeeds directly.
            self.interrupted_pull = None;
        }
        Ok(())
    }

    fn execute(
        &mut self,
        action: SyncAction,
        emit: &impl Fn(WorkerUpdate),
    ) -> Result<Option<DeferredPull>, Failure> {
        match action {
            SyncAction::Connect { server, account, password, otp, remember } => {
                let client = self.https_client_for_server(server.trim())?;
                let server = client.server().to_owned();
                let account = account.trim().to_owned();
                if self.configured.as_ref().is_some_and(|activation| {
                    activation.source.server != server || activation.source.account != account
                }) {
                    self.interrupted_pull = None;
                }
                self.credentials = Some(self.prepare_login(server, account, password, remember)?);
                self.authenticate(
                    client,
                    (!otp.expose().is_empty()).then_some(otp.expose()),
                    emit,
                )?;
                if self.view.connected && !self.control.is_paused() {
                    emit(WorkerUpdate::NetworkRecovered);
                    return Ok(self.take_interrupted_pull().map(|request| {
                        self.defer_pull(request, PullAuthentication::AlreadyAuthenticated)
                    }));
                }
            }
            SyncAction::SetWritebackEnabled { source_id, mapping, enabled } => {
                self.set_writeback_enabled(source_id, &mapping, enabled)?;
            }
            SyncAction::SelectNotebook(notebook_id) => self.select_notebook(&notebook_id, None)?,
            SyncAction::SwitchNotebook { expected_notebook_id, notebook_id } => {
                self.select_notebook(&notebook_id, Some(&expected_notebook_id))?;
            }
            SyncAction::RemoveNotebook(notebook_id) => self.remove_notebook(&notebook_id)?,
            SyncAction::SetAutomatic(automatic) => {
                let (store, source) = self.active_store()?;
                store.set_automatic(&source, automatic)?;
                self.refresh()?;
                if automatic && let Some(pull) = self.deferred_authenticated_pull() {
                    return Ok(Some(pull));
                }
            }
            SyncAction::Preview => self.preview()?,
            SyncAction::ConfirmFirst { transfer, preview_id, copies } => {
                let preview = self
                    .view
                    .first_upload
                    .clone()
                    .filter(|preview| preview.id == preview_id)
                    .ok_or("首次同步预览已过期，请重新预览")?;
                let result = self.run_sync_cycle(
                    emit,
                    &PullRequest::regular(PullScope::Full),
                    Some((transfer, &preview.plan, copies.as_slice())),
                );
                self.clear_mapping_preview();
                self.refresh()?;
                result?;
            }
            SyncAction::Adopt(candidate) => self.adopt_legacy(candidate, None)?,
            SyncAction::InspectLegacy { object_id, path } => {
                self.inspect_legacy(&object_id, &path)?
            }
            SyncAction::AdoptManual(selection) => {
                if self.view.manual_legacy_selection.as_ref() != Some(selection.as_ref()) {
                    return Err("请重新检查本地笔记路径".into());
                }
                self.adopt_legacy(selection.candidate, Some(selection.local))?;
            }
            SyncAction::SetLegacyDecision { object_id, decision } => {
                let candidate = self
                    .view
                    .legacy_candidates
                    .iter()
                    .find(|candidate| candidate.listing.object_id == object_id)
                    .ok_or("请重新预览此条目的接管选择")?;
                if decision == LegacyDecision::ImportSeparately
                    && !matches!(candidate.preview, LegacyPreview::Review { .. })
                {
                    return Err("请重新预览需要手动处理的旧笔记".into());
                }
                let (store, source) = self.active_store()?;
                store.set_legacy_decision(&source, &object_id, decision)?;
                Arc::make_mut(&mut self.view.legacy_candidates)
                    .retain(|candidate| candidate.listing.object_id != object_id);
                if self
                    .view
                    .manual_legacy_selection
                    .as_ref()
                    .is_some_and(|selection| selection.candidate.listing.object_id == object_id)
                {
                    self.view.manual_legacy_selection = None;
                }
                self.view.message = "已保存此条目的接管选择".to_owned();
            }
            SyncAction::Pull => {
                return Ok(Some(self.defer_pull(
                    PullRequest::regular(PullScope::Full),
                    PullAuthentication::AllowReauthentication,
                )));
            }
            SyncAction::PullAutomatically => {
                if let Some(pull) = self.deferred_authenticated_pull() {
                    return Ok(Some(pull));
                }
                return Ok(Some(self.defer_pull(
                    PullRequest::automatic(PullScope::Full),
                    PullAuthentication::AllowReauthentication,
                )));
            }
            SyncAction::Retry(object_id) => {
                let request = PullRequest::regular(PullScope::Notes(HashSet::from([object_id])));
                return Ok(Some(
                    self.defer_pull(request, PullAuthentication::AllowReauthentication),
                ));
            }
            SyncAction::RetryFailed => {
                let selected: HashSet<_> = self.view.failed_pull_ids().map(str::to_owned).collect();
                if selected.is_empty() {
                    self.view.message = "当前映射中没有失败项".to_owned();
                } else {
                    return Ok(Some(self.defer_pull(
                        PullRequest::regular(PullScope::Notes(selected)),
                        PullAuthentication::AllowReauthentication,
                    )));
                }
            }
            SyncAction::RetrySaved { source_id, object_ids } => {
                let Some(activation) =
                    self.configured.as_ref().filter(|activation| activation.source.id == source_id)
                else {
                    return Ok(None);
                };
                return Ok(Some(DeferredPull {
                    generation: Some(activation.generation),
                    request: PullRequest::automatic(PullScope::Notes(object_ids)),
                    authentication: PullAuthentication::AllowReauthentication,
                }));
            }
            SyncAction::ResumeScopedPull => {
                return Ok(self.interrupted_pull.as_ref().map(|interrupted| DeferredPull {
                    generation: Some(interrupted.generation),
                    request: PullRequest::automatic(interrupted.request.scope.clone()),
                    authentication: PullAuthentication::AllowReauthentication,
                }));
            }
            SyncAction::CheckLocalAttachments => {
                self.refresh_attachment_archives()?;
                self.check_local_attachments(AttachmentCheck::Contents);
                self.view.message = "已检查本地附件".to_owned();
            }
            SyncAction::OpenAttachment(path) => {
                if let Err(error) = self.inspect_attachment(&path).and_then(|path| open_file(&path))
                {
                    self.view.message = format!("打开附件失败 · {error}");
                }
            }
            SyncAction::RestoreAttachment(path) => {
                self.view.message = match self.restore_attachment(&path) {
                    Ok(()) => "已从本地同步库恢复附件".to_owned(),
                    Err(error) => format!("本地附件恢复失败 · {error}"),
                };
            }
            SyncAction::ExportConflict(object_id) => {
                let (store, source) = self.active_store()?;
                let directory = store.export_conflict(&source, &object_id)?;
                self.view.message = format!("冲突快照已导出至 {}", directory.display());
            }
            SyncAction::DismissConflict => self.view.conflict_review = None,
            SyncAction::ApplyReview(batch) => self.apply_review(&batch, emit)?,
            SyncAction::PreserveConflictCopy(version) => self.preserve_conflict_copy(&version)?,
            SyncAction::InspectConflict(object_id) => {
                self.view.message.clear();
                let (_, source) = self.active_store()?;
                self.view.conflict_review = self.conflict_editor(&source)?.review(&object_id)?;
            }
            SyncAction::OpenConflictDocument { version, document } => {
                let (_, source) = self.active_store()?;
                let editor = self.conflict_editor(&source)?;
                let path = editor.open(&version, document)?;
                self.view.conflict_review = editor.review(&version.object_id)?;
                emit(WorkerUpdate::OpenDocument(path));
            }
            SyncAction::SaveMergeDraft { version, expected } => {
                let (_, source) = self.active_store()?;
                let editor = self.conflict_editor(&source)?;
                editor.save(&version, expected)?;
                self.view.conflict_review = editor.review(&version.object_id)?;
                self.view.message = "合并稿已记录，可继续处理此冲突。".to_owned();
            }
            SyncAction::QueueConflictWrite { version, choice } => {
                self.queue_conflict_write(&version, choice)?;
            }
            SyncAction::ResolveConflict { version, choice } => {
                self.resolve_conflict(&version, choice)?
            }
            SyncAction::ReviewDetach(object_id) => self.review_detach(&object_id)?,
            SyncAction::ConfirmDetach(expected) => self.apply_detach(&expected)?,
            SyncAction::DismissDetach => self.view.detach_preview = None,
            SyncAction::ReviewMove(object_id) => self.review_move(&object_id)?,
            SyncAction::ConfirmMove(expected) => self.apply_move(&expected)?,
            SyncAction::DismissMove => self.view.move_preview = None,
            SyncAction::PreviewRecycleBatch => self.preview_recycle_batch()?,
            SyncAction::DismissRecycleBatch => self.view.recycle_preview = None,
            SyncAction::PreviewLocalChanges(notebook_id) => {
                self.preview_local_changes(&notebook_id)?
            }
            SyncAction::QueueLocalChanges { review, selected } => {
                self.queue_local_changes(&review, &selected)?
            }
            SyncAction::QueueExistingNotes { review, selected } => {
                self.queue_existing_notes(&review, &selected)?
            }
            SyncAction::PreserveSimplifiedCopy { review, note_id } => {
                self.preserve_simplified_copy(&review, note_id)?
            }
            SyncAction::QueueReviewedCopy { review, note_id } => {
                self.queue_reviewed_copy(&review, note_id)?
            }
            SyncAction::DismissLocalChanges => self.view.local_changes = None,
            SyncAction::ExportDiagnostics => self.export_diagnostics()?,
            SyncAction::OpenCenter => {
                if !self.reconcile_source()? {
                    self.refresh_mapping_changes()?;
                }
            }
            SyncAction::Disconnect | SyncAction::Pause | SyncAction::OpenNote(_) => {}
        }
        Ok(None)
    }

    fn prepare_login(
        &mut self,
        server: String,
        account: String,
        password: SensitiveText,
        preference: RememberLogin,
    ) -> Result<Credentials, Failure> {
        let existing = self
            .credentials
            .take_if(|credentials| credentials.server == server && credentials.account == account);
        let existing = match (existing, &self.configured) {
            (None, Some(activation))
                if activation.source.server == server && activation.source.account == account =>
            {
                let store = self.store.as_ref().ok_or("请先连接 Note Station")?;
                store.require_activation(activation)?;
                self.remembered_login(activation)
            }
            (existing, _) => existing,
        };
        let retained = existing
            .as_ref()
            .map_or(CredentialRetention::SessionOnly, |credentials| credentials.retention);
        let has_new_password = !password.expose().is_empty();
        let retention = retained.requested(preference, has_new_password);
        let (password, activation) = if has_new_password {
            (password, Activation::Explicit)
        } else {
            let existing = existing.ok_or("请输入 DSM 密码")?;
            (existing.password, existing.activation)
        };
        Ok(Credentials { server, account, password, retention, activation })
    }

    fn remembered_login(&self, activation: &SourceActivation) -> Option<Credentials> {
        let source = &activation.source;
        let password = self.credential_vault.read(source)?;
        Some(Credentials {
            server: source.server.clone(),
            account: source.account.clone(),
            password,
            retention: CredentialRetention::Remembered,
            activation: Activation::Existing(activation.clone()),
        })
    }

    fn preview_local_changes(&mut self, notebook_id: &str) -> Result<(), Failure> {
        let (store, source) = self.active_store()?;
        let catalog = Catalog::open(&self.workspace.metadata_directory().join("catalog.sqlite3"))?;
        self.view.local_changes = Some(Arc::new(notora_sync::writeback_review::preview(
            store,
            &catalog,
            &source,
            notebook_id,
        )?));
        self.view.message.clear();
        Ok(())
    }

    fn preview_recycle_batch(&mut self) -> Result<(), Failure> {
        let (store, source) = self.active_store()?;
        let catalog = Catalog::open(&self.workspace.metadata_directory().join("catalog.sqlite3"))?;
        let trashed: HashSet<_> =
            catalog.trash_entries()?.into_iter().map(|entry| entry.note_id).collect();
        let baselines = store.baselines(&source)?;
        let selection = baselines
            .iter()
            .filter(|baseline| trashed.contains(&baseline.note_id))
            .map(|baseline| RecycleSelection { baseline, remote: RemoteEvidence::NotListed })
            .collect::<Vec<_>>();
        let entries = if selection.is_empty() {
            Arc::default()
        } else {
            // The current provider keeps recycle propagation local. Its preview uses the
            // last confirmed bindings and remains available without a session.
            let preview = writeback_lifecycle::preview_recycle_batch(
                store,
                &catalog,
                &source,
                &LifecyclePolicy::default(),
                &selection,
            )?;
            Arc::from(preview.entries())
        };
        self.view.recycle_preview = Some(entries);
        self.view.message.clear();
        Ok(())
    }

    fn set_writeback_enabled(
        &mut self,
        source_id: uuid::Uuid,
        mapping: &Mapping,
        enabled: bool,
    ) -> Result<(), Failure> {
        let (store, source) = self.active_store()?;
        if source.id != source_id {
            return Err("连接已变化，请重新打开笔记本写入设置。".into());
        }
        if enabled {
            let session =
                self.session_for_source(&source).ok_or("请先登录已通过写入验证的连接。")?;
            if !write_dispatch::verified_write_notebooks(&source, session)
                .contains(&mapping.notebook_id)
            {
                return Err("此笔记本尚未通过写入验证。".into());
            }
            if !matches!(
                self.write_device.prepare_review(store, &source),
                Ok(WriteReview::Verified)
            ) {
                self.view.write_review_required = true;
                return Err("请先完成一次完整的只读同步核对。".into());
            }
            if !session.notebooks()?.iter().any(|notebook| {
                notebook.object_id == mapping.notebook_id
                    && notebook.kind == NotebookKind::Standard
                    && notebook.access == NotebookAccess::ReadWrite
            }) {
                return Err("此笔记本当前没有编辑权限。".into());
            }
        }
        if enabled {
            let catalog =
                Catalog::open(&self.workspace.metadata_directory().join("catalog.sqlite3"))?;
            let review =
                writeback_review::enable_observed_writeback(store, &catalog, &source, mapping)?;
            if mapping.directory.as_os_str().is_empty()
                && review
                    .entries()
                    .iter()
                    .all(|entry| entry.state == writeback_review::ReviewState::Unchanged)
            {
                self.view.local_changes = None;
                self.view.message = "已启用写入，没有需要确认的已有笔记。".into();
            } else {
                self.view.local_changes = Some(Arc::new(review));
                self.view.message.clear();
            }
        } else {
            store.set_writeback_enabled(&source, mapping, false)?;
            self.view.message = "已暂停此映射的写入，待发送记录仍保存在本机。".to_owned();
        }
        self.refresh()
    }

    fn session_for_source(&self, source: &Source) -> Option<&Session> {
        self.session
            .as_ref()
            .filter(|(connected, _)| self.view.connected && connected == source)
            .map(|(_, session)| session)
    }

    /// 仅保留因工作区写锁繁忙而需要重试的观察记录。
    fn enqueue_pending_saves(
        &mut self,
        saves: &mut Vec<ObservedSaves>,
        emit: &impl Fn(WorkerUpdate),
    ) {
        saves.retain(|observed| {
            self.try_enqueue_saved_changes(observed, emit) == SaveEnqueueOutcome::RetryLater
        });
    }

    fn try_enqueue_saved_changes(
        &mut self,
        observed: &ObservedSaves,
        emit: &impl Fn(WorkerUpdate),
    ) -> SaveEnqueueOutcome {
        use SaveEnqueueOutcome::*;
        let (outcome, message) = match self.capture_saved_changes(observed) {
            Ok(result) if result.failed > 0 => (
                if result.queued > 0 { PartiallyQueued } else { Failed },
                Some(format!("{} 篇笔记未能自动入队，可在本地变更预览中核对。", result.failed)),
            ),
            Ok(result) if result.queued > 0 => (Queued, None),
            Ok(_) => return Skipped,
            Err(error)
                if matches!(
                    error.downcast_ref::<writeback_review::Error>(),
                    Some(writeback_review::Error::Store(StoreError::WriterBusy))
                ) =>
            {
                return RetryLater;
            }
            Err(error) => (Failed, Some(format!("无法保存待发送记录：{error}"))),
        };
        if let Some(message) = &message {
            self.view.message.clone_from(message);
        }
        emit(WorkerUpdate::Saved {
            source_id: observed.source_id,
            outbox: self.view.outbox.clone(),
            queued: matches!(outcome, Queued | PartiallyQueued),
            message,
        });
        outcome
    }

    fn capture_saved_changes(
        &mut self,
        observed: &ObservedSaves,
    ) -> Result<CapturedSaves, Failure> {
        let Some(activation) = &self.configured else { return Ok(CapturedSaves::default()) };
        let source = &activation.source;
        if source.id != observed.source_id || activation.generation != observed.generation {
            return Ok(CapturedSaves::default());
        }
        let store = self.store.as_ref().ok_or("同步存储不可用")?;
        match store.writeback_enabled(source, &observed.mapping) {
            Ok(false) | Err(StoreError::InactiveSource | StoreError::StaleMapping) => {
                return Ok(CapturedSaves::default());
            }
            Ok(true) => {}
            Err(error) => return Err(error.into()),
        }
        let catalog = Catalog::open(&self.workspace.metadata_directory().join("catalog.sqlite3"))?;
        let results = match writeback_review::capture_observed_for_activation(
            store,
            &catalog,
            activation,
            &observed.mapping,
            &observed.observations,
        ) {
            Ok(results) => results,
            Err(writeback_review::Error::Store(StoreError::InactiveSource)) => {
                return Ok(CapturedSaves::default());
            }
            Err(error) => return Err(error.into()),
        };
        let queued = results.iter().filter(|result| result.operation.is_ok()).count();
        if queued > 0 {
            let capabilities = self
                .session_for_source(source)
                .map(|session| write_dispatch::verified_write_capabilities(source, session));
            self.view.outbox = read_outbox(
                store,
                source,
                &self.view.baselines,
                &self.view.mappings,
                capabilities.as_ref(),
            );
        }
        Ok(CapturedSaves { queued, failed: results.len() - queued })
    }

    fn queue_existing_notes(
        &mut self,
        review: &WritebackReview,
        selected: &[NoteId],
    ) -> Result<(), Failure> {
        use super::existing_notes::title_key;
        if selected.is_empty()
            || self.view.local_changes.as_deref() != Some(review)
            || !self.view.can_queue_existing_notes(review.mapping())
            || self.view.existing_notes(review).candidates != selected
        {
            return Err("可新增的笔记或写入权限已变化，请重新预览。".into());
        }
        let (store, source) = self.active_store()?;
        let session = self.session_for_source(&source).ok_or("请先登录 DSM")?;
        let target = &review.mapping().notebook_id;
        if !write_dispatch::verified_write_capabilities(&source, session).allows_create(target)
            || !session.notebooks()?.iter().any(|book| {
                book.object_id == *target
                    && book.kind == NotebookKind::Standard
                    && book.access == NotebookAccess::ReadWrite
            })
        {
            return Err("目标笔记本当前无法新建笔记。".into());
        }
        let ids = selected.iter().copied().collect::<HashSet<_>>();
        let titles = review
            .entries()
            .iter()
            .filter(|entry| ids.contains(&entry.note_id))
            .map(|entry| title_key(&entry.title))
            .collect::<HashSet<_>>();
        if session
            .notes()?
            .iter()
            .any(|note| note.parent_id == *target && titles.contains(&title_key(&note.title)))
        {
            return Err("群晖出现同名笔记，本次未加入队列。请同步后重新预览。".into());
        }
        let catalog = Catalog::open(&self.workspace.metadata_directory().join("catalog.sqlite3"))?;
        let queued =
            writeback_review::enqueue_existing_notes(store, &catalog, &source, review, selected)?;
        self.finish_local_queue(&queued)
    }

    fn queue_local_changes(
        &mut self,
        review: &WritebackReview,
        selected: &[NoteId],
    ) -> Result<(), Failure> {
        if self.view.local_changes.as_deref() != Some(review) || selected.is_empty() {
            return Err("请重新预览并勾选要加入待发送队列的笔记。".into());
        }
        if !self.view.can_queue(&review.mapping().notebook_id) {
            return Err("当前笔记本的写入权限或发送队列不可用。".into());
        }
        if review.entries().iter().any(|entry| {
            (entry.is_copy_reapproval() || review.mapping().directory.as_os_str().is_empty())
                && selected.contains(&entry.note_id)
                && !self.view.can_queue_review_entry(review.mapping(), entry)
        }) {
            if review.mapping().directory.as_os_str().is_empty() {
                return Err("所选笔记当前无法写入，请核对写入权限。".into());
            }
            if self.view.can_queue_copy(review.mapping()) {
                return Err(writeback_review::Error::CopyAttachmentsUnavailable.into());
            }
            return Err("当前映射无法重新审批副本新建。".into());
        }
        let (store, source) = self.active_store()?;
        let catalog = Catalog::open(&self.workspace.metadata_directory().join("catalog.sqlite3"))?;
        let queued = notora_sync::writeback_review::enqueue_selection(
            store, &catalog, &source, review, selected,
        )?;
        self.finish_local_queue(&queued)
    }

    fn finish_local_queue(
        &mut self,
        queued: &[writeback_review::QueuedSelection],
    ) -> Result<(), Failure> {
        let success = queued.iter().filter(|selection| selection.operation.is_ok()).count();
        let failed = queued.len() - success;
        self.view.local_changes = None;
        self.view.message = if failed == 0 {
            format!("已将 {success} 篇笔记加入待发送队列。")
        } else {
            format!("已将 {success} 篇笔记加入待发送队列，另有 {failed} 篇需重新预览。")
        };
        self.refresh()
    }

    fn preserve_simplified_copy(
        &mut self,
        review: &WritebackReview,
        note_id: NoteId,
    ) -> Result<(), Failure> {
        if self.view.local_changes.as_deref() != Some(review) {
            return Err("请重新预览要另存简化副本的笔记。".into());
        }
        let (store, source) = self.active_store()?;
        let catalog = Catalog::open(&self.workspace.metadata_directory().join("catalog.sqlite3"))?;
        let copy =
            writeback_review::preserve_simplified_copy(store, &catalog, &source, review, note_id)?;
        self.view.message = format!("已保存简化副本至 {}。", copy.relative_path.display());
        Ok(())
    }

    fn queue_reviewed_copy(
        &mut self,
        review: &WritebackReview,
        note_id: NoteId,
    ) -> Result<(), Failure> {
        use notora_sync::send_engine::AttachmentCapability;

        if self.view.local_changes.as_deref() != Some(review) {
            return Err("请重新预览要另存为 NAS 新笔记的修订。".into());
        }
        if !self.view.can_queue_copy(review.mapping()) {
            return Err("当前映射无法另存为 NAS 新笔记。".into());
        }
        let (store, source) = self.active_store()?;
        let session = self.session_for_source(&source).ok_or("请先登录 DSM")?;
        let policy = write_dispatch::verified_write_capabilities(&source, session);
        let notebook = &review.mapping().notebook_id;
        if !policy.allows_create(notebook) {
            return Err("当前服务没有已验证的笔记新建能力。".into());
        }
        let attachments = if policy.allows_multipart_create(notebook) {
            AttachmentCapability::Atomic
        } else {
            AttachmentCapability::Unavailable
        };
        let catalog = Catalog::open(&self.workspace.metadata_directory().join("catalog.sqlite3"))?;
        let copy = writeback_review::enqueue_reviewed_copy(
            store,
            &catalog,
            &source,
            review,
            note_id,
            attachments,
        )?;
        self.view.local_changes = None;
        self.view.message = format!("副本 {} 已加入待发送队列。", copy.relative_path.display());
        self.refresh()
    }

    fn review_detach(&mut self, object_id: &str) -> Result<(), Failure> {
        self.view.detach_preview = None;
        let (store, source) = self.active_store()?;
        let catalog = Catalog::open(&self.workspace.metadata_directory().join("catalog.sqlite3"))?;
        let baseline = Self::bound_baseline(store, &source, object_id)?;
        let review = writeback_lifecycle::plan(LifecycleRequest {
            store,
            catalog: &catalog,
            source: &source,
            baseline: &baseline,
            policy: &LifecyclePolicy::default(),
            remote: RemoteEvidence::NotListed,
        })?;
        let Decision::Detach(preview) = review else {
            return Err("当前本地笔记无法解除绑定，请检查它是否已移出同步目录并完成保存。".into());
        };
        self.view.message.clear();
        self.view.detach_preview = Some(preview);
        Ok(())
    }

    fn apply_detach(&mut self, expected: &DetachIntent) -> Result<(), Failure> {
        if self.view.detach_preview.as_ref() != Some(expected) {
            return Err("请重新核对解除绑定的路径。".into());
        }
        let (store, source) = self.active_store()?;
        let object_id = &expected.expected.object_id;
        let catalog = Catalog::open(&self.workspace.metadata_directory().join("catalog.sqlite3"))?;
        let baseline = Self::bound_baseline(store, &source, object_id)?;
        let (_, published) = engine::confirm_detach_with_control(
            LifecycleRequest {
                store,
                catalog: &catalog,
                source: &source,
                baseline: &baseline,
                policy: &LifecyclePolicy::default(),
                remote: RemoteEvidence::NotListed,
            },
            expected,
            &self.control,
        )?;
        if let Some(markdown_digest) = published {
            Arc::make_mut(&mut self.view.detached_note_publications).insert(
                expected.note_id,
                PublishedDetachedNote {
                    note_id: expected.note_id,
                    relative_path: expected.local_path.clone(),
                    markdown_digest,
                },
            );
        }
        self.view.detach_preview = None;
        Arc::make_mut(&mut self.view.items).retain(|item| item.object_id != *object_id);
        self.view.message = "已解除绑定，保留本地文件与 NAS 副本。".to_owned();
        self.refresh()
    }

    fn bound_baseline(
        store: &Store,
        source: &Source,
        object_id: &str,
    ) -> Result<engine::Baseline, Failure> {
        store
            .baselines(source)?
            .into_iter()
            .find(|base| base.object_id == object_id)
            .ok_or_else(|| "笔记的同步绑定已变化。".into())
    }

    fn review_move(&mut self, object_id: &str) -> Result<(), Failure> {
        self.view.move_preview = None;
        self.view.move_preview = Some(self.check_move(object_id, None)?);
        self.view.message.clear();
        Ok(())
    }

    fn apply_move(&mut self, expected: &MoveReview) -> Result<(), Failure> {
        if self.view.move_preview.as_ref() != Some(expected) {
            return Err("请重新核对跨笔记本移动。".into());
        }
        self.check_move(&expected.intent.expected.object_id, Some(expected))?;
        self.view.move_preview = None;
        self.view.message = format!("跨笔记本移动已加入待发送队列。{MOVE_LOCAL_CHANGES_REVIEW}");
        self.refresh()
    }

    fn check_move(
        &self,
        object_id: &str,
        confirmed: Option<&MoveReview>,
    ) -> Result<MoveReview, Failure> {
        if self.control.is_paused() {
            return Err("请恢复同步后再核对移动。".into());
        }
        let (store, source) = self.active_store()?;
        let session = self.session_for_source(&source).ok_or("请先登录 DSM。")?;
        let verified = write_dispatch::verified_move_notebooks(&source, session);
        if verified.len() < 2 {
            return Err("当前来源没有两个通过移动验证的笔记本。".into());
        }
        let catalog = Catalog::open(&self.workspace.metadata_directory().join("catalog.sqlite3"))?;
        let baseline = Self::bound_baseline(store, &source, object_id)?;
        let mappings = store.mappings(&source)?;
        let (origin, destination) = move_mappings(&catalog, &baseline, &mappings)?
            .ok_or("当前笔记未移动到另一同步目录。")?;
        let epoch = self.verified_move_epoch(store, &source)?;
        let policy =
            move_policy(store, &source, [origin, destination], &verified, &session.notebooks()?)?;
        let remote = session.note(object_id, &origin.notebook_id)?.summary;
        if remote.disposition != NoteDisposition::Active || self.control.is_paused() {
            return Err("当前远端笔记无法移动，请刷新并重新核对。".into());
        }
        let remote = RemoteRevision {
            object_id: remote.object_id,
            notebook_id: remote.parent_id,
            version: remote.version,
        };
        let request = || LifecycleRequest {
            store,
            catalog: &catalog,
            source: &source,
            baseline: &baseline,
            policy: &policy,
            remote: RemoteEvidence::Active(&remote),
        };
        let review = read_move_review(request(), &self.workspace, epoch)?;
        if let Some(confirmed) = confirmed {
            if confirmed != &review || self.control.is_paused() {
                return Err("移动范围或本地已保存版本发生变化，请重新核对。".into());
            }
            writeback_lifecycle::confirm(
                request(),
                &Decision::Move(review.intent.clone()),
                LocalConfirmation {
                    note_id: review.intent.note_id,
                    markdown_digest: &review.markdown_digest,
                },
            )?;
        }
        Ok(review)
    }

    fn verified_move_epoch(&self, store: &Store, source: &Source) -> Result<uuid::Uuid, Failure> {
        let state = store.writeback_state(source)?;
        if store.mappings_reviewed(source)?
            && matches!(self.write_device.prepare_review(store, source)?, WriteReview::Verified)
            && store.writeback_state(source)? == state
            && let Some(state) = state
        {
            return Ok(state.approval_epoch);
        }
        Err("请先完成一次完整的只读同步核对。".into())
    }

    fn move_candidates(&self, source: &Source) -> Result<HashSet<String>, Failure> {
        let mut candidates = HashSet::new();
        let Some(session) = self.session_for_source(source) else { return Ok(candidates) };
        if self.view.write_review_required || !self.view.mappings_reviewed {
            return Ok(candidates);
        }
        let verified = write_dispatch::verified_move_notebooks(source, session);
        let eligible = self
            .view
            .mapping_writeback
            .iter()
            .filter(|setting| {
                setting.preference == WritebackPreference::Enabled
                    && verified.contains(&setting.mapping.notebook_id)
                    && self.view.notebook_allows_writes(&setting.mapping.notebook_id)
            })
            .map(|setting| setting.mapping.clone())
            .collect::<Vec<_>>();
        if eligible.len() < 2 {
            return Ok(candidates);
        }
        let catalog = Catalog::open(&self.workspace.metadata_directory().join("catalog.sqlite3"))?;
        for baseline in self.view.baselines.iter() {
            if move_mappings(&catalog, baseline, &eligible)?.is_some() {
                candidates.insert(baseline.object_id.clone());
            }
        }
        Ok(candidates)
    }

    fn conflict_editor<'a>(
        &'a self,
        source: &'a Source,
    ) -> Result<super::conflict_editor::ConflictEditor<'a>, Failure> {
        let store = self.store.as_ref().ok_or("请先连接 Note Station")?;
        store.require_active(source)?;
        Ok(super::conflict_editor::ConflictEditor { workspace: &self.workspace, store, source })
    }

    fn preserve_conflict_copy(
        &mut self,
        version: &notora_sync::conflict::ConflictVersion,
    ) -> Result<(), Failure> {
        let (store, source) = self.active_store()?;
        let catalog = Catalog::open(&self.workspace.metadata_directory().join("catalog.sqlite3"))?;
        let copy = if let Some(session) = self.session_for_source(&source) {
            engine::ConflictResolutionJob {
                workspace: &self.workspace,
                catalog: &catalog,
                store,
                source: &source,
                reader: &SessionReader::new(session),
                control: &self.control,
            }
            .preserve_copy(version)?
        } else {
            engine::preserve_local_conflict_copy(store, &catalog, &source, version)?
        };
        self.view.message = format!("已保存本地副本至 {}。", copy.relative_path.display());
        Ok(())
    }

    fn queue_conflict_write(
        &mut self,
        version: &notora_sync::conflict::ConflictVersion,
        choice: writeback_review::ConflictWrite,
    ) -> Result<notora_sync::outbox::Operation, Failure> {
        let (store, source) = self.active_store()?;
        let session = self.session_for_source(&source).ok_or("请先登录 DSM")?;
        let baseline = Self::bound_baseline(store, &source, &version.object_id)?;
        let mapping = self
            .view
            .mappings
            .iter()
            .find(|mapping| {
                mapping.notebook_id == baseline.notebook_id
                    && match choice {
                        writeback_review::ConflictWrite::SaveCopy => {
                            self.view.can_queue_copy(mapping)
                        }
                        _ => self
                            .view
                            .choices(&version.object_id)
                            .contains(&super::review::Decision::Local),
                    }
            })
            .ok_or("请核对笔记本写入权限")?;
        let catalog = Catalog::open(&self.workspace.metadata_directory().join("catalog.sqlite3"))?;
        let job = engine::ConflictResolutionJob {
            workspace: &self.workspace,
            catalog: &catalog,
            store,
            source: &source,
            reader: &SessionReader::new(session),
            control: &self.control,
        };
        let policy = write_dispatch::verified_write_capabilities(&source, session);
        let operation =
            writeback_review::enqueue_reviewed_conflict(&job, mapping, version, choice, &policy)?;
        self.view.conflict_review = None;
        self.view.message = match choice {
            writeback_review::ConflictWrite::Merge(_) => "已应用合并稿，等待上传。",
            writeback_review::ConflictWrite::Overwrite => {
                "已排队覆盖所选远端版本，若版本再次变化将停止发送。"
            }
            writeback_review::ConflictWrite::SaveCopy => {
                "NAS 副本已排队。原件和冲突快照保留，回读后可选择采用远端版。"
            }
        }
        .to_owned();
        self.refresh()?;
        Ok(operation)
    }

    fn resolve_conflict(
        &mut self,
        version: &notora_sync::conflict::ConflictVersion,
        choice: engine::ConflictResolution,
    ) -> Result<(), Failure> {
        let (session_source, session) = self.session.as_ref().ok_or("请先登录以复核远端版本")?;
        let (store, source) = self.active_store()?;
        if *session_source != source {
            return Err("连接已变化，请重新拉取冲突".into());
        }
        let catalog = Catalog::open(&self.workspace.metadata_directory().join("catalog.sqlite3"))?;
        let job = engine::ConflictResolutionJob {
            workspace: &self.workspace,
            catalog: &catalog,
            store,
            source: &source,
            reader: &SessionReader::new(session),
            control: &self.control,
        };
        let state = job.resolve(version, choice)?;
        self.view.message = match state {
            ItemState::Applied => {
                self.view.conflict_review = None;
                if let Some(item) = Arc::make_mut(&mut self.view.items)
                    .iter_mut()
                    .find(|item| item.object_id == version.object_id)
                {
                    item.state = if choice == engine::ConflictResolution::AdoptRemote {
                        ItemState::Applied
                    } else {
                        ItemState::LocalOnly
                    };
                }
                "已应用到本地。可从历史中找回冲突快照。"
            }
            ItemState::Deferred => "笔记仍在编辑或同步已暂停，请完成编辑或恢复同步后重试。",
            _ => "执行期间检测到新的冲突，快照已保留。",
        }
        .to_owned();
        self.refresh()
    }

    fn export_diagnostics(&mut self) -> Result<(), Failure> {
        let diagnostic = self.diagnostic_client.as_ref().ok_or("暂无可导出的连接诊断")?;
        let json = diagnostic.client.diagnostic_snapshot().to_json()?;
        let relative = Path::new(notora_core::scan::NOTE_STATION_RESOURCES_DIRECTORY);
        let directory = self.workspace.resolve_relative_path(relative)?;
        if directory != self.workspace.root().join(relative) {
            return Err("诊断目录为符号链接".into());
        }
        std::fs::create_dir_all(&directory)?;
        let mut file = tempfile::Builder::new()
            .prefix("Note Station 诊断-")
            .suffix(".json")
            .tempfile_in(&directory)?;
        file.write_all(json.as_bytes())?;
        file.as_file().sync_all()?;
        let (_, path) = file.keep()?;
        self.view.message = format!("诊断已导出至 {}", path.display());
        Ok(())
    }

    fn authenticate_cached(&mut self, emit: &impl Fn(WorkerUpdate)) -> Result<(), Failure> {
        let credentials = self.credentials.as_ref().ok_or("请输入 DSM 登录信息")?;
        let client = self.https_client_for_server(&credentials.server)?;
        self.authenticate(client, None, emit)
    }

    fn authenticate(
        &mut self,
        mut client: Client,
        otp: Option<&str>,
        emit: &impl Fn(WorkerUpdate),
    ) -> Result<(), Failure> {
        if self.control.is_paused() {
            return Ok(());
        }
        let credentials = self.credentials.as_ref().ok_or("请输入 DSM 登录信息")?;
        if let Activation::Existing(activation) = &credentials.activation {
            self.store.as_ref().ok_or("请先连接 Note Station")?.require_activation(activation)?;
        }
        self.view.phase = SyncPhase::Authenticating;
        self.view.connected = false;
        self.session = None;
        emit(WorkerUpdate::View(self.view.clone()));
        if let Some(previous) = &self.diagnostic_client
            && previous.account == credentials.account
        {
            client.continue_diagnostics_from(&previous.client);
        }
        self.diagnostic_client =
            Some(DiagnosticClient { client: client.clone(), account: credentials.account.clone() });
        self.view.diagnostics_available = true;
        let session = match client.login(&credentials.account, credentials.password.expose(), otp) {
            Ok(LoginOutcome::Authenticated(session)) => session,
            Ok(LoginOutcome::NeedsOtp) => {
                self.wait_for_verification_code("DSM 需要双重验证，请输入验证码后再次连接");
                return Ok(());
            }
            Err(error) if otp.is_some() && error.is_verification_code_rejected() => {
                self.wait_for_verification_code("DSM 未接受验证码，请输入新验证码后重试");
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };
        self.view.message = "DSM 会话已认证，正在检查 Note Station 权限".to_owned();
        emit(WorkerUpdate::View(self.view.clone()));
        if self.control.is_paused() {
            return Ok(());
        }
        let diagnostics = session.diagnostics()?;
        diagnostics.application?;
        diagnostics.notebooks?;
        if self.control.is_paused() {
            return Ok(());
        }
        let notebooks = session.notebooks()?;
        if self.control.is_paused() {
            return Ok(());
        }
        let store = self.store.get_or_insert(Store::open(&self.workspace)?);
        let change = store.begin_connection_change()?;
        if self.control.is_paused() {
            return Ok(());
        }
        let activation = match &credentials.activation {
            Activation::Explicit => {
                change.select_source_activation(client.server(), &credentials.account)?
            }
            Activation::Existing(activation) => {
                store.require_activation(activation)?;
                activation.clone()
            }
        };
        let source = &activation.source;
        self.view.write_review_required =
            !matches!(self.write_device.prepare_review(store, source), Ok(WriteReview::Verified));
        let source_changed = self.configured.as_ref() != Some(&activation);
        if source_changed {
            self.preview_mappings = None;
            self.view.preview = None;
            self.view.first_upload = None;
            self.view.last_success = None;
            self.view.full_pull_failure = None;
            self.view.items = Arc::default();
            self.view.baselines = Arc::default();
            self.view.merge_attachments = Arc::default();
            self.view.detached_attachments = Arc::default();
            self.view.detached_note_publications = Arc::default();
            self.view.attachment_issues = Arc::default();
            self.view.conflict_review = None;
            self.view.detach_preview = None;
            self.view.move_preview = None;
            self.view.recycle_preview = None;
            self.view.local_changes = None;
            self.view.active_conflict_ids = Arc::default();
            self.view.review = Default::default();
            self.view.conflict_history_ids = Arc::default();
            self.view.legacy_candidates = Arc::default();
            self.view.manual_legacy_selection = None;
            self.view.notebooks = Arc::default();
        }
        let (retention, credential_notice) = credentials.retention.after_login(
            &self.credential_vault,
            source,
            &credentials.password,
            source_changed,
        );
        drop(change);
        self.view.remembered = retention == CredentialRetention::Remembered;
        self.view.phase = SyncPhase::Idle;
        self.view.connected = true;
        self.view.message = append_notice("HTTPS 与 Note Station 权限检查通过", credential_notice);
        self.view.update_notebooks(notebooks);
        self.session = Some((source.clone(), session));
        if let Some(credentials) = self.credentials.as_mut() {
            credentials.activation = Activation::Existing(activation.clone());
            credentials.retention = retention;
        }
        self.configured = Some(activation);
        self.refresh()
    }

    fn wait_for_verification_code(&mut self, message: &str) {
        self.view.phase = SyncPhase::WaitingOtp;
        self.view.message = message.to_owned();
    }

    fn https_client_for_server(&self, server: &str) -> Result<Client, Failure> {
        let client = Client::new(server)?;
        if !client.server().starts_with("https://") {
            return Err("请填写 HTTPS 服务地址".into());
        }
        #[cfg(test)]
        if let Some(replay) = &self.replay_client {
            if replay.server() != client.server() {
                return Err("回放客户端只连接指定夹具".into());
            }
            return Ok(replay.with_fresh_test_diagnostics());
        }
        Ok(client)
    }

    fn disconnect(&mut self, mode: &DisconnectMode) -> Result<(), Failure> {
        let (store, activation) =
            self.store.as_ref().zip(self.configured.as_ref()).ok_or("请先连接 Note Station")?;
        let change = store.begin_connection_change()?;
        let preparation = change.disconnect_activation_with_preparation(activation, |source| {
            self.credential_vault.prepare_forget(source)
        })?;
        let outcome = self.credential_vault.finish_forget(&activation.source, preparation);
        drop(change);
        self.configured = None;
        if let Some((_, session)) = self.session.take()
            && matches!(mode, DisconnectMode::LogOut)
        {
            let _ = session.logout();
        }
        self.credentials = None;
        self.preview_mappings = None;
        self.view = SyncView {
            workspace_open: true,
            remember_available: self.view.remember_available,
            diagnostics_available: self.diagnostic_client.is_some(),
            message: append_notice("已断开，笔记和附件仍保存在工作区", outcome.notice()),
            ..SyncView::default()
        };
        Ok(())
    }

    fn select_notebook(
        &mut self,
        notebook_id: &str,
        previous: Option<&str>,
    ) -> Result<(), Failure> {
        if !self.view.connected || !self.view.notebook_is_available(notebook_id) {
            return Err("此笔记本当前不可读取或类型不受支持".into());
        }
        let (store, source) = self.active_store()?;
        let selection = if let Some(expected) = previous {
            let lease = store.acquire_writer()?;
            let mappings = store.mappings(&source)?;
            if mapping_needs_readback(store, &source, &mappings, expected)? {
                return Err("当前笔记本还有待确认的写入，请先回读再切换。".into());
            }
            store.switch_root_mapping_locked(&source, expected, notebook_id, &lease)
        } else {
            store.select_root_mapping(&source, notebook_id)
        };
        match selection {
            Ok(true) => self.mapping_changed(),
            Ok(false) => {}
            Err(StoreError::OverlappingMapping) => {
                self.refresh_mapping_changes()?;
                return Err("当前工作区的同步范围已变化，请核对后重新选择。".into());
            }
            Err(error) => return Err(error.into()),
        }
        self.refresh()
    }

    fn remove_notebook(&mut self, notebook_id: &str) -> Result<(), Failure> {
        let (store, source) = self.active_store()?;
        let lease = store.acquire_writer()?;
        let mappings = store.mappings(&source)?;
        if mapping_needs_readback(store, &source, &mappings, notebook_id)? {
            drop(lease);
            self.refresh()?;
            return Err(
                "此笔记本还有待确认的写入，请先回读待发送队列中的相关事项，再解除同步。".into()
            );
        }
        let changed = store.remove_mapping_locked(&source, notebook_id, &lease)?;
        drop(lease);
        if changed {
            self.mapping_changed();
        }
        self.refresh()
    }

    fn refresh_mapping_changes(&mut self) -> Result<(), Failure> {
        if let (Some(store), Some(activation)) = (&self.store, &self.configured)
            && store.mappings(&activation.source)? != *self.view.mappings
        {
            self.refresh()?;
            self.mapping_changed();
        }
        Ok(())
    }

    fn mapping_changed(&mut self) {
        self.clear_mapping_preview();
        self.interrupted_pull = None;
        self.view.full_pull_failure = None;
        self.view.local_changes = None;
        self.view.detach_preview = None;
        self.view.move_preview = None;
        self.view.recycle_preview = None;
        self.view.message = if self.view.connected {
            self.view.phase = SyncPhase::Idle;
            "同步笔记本已更新，请预览后同步"
        } else {
            "同步笔记本已更新，请登录后继续"
        }
        .to_owned();
    }

    fn clear_mapping_preview(&mut self) {
        self.preview_mappings = None;
        self.view.preview = None;
        self.view.first_upload = None;
        self.view.legacy_candidates = Arc::default();
        self.view.manual_legacy_selection = None;
    }

    fn preview(&mut self) -> Result<(), Failure> {
        self.clear_mapping_preview();
        let (connected_source, session) = self.session.as_ref().ok_or("请先登录 DSM")?;
        let (store, source) = self.active_store()?;
        if *connected_source != source {
            return Err("连接已在其他窗口切换，请重新登录".into());
        }
        let mappings = store.mappings(&source)?;
        let baselines = store.baselines(&source)?;
        let bound_notebooks: HashMap<_, _> = baselines
            .iter()
            .map(|baseline| (baseline.object_id.as_str(), baseline.notebook_id.as_str()))
            .collect();
        let detached = store.detached_ids(&source)?;
        let reader = SessionReader::new(session);
        let inventory = reader.inventory()?;
        let first_upload = if matches!(mappings.as_slice(), [mapping] if mapping.directory.as_os_str().is_empty())
            && !store.mappings_reviewed(&source)?
        {
            let catalog =
                Catalog::open(&self.workspace.metadata_directory().join("catalog.sqlite3"))?;
            let job = WriteDispatchJob {
                store,
                catalog: &catalog,
                source: &source,
                session,
                control: &self.control,
                observe: WriteObserver::Silent,
            };
            match job.preview_first_upload(&inventory) {
                Ok(plan) => Some(plan),
                Err(write_dispatch::Error::FirstUploadUnavailable) => None,
                Err(error) => return Err(error.into()),
            }
        } else {
            None
        };
        let legacy = LegacyIndex::open(&self.workspace, &source)?;
        let mut new = 0;
        let mut skipped = SkippedNotes::default();
        let mut existing = 0;
        let mut exact = 0;
        let mut candidates = Vec::new();
        for listing in inventory.listings {
            let bound_notebook = bound_notebooks.get(listing.object_id.as_str()).copied();
            let notebook_id = match (listing.disposition, bound_notebook) {
                (engine::Disposition::Recycled, Some(original)) => original,
                _ => listing.notebook_id.as_str(),
            };
            if !mappings.iter().any(|mapping| mapping.notebook_id == notebook_id) {
                continue;
            }
            if detached.contains(&listing.object_id) {
                skipped.detached += 1;
                continue;
            }
            if listing.disposition != engine::Disposition::Active {
                skipped.record_disposition(listing.disposition);
                continue;
            }
            if bound_notebook.is_some() {
                existing += 1;
                continue;
            }
            if !legacy.has_revision(&listing) {
                new += 1;
                continue;
            }
            match store.legacy_decision(&source, &listing.object_id)? {
                Some(LegacyDecision::Ignore) => skipped.legacy_ignored += 1,
                Some(LegacyDecision::ImportSeparately) => new += 1,
                None => {
                    let preview = legacy.preview(&reader.detail(&listing)?)?;
                    if matches!(preview, LegacyPreview::Exact { .. }) {
                        exact += 1;
                    }
                    candidates.push(LegacyCandidate { listing, preview });
                }
            }
        }
        let review = candidates.len() - exact;
        if let Some(notebooks) = inventory.notebooks {
            self.view.update_notebooks(notebooks);
        }
        self.preview_mappings = Some(mappings);
        self.view.preview = Some(new + existing + exact);
        self.view.first_upload = first_upload.filter(|_| candidates.is_empty()).map(|plan| {
            Arc::new(super::FirstUploadPreview { id: uuid::Uuid::new_v4(), plan, downloads: new })
        });
        self.view.legacy_candidates = Arc::new(candidates);
        self.view.phase = SyncPhase::Idle;
        let skipped = skipped.summary();
        self.view.message = format!(
            "预览 · 新增 {new} 篇 · 已绑定 {existing} 篇 · 可接管 {exact} 篇 · 待确认 {review} 篇 · {skipped}"
        );
        Ok(())
    }

    fn inspect_legacy(&mut self, object_id: &str, path: &Path) -> Result<(), Failure> {
        self.active_store()?;
        let candidate = self
            .view
            .legacy_candidates
            .iter()
            .find(|candidate| {
                candidate.listing.object_id == object_id
                    && matches!(candidate.preview, LegacyPreview::Review { .. })
            })
            .ok_or("请重新预览待接管的笔记")?
            .clone();
        let catalog = Catalog::open(&self.workspace.metadata_directory().join("catalog.sqlite3"))?;
        let local = inspect_manual_candidate(&self.workspace, &catalog, path)?;
        self.view.message = format!("已检查 {}，确认后将关联此文件", local.path.display());
        self.view.manual_legacy_selection = Some(ManualLegacySelection { candidate, local });
        Ok(())
    }

    fn adopt_legacy(
        &mut self,
        candidate: LegacyCandidate,
        manual: Option<ManualLegacyCandidate>,
    ) -> Result<(), Failure> {
        if !self.view.legacy_candidates.contains(&candidate) {
            return Err("请重新预览待接管的笔记".into());
        }
        let (connected_source, session) = self.session.as_ref().ok_or("请先登录 DSM")?;
        let (store, source) = self.active_store()?;
        if *connected_source != source {
            return Err("连接已变化，请重新预览".into());
        }
        let catalog = Catalog::open(&self.workspace.metadata_directory().join("catalog.sqlite3"))?;
        let reader = SessionReader::new(session);
        let request = LegacyAdoption {
            workspace: &self.workspace,
            catalog: &catalog,
            store,
            source: &source,
            reader: &reader,
            control: &self.control,
            listing: &candidate.listing,
            expected: &candidate.preview,
        };
        if let Some(manual) = manual {
            engine::adopt_legacy_manually(&request, &manual)?;
        } else {
            engine::adopt_legacy(&request)?;
        }
        self.view.manual_legacy_selection = None;
        Arc::make_mut(&mut self.view.legacy_candidates)
            .retain(|current| current.listing.object_id != candidate.listing.object_id);
        self.view.message = format!("已关联「{}」的本地文件", candidate.listing.title);
        self.refresh()
    }

    fn permits_pull(&self, request: &PullRequest) -> Result<bool, Failure> {
        if request.trigger == PullTrigger::Regular {
            return Ok(true);
        }
        let (store, source) = self.active_store()?;
        Ok(store.automatic(&source)? && store.mappings_reviewed(&source)?)
    }

    fn pull_with_reauthentication(
        &mut self,
        emit: &impl Fn(WorkerUpdate),
        request: &mut PullRequest,
    ) -> Result<(), Failure> {
        if self.reconcile_source()?
            || self.control.is_paused()
            || self.view.phase == SyncPhase::WaitingOtp
        {
            return Ok(());
        }
        if !self.permits_pull(request)? {
            self.refresh()?;
            emit(WorkerUpdate::AutomaticPullDeferred);
            return Ok(());
        }
        self.interrupted_pull = None;
        if !self.view.connected && self.credentials.is_some() {
            self.remember_interrupted_pull(request.clone(), InterruptedPullStage::WaitingToRetry);
            self.authenticate_cached(emit)?;
            return self.resume_interrupted_pull(emit, request);
        }
        let Err(error) = self.sync_with_retry_tracking(emit, request) else { return Ok(()) };
        if nas_error(&*error).is_some_and(|error| error.kind() == ErrorKind::AuthenticationRequired)
            && !self.control.is_paused()
            && self.credentials.is_some()
        {
            self.authenticate_cached(emit)?;
            if self.view.phase == SyncPhase::WaitingOtp {
                self.refresh()?;
            }
            return self.resume_interrupted_pull(emit, request);
        }
        Err(error)
    }

    fn remember_interrupted_pull(&mut self, request: PullRequest, stage: InterruptedPullStage) {
        self.interrupted_pull = self.configured.as_ref().map(|activation| InterruptedPull {
            generation: activation.generation,
            request,
            stage,
        });
    }

    fn remember_retryable_scope(&mut self, request: &PullRequest, outcomes: &[Item]) {
        let PullScope::Notes(selected) = &request.scope else { return };
        let mut remaining = selected.clone();
        for item in outcomes {
            if !matches!(item.state, ItemState::Failed(_)) {
                remaining.remove(&item.object_id);
            }
        }
        if !remaining.is_empty() {
            self.remember_interrupted_pull(
                PullRequest { scope: PullScope::Notes(remaining), trigger: request.trigger },
                InterruptedPullStage::WaitingToRetry,
            );
        }
    }

    fn take_interrupted_pull(&mut self) -> Option<PullRequest> {
        self.interrupted_pull.take().and_then(|pull| {
            self.configured
                .as_ref()
                .is_some_and(|activation| activation.generation == pull.generation)
                .then_some(pull.request)
        })
    }

    fn deferred_authenticated_pull(&self) -> Option<DeferredPull> {
        if !self.view.connected || self.view.phase != SyncPhase::Idle || self.control.is_paused() {
            return None;
        }
        let pull = self.interrupted_pull.as_ref().filter(|pull| {
            pull.stage == InterruptedPullStage::Authenticated
                && self
                    .configured
                    .as_ref()
                    .is_some_and(|active| active.generation == pull.generation)
        })?;
        Some(self.defer_pull(pull.request.clone(), PullAuthentication::AllowReauthentication))
    }

    fn resume_interrupted_pull(
        &mut self,
        emit: &impl Fn(WorkerUpdate),
        pending_request: &mut PullRequest,
    ) -> Result<(), Failure> {
        if !self.view.connected || self.control.is_paused() {
            return Ok(());
        }
        if let Some(request) = self.take_interrupted_pull() {
            // Waiting for another writer must retain the remaining scope of this batch.
            *pending_request = request;
            self.pull_after_authentication(emit, pending_request)?;
        }
        Ok(())
    }

    fn pull_after_authentication(
        &mut self,
        emit: &impl Fn(WorkerUpdate),
        request: &PullRequest,
    ) -> Result<(), Failure> {
        if !self.permits_pull(request)? {
            self.remember_interrupted_pull(request.clone(), InterruptedPullStage::Authenticated);
            return self.refresh();
        }
        self.sync_with_retry_tracking(emit, request)
    }

    fn sync_with_retry_tracking(
        &mut self,
        emit: &impl Fn(WorkerUpdate),
        request: &PullRequest,
    ) -> Result<(), Failure> {
        let result = self.run_sync_cycle(emit, request, None);
        if !self.control.is_paused()
            && let Err(error) = &result
            && !workspace_writer_busy(&**error)
        {
            if request.scope.is_full() {
                self.view.full_pull_failure = Some(error.to_string());
            }
            if self.interrupted_pull.is_none()
                && nas_error(&**error).is_some_and(|error| {
                    error.kind() == ErrorKind::AuthenticationRequired
                        || (!request.scope.is_full() && error.retry_hint().is_some())
                })
            {
                self.remember_interrupted_pull(
                    request.clone(),
                    InterruptedPullStage::WaitingToRetry,
                );
            }
        }
        result
    }

    /// 同一写锁下先处理待发送项，再拉取。局部重试只允许回读恢复。
    fn run_sync_cycle(
        &mut self,
        emit: &impl Fn(WorkerUpdate),
        request: &PullRequest,
        first: Option<(FirstTransfer, &write_dispatch::FirstUpload, &[NoteId])>,
    ) -> Result<(), Failure> {
        let scope = &request.scope;
        let (connected_source, session) = self.session.as_ref().ok_or("请先登录 DSM")?;
        let (store, activation) =
            self.store.as_ref().zip(self.configured.as_ref()).ok_or("请先连接 Note Station")?;
        let lease = store.acquire_writer()?;
        store.require_activation(activation)?;
        let source = &activation.source;
        if connected_source != source {
            return Err("连接已在其他窗口切换，请重新登录".into());
        }
        if self.view.mappings.is_empty() {
            return Err("请先选择同步笔记本".into());
        }
        self.view.mappings_reviewed = store.mappings_reviewed(source)?;
        let first_sync = !self.view.mappings_reviewed;
        let catalog = Catalog::open(&self.workspace.metadata_directory().join("catalog.sqlite3"))?;
        let write_job = WriteDispatchJob {
            store,
            catalog: &catalog,
            source,
            session,
            control: &self.control,
            observe: self.write_observer.clone(),
        };
        if let Some((transfer, plan, copies)) = first {
            if transfer == FirstTransfer::Upload {
                write_job.first_upload_locked(plan, copies, &lease)?;
                store.confirm_upload_only_locked(
                    source,
                    std::slice::from_ref(plan.mapping()),
                    &lease,
                )?;
                self.view.message = format!(
                    "已上传 {} 篇，未下载群晖笔记。自动同步已关闭。",
                    plan.upload_count() + copies.len()
                );
                self.view.phase = SyncPhase::Idle;
                self.interrupted_pull = None;
                return Ok(());
            }
            write_job.first_merge_locked(plan, copies, &lease)?;
        }
        if first_sync {
            let expected =
                self.preview_mappings.as_deref().ok_or("首次同步或修改映射后请先预览笔记本")?;
            store.confirm_mappings_locked(source, expected, &lease)?;
            self.view.mappings_reviewed = true;
            self.view.first_upload = None;
        }
        let write_review = self.write_device.prepare_review_locked(store, source, &lease);
        let mode = if first_sync {
            WriteDispatchMode::RecoverOnly
        } else {
            write_dispatch_mode(scope, &write_review, &self.write_device)
        };
        let write_status = dispatch_pending_write(&write_job, scope, mode, &lease)?;
        let job = engine::PullJob {
            workspace: &self.workspace,
            catalog: &catalog,
            store,
            source,
            reader: &SessionReader::new(session),
            control: &self.control,
        };
        let report = match pull_with_progress(&job, scope, &lease, emit) {
            Err(engine::Error::AuthenticationInterrupted { source, processed_items }) => {
                if !self.control.is_paused() {
                    self.remember_retryable_scope(request, &processed_items);
                }
                self.update_pulled_items(processed_items, scope, false);
                return Err(source);
            }
            result => result?,
        };
        let (write_review_required, review_message) = finish_write_review(
            &self.write_device,
            store,
            source,
            write_review,
            completed_read_only_review(scope, &report),
            &lease,
        );
        self.view.write_review_required = write_review_required;
        self.view.message = sync_summary(&report, write_status, review_message);
        if let Some((_, plan, copies)) = first {
            self.view.message =
                format!("已上传 {} 篇 · {}", plan.upload_count() + copies.len(), self.view.message);
        }
        self.finish_sync_cycle(request, report, emit)
    }

    fn finish_sync_cycle(
        &mut self,
        request: &PullRequest,
        mut report: engine::Report,
        emit: &impl Fn(WorkerUpdate),
    ) -> Result<(), Failure> {
        let scope = &request.scope;
        if scope.is_full() && !report.paused && report.retry.is_none() {
            self.view.full_pull_failure = None;
        }
        if let Some(notebooks) = report.notebooks.take() {
            self.view.update_notebooks(notebooks);
        }
        if report.retry.is_some() && !report.paused {
            self.remember_retryable_scope(request, &report.items);
        }
        self.update_pulled_items(report.items, scope, !report.paused && report.retry.is_none());
        self.view.phase = if report.paused {
            SyncPhase::Paused
        } else if let Some(retry) = report.retry {
            retry_phase(retry)
        } else {
            SyncPhase::Idle
        };
        if let Some(retry) = report.retry {
            self.emit_retryable_failure(retry_phase(retry), emit);
            if let Err(error) = self.refresh() {
                self.view.message.push_str(&format!(" · 无法刷新同步状态：{error}"));
            }
            return Ok(());
        }
        if !report.paused {
            emit(WorkerUpdate::NetworkRecovered);
        }
        self.refresh()
    }

    fn update_pulled_items(&mut self, updates: Vec<Item>, scope: &PullScope, complete: bool) {
        if scope.is_full() && complete {
            self.view.items = Arc::new(updates);
            return;
        }
        let items = Arc::make_mut(&mut self.view.items);
        let mut positions = items
            .iter()
            .enumerate()
            .map(|(index, item)| (item.object_id.clone(), index))
            .collect::<HashMap<_, _>>();
        for item in updates {
            if let Some(index) = positions.remove(&item.object_id) {
                items[index] = item;
            } else {
                items.push(item);
            }
        }
        if !complete {
            return;
        }
        for (object_id, index) in positions {
            if scope.includes(&object_id) {
                let item = &mut items[index];
                item.state = match &self.view.visible_notebooks {
                    Some(visible) if !visible.contains(&item.notebook_id) => {
                        ItemState::NotebookUnavailable
                    }
                    _ => ItemState::MissingRemote,
                };
            }
        }
    }

    fn active_store(&self) -> Result<(&Store, Source), Failure> {
        let store = self.store.as_ref().ok_or("请先连接 Note Station")?;
        let activation = self.configured.as_ref().ok_or("请先连接 Note Station")?;
        store.require_activation(activation)?;
        Ok((store, activation.source.clone()))
    }

    fn reconcile_source(&mut self) -> Result<bool, Failure> {
        if self.store.is_none() && Store::exists(&self.workspace) {
            self.store = Some(Store::open(&self.workspace)?);
        }
        let Some(store) = &self.store else { return Ok(false) };
        let activation = store.active_source_activation()?;
        if self.configured == activation {
            return Ok(false);
        }
        let same_source = self
            .configured
            .as_ref()
            .zip(activation.as_ref())
            .is_some_and(|(previous, current)| previous.source == current.source);

        self.session = None;
        self.credentials = None;
        self.diagnostic_client = None;
        self.preview_mappings = None;
        self.interrupted_pull = None;
        self.configured = activation;
        self.view = SyncView {
            workspace_open: true,
            remember_available: self.view.remember_available,
            ..SyncView::default()
        };
        if self.configured.is_some() {
            self.view.phase = SyncPhase::WaitingLogin;
            self.view.write_review_required = true;
            self.view.message = if same_source {
                "其他窗口已重新启用同步，请登录当前账号。"
            } else {
                "其他窗口已切换同步来源，请登录当前账号。"
            }
            .to_owned();
            self.refresh()?;
        } else {
            self.view.message = "其他窗口已断开同步，笔记和附件仍保存在工作区。".to_owned();
        }
        Ok(true)
    }

    fn refresh(&mut self) -> Result<(), Failure> {
        let (Some(store), Some(activation)) = (&self.store, &self.configured) else {
            return Ok(());
        };
        store.require_activation(activation)?;
        let source = &activation.source;
        self.view.source_generation = Some(activation.generation);
        self.view.server.clone_from(&source.server);
        self.view.account.clone_from(&source.account);
        self.view.automatic = store.automatic(source)?;
        self.view.mappings = Arc::new(store.mappings(source)?);
        let capabilities = self
            .session_for_source(source)
            .map(|session| write_dispatch::verified_write_capabilities(source, session));
        self.view.editable_notebooks = Arc::new(
            self.view
                .mappings
                .iter()
                .filter(|mapping| {
                    capabilities
                        .as_ref()
                        .is_some_and(|policy| policy.allows_edit(&mapping.notebook_id))
                })
                .map(|mapping| mapping.notebook_id.clone())
                .collect(),
        );
        self.view.mapping_writeback = Arc::new(
            self.view
                .mappings
                .iter()
                .map(|mapping| {
                    Ok(MappingWriteSetting {
                        source_id: source.id,
                        mapping: mapping.clone(),
                        preference: store.writeback_preference(source, mapping)?,
                        can_create: capabilities
                            .as_ref()
                            .is_some_and(|policy| policy.allows_create(&mapping.notebook_id)),
                        can_create_with_attachments: capabilities.as_ref().is_some_and(|policy| {
                            policy.allows_multipart_create(&mapping.notebook_id)
                        }),
                        can_enable: !self.view.write_review_required
                            && capabilities.as_ref().is_some_and(|policy| {
                                policy.allows_writeback(&mapping.notebook_id)
                            })
                            && self.view.notebook_allows_writes(&mapping.notebook_id),
                    })
                })
                .collect::<Result<Vec<_>, notora_sync::store::Error>>()?,
        );
        self.view.mappings_reviewed = store.mappings_reviewed(source)?;
        self.view.last_success = store.last_success(source)?;
        self.view.baselines = Arc::new(store.baselines(source)?);
        self.view.outbox = read_outbox(
            store,
            source,
            &self.view.baselines,
            &self.view.mappings,
            capabilities.as_ref(),
        );
        self.view.move_candidates = Arc::new(self.move_candidates(source)?);
        let missing = self
            .view
            .baselines
            .iter()
            .filter(|base| !self.view.items.iter().any(|item| item.object_id == base.object_id))
            .map(|base| Item {
                object_id: base.object_id.clone(),
                notebook_id: base.notebook_id.clone(),
                note_id: Some(base.note_id),
                title: base.title.clone(),
                state: ItemState::Unchanged,
            })
            .collect::<Vec<_>>();
        Arc::make_mut(&mut self.view.items).extend(missing);
        let conflicts = store.conflicts(source)?;
        self.view.review.versions = Arc::new(
            conflicts
                .iter()
                .filter(|c| {
                    c.local.is_some() && c.remote_state == engine::ConflictRemoteState::Active
                })
                .map(|c| {
                    Ok((c.remote.object_id.clone(), notora_sync::conflict::conflict_version(c)?))
                })
                .collect::<Result<HashMap<_, _>, StoreError>>()?,
        );
        for item in Arc::make_mut(&mut self.view.items).iter_mut() {
            if item.state == ItemState::Conflict
                && !conflicts.iter().any(|c| c.remote.object_id == item.object_id)
            {
                item.state = ItemState::LocalOnly;
            }
        }
        self.view.active_conflict_ids =
            Arc::new(conflicts.iter().map(|conflict| conflict.remote.object_id.clone()).collect());
        for conflict in conflicts {
            if let Some(item) = Arc::make_mut(&mut self.view.items)
                .iter_mut()
                .find(|item| item.object_id == conflict.remote.object_id)
            {
                if !matches!(item.state, ItemState::Failed(_)) {
                    item.state = ItemState::Conflict;
                }
            } else {
                Arc::make_mut(&mut self.view.items).push(Item {
                    object_id: conflict.remote.object_id,
                    notebook_id: conflict.remote.notebook_id,
                    note_id: conflict.base.map(|base| base.note_id),
                    title: conflict.remote.title,
                    state: ItemState::Conflict,
                });
            }
        }
        self.view.conflict_history_ids = Arc::new(store.conflict_history_ids(source)?);
        if let Some(review) = &self.view.conflict_review {
            self.view.conflict_review =
                self.conflict_editor(source)?.review(&review.latest.object_id)?;
        }
        self.refresh_attachment_archives()?;
        self.check_local_attachments(AttachmentCheck::LocationAndSize);
        Ok(())
    }

    fn refresh_attachment_archives(&mut self) -> Result<(), Failure> {
        if self.store.is_none() || self.configured.is_none() {
            self.view.merge_attachments = Arc::default();
            self.view.detached_attachments = Arc::default();
            return Ok(());
        }
        let (store, source) = self.active_store()?;
        let catalog = Catalog::open(&self.workspace.metadata_directory().join("catalog.sqlite3"))?;
        let mut resources = store.referenced_merge_resources(&source, &catalog)?;
        let detached = store.detached_note_attachments(&source, &catalog)?;
        for baseline in &*self.view.baselines {
            if let Some(archived) = resources.get_mut(&baseline.note_id) {
                archived.retain(|resource| {
                    !baseline
                        .resources
                        .iter()
                        .any(|remote| remote.relative_path == resource.relative_path)
                });
            }
        }
        self.view.merge_attachments = Arc::new(resources);
        self.view.detached_attachments = Arc::new(detached);
        Ok(())
    }

    fn check_local_attachments(&mut self, check: AttachmentCheck) {
        self.view.attachment_issues = Arc::new(
            self.view
                .local_attachments()
                .filter_map(|resource| {
                    self.attachment_path(resource, check)
                        .err()
                        .or_else(|| {
                            // Size alone cannot clear a previously verified content mismatch.
                            match (check, self.view.attachment_issues.get(&resource.relative_path))
                            {
                                (
                                    AttachmentCheck::LocationAndSize,
                                    Some(AttachmentIssue::ContentMismatch),
                                ) => Some(AttachmentIssue::ContentMismatch),
                                _ => None,
                            }
                        })
                        .map(|issue| (resource.relative_path.clone(), issue))
                })
                .collect(),
        );
    }

    fn record_failure(&mut self, error: &(dyn std::error::Error + 'static)) {
        if matches!(error.downcast_ref::<StoreError>(), Some(StoreError::InactiveSource))
            && matches!(self.reconcile_source(), Ok(true))
        {
            return;
        }
        let nas = nas_error(error);
        let retry = nas.and_then(SynologyError::retry_hint);
        let kind = nas.map(SynologyError::kind);
        self.view.phase = match (retry, kind) {
            (Some(retry), _) => retry_phase(retry),
            (_, Some(ErrorKind::CredentialsRejected | ErrorKind::AuthenticationRequired)) => {
                self.session = None;
                self.view.connected = false;
                SyncPhase::WaitingLogin
            }
            _ => SyncPhase::Idle,
        };
        let context = match kind {
            Some(ErrorKind::Tls) => "证书校验或 HTTPS 握手失败",
            Some(ErrorKind::AccessDenied) => "DSM 账号没有所需的 Note Station 权限",
            Some(ErrorKind::Network) => "暂时无法连接 NAS",
            _ if matches!(retry, Some(RetryHint::ServerBusy { .. })) => "NAS 暂时不可用，稍后重试",
            _ => "同步操作失败",
        };
        self.view.message = format!("{context} · {error}");
    }

    fn attachment_path(
        &self,
        resource: &Resource,
        check: AttachmentCheck,
    ) -> Result<PathBuf, AttachmentIssue> {
        local_attachment_path(&self.workspace, resource, check).map_err(|issue| match issue {
            AttachmentIssue::Missing
                if self.store.as_ref().is_some_and(|store| {
                    store.object_is_cached(&resource.digest, resource.size)
                }) =>
            {
                AttachmentIssue::MissingWithLocalCopy
            }
            _ => issue,
        })
    }

    fn inspect_attachment(&mut self, path: &Path) -> Result<PathBuf, Failure> {
        let resource = self
            .view
            .local_attachments()
            .find(|resource| resource.relative_path == path)
            .ok_or("附件不属于当前工作区的同步记录")?;
        let absolute = match self.attachment_path(resource, AttachmentCheck::Contents) {
            Ok(absolute) => absolute,
            Err(issue) => {
                Arc::make_mut(&mut self.view.attachment_issues).insert(path.to_owned(), issue);
                return Err(issue.message().into());
            }
        };
        if self.view.attachment_issues.contains_key(path) {
            Arc::make_mut(&mut self.view.attachment_issues).remove(path);
        }
        Ok(absolute)
    }

    fn restore_attachment(&mut self, path: &Path) -> Result<(), Failure> {
        let (store, source) = self.active_store()?;
        let restored = engine::restore_cached_attachment(store, &source, path);
        let local = self.inspect_attachment(path);
        restored?;
        local?;
        Ok(())
    }
}

fn pull_with_progress(
    job: &engine::PullJob<'_, impl Reader>,
    scope: &PullScope,
    lease: &WriterLease,
    emit: &impl Fn(WorkerUpdate),
) -> Result<engine::Report, engine::Error> {
    let mut last_progress = None::<Instant>;
    let mut showing_note = false;
    let mut published_attachment_notes = HashSet::new();
    let on_progress = |progress: Progress<'_>| {
        let now = Instant::now();
        let phase_changed = match progress {
            Progress::AttachmentPublished { note_id } => {
                published_attachment_notes.insert(note_id);
                return;
            }
            Progress::Note { stage: NoteStage::Attachment { received: 1.., .. }, .. } => false,
            Progress::Note { .. } => true,
            _ => showing_note,
        };
        if (phase_changed
            || last_progress.is_none_or(|last| now.duration_since(last) >= PROGRESS_INTERVAL))
            && let Some(phase) = SyncPhase::from_pull_progress(progress)
        {
            last_progress = Some(now);
            showing_note = matches!(progress, Progress::Note { .. });
            emit(WorkerUpdate::Progress(phase));
        }
    };
    let report = job.run_reviewed_locked(scope, lease, on_progress);
    if !published_attachment_notes.is_empty() {
        emit(WorkerUpdate::AttachmentsPublished(published_attachment_notes));
    }
    report
}

fn sync_summary(
    report: &engine::Report,
    write_status: Option<String>,
    review_message: Option<String>,
) -> String {
    let counts = PullItemCounts::from_items(&report.items);
    let pending = counts.requiring_attention();
    let mut summary = format!(
        "本轮更新 {} 篇 · 待处理 {pending} 篇 · {}",
        counts.applied,
        counts.skipped.summary()
    );
    if report.unavailable_mappings > 0 {
        summary.push_str(&format!(" · {} 个映射的笔记本当前不可访问", report.unavailable_mappings));
    }
    for message in write_status.into_iter().chain(review_message) {
        summary.push_str(" · ");
        summary.push_str(&message);
    }
    summary
}

fn write_dispatch_mode<'a>(
    scope: &PullScope,
    review: &Result<WriteReview, StoreError>,
    device: &'a WriteDevice,
) -> WriteDispatchMode<'a> {
    match (scope, review) {
        (PullScope::Full, Ok(WriteReview::Verified)) => {
            WriteDispatchMode::SubmitIfAuthorized(device)
        }
        _ => WriteDispatchMode::RecoverOnly,
    }
}

fn dispatch_pending_write(
    job: &WriteDispatchJob<'_>,
    scope: &PullScope,
    mode: WriteDispatchMode<'_>,
    lease: &WriterLease,
) -> Result<Option<String>, Failure> {
    use write_dispatch::WriteDispatchOutcome;

    let outcome = match job.run_locked(scope, mode, lease) {
        Ok(status) => status,
        Err(error)
            if nas_error(&error).is_some_and(|error| {
                error.retry_hint().is_some() || error.kind() == ErrorKind::AuthenticationRequired
            }) =>
        {
            return Err(error.into());
        }
        Err(error) => return Ok(Some(format!("暂未处理待发送项：{error}"))),
    };
    let status = match outcome {
        WriteDispatchOutcome::Idle => return Ok(None),
        WriteDispatchOutcome::AwaitingReadBack(_) => "提交结果仍待回读核对",
        WriteDispatchOutcome::Advanced(_) => "已回读确认一项写入",
        WriteDispatchOutcome::RemoteChanged(_) => "待发送笔记的远端版本已变化",
        WriteDispatchOutcome::LocalPending { operation_id, reason } => {
            return Ok(Some(format_local_pending_message(
                job.store,
                job.source,
                operation_id,
                reason,
            )));
        }
    };
    Ok(Some(status.to_owned()))
}

fn format_local_pending_message(
    store: &Store,
    source: &Source,
    operation_id: uuid::Uuid,
    reason: write_dispatch::LocalPendingReason,
) -> String {
    let title = Outbox::open(store)
        .and_then(|queue| queue.operations(source))
        .ok()
        .and_then(|operations| {
            operations
                .into_iter()
                .find(|operation| operation.id == operation_id)
                .map(|operation| operation.change.revision.title)
        })
        .filter(|title| !title.trim().is_empty());
    match title {
        Some(title) => format!("「{title}」{reason}"),
        None => reason.to_string(),
    }
}

fn workspace_writer_busy(error: &(dyn std::error::Error + 'static)) -> bool {
    matches!(error.downcast_ref::<StoreError>(), Some(StoreError::WriterBusy))
}

fn append_notice(message: &str, notice: Option<&str>) -> String {
    match notice {
        Some(notice) => format!("{message}。{notice}"),
        None => message.to_owned(),
    }
}

#[derive(Clone, Copy)]
enum AttachmentCheck {
    LocationAndSize,
    Contents,
}

fn local_attachment_path(
    workspace: &Workspace,
    resource: &Resource,
    check: AttachmentCheck,
) -> Result<PathBuf, AttachmentIssue> {
    let absolute =
        workspace.resolve_relative_path(&resource.relative_path).map_err(|error| match error {
            WorkspaceError::Io { source, .. } if source.kind() == io::ErrorKind::NotFound => {
                AttachmentIssue::Missing
            }
            _ => AttachmentIssue::Unavailable,
        })?;
    if absolute != workspace.root().join(&resource.relative_path) {
        return Err(AttachmentIssue::Unavailable);
    }
    let metadata = std::fs::symlink_metadata(&absolute).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            AttachmentIssue::Missing
        } else {
            AttachmentIssue::Unavailable
        }
    })?;
    if !metadata.is_file() {
        return Err(AttachmentIssue::Unavailable);
    }
    if metadata.len() != resource.size {
        return Err(AttachmentIssue::SizeMismatch);
    }
    if matches!(check, AttachmentCheck::Contents) {
        let revision =
            appkit_core::file_safety::capture_revision(&absolute).map_err(|error| match error {
                appkit_core::file_safety::FileSafetyError::Io { source, .. }
                    if source.kind() == io::ErrorKind::NotFound =>
                {
                    AttachmentIssue::Missing
                }
                _ => AttachmentIssue::Unavailable,
            })?;
        if revision.size != resource.size {
            return Err(AttachmentIssue::SizeMismatch);
        }
        if revision.content_hash.to_hex().as_str() != resource.digest {
            return Err(AttachmentIssue::ContentMismatch);
        }
    }
    Ok(absolute)
}

fn retry_phase(retry: RetryHint) -> SyncPhase {
    match retry {
        RetryHint::Network => SyncPhase::WaitingNetwork,
        RetryHint::ServerBusy { retry_after } => SyncPhase::WaitingServer { retry_after },
    }
}

fn nas_error<'a>(mut error: &'a (dyn std::error::Error + 'static)) -> Option<&'a SynologyError> {
    loop {
        if let Some(error) = error.downcast_ref::<SynologyError>() {
            return Some(error);
        }
        if let Some(error) = error.downcast_ref::<std::io::Error>()
            && let Some(inner) = error.get_ref()
        {
            return nas_error(inner);
        }
        error = error.source()?;
    }
}

fn open_file(path: &Path) -> Result<(), Failure> {
    let extension =
        path.extension().and_then(|value| value.to_str()).unwrap_or("").to_ascii_lowercase();
    if !matches!(
        extension.as_str(),
        "pdf"
            | "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "bmp"
            | "tif"
            | "tiff"
            | "heic"
            | "txt"
            | "md"
            | "csv"
            | "docx"
            | "xlsx"
            | "pptx"
            | "odt"
            | "ods"
            | "mp3"
            | "m4a"
            | "wav"
            | "mp4"
            | "mov"
            | "zip"
    ) {
        return Err("此附件已保存在工作区，文件类型不支持直接打开".into());
    }
    let launcher = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(target_os = "windows") {
        "explorer.exe"
    } else {
        "xdg-open"
    };
    let status = std::process::Command::new(launcher).arg(path).status()?;
    if status.success() { Ok(()) } else { Err("系统无法打开此附件".into()) }
}

fn move_mappings<'a>(
    catalog: &Catalog,
    baseline: &engine::Baseline,
    mappings: &'a [Mapping],
) -> Result<Option<(&'a Mapping, &'a Mapping)>, notora_core::CatalogError> {
    let Some(note) = catalog.active_note(baseline.note_id)? else { return Ok(None) };
    if note.kind != DocumentKind::Markdown {
        return Ok(None);
    }
    let origin = mappings.iter().find(|mapping| {
        mapping.notebook_id == baseline.notebook_id
            && mapping.contains_note_path(&baseline.relative_path)
    });
    let destination = mappings.iter().find(|mapping| {
        mapping.notebook_id != baseline.notebook_id
            && mapping.contains_note_path(&note.relative_path)
    });
    Ok(origin.zip(destination))
}

fn move_policy(
    store: &Store,
    source: &Source,
    mappings: [&Mapping; 2],
    verified: &[String],
    notebooks: &[Notebook],
) -> Result<LifecyclePolicy, Failure> {
    let mut policy = LifecyclePolicy {
        capabilities: LifecycleCapabilities {
            move_note: MoveCapability::Conditional,
            ..LifecycleCapabilities::default()
        },
        ..LifecyclePolicy::default()
    };
    for mapping in mappings {
        let id = &mapping.notebook_id;
        if !verified.contains(id) || !store.writeback_enabled(source, mapping)? {
            return Err("来源或目标笔记本未开启经过验证的移动。".into());
        }
        if !notebooks.iter().any(|book| {
            book.object_id == *id
                && book.kind == NotebookKind::Standard
                && book.access == NotebookAccess::ReadWrite
        }) {
            return Err("来源或目标笔记本已无编辑权限。".into());
        }
        policy.mappings.insert(
            id.clone(),
            MappingPolicy {
                access: NotebookAccess::ReadWrite,
                writeback: WritebackPolicy::Enabled,
                recycle: RecyclePolicy::LocalOnly,
            },
        );
    }
    Ok(policy)
}

fn read_move_review(
    request: LifecycleRequest<'_>,
    workspace: &Workspace,
    epoch: uuid::Uuid,
) -> Result<MoveReview, Failure> {
    let previous_path = request.baseline.relative_path.clone();
    let Decision::Move(intent) = writeback_lifecycle::plan(request)? else {
        return Err("此笔记当前无法移动，请重新核对本地位置及远端版本。".into());
    };
    if intent.approval_epoch != Some(epoch) {
        return Err("同步写入资格已变化，请重新核对移动。".into());
    }
    let path = workspace.resolve_relative_path(&intent.local_path)?;
    if path != workspace.root().join(&intent.local_path) {
        return Err("已保存笔记的路径已变化。".into());
    }
    let rev = appkit_core::file_safety::capture_revision(&path)?;
    Ok(MoveReview { intent, previous_path, markdown_digest: rev.content_hash.to_hex().to_string() })
}

fn completed_read_only_review(scope: &PullScope, report: &engine::Report) -> bool {
    scope.is_full()
        && !report.paused
        && report.unavailable_mappings == 0
        && !report.items.iter().any(|item| matches!(item.state, ItemState::Failed(_)))
}

fn finish_write_review(
    device: &WriteDevice,
    store: &Store,
    source: &Source,
    review: Result<WriteReview, StoreError>,
    completed: bool,
    lease: &WriterLease,
) -> (bool, Option<String>) {
    let outcome = match review {
        Ok(WriteReview::Verified) => return (false, None),
        Ok(WriteReview::Required(_)) if !completed => return (true, None),
        Ok(WriteReview::Required(state)) => {
            device.complete_review_locked(store, source, state, lease)
        }
        Err(error) => Err(error),
    };
    match outcome {
        Ok(true) => (false, Some("只读核对已完成".to_owned())),
        Ok(false) => (true, Some("同步记录已变化，需要重新完整核对".to_owned())),
        Err(error) => (true, Some(format!("本机写入检查点不可用：{error}"))),
    }
}

fn read_outbox(
    store: &Store,
    source: &Source,
    baselines: &[engine::Baseline],
    mappings: &[Mapping],
    capabilities: Option<&VerifiedWriteCapabilities>,
) -> OutboxView {
    let state = store.writeback_state(source);
    let other_source_bindings = store.notes_bound_to_other_sources(source);
    match (
        Outbox::open(store).and_then(|queue| queue.operations(source)),
        state,
        other_source_bindings,
    ) {
        (Ok(operations), Ok(state), Ok(other_source_bindings)) => {
            OutboxView::Ready(Arc::new(queued_notes_with_store(
                Some((store, source)),
                &operations,
                baselines,
                mappings,
                &other_source_bindings,
                state.map(|state| state.approval_epoch),
                capabilities,
            )))
        }
        _ => OutboxView::Unavailable,
    }
}

fn mapping_needs_readback(
    store: &Store,
    source: &Source,
    mappings: &[Mapping],
    notebook_id: &str,
) -> Result<bool, Failure> {
    let Some(mapping) = mappings.iter().find(|mapping| mapping.notebook_id == notebook_id) else {
        return Ok(false);
    };
    let baselines = store.baselines(source)?;
    let OutboxView::Ready(rows) = read_outbox(store, source, &baselines, mappings, None) else {
        return Err("暂时无法检查待发送队列，请稍后再更改同步笔记本。".into());
    };
    Ok(rows.iter().any(|row| readback_uses_mapping(row, mapping)))
}

fn readback_uses_mapping(row: &QueuedNote, mapping: &Mapping) -> bool {
    let is_destination = row.notebook_id == mapping.notebook_id;
    let is_origin = row.move_origin_notebook_id.as_deref() == Some(mapping.notebook_id.as_str());
    if row.state.readback_object_id().is_some() {
        return is_destination || is_origin;
    }
    match &row.state {
        QueuedNoteState::AwaitingMoveReadback(MoveReadback::NeedsOriginalMappings(approval))
        | QueuedNoteState::AwaitingMoveBinding(Some(MoveReadback::NeedsOriginalMappings(
            approval,
        ))) => {
            (is_destination && approval.destination_directory == mapping.directory)
                || (is_origin && approval.origin_directory == mapping.directory)
        }
        _ => false,
    }
}

#[cfg(test)]
fn queued_notes(
    operations: &[Operation],
    baselines: &[engine::Baseline],
    mappings: &[Mapping],
    other_source_bindings: &HashSet<NoteId>,
    approval_epoch: Option<uuid::Uuid>,
    capabilities: Option<&VerifiedWriteCapabilities>,
) -> Vec<QueuedNote> {
    queued_notes_with_store(
        None,
        operations,
        baselines,
        mappings,
        other_source_bindings,
        approval_epoch,
        capabilities,
    )
}

fn queued_notes_with_store(
    projection_context: Option<(&Store, &Source)>,
    operations: &[Operation],
    baselines: &[engine::Baseline],
    mappings: &[Mapping],
    other_source_bindings: &HashSet<NoteId>,
    approval_epoch: Option<uuid::Uuid>,
    capabilities: Option<&VerifiedWriteCapabilities>,
) -> Vec<QueuedNote> {
    let mut rows = Vec::new();
    let mut later_move_origins = HashSet::new();
    for operation in operations.iter().rev() {
        if let (ChangeKind::Move, Phase::Confirmed { remote, .. }, Some(origin)) =
            (operation.change.kind, &operation.phase, &operation.change.base)
        {
            // A later confirmed move from this destination proves its binding had advanced.
            let completed = later_move_origins.contains(&(
                operation.note_id,
                remote.object_id.as_str(),
                remote.notebook_id.as_str(),
            ));
            later_move_origins.insert((
                operation.note_id,
                origin.object_id.as_str(),
                origin.notebook_id.as_str(),
            ));
            if completed {
                continue;
            }
        }
        let Some(mut row) = queued_note(operation, baselines, mappings, approval_epoch) else {
            continue;
        };
        if operation.change.kind == ChangeKind::Create
            && matches!(operation.phase, Phase::Queued | Phase::Preparing)
            && other_source_bindings.contains(&operation.note_id)
        {
            row.state = QueuedNoteState::Blocked(
                write_dispatch::LocalPendingReason::DifferentSourceBinding,
            );
        } else if row.state == QueuedNoteState::Waiting {
            let reason = match operation.change.kind {
                ChangeKind::Create
                    if !mappings
                        .iter()
                        .any(|mapping| operation.matches_create_mapping(mapping)) =>
                {
                    Some(write_dispatch::LocalPendingReason::CreateMappingChanged)
                }
                ChangeKind::Edit | ChangeKind::Rename
                    if write_dispatch::mapped_edit_baseline(operation, baselines, mappings)
                        .is_none() =>
                {
                    Some(write_dispatch::LocalPendingReason::EditMappingUnavailable)
                }
                ChangeKind::Move
                    if operation
                        .move_approval
                        .as_ref()
                        .is_none_or(|approval| !approval.matches_mappings(mappings)) =>
                {
                    Some(write_dispatch::LocalPendingReason::MoveMappingChanged)
                }
                _ => capabilities.and_then(|policy| policy.blocking_reason(operation)).or_else(
                    || {
                        let (store, source) = projection_context?;
                        write_dispatch::projection_blocking_reason(
                            store, source, baselines, mappings, operation,
                        )
                    },
                ),
            };
            if let Some(reason) = reason {
                row.state = QueuedNoteState::Blocked(reason);
            }
        }
        rows.push(row);
    }
    rows.reverse();
    rows
}

fn queued_note(
    operation: &Operation,
    baselines: &[engine::Baseline],
    mappings: &[Mapping],
    approval_epoch: Option<uuid::Uuid>,
) -> Option<QueuedNote> {
    let create_readback = |object_id: &str| {
        if mappings.iter().any(|mapping| operation.matches_create_mapping(mapping)) {
            CreateReadback::Ready(object_id.to_owned())
        } else {
            CreateReadback::NeedsOriginalMapping(object_id.to_owned())
        }
    };
    let state = match &operation.phase {
        Phase::Queued | Phase::Preparing
            if approval_epoch.is_some_and(|epoch| !operation.can_submit_in_epoch(epoch)) =>
        {
            QueuedNoteState::NeedsRecoveryApproval
        }
        Phase::Queued | Phase::Preparing => QueuedNoteState::Waiting,
        Phase::BaseChanged => QueuedNoteState::RemoteChanged,
        Phase::Confirmed { remote, .. }
            if operation.change.kind == ChangeKind::Create
                && !baselines.iter().any(|baseline| {
                    baseline.note_id == operation.note_id && baseline.object_id == remote.object_id
                }) =>
        {
            QueuedNoteState::AwaitingCreateBinding(create_readback(&remote.object_id))
        }
        Phase::Confirmed { remote, .. }
            if operation.change.kind == ChangeKind::Move
                && !baselines.iter().any(|baseline| {
                    baseline.note_id == operation.note_id
                        && baseline.object_id == remote.object_id
                        && baseline.notebook_id == remote.notebook_id
                }) =>
        {
            QueuedNoteState::AwaitingMoveBinding(queued_move_readback(
                operation, baselines, mappings,
            ))
        }
        Phase::Confirmed { .. } => {
            let object_id = write_dispatch::bound_edit_readback_object(operation, baselines)?;
            let mapped =
                mappings.iter().any(|mapping| mapping.notebook_id == operation.change.notebook_id);
            QueuedNoteState::AwaitingEditBinding(mapped.then(|| object_id.to_owned()))
        }
        Phase::NeedsReconciliation { reason: ReconciliationReason::UnverifiedCreate, .. } => {
            QueuedNoteState::UnverifiedCreate
        }
        _ => {
            if let Some(movement) = queued_move_readback(operation, baselines, mappings) {
                QueuedNoteState::AwaitingMoveReadback(movement)
            } else if let Some(object_id) =
                write_dispatch::bound_write_readback_object(operation, baselines, mappings)
            {
                QueuedNoteState::AwaitingEditReadback(object_id.to_owned())
            } else if let Some(receipt) = operation.create_receipt() {
                QueuedNoteState::AwaitingCreateReadback(create_readback(&receipt.object_id))
            } else {
                QueuedNoteState::NeedsReview
            }
        }
    };
    Some(QueuedNote {
        operation_id: operation.id,
        note_id: operation.note_id,
        notebook_id: operation.change.notebook_id.clone(),
        move_origin_notebook_id: operation
            .move_approval
            .as_ref()
            .map(|approval| approval.origin.notebook_id.clone()),
        title: operation.change.revision.title.clone(),
        state,
    })
}

fn queued_move_readback(
    operation: &Operation,
    baselines: &[engine::Baseline],
    mappings: &[Mapping],
) -> Option<MoveReadback> {
    let approval = operation.move_approval.as_ref()?;
    let object_id = write_dispatch::bound_move_readback_object(operation, baselines)?.to_owned();
    if approval.matches_mappings(mappings) {
        return Some(MoveReadback::Ready(object_id));
    }
    Some(MoveReadback::NeedsOriginalMappings(MoveReadbackMappings {
        object_id,
        origin_directory: approval.origin.directory.clone(),
        destination_directory: approval.destination.directory.clone(),
    }))
}

#[cfg(test)]
mod tests {
    use notora_core::scan::scan_workspace;
    use notora_sync::synology::{Notebook, NotebookAccess};
    use serde_json::json;

    use super::*;
    use crate::synology_replay::{MockDsm, Request, Response};

    const SAVED_NOTEBOOK: &str = "meetings";
    const RETRIED_NOTE: &str = "note-with-expired-session";
    const FIXTURE_OTP: &str = "135790";

    #[test]
    fn only_full_sync_with_verified_device_can_attempt_submission() {
        let directory = tempfile::tempdir().expect("为设备创建临时目录");
        let device = WriteDevice::new(directory.path().to_owned());
        let verified = Ok(WriteReview::Verified);
        let scoped = PullScope::Notes(HashSet::from([RETRIED_NOTE.to_owned()]));
        assert!(matches!(
            write_dispatch_mode(&scoped, &verified, &device),
            WriteDispatchMode::RecoverOnly
        ));
        assert!(matches!(
            write_dispatch_mode(&PullScope::Full, &Err(StoreError::WriterBusy), &device),
            WriteDispatchMode::RecoverOnly
        ));
        assert!(matches!(write_dispatch_mode(&PullScope::Full, &verified, &device),
            WriteDispatchMode::SubmitIfAuthorized(selected) if std::ptr::eq(selected, &device)));
    }

    #[test]
    fn sync_summary_preserves_unavailable_mappings_write_status_and_review_message() {
        let report = engine::Report { unavailable_mappings: 2, ..Default::default() };
        let summary = sync_summary(&report, Some("等待回读".into()), Some("请核对".into()));
        assert!(summary.starts_with("本轮更新 0 篇 · 待处理 0 篇"));
        assert!(summary.ends_with(" · 2 个映射的笔记本当前不可访问 · 等待回读 · 请核对"));
    }

    #[test]
    fn local_attachment_checks_keep_offline_state_and_report_changed_or_missing_files() {
        let original = b"original!";
        let replacement: &[u8; 9] = b"replaced!";
        let directory = tempfile::tempdir().expect("创建测试工作区");
        let workspace = Workspace::open_or_initialize(directory.path()).expect("打开测试工作区");
        let relative_path = PathBuf::from("原件.fixture");
        let absolute_path = workspace.root().join(&relative_path);
        std::fs::write(&absolute_path, original).expect("保存原件夹具");
        let recorded_digest = appkit_core::file_safety::capture_revision(&absolute_path)
            .expect("读取原件摘要")
            .content_hash
            .to_hex()
            .to_string();
        std::fs::write(&absolute_path, b"cut").expect("写入截断后的原件");
        let mut worker = Worker {
            workspace,
            control: Arc::default(),
            write_device: WriteDevice::new(directory.path().join("profile")),
            write_observer: WriteObserver::Silent,
            session: None,
            credentials: None,
            credential_vault: CredentialVault::new(directory.path().join("profile")),
            diagnostic_client: None,
            store: None,
            configured: None,
            preview_mappings: None,
            interrupted_pull: None,
            replay_client: None,
            view: SyncView {
                phase: SyncPhase::WaitingNetwork,
                baselines: Arc::new(vec![engine::Baseline {
                    object_id: "minutes".into(),
                    notebook_id: "work".into(),
                    version: "1".into(),
                    note_id: NoteId::generate(),
                    relative_path: "周会.md".into(),
                    title: "周会".into(),
                    html: recorded_digest.clone(),
                    markdown: recorded_digest.clone(),
                    local_markdown: None,
                    local_title: None,
                    metadata: recorded_digest.clone(),
                    projection: recorded_digest.clone(),
                    converter_version: 1,
                    format_limitations: 0,
                    resources: vec![Resource {
                        name: "原件.fixture".into(),
                        relative_path: relative_path.clone(),
                        digest: recorded_digest,
                        size: original.len() as u64,
                    }],
                    local_attachment_aliases: Vec::new(),
                }]),
                ..SyncView::default()
            },
        };

        let mut pending = PendingCommands::default();
        let mut run_action = |worker: &mut Worker, action| {
            worker.process_command(Some(WorkerCommand::Action(action)), &mut pending, &|_| {});
        };
        run_action(&mut worker, SyncAction::OpenAttachment(relative_path.clone()));
        assert!(
            worker.view.message.contains("本地附件大小与原件不符"),
            "实际提示：{}",
            worker.view.message
        );
        assert_eq!(worker.view.phase, SyncPhase::WaitingNetwork);
        assert_eq!(worker.view.attachment_issues[&relative_path], AttachmentIssue::SizeMismatch);

        std::fs::write(&absolute_path, replacement).expect("换成相同大小的不同文件");
        run_action(&mut worker, SyncAction::CheckLocalAttachments);
        assert_eq!(
            worker.view.attachment_issues.get(&relative_path).map(|issue| issue.message()),
            Some("本地附件内容与原件不符")
        );
        worker.check_local_attachments(AttachmentCheck::LocationAndSize);
        assert_eq!(worker.view.attachment_issues[&relative_path], AttachmentIssue::ContentMismatch);
        run_action(&mut worker, SyncAction::OpenAttachment(relative_path.clone()));
        assert!(worker.view.message.contains("本地附件内容与原件不符"));
        assert_eq!(std::fs::read(&absolute_path).expect("保留本地替换文件"), replacement);

        std::fs::write(&absolute_path, original).expect("恢复原件的完整大小");
        run_action(&mut worker, SyncAction::CheckLocalAttachments);
        assert!(worker.view.attachment_issues.is_empty());

        std::fs::remove_file(&absolute_path).expect("模拟本地原件丢失");
        run_action(&mut worker, SyncAction::CheckLocalAttachments);
        assert_eq!(worker.view.attachment_issues[&relative_path], AttachmentIssue::Missing);
        assert_eq!(worker.view.phase, SyncPhase::WaitingNetwork);

        #[cfg(unix)]
        {
            let replacement = directory.path().join("same-size.fixture");
            std::fs::write(&replacement, original).expect("创建同样大小的替代文件");
            std::os::unix::fs::symlink(&replacement, absolute_path).expect("模拟附件被换成链接");
            run_action(&mut worker, SyncAction::CheckLocalAttachments);
            assert_eq!(worker.view.attachment_issues[&relative_path], AttachmentIssue::Unavailable);
        }
    }

    #[test]
    fn an_unsent_create_in_a_changed_directory_is_blocked_until_reapproved() {
        use notora_sync::outbox::{Change, SavedRevision};
        use notora_sync::write_dispatch::LocalPendingReason;

        let directory = tempfile::tempdir().expect("创建测试工作区");
        let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
        let store = Store::open(&workspace).expect("打开同步库");
        let source = store.select_source("https://nas.example", "fixture").expect("保存来源");
        let approved = Mapping { notebook_id: "meetings".into(), directory: "会议".into() };
        store.save_mapping(&source, &approved).expect("保存初次审批的映射");
        let change = Change {
            kind: ChangeKind::Create,
            notebook_id: approved.notebook_id.clone(),
            base: None,
            revision: SavedRevision {
                title: "旧审批范围的草稿".into(),
                markdown_digest: store.put_object(b"Approved local note\n").expect("存档正文"),
                attachments: Vec::new(),
            },
        };
        let queue = Outbox::open(&store).expect("读取队列");
        let note_id = NoteId::generate();
        let original = queue
            .enqueue_for_mapping(&source, note_id, change.clone(), &approved)
            .expect("按原目录审批");
        let snapshot = |mapping: &Mapping| match read_outbox(
            &store,
            &source,
            &[],
            std::slice::from_ref(mapping),
            None,
        ) {
            OutboxView::Ready(rows) => rows[0].clone(),
            OutboxView::Unavailable => panic!("队列应可读取"),
        };
        assert_eq!(snapshot(&approved).state, QueuedNoteState::Waiting);

        let revised = Mapping { directory: "会议/子目录".into(), ..approved };
        store.save_mapping(&source, &revised).expect("将映射调整为原来的子目录");
        let blocked = snapshot(&revised);
        assert_eq!(blocked.operation_id, original.id);
        assert_eq!(
            blocked.state,
            QueuedNoteState::Blocked(LocalPendingReason::CreateMappingChanged)
        );
        assert_eq!(
            queue.operations(&source).expect("读取仍保留的原记录").as_slice(),
            std::slice::from_ref(&original)
        );

        let approved_again = queue
            .enqueue_for_mapping(&source, note_id, change, &revised)
            .expect("按现有目录重新逐项审批");
        assert_eq!(approved_again.id, original.id);
        assert_eq!(snapshot(&revised).state, QueuedNoteState::Waiting);
    }

    #[test]
    fn read_outbox_reports_subdivided_writeback_reason_per_queued_note() {
        use notora_sync::conversion::writeback::WritebackError;
        use notora_sync::outbox::{Change, SavedRevision};
        use notora_sync::write_dispatch::LocalPendingReason;

        let directory = tempfile::tempdir().expect("创建测试工作区");
        let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
        let store = Store::open(&workspace).expect("打开同步库");
        let source = store.select_source("https://nas.example", "fixture").expect("保存来源");
        let mapping = Mapping { notebook_id: "tips".into(), directory: PathBuf::new() };
        store.save_mapping(&source, &mapping).expect("保存根目录映射");
        let queue = Outbox::open(&store).expect("打开队列");

        let enqueue_plain = |title: &str, body: &[u8]| {
            let change = Change {
                kind: ChangeKind::Create,
                notebook_id: mapping.notebook_id.clone(),
                base: None,
                revision: SavedRevision {
                    title: title.into(),
                    markdown_digest: store.put_object(body).expect("保存正文"),
                    attachments: Vec::new(),
                },
            };
            queue
                .enqueue_for_mapping(&source, NoteId::generate(), change, &mapping)
                .expect("入队新建笔记")
        };

        let task_note = enqueue_plain("待办清单", "- [ ] 检查配置\n".as_bytes());
        let plain_note = enqueue_plain("普通笔记", "PATH=$HOME/bin:$PATH\n".as_bytes());

        let OutboxView::Ready(rows) =
            read_outbox(&store, &source, &[], std::slice::from_ref(&mapping), None)
        else {
            panic!("队列应可读取");
        };
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows.iter().find(|row| row.operation_id == task_note.id).map(|row| &row.state),
            Some(&QueuedNoteState::Blocked(LocalPendingReason::Writeback(
                WritebackError::TaskList
            )))
        );
        assert_eq!(
            rows.iter().find(|row| row.operation_id == plain_note.id).map(|row| &row.state),
            Some(&QueuedNoteState::Waiting)
        );
        assert_eq!(
            format_local_pending_message(
                &store,
                &source,
                task_note.id,
                LocalPendingReason::Writeback(WritebackError::TaskList),
            ),
            "「待办清单」暂不支持写回任务列表（- [ ] / - [x]）"
        );
    }

    #[test]
    fn automatic_dispatch_requires_write_access_to_both_notebooks_for_a_move() {
        use notora_sync::outbox::{Change, MoveApproval, SavedRevision};

        let directory = tempfile::tempdir().expect("创建测试工作区");
        let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
        let store = Store::open(&workspace).expect("打开同步库");
        let source = store.select_source("https://nas.example", "fixture").expect("保存来源");
        let origin = Mapping { notebook_id: "origin".into(), directory: "来源".into() };
        let destination = Mapping { notebook_id: "target".into(), directory: "目标".into() };
        let change = Change {
            kind: ChangeKind::Move,
            notebook_id: destination.notebook_id.clone(),
            base: Some(RemoteRevision {
                object_id: "move-note".into(),
                notebook_id: origin.notebook_id.clone(),
                version: "1".into(),
            }),
            revision: SavedRevision {
                title: "待移动的笔记".into(),
                markdown_digest: store.put_object(b"Reviewed note\n").expect("保存正文"),
                attachments: Vec::new(),
            },
        };
        let mut operation = Outbox::open(&store)
            .expect("打开队列")
            .enqueue(&source, NoteId::generate(), change)
            .expect("准备移动队列记录");
        operation.move_approval = Some(MoveApproval {
            origin: origin.clone(),
            destination: destination.clone(),
            local_path: destination.directory.join("待移动的笔记.md"),
        });
        let operations = std::slice::from_ref(&operation);
        let mappings = [origin.clone(), destination.clone()];
        let rows = queued_notes(operations, &[], &mappings, &HashSet::new(), None, None);
        let setting = |mapping| MappingWriteSetting {
            source_id: source.id,
            mapping,
            preference: WritebackPreference::Enabled,
            can_enable: true,
            can_create: true,
            can_create_with_attachments: false,
        };
        let destination = setting(destination);
        let origin = setting(origin);
        let mut view =
            SyncView { outbox: OutboxView::Ready(Arc::new(rows)), ..SyncView::default() };
        for (origin, expected) in [
            (origin.clone(), vec![operation.id]),
            (
                MappingWriteSetting { preference: WritebackPreference::Paused, ..origin.clone() },
                Vec::new(),
            ),
            (MappingWriteSetting { can_enable: false, ..origin.clone() }, Vec::new()),
            (origin, vec![operation.id]),
        ] {
            view.mapping_writeback = Arc::new(vec![destination.clone(), origin]);
            assert_eq!(view.ready_to_send(), Some((source.id, expected)));
        }
    }

    #[test]
    fn confirmed_move_stays_in_the_queue_until_the_same_note_is_bound_at_the_destination() {
        use notora_sync::outbox::{
            Change, ExpectedReadBack, MoveApproval, Reconciliation, RemoteDisposition,
            SavedRevision, SubmissionExpectation,
        };

        let directory = tempfile::tempdir().expect("创建测试工作区");
        let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
        let store = Store::open(&workspace).expect("打开同步库");
        let source = store.select_source("https://nas.example", "fixture").expect("保存来源");
        let note_id = NoteId::generate();
        let origin = RemoteRevision {
            object_id: "moved-note".into(),
            notebook_id: "origin".into(),
            version: "1".into(),
        };
        let confirmed =
            RemoteRevision { notebook_id: "target".into(), version: "2".into(), ..origin.clone() };
        let origin_mapping =
            Mapping { notebook_id: origin.notebook_id.clone(), directory: "来源".into() };
        let destination =
            Mapping { notebook_id: confirmed.notebook_id.clone(), directory: "目标".into() };
        let digest = "a".repeat(64);
        let change = Change {
            kind: ChangeKind::Move,
            notebook_id: confirmed.notebook_id.clone(),
            base: Some(origin.clone()),
            revision: SavedRevision {
                title: "移动笔记".into(),
                markdown_digest: digest.clone(),
                attachments: Vec::new(),
            },
        };
        let mut operation = Outbox::open(&store)
            .expect("打开队列")
            .enqueue(&source, note_id, change)
            .expect("准备移动夹具");
        operation.move_approval = Some(MoveApproval {
            origin: origin_mapping.clone(),
            destination: destination.clone(),
            local_path: "目标/移动笔记.md".into(),
        });
        let expected = ExpectedReadBack {
            notebook_id: confirmed.notebook_id.clone(),
            title: operation.change.revision.title.clone(),
            body_digest: digest.clone(),
            attachments: Vec::new(),
            disposition: RemoteDisposition::Active,
        };
        operation.phase = Phase::Confirmed { remote: confirmed.clone(), content: expected.clone() };
        let original = engine::Baseline {
            object_id: origin.object_id,
            notebook_id: origin.notebook_id,
            version: origin.version,
            note_id,
            relative_path: "来源/移动笔记.md".into(),
            title: operation.change.revision.title.clone(),
            html: digest.clone(),
            markdown: digest.clone(),
            local_markdown: None,
            local_title: None,
            metadata: digest.clone(),
            projection: digest,
            converter_version: 1,
            format_limitations: 0,
            resources: Vec::new(),
            local_attachment_aliases: Vec::new(),
        };
        let mappings = [origin_mapping.clone(), destination.clone()];
        let original_binding = std::slice::from_ref(&original);
        let row = queued_note(&operation, original_binding, &mappings, None)
            .expect("已经远端确认但还未更新本地归属的移动应显示");
        assert_eq!(row.note_id, note_id);
        assert_eq!(row.notebook_id, confirmed.notebook_id);
        assert_eq!(row.state.readback_object_id(), Some(confirmed.object_id.as_str()));
        assert_eq!(
            row.state,
            QueuedNoteState::AwaitingMoveBinding(Some(MoveReadback::Ready(
                confirmed.object_id.clone()
            )))
        );
        let row =
            queued_note(&operation, original_binding, std::slice::from_ref(&destination), None)
                .expect("缺少原映射时保留待绑定记录");
        assert_eq!(row.state.readback_object_id(), None);
        assert_eq!(
            row.state,
            QueuedNoteState::AwaitingMoveBinding(Some(MoveReadback::NeedsOriginalMappings(
                MoveReadbackMappings {
                    object_id: confirmed.object_id.clone(),
                    origin_directory: origin_mapping.directory.clone(),
                    destination_directory: destination.directory.clone(),
                }
            ),))
        );

        let mut awaiting_receipt = operation.clone();
        awaiting_receipt.phase = Phase::NeedsReconciliation {
            pending: Reconciliation::Submission {
                expected: SubmissionExpectation::Exact(expected),
                response: None,
            },
            reason: ReconciliationReason::Interrupted,
        };
        let row = queued_note(&awaiting_receipt, original_binding, &mappings, None)
            .expect("回执丢失时保留所选移动的核对入口");
        assert_eq!(row.state.readback_object_id(), Some(confirmed.object_id.as_str()));
        assert_eq!(
            row.state,
            QueuedNoteState::AwaitingMoveReadback(MoveReadback::Ready(confirmed.object_id))
        );
        let applied = engine::Baseline {
            notebook_id: confirmed.notebook_id,
            version: "9".into(),
            relative_path: "目标/移动笔记.md".into(),
            ..original
        };
        let other_note = engine::Baseline { note_id: NoteId::generate(), ..applied.clone() };
        let other_object = engine::Baseline { object_id: "unrelated".into(), ..applied.clone() };
        assert!(queued_note(&operation, &[other_note, other_object], &mappings, None).is_some());
        assert!(queued_note(&operation, std::slice::from_ref(&applied), &mappings, None).is_none());

        let moved_again = RemoteRevision {
            notebook_id: "next-target".into(),
            object_id: applied.object_id.clone(),
            version: "10".into(),
        };
        let mut next = operation.clone();
        let next_destination = Mapping {
            notebook_id: moved_again.notebook_id.clone(),
            directory: "下一目标".into(),
        };
        next.move_approval = Some(MoveApproval {
            origin: destination.clone(),
            destination: next_destination.clone(),
            local_path: "下一目标/移动笔记.md".into(),
        });
        next.change.notebook_id = moved_again.notebook_id.clone();
        next.change.base = Some(RemoteRevision {
            notebook_id: applied.notebook_id.clone(),
            object_id: applied.object_id.clone(),
            version: applied.version.clone(),
        });
        let Phase::Confirmed { remote, content } = &mut next.phase else {
            panic!("夹具保留已确认的移动");
        };
        *remote = moved_again.clone();
        content.notebook_id.clone_from(&moved_again.notebook_id);
        let history = [operation, next];
        let mappings = [origin_mapping, destination, next_destination];
        let waiting = queued_notes(
            &history,
            std::slice::from_ref(&applied),
            &mappings,
            &HashSet::new(),
            None,
            None,
        );
        assert_eq!(waiting.len(), 1);
        assert_eq!(waiting[0].notebook_id, moved_again.notebook_id);
        let latest_binding = engine::Baseline {
            notebook_id: moved_again.notebook_id,
            version: moved_again.version,
            ..applied
        };
        assert!(
            queued_notes(&history, &[latest_binding], &mappings, &HashSet::new(), None, None)
                .is_empty()
        );
    }

    #[test]
    fn mapping_writeback_requires_a_verified_session_but_can_be_paused_offline() {
        use notora_sync::write_settings::WritebackPreference;

        let directory = tempfile::tempdir().expect("临时工作区可用");
        let workspace = Workspace::open_or_initialize(directory.path()).expect("工作区可用");
        let store = Store::open(&workspace).expect("同步存储可用");
        let source = store.select_source("https://nas.example", "writer").expect("保存连接");
        let mapping = Mapping { notebook_id: "会议".into(), directory: "Sync".into() };
        store.save_mapping(&source, &mapping).expect("保存映射");
        let mut worker = Worker {
            workspace,
            control: Arc::default(),
            write_device: WriteDevice::new(directory.path().join("unused-device-profile")),
            write_observer: WriteObserver::Silent,
            session: None,
            credentials: None,
            credential_vault: CredentialVault::new(directory.path().join("unused-device-profile")),
            diagnostic_client: None,
            configured: store.active_source_activation().expect("读取活动连接"),
            store: Some(store),
            preview_mappings: None,
            interrupted_pull: None,
            replay_client: None,
            view: SyncView {
                connected: true,
                notebooks: Arc::new(vec![Notebook {
                    object_id: mapping.notebook_id.clone(),
                    title: "会议".to_owned(),
                    kind: NotebookKind::Standard,
                    access: NotebookAccess::ReadWrite,
                }]),
                ..SyncView::default()
            },
        };
        let action = |source_id, enabled| SyncAction::SetWritebackEnabled {
            source_id,
            mapping: mapping.clone(),
            enabled,
        };
        let emit = |_| panic!("更改偏好本身不发送 NAS 请求");
        assert!(worker.execute(action(source.id, true), &emit).is_err());
        assert!(worker.execute(action(uuid::Uuid::new_v4(), false), &emit).is_err());
        worker
            .store
            .as_ref()
            .expect("存储仍打开")
            .set_writeback_enabled(&source, &mapping, true)
            .expect("夹具预存已启用的写入偏好");
        worker.view.connected = false;
        worker.execute(action(source.id, false), &emit).expect("离线也可暂停");
        let [setting] = worker.view.mapping_writeback.as_slice() else {
            panic!("应显示当前映射偏好")
        };
        assert_eq!(setting.preference, WritebackPreference::Paused);
        assert!(!setting.can_enable);
    }

    #[test]
    fn observed_save_is_durable_offline_and_scoped_to_its_original_mapping() {
        use notora_sync::writeback_review::SavedObservation;

        let directory = tempfile::tempdir().expect("临时工作区可用");
        let workspace = Workspace::open_or_initialize(directory.path()).expect("工作区可用");
        let store = Store::open(&workspace).expect("同步存储可用");
        let source = store.select_source("https://nas.example", "writer").expect("保存连接");
        let mapping = Mapping { notebook_id: "meetings".into(), directory: "会议".into() };
        store.save_mapping(&source, &mapping).expect("保存映射");
        store.set_writeback_enabled(&source, &mapping, true).expect("预存启用偏好");
        let relative_path = mapping.directory.join("一.md");
        std::fs::create_dir(workspace.root().join(&mapping.directory)).expect("创建映射目录");
        std::fs::write(workspace.root().join(&relative_path), "已保存").expect("保存笔记");
        let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
            .expect("打开目录索引");
        scan_workspace(&workspace, &catalog).expect("索引本地保存");
        let mut worker = Worker {
            workspace: workspace.clone(),
            control: Arc::default(),
            write_device: WriteDevice::new(directory.path().join("unused-device-profile")),
            write_observer: WriteObserver::Silent,
            session: None,
            credentials: None,
            credential_vault: CredentialVault::new(directory.path().join("unused-device-profile")),
            diagnostic_client: None,
            configured: store.active_source_activation().expect("读取活动连接"),
            store: Some(store),
            preview_mappings: None,
            interrupted_pull: None,
            replay_client: None,
            view: SyncView { phase: SyncPhase::WaitingLogin, ..SyncView::default() },
        };
        let mut observed = ObservedSaves {
            source_id: uuid::Uuid::new_v4(),
            generation: worker.configured.as_ref().expect("读取启用记录").generation,
            mapping: mapping.clone(),
            observations: vec![SavedObservation::Watcher(relative_path.clone())],
        };
        assert_eq!(worker.capture_saved_changes(&observed).expect("忽略旧连接").queued, 0);
        observed.source_id = source.id;
        observed.mapping.directory = "旧位置".into();
        assert_eq!(worker.capture_saved_changes(&observed).expect("忽略旧映射").queued, 0);
        observed.mapping = mapping;
        let competing_store = Store::open(&workspace).expect("打开同一工作区的另一窗口");
        let lease = competing_store.acquire_writer().expect("另一窗口持有同步租约");
        assert_eq!(
            worker.try_enqueue_saved_changes(&observed, &|_| panic!("等待租约时保持当前界面")),
            SaveEnqueueOutcome::RetryLater
        );
        drop(lease);
        assert_eq!(
            worker.try_enqueue_saved_changes(&observed, &|_| {}),
            SaveEnqueueOutcome::Queued
        );
        assert_eq!(
            worker.try_enqueue_saved_changes(&observed, &|_| panic!("重复观察无需通知")),
            SaveEnqueueOutcome::Skipped
        );
        assert_eq!(worker.view.phase, SyncPhase::WaitingLogin);

        drop(worker);
        let reopened = Store::open(&workspace).expect("重新打开同步存储");
        let queued =
            Outbox::open(&reopened).expect("打开队列").operations(&source).expect("读取队列");
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].phase, Phase::Queued);
        assert_eq!(queued[0].change.notebook_id, observed.mapping.notebook_id);
    }

    fn save_waiting_on_writer() -> (tempfile::TempDir, Worker, PendingCommands) {
        save_waiting_on_writer_at("https://nas.example")
    }

    fn save_waiting_on_writer_at(server: &str) -> (tempfile::TempDir, Worker, PendingCommands) {
        use notora_sync::writeback_review::SavedObservation;

        let directory = tempfile::tempdir().expect("临时工作区可用");
        let workspace = Workspace::open_or_initialize(directory.path()).expect("工作区可用");
        let store = Store::open(&workspace).expect("同步存储可用");
        let source = store.select_source(server, "writer").expect("保存连接");
        let mapping = Mapping { notebook_id: SAVED_NOTEBOOK.into(), directory: "会议".into() };
        store.save_mapping(&source, &mapping).expect("保存映射");
        store.set_writeback_enabled(&source, &mapping, true).expect("预存启用偏好");
        let relative_path = mapping.directory.join("一.md");
        std::fs::create_dir(workspace.root().join(&mapping.directory)).expect("创建映射目录");
        std::fs::write(workspace.root().join(&relative_path), "最新保存").expect("保存笔记");
        let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
            .expect("打开目录索引");
        scan_workspace(&workspace, &catalog).expect("索引本地保存");
        let mut worker = Worker {
            workspace: workspace.clone(),
            control: Arc::default(),
            write_device: WriteDevice::new(directory.path().join("unused-device-profile")),
            write_observer: WriteObserver::Silent,
            session: None,
            credentials: None,
            credential_vault: CredentialVault::new(directory.path().join("unused-device-profile")),
            diagnostic_client: None,
            configured: store.active_source_activation().expect("读取活动连接"),
            store: Some(store),
            preview_mappings: None,
            interrupted_pull: None,
            replay_client: None,
            view: SyncView { phase: SyncPhase::WaitingLogin, ..SyncView::default() },
        };
        let competing = Store::open(&workspace).expect("打开同工作区的另一窗口");
        let lease = competing.acquire_writer().expect("另一窗口先持有写入租约");
        let mut deferred = PendingCommands::default();
        worker.process_command(
            Some(WorkerCommand::Observe(ObservedSaves {
                source_id: source.id,
                generation: worker.configured.as_ref().expect("读取启用记录").generation,
                mapping,
                observations: vec![SavedObservation::Watcher(relative_path)],
            })),
            &mut deferred,
            &|_| panic!("等待租约的观察没有完成"),
        );
        assert_eq!(deferred.saves.len(), 1);
        drop(lease);
        (directory, worker, deferred)
    }

    #[test]
    fn a_rate_limited_round_preserves_items_it_did_not_reach() {
        let (_directory, mut worker, _pending) = save_waiting_on_writer();
        let item = |object_id: &str, state| Item {
            object_id: object_id.into(),
            notebook_id: "meetings".into(),
            note_id: None,
            title: object_id.into(),
            state,
        };
        let completed = item("already-local", ItemState::Unchanged);
        let untouched = item("untouched-conflict", ItemState::Conflict);
        worker.view.items = Arc::new(vec![completed, untouched.clone()]);
        let applied = item("already-local", ItemState::Applied);
        let limited = item("limited-note", ItemState::Failed("NAS 暂时繁忙".into()));

        worker.update_pulled_items(vec![applied.clone(), limited.clone()], &PullScope::Full, false);
        assert_eq!(worker.view.items.as_slice(), [applied, untouched, limited]);
    }

    #[test]
    fn startup_sends_readiness_instead_of_completing_a_pull_command() {
        let directory = tempfile::tempdir().expect("临时工作区可用");
        let workspace = Workspace::open_or_initialize(directory.path()).expect("工作区可用");
        let (commands, pending) = mpsc::channel();
        let (results, updates) = mpsc::channel();
        let product = crate::product::NotoraProduct::new();
        drop(commands);
        run(
            workspace.descriptor(),
            Arc::default(),
            directory.path().join("unused-device-profile"),
            pending,
            results,
            product.event_sender(),
            Default::default(),
        );

        assert!(matches!(updates.try_recv(), Ok(WorkerUpdate::Ready(view)) if view.workspace_open));
        assert!(matches!(updates.try_recv(), Err(mpsc::TryRecvError::Disconnected)));
    }

    #[test]
    fn startup_requires_a_full_pull_before_approving_writeback_on_a_new_device() {
        let directory = tempfile::tempdir().expect("创建测试目录");
        let workspace_root = directory.path().join("workspace");
        let profile = directory.path().join("profile");
        std::fs::create_dir(&workspace_root).expect("创建测试工作区");
        std::fs::create_dir(&profile).expect("创建独立的设备配置");
        let workspace = Workspace::open_or_initialize(&workspace_root).expect("打开工作区");
        let store = Store::open(&workspace).expect("打开已有同步库");
        let source =
            store.select_source("https://nas.example", "fixture").expect("设置已导入的来源");
        let mapping = Mapping { notebook_id: "book".into(), directory: "会议".into() };
        store.save_mapping(&source, &mapping).expect("保存已导入的映射");
        store.set_writeback_enabled(&source, &mapping, true).expect("模拟旧设备启用了写回");
        let (commands, pending) = mpsc::channel();
        let (results, updates) = mpsc::channel();
        let product = crate::product::NotoraProduct::new();
        drop(commands);
        run(
            workspace.descriptor(),
            Arc::default(),
            profile.clone(),
            pending,
            results,
            product.event_sender(),
            Default::default(),
        );

        let ready = updates
            .try_iter()
            .find_map(|update| match update {
                WorkerUpdate::Ready(view) => Some(view),
                _ => None,
            })
            .expect("实际工作线程已完成启动");
        assert!(ready.write_review_required);
        assert!(!store.writeback_enabled(&source, &mapping).expect("读取映射状态"));

        let device = WriteDevice::new(profile);
        let lease = store.acquire_writer().expect("持有本轮同步租约");
        let selected = PullScope::Notes(HashSet::from(["单条".to_owned()]));
        let only_one_note = completed_read_only_review(&selected, &engine::Report::default());
        let (still_required, _) = finish_write_review(
            &device,
            &store,
            &source,
            device.prepare_review_locked(&store, &source, &lease),
            only_one_note,
            &lease,
        );
        assert!(still_required);
        let full = completed_read_only_review(&PullScope::Full, &engine::Report::default());
        let (still_required, _) = finish_write_review(
            &device,
            &store,
            &source,
            device.prepare_review_locked(&store, &source, &lease),
            full,
            &lease,
        );
        assert!(!still_required);
        assert!(!store.writeback_enabled(&source, &mapping).expect("完整核对不恢复旧启用选择"));
    }

    #[test]
    fn retry_after_writer_release_enqueues_once_and_clears_the_observation() {
        let (_directory, mut worker, mut pending) = save_waiting_on_writer();
        let (sender, updates) = mpsc::channel();
        let emit = |update| sender.send(update).expect("接收保存进度");

        worker.process_command(None, &mut pending, &emit);
        assert!(pending.saves.is_empty());
        assert!(matches!(
            updates.try_recv(),
            Ok(WorkerUpdate::Saved { queued: true, message: None, .. })
        ));

        worker.process_command(None, &mut pending, &emit);
        assert!(matches!(updates.try_recv(), Err(mpsc::TryRecvError::Empty)));
        let store = worker.store.as_ref().expect("测试工作区有同步存储");
        let source = &worker.configured.as_ref().expect("测试连接已启用").source;
        let queue = Outbox::open(store).expect("打开待发送队列");
        assert_eq!(queue.operations(source).expect("读取待发送项").len(), 1);
    }

    #[test]
    fn a_pull_waits_for_the_save_deferred_on_the_writer_lease() {
        let (_directory, mut worker, mut deferred) = save_waiting_on_writer();
        let (sender, updates) = mpsc::channel();
        worker.process_command(
            Some(WorkerCommand::Action(SyncAction::Pull)),
            &mut deferred,
            &|update| sender.send(update).expect("接收测试进度"),
        );

        assert!(matches!(updates.try_recv(), Ok(WorkerUpdate::Saved { queued: true, .. })));
        assert!(matches!(updates.try_recv(), Ok(WorkerUpdate::Complete(_))));
        assert!(deferred.saves.is_empty());
    }

    #[test]
    fn a_save_waiting_on_the_previous_activation_cannot_approve_a_write_after_reconnection() {
        let (_directory, mut worker, mut pending) = save_waiting_on_writer();
        let mapping = pending.saves[0].mapping.clone();
        let activation = worker.configured.clone().expect("原连接已启用");
        let competing = Store::open(&worker.workspace).expect("打开同一个同步库");
        competing.disconnect_activation(&activation).expect("另一窗口断开连接");
        let source = &activation.source;
        assert_eq!(
            competing.select_source(&source.server, &source.account).expect("恢复来源"),
            *source
        );
        competing.set_writeback_enabled(source, &mapping, true).expect("重新启用映射写入");
        assert_eq!(
            worker.capture_saved_changes(&pending.saves[0]).expect("租约内复核启用记录").queued,
            0
        );

        let (sender, updates) = mpsc::channel();
        worker.process_command(
            Some(WorkerCommand::Action(SyncAction::OpenCenter)),
            &mut pending,
            &|update| sender.send(update).expect("接收后台状态"),
        );

        assert!(pending.saves.is_empty());
        let queue = Outbox::open(&competing).expect("打开待发送队列");
        assert!(queue.operations(source).expect("读取队列").is_empty(), "旧观察不能作为本轮审批");
        assert!(matches!(updates.try_recv(), Ok(WorkerUpdate::Complete(_))));
        assert!(matches!(updates.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }

    #[test]
    fn disconnect_persists_the_credential_opt_out_before_deactivating_the_source() {
        let (directory, mut worker, _) = save_waiting_on_writer();
        let profile = directory.path().join("credential-profile");
        let replay = crate::note_station::ReplayCredentialVault::default();
        worker.credential_vault =
            CredentialVault::with_replay(profile.clone(), Some(replay.clone()));
        let activation = worker.configured.clone().expect("读取活动来源");
        let source = &activation.source;
        let password = SensitiveText::new("fixture-password".into());
        assert!(worker.credential_vault.write(source, &password));

        let store = Store::open(&worker.workspace).expect("打开共享工作区");
        let lease = store.acquire_writer().expect("另一窗口暂时持有同步租约");
        assert!(worker.disconnect(&DisconnectMode::LocalOnly).is_err());
        assert_eq!(worker.credential_vault.read(source), Some(password));
        drop(lease);

        let workspace = worker.workspace.clone();
        let original = activation.clone();
        replay.before_next_suppression(move || {
            let store = Store::open(&workspace).expect("检查来源状态");
            assert_eq!(store.active_source_activation().expect("读取活动来源"), Some(original));
        });
        let workspace = worker.workspace.clone();
        let source_at_removal = source.clone();
        let reopened = CredentialVault::with_replay(profile.clone(), Some(replay.clone()));
        replay.before_next_change(move || {
            let store = Store::open(&workspace).expect("在删除本机凭据前重新打开工作区");
            assert_eq!(store.active_source().expect("来源已停用"), None);
            assert_eq!(reopened.read(&source_at_removal), None, "此时退出也应屏蔽密码");
        });
        replay.reject_next_forget();
        worker.disconnect(&DisconnectMode::LocalOnly).expect("允许离线断开");

        assert_eq!(store.active_source().expect("检查来源已关闭"), None);
        assert!(replay.contains(source), "模拟删除未完成，底层仍然保存密码");
        assert_eq!(
            store.select_source(&source.server, &source.account).expect("重新启用来源"),
            *source
        );
        let reopened_vault = CredentialVault::with_replay(profile, Some(replay));
        assert_eq!(reopened_vault.read(source), None, "重新打开设备配置时应屏蔽旧密码");
    }

    #[test]
    fn scoped_retries_wait_for_a_local_save_held_by_another_writer() {
        let object_id = "failed-note".to_owned();
        let selected = HashSet::from([object_id.clone()]);
        let actions = [
            ("单项重试", SyncAction::Retry(object_id.clone())),
            ("批量重试", SyncAction::RetryFailed),
            ("定时恢复", SyncAction::ResumeScopedPull),
        ];
        for (label, action) in actions {
            let (_directory, mut worker, mut pending) = save_waiting_on_writer();
            let mapping = pending.saves[0].mapping.clone();
            worker.view.mappings = Arc::new(vec![mapping.clone()]);
            worker.view.items = Arc::new(vec![Item {
                notebook_id: mapping.notebook_id.clone(),
                object_id: object_id.clone(),
                note_id: None,
                title: "同步失败项".into(),
                state: ItemState::Failed("NAS 暂时繁忙".into()),
            }]);
            if matches!(action, SyncAction::ResumeScopedPull) {
                let (store, source) = worker.active_store().expect("测试来源已启用");
                store
                    .confirm_mappings(&source, std::slice::from_ref(&mapping))
                    .expect("自动重试前已确认映射");
                worker.remember_interrupted_pull(
                    PullRequest::regular(PullScope::Notes(selected.clone())),
                    InterruptedPullStage::WaitingToRetry,
                );
            }
            let competing = Store::open(&worker.workspace).expect("打开同一个同步库");
            let lease = competing.acquire_writer().expect("另一窗口仍持有租约");
            let (sender, updates) = mpsc::channel();
            let emit = |update| sender.send(update).expect("接收测试进度");

            worker.process_command(Some(WorkerCommand::Action(action)), &mut pending, &emit);

            assert!(
                matches!(&pending.pull, Some(pull)
                    if matches!(&pull.request.scope, PullScope::Notes(ids) if ids == &selected)),
                "{label}应保留原范围并等待本地保存"
            );
            assert!(matches!(updates.try_recv(), Err(mpsc::TryRecvError::Empty)), "{label}");
            drop(lease);
            worker.process_command(None, &mut pending, &emit);

            assert!(matches!(updates.try_recv(), Ok(WorkerUpdate::Saved { queued: true, .. })));
            assert!(matches!(updates.try_recv(), Ok(WorkerUpdate::Complete(_))));
            assert!(pending.saves.is_empty());
            assert!(pending.pull.is_none());
        }
    }

    #[test]
    fn otp_recovery_waits_for_a_local_save_before_resuming_the_selected_note() {
        let dsm = MockDsm::start_https(respond_to_otp_recovery);
        let server = dsm.url();
        let (_directory, mut worker, mut pending) = save_waiting_on_writer_at(&server);
        let activation = worker.configured.clone().expect("已绑定回放来源");
        let source = &activation.source;
        let mapping = &pending.saves[0].mapping;
        let competing = Store::open(&worker.workspace).expect("打开同一个同步库");
        competing.confirm_mappings(source, std::slice::from_ref(mapping)).expect("确认映射");
        let lease = competing.acquire_writer().expect("另一窗口仍持有租约");
        worker.replay_client =
            Some(Client::from_loopback_test_root(&server, dsm.root_der()).expect("信任回环证书"));
        worker.credentials = Some(Credentials {
            server: server.clone(),
            account: source.account.clone(),
            password: SensitiveText::new("fixture-password".into()),
            retention: CredentialRetention::SessionOnly,
            activation: Activation::Existing(activation.clone()),
        });
        worker.view.phase = SyncPhase::WaitingOtp;
        worker.remember_interrupted_pull(
            PullRequest::regular(PullScope::Notes(HashSet::from([RETRIED_NOTE.into()]))),
            InterruptedPullStage::WaitingToRetry,
        );
        let (sender, updates) = mpsc::channel();
        let emit = |update| sender.send(update).expect("接收测试进度");

        worker.process_command(
            Some(WorkerCommand::Action(SyncAction::Connect {
                server,
                account: source.account.clone(),
                password: SensitiveText::new(String::new()),
                otp: SensitiveText::new(FIXTURE_OTP.into()),
                remember: RememberLogin::Disable,
            })),
            &mut pending,
            &emit,
        );

        assert!(worker.view.connected);
        assert!(pending.pull.is_some());
        let during_login: Vec<_> = updates.try_iter().collect();
        assert!(during_login.iter().any(|update| matches!(update, WorkerUpdate::NetworkRecovered)));
        assert!(during_login.iter().all(|update| {
            !matches!(update, WorkerUpdate::Complete(_) | WorkerUpdate::Saved { .. })
        }));
        assert!(!dsm.methods().contains("get"));

        drop(lease);
        worker.process_command(None, &mut pending, &emit);

        assert!(matches!(updates.try_recv(), Ok(WorkerUpdate::Saved { queued: true, .. })));
        assert!(matches!(updates.try_iter().last(), Some(WorkerUpdate::Complete(view))
            if view.baselines.iter().map(|base| base.object_id.as_str()).eq([RETRIED_NOTE])));
        assert!(pending.pull.is_none());
        assert!(pending.saves.is_empty());
    }

    fn respond_to_otp_recovery(request: &Request) -> Response {
        let note = |object_id| {
            json!({
                "object_id": object_id, "parent_id": SAVED_NOTEBOOK, "title": object_id,
                "ver": 1, "content": "<p>远端正文</p>"
            })
        };
        match (request.field("api"), request.field("method")) {
            ("SYNO.API.Info", "query") => Response::success(json!({
                "SYNO.API.Auth": {"path": "entry.cgi", "minVersion": 3, "maxVersion": 7},
                "SYNO.Entry.Request": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 1},
                "SYNO.NoteStation.Note": {"path": "entry.cgi", "minVersion": 1, "maxVersion": 3}
            })),
            ("SYNO.API.Auth", "login") => {
                assert_eq!(request.field("otp_code"), FIXTURE_OTP);
                Response::success(json!({"sid": "fixture-session", "synotoken": "fixture-token"}))
            }
            ("SYNO.Entry.Request", "request") => {
                let replies: Vec<_> = request
                    .operations()
                    .iter()
                    .map(|operation| {
                        let api = operation["api"].as_str().expect("请求带有 API 名称");
                        let payload = match api {
                            "SYNO.NoteStation.Info" => json!({}),
                            "SYNO.NoteStation.Notebook" => json!({"total": 1, "notebooks": [
                                {"object_id": SAVED_NOTEBOOK, "title": "会议", "perm": "rw"}
                            ]}),
                            "SYNO.NoteStation.Note" => json!({"total": 2, "notes": [
                                note(RETRIED_NOTE), note("unselected-note")
                            ]}),
                            _ => panic!("未预期的复合请求 {operation}"),
                        };
                        json!({"api": api, "success": true, "data": payload})
                    })
                    .collect();
                Response::success(json!({"result": replies}))
            }
            ("SYNO.NoteStation.Note", "get") => {
                let selected = serde_json::from_str::<String>(request.field("object_id"))
                    .expect("请求带有笔记 ID");
                assert_eq!(selected, RETRIED_NOTE);
                Response::success(note(RETRIED_NOTE))
            }
            (api, method) => panic!("未预期的回放请求 {api}.{method}"),
        }
    }

    #[test]
    fn pausing_cancels_the_pending_pull_but_keeps_the_local_save() {
        let (_directory, mut worker, mut pending) = save_waiting_on_writer();
        let competing = Store::open(&worker.workspace).expect("打开同一个同步库");
        let lease = competing.acquire_writer().expect("另一窗口仍持有租约");
        let (sender, updates) = mpsc::channel();
        let emit = |update| sender.send(update).expect("接收测试进度");
        worker.process_command(Some(WorkerCommand::Action(SyncAction::Pull)), &mut pending, &emit);

        assert!(pending.pull.is_some());
        assert!(matches!(updates.try_recv(), Err(mpsc::TryRecvError::Empty)));
        worker.control.pause();
        worker.process_command(Some(WorkerCommand::CancelPull), &mut pending, &emit);
        assert!(pending.pull.is_none());
        assert!(matches!(updates.try_recv(), Ok(WorkerUpdate::Complete(_))));
        assert_eq!(pending.saves.len(), 1);

        drop(lease);
        worker.control.resume();
        worker.process_command(None, &mut pending, &emit);
        assert!(matches!(updates.try_recv(), Ok(WorkerUpdate::Saved { queued: true, .. })));
        assert!(matches!(updates.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }

    #[test]
    fn closing_the_command_channel_flushes_received_local_saves() {
        let (_directory, mut worker, mut deferred) = save_waiting_on_writer();
        deferred.pull = Some(worker.defer_pull(
            PullRequest::regular(PullScope::Full),
            PullAuthentication::AllowReauthentication,
        ));
        let (commands, receiver) = mpsc::channel();
        drop(commands);
        let (sender, updates) = mpsc::channel();
        worker
            .run_commands(receiver, deferred, &|update| sender.send(update).expect("接收测试进度"));

        assert!(matches!(updates.try_recv(), Ok(WorkerUpdate::Saved { queued: true, .. })));
        assert!(matches!(updates.try_recv(), Err(mpsc::TryRecvError::Empty)));
        let store = worker.store.as_ref().expect("同步存储打开");
        let source = &worker.configured.as_ref().expect("同步来源已设置").source;
        assert_eq!(
            Outbox::open(store).expect("打开队列").operations(source).expect("读取队列").len(),
            1
        );
    }

    #[test]
    fn queue_command_persists_one_reviewed_save_and_never_requires_a_network_session() {
        let directory = tempfile::tempdir().expect("临时工作区可用");
        let workspace = Workspace::open_or_initialize(directory.path()).expect("工作区可用");
        let store = Store::open(&workspace).expect("同步存储可用");
        let source = store.select_source("https://nas.example", "writer").expect("保存连接");
        let mapping = Mapping { notebook_id: "notebook".into(), directory: "会议".into() };
        store.save_mapping(&source, &mapping).expect("保存映射");
        let destination = workspace.root().join(&mapping.directory);
        std::fs::create_dir(&destination).expect("创建映射目录");
        std::fs::write(destination.join("一.md"), "第一篇").expect("创建本地笔记");
        std::fs::write(destination.join("二.md"), "第二篇").expect("创建本地笔记");
        let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
            .expect("目录可用");
        scan_workspace(&workspace, &catalog).expect("将两篇笔记加到目录");

        let mut worker = Worker {
            workspace: workspace.clone(),
            control: Arc::new(PullControl::default()),
            write_device: WriteDevice::new(directory.path().join("unused-device-profile")),
            write_observer: WriteObserver::Silent,
            session: None,
            credentials: None,
            credential_vault: CredentialVault::new(directory.path().join("unused-device-profile")),
            diagnostic_client: None,
            configured: store.active_source_activation().expect("读取活动连接"),
            store: Some(store),
            preview_mappings: None,
            interrupted_pull: None,
            replay_client: None,
            view: SyncView {
                connected: true,
                notebooks: Arc::new(vec![Notebook {
                    object_id: mapping.notebook_id.clone(),
                    title: "会议".to_owned(),
                    kind: NotebookKind::Standard,
                    access: NotebookAccess::ReadOnly,
                }]),
                ..SyncView::default()
            },
        };
        let emit = |_| panic!("预览和入队无需后台网络进度事件");
        worker
            .execute(SyncAction::PreviewLocalChanges(mapping.notebook_id), &emit)
            .expect("可以预览只读笔记本");
        let review = worker.view.local_changes.clone().expect("本地变更已预览");
        let selected = review.entries()[0].note_id;
        let action = SyncAction::QueueLocalChanges { review, selected: vec![selected] };
        assert!(worker.execute(action.clone(), &emit).is_err());
        Arc::make_mut(&mut worker.view.notebooks)[0].access = NotebookAccess::ReadWrite;
        worker.execute(action, &emit).expect("批准当前所选内容");
        assert!(worker.view.local_changes.is_none());
        let OutboxView::Ready(items) = &worker.view.outbox else {
            panic!("待发送队列应可读");
        };
        assert_eq!(items.iter().map(|item| item.note_id).collect::<Vec<_>>(), [selected]);
        drop(worker);
        let reopened = Store::open(&workspace).expect("同步存储可重开");
        let operations = Outbox::open(&reopened)
            .expect("队列可用")
            .operations(&source)
            .expect("已勾选项仍在队列");
        assert_eq!(operations.len(), 1);
        assert_eq!(operations[0].note_id, selected);
        assert_eq!(operations[0].phase, Phase::Queued);
    }

    #[test]
    fn move_policy_requires_permission_and_approval_in_both_mappings() {
        let directory = tempfile::tempdir().expect("创建测试工作区");
        let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
        let store = Store::open(&workspace).expect("打开同步库");
        let source = store.select_source("https://nas.example", "fixture").expect("保存来源");
        let origin = Mapping { notebook_id: "origin".into(), directory: "进行中".into() };
        let destination = Mapping { notebook_id: "archive".into(), directory: "已归档".into() };
        let pair = [&origin, &destination];
        for mapping in pair {
            store.save_mapping(&source, mapping).expect("保存精确映射");
            store.set_writeback_enabled(&source, mapping, true).expect("两侧均开启写入");
        }
        let verified = pair.map(|mapping| mapping.notebook_id.clone());
        let mut notebooks = verified.clone().map(|object_id| Notebook {
            title: object_id.clone(),
            object_id,
            kind: NotebookKind::Standard,
            access: NotebookAccess::ReadWrite,
        });
        assert_eq!(
            move_policy(&store, &source, pair, &verified, &notebooks)
                .expect("两端资格和权限可用")
                .capabilities
                .move_note,
            MoveCapability::Conditional,
        );
        assert!(move_policy(&store, &source, pair, &verified[..1], &notebooks).is_err());
        notebooks[0].access = NotebookAccess::ReadOnly;
        assert!(move_policy(&store, &source, pair, &verified, &notebooks).is_err());
        notebooks[0].access = NotebookAccess::ReadWrite;
        notebooks[1].kind = NotebookKind::Smart;
        assert!(move_policy(&store, &source, pair, &verified, &notebooks).is_err());
        notebooks[1].kind = NotebookKind::Standard;
        store.set_writeback_enabled(&source, &destination, false).expect("暂停目标");
        assert!(move_policy(&store, &source, pair, &verified, &notebooks).is_err());
        assert!(
            Outbox::open(&store).expect("打开队列").operations(&source).expect("读队列").is_empty()
        );
    }
}
