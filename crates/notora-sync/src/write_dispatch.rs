//! Notebook-scoped authorization for submitting approved Note Station changes.

mod capability_view;
mod checkpoint;
mod create_checkpoint;
mod deployments;
mod first_upload;
pub use first_upload::FirstUpload;
mod move_checkpoint;
mod transport;
mod upload_progress;

#[cfg(test)]
mod create_tests;
#[cfg(test)]
mod nas_acceptance;
#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::sync::Arc;

use notora_core::{Catalog, NoteId};
use uuid::Uuid;

use crate::conversion::writeback::{FormatBlock, WritebackError};
use crate::engine::{
    Baseline, ConfirmedWrite, ConfirmedWriteError, Detail, PullControl, PullScope, Reader,
    SessionReader, advance_confirmed_write_locked, create_candidate_path, pending_move,
};
use crate::outbound_projection;
use crate::outbox::{ChangeKind, ExpectedReadBack, MoveApproval, Operation, Outbox, Phase};
use crate::send_engine::{AttachmentCapability, SendOutcome, Sender};
use crate::store::{self, Mapping, Source, Store, WriterLease};
use crate::synology::{self, ErrorKind, Notebook, NotebookAccess, NotebookKind, Session};
use crate::write_device::WriteDevice;

use crate::send_engine::Error::Preflight;
pub use crate::send_engine::WriteStage;
use LocalPendingReason::{
    CreateBindingUnavailable, CreateMappingChanged, DeviceReviewRequired, EditBindingUnavailable,
    EditCapability, MoveBindingUnavailable, NotReady, RemoteBaseChanged,
};
use WriteDispatchOutcome::{Advanced, AwaitingReadBack, Idle, LocalPending, RemoteChanged};
use transport::SessionWriteTransport;
pub use transport::TransportError;
type DispatchResult = Result<WriteDispatchOutcome, Error>;

const WRITE_API_VERSION: u16 = 3;

pub use capability_view::{VerifiedWriteCapabilities, verified_write_capabilities};
#[cfg(test)]
use deployments::{deployment_fingerprint, parse_deployments};
use deployments::{grants_for_deployments, release_deployments};

pub(crate) struct WriteGrant {
    source: Source,
    session: Arc<()>,
    notebook_id: String,
    api_path: String,
    conditional_edit: Option<AttachmentCapability>,
    standalone_attachments: bool,
    acknowledged_create: Option<AttachmentCapability>,
    conditional_move: bool,
}

impl WriteGrant {
    pub(crate) fn allows(
        &self,
        source: &Source,
        notebook_id: &str,
        api_path: &str,
        version: u16,
    ) -> bool {
        self.source == *source
            && self.notebook_id == notebook_id
            && self.api_path == api_path
            && version == WRITE_API_VERSION
    }

    pub(crate) fn allows_edit(&self) -> bool {
        self.conditional_edit.is_some()
    }

    pub(crate) fn allows_attachments(&self) -> bool {
        self.conditional_edit == Some(AttachmentCapability::Atomic)
    }

    pub(crate) fn allows_standalone_attachments(&self) -> bool {
        self.allows_attachments() && self.standalone_attachments
    }

    pub(crate) fn allows_create(&self) -> bool {
        self.acknowledged_create.is_some()
    }

    pub(crate) fn allows_create_attachments(&self) -> bool {
        self.acknowledged_create == Some(AttachmentCapability::Atomic)
    }

    pub(crate) fn allows_move(&self) -> bool {
        self.conditional_move
    }

    pub(crate) fn matches_session(&self, identity: &Arc<()>) -> bool {
        Arc::ptr_eq(&self.session, identity)
    }

    #[cfg(test)]
    pub(crate) fn fixture(
        session: &Session,
        source: &Source,
        notebook_id: &str,
        attachments: AttachmentCapability,
    ) -> Self {
        assert!(session.is_write_fixture());
        assert!(session.matches_write_source(source));
        Self {
            source: source.clone(),
            session: session.write_session_identity().clone(),
            notebook_id: notebook_id.to_owned(),
            api_path: session.note_write_path(),
            conditional_edit: Some(attachments),
            standalone_attachments: false,
            acknowledged_create: None,
            conditional_move: false,
        }
    }

    #[cfg(test)]
    fn standalone_fixture(session: &Session, source: &Source, notebook_id: &str) -> Self {
        Self {
            standalone_attachments: true,
            ..Self::fixture(session, source, notebook_id, AttachmentCapability::Atomic)
        }
    }

    #[cfg(test)]
    pub(crate) fn create_fixture(session: &Session, source: &Source, notebook_id: &str) -> Self {
        Self {
            acknowledged_create: Some(AttachmentCapability::Unavailable),
            ..Self::fixture(session, source, notebook_id, AttachmentCapability::Unavailable)
        }
    }

    #[cfg(test)]
    pub(crate) fn multipart_create_fixture(
        session: &Session,
        source: &Source,
        notebook_id: &str,
    ) -> Self {
        Self {
            conditional_edit: None,
            acknowledged_create: Some(AttachmentCapability::Atomic),
            ..Self::fixture(session, source, notebook_id, AttachmentCapability::Unavailable)
        }
    }

    #[cfg(test)]
    pub(crate) fn move_fixture(session: &Session, source: &Source, notebook_id: &str) -> Self {
        Self {
            conditional_move: true,
            ..Self::fixture(session, source, notebook_id, AttachmentCapability::Unavailable)
        }
    }
}

pub fn verified_write_notebooks(source: &Source, session: &Session) -> Vec<String> {
    verified_grants(source, session).into_iter().map(|grant| grant.notebook_id).collect()
}

pub fn verified_multipart_create_notebooks(source: &Source, session: &Session) -> Vec<String> {
    verified_grants(source, session)
        .into_iter()
        .filter(WriteGrant::allows_create_attachments)
        .map(|grant| grant.notebook_id)
        .collect()
}

pub fn verified_move_notebooks(source: &Source, session: &Session) -> Vec<String> {
    verified_grants(source, session)
        .into_iter()
        .filter(WriteGrant::allows_move)
        .map(|grant| grant.notebook_id)
        .collect()
}

/// Plain creates use a separate receipt format and are recovered by the create path.
pub(crate) fn load_verified_snapshot(
    store: &Store,
    source: &Source,
    operation: &Operation,
) -> Result<Option<Detail>, store::Error> {
    match operation.change.kind {
        ChangeKind::Create if operation.change.revision.attachments.is_empty() => Ok(None),
        ChangeKind::Recycle => Ok(None),
        _ => move_checkpoint::load(store, source, operation),
    }
}

fn verified_grants(source: &Source, session: &Session) -> Vec<WriteGrant> {
    grants_for_deployments(source, session, release_deployments(), || {
        session.write_release_evidence(false)
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteDispatchOutcome {
    Idle,
    AwaitingReadBack(Uuid),
    Advanced(Uuid),
    RemoteChanged(Uuid),
    LocalPending { operation_id: Uuid, reason: LocalPendingReason },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteProgress<'a> {
    pub notebook_id: &'a str,
    pub title: &'a str,
    pub kind: ChangeKind,
    pub stage: WriteStage,
}

pub type SharedWriteObserver = Arc<dyn Fn(WriteProgress<'_>) + Send + Sync>;

#[derive(Clone, Default)]
pub enum WriteObserver<'a> {
    #[default]
    Silent,
    /// Stage changes on the dispatching thread.
    Stages(&'a dyn Fn(WriteProgress<'_>)),
    /// Stage changes and progress from owned multipart readers.
    Shared(SharedWriteObserver),
}

impl WriteObserver<'_> {
    fn report(&self, progress: WriteProgress<'_>) {
        match self {
            Self::Silent => {}
            Self::Stages(observe) => observe(progress),
            Self::Shared(observe) => observe(progress),
        }
    }

    fn upload_observer(&self) -> Option<SharedWriteObserver> {
        match self {
            Self::Shared(observe) => Some(Arc::clone(observe)),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LocalPendingReason {
    #[error("此设备需要核对工作区或重新审批此项写入")]
    DeviceReviewRequired,
    #[error("当前服务没有已验证的笔记新建能力")]
    CreateCapability,
    #[error("当前服务未通过已有笔记的并发写回核对，修改已保留在本地")]
    EditCapability,
    #[error("来源与目标笔记本尚未通过跨笔记本移动核对")]
    MoveCapability,
    #[error("当前服务没有已验证且可恢复的回收传播能力")]
    RecycleCapability,
    #[error("新建意图需要按当前映射目录重新预览并确认")]
    CreateMappingChanged,
    #[error("目标笔记本的编辑权限已变化，新建笔记已保留在本地")]
    CreatePermissionChanged,
    #[error("请恢复覆盖原笔记所在目录的笔记本映射")]
    EditMappingUnavailable,
    #[error("原笔记本的编辑权限已变化，修订已保留在本地")]
    EditPermissionChanged,
    #[error("请按当前来源和目标映射重新核对移动")]
    MoveMappingChanged,
    #[error("跨笔记本移动需要来源和目标笔记本的编辑权限")]
    MovePermissionChanged,
    #[error("此笔记已有其他 Note Station 来源的同步记录")]
    DifferentSourceBinding,
    #[error("远端新建已经确认，原本地笔记暂时无法绑定")]
    CreateBindingUnavailable,
    #[error("远端编辑已经确认，原本地笔记暂时无法更新基线")]
    EditBindingUnavailable,
    #[error("远端移动已经确认，原本地笔记暂时无法更新绑定")]
    MoveBindingUnavailable,
    #[error("当前服务没有已验证的附件写入能力")]
    AttachmentCapability,
    #[error("当前服务没有已验证的普通附件写入能力")]
    StandaloneAttachmentCapability,
    #[error("当前修订与共同基线语义相同")]
    UnchangedContent,
    #[error("当前修订不能安全转换为远端格式")]
    UnsupportedFormat,
    #[error(transparent)]
    Writeback(WritebackError),
    #[error("发送修订与现有笔记绑定不一致")]
    BaseMismatch,
    #[error("远端基线快照无法验证")]
    InvalidSnapshot,
    #[error("新增附件缺少已验证的提交形状")]
    UnverifiedAttachment,
    #[error("旧导入正文与远端投影不同，需要先确认差异")]
    LegacyProjection,
    #[error("候选写回请求不满足群晖接口约束")]
    InvalidWriteRequest,
    #[error("{0}与无法安全重建的远端区块重叠")]
    FormatOverlap(FormatBlock),
    #[error("无法读取当前修订或远端基线对象")]
    ObjectUnavailable,
    #[error("待发送笔记的远端版本已变化")]
    RemoteBaseChanged,
    #[error("发送前本地笔记已加密、移动或无法核对")]
    LocalNoteChanged,
    #[error("暂时无法读取待写入的远端笔记")]
    PreflightNoteUnavailable,
    #[error("此操作尚未具备发送条件")]
    NotReady,
}

impl From<outbound_projection::Error> for LocalPendingReason {
    fn from(error: outbound_projection::Error) -> Self {
        match error {
            outbound_projection::Error::Storage(_) => Self::ObjectUnavailable,
            outbound_projection::Error::BaseMismatch => Self::BaseMismatch,
            outbound_projection::Error::InvalidSnapshot => Self::InvalidSnapshot,
            outbound_projection::Error::UnverifiedAttachment => Self::UnverifiedAttachment,
            outbound_projection::Error::UnsupportedChange => Self::UnsupportedFormat,
            outbound_projection::Error::LegacyProjection => Self::LegacyProjection,
            outbound_projection::Error::Writeback(WritebackError::FormatOverlap(block)) => {
                Self::FormatOverlap(block)
            }
            outbound_projection::Error::Writeback(reason) => Self::Writeback(reason),
            outbound_projection::Error::Protocol(_) => Self::InvalidWriteRequest,
        }
    }
}

impl WriteDispatchOutcome {
    fn local_pending(operation_id: Uuid, reason: LocalPendingReason) -> Self {
        Self::LocalPending { operation_id, reason }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Review(#[from] crate::writeback_review::Error),
    #[error("首次上传需要可写的普通笔记本及 Note Station v3 新建接口")]
    FirstUploadUnavailable,
    #[error("上传未全部完成，请检查同步记录后重新预览")]
    FirstUploadInterrupted,
    #[error("已上传 {completed} 篇。「{title}」未发送，{reason}。请重新预览。")]
    FirstUploadPending { completed: usize, title: String, reason: LocalPendingReason },
    #[error(transparent)]
    Store(#[from] store::Error),
    #[error(transparent)]
    Queue(#[from] crate::outbox::Error),
    #[error("{0}")]
    Session(#[from] crate::synology::Error),
    #[error("{0}")]
    Sending(#[from] crate::send_engine::Error<TransportError>),
    #[error("{0}")]
    Confirmed(#[from] crate::engine::ConfirmedWriteError),
    #[error("读取已确认的远端笔记失败：{0}")]
    ReadBack(#[from] std::io::Error),
}

impl Error {
    fn is_unavailable_readback_target(&self) -> bool {
        let cause = match self {
            Self::Sending(crate::send_engine::Error::ReadBack(TransportError::Session(error))) => {
                Some(error)
            }
            Self::ReadBack(error) => error.get_ref().and_then(|cause| cause.downcast_ref()),
            Self::Confirmed(ConfirmedWriteError::Pull(
                crate::engine::Error::RemoteChanged
                | crate::engine::Error::AttachmentRevisionChanged,
            )) => return true,
            Self::Confirmed(ConfirmedWriteError::Pull(error)) => error.synology_error(),
            _ => None,
        };
        cause.is_some_and(|error: &synology::Error| {
            error.is_note_not_found()
                || matches!(
                    error.kind(),
                    ErrorKind::AccessDenied
                        | ErrorKind::RemoteChanged
                        | ErrorKind::InvalidNoteDetail
                        | ErrorKind::AttachmentDigestMismatch
                )
        })
    }
}

/// Drive at most one approved write or established checkpoint for a verified deployment.
pub fn run_next_write(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    session: &Session,
    control: &PullControl,
    device: &WriteDevice,
) -> DispatchResult {
    let job = WriteDispatchJob {
        store,
        catalog,
        source,
        session,
        control,
        observe: WriteObserver::Silent,
    };
    job.run_next(device)
}

/// Reports which authorized operation is being checked, sent, verified or applied.
pub fn run_next_write_with_progress(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    session: &Session,
    control: &PullControl,
    device: &WriteDevice,
    observe: WriteObserver<'_>,
) -> DispatchResult {
    WriteDispatchJob { store, catalog, source, session, control, observe }.run_next(device)
}

/// Recovers a durably recorded create receipt without granting any NAS write permission.
pub fn recover_next_create_with_progress(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    session: &Session,
    control: &PullControl,
    observe: WriteObserver<'_>,
) -> DispatchResult {
    WriteDispatchJob { store, catalog, source, session, control, observe }
        .dispatch(DispatchAuthority::RecoverCreates(&PullScope::Full), Vec::new())
}

/// Reconciles at most one create by its stored remote object ID within the requested pull scope.
pub fn recover_next_create_in_scope_with_progress(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    session: &Session,
    control: &PullControl,
    scope: &PullScope,
    observe: WriteObserver<'_>,
) -> DispatchResult {
    WriteDispatchJob { store, catalog, source, session, control, observe }
        .dispatch(DispatchAuthority::RecoverCreates(scope), Vec::new())
}

/// Recovers a known create or bound write in scope using the authenticated read APIs.
pub fn recover_next_write_in_scope_with_progress(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    session: &Session,
    control: &PullControl,
    scope: &PullScope,
    observe: WriteObserver<'_>,
) -> DispatchResult {
    WriteDispatchJob { store, catalog, source, session, control, observe }
        .dispatch(DispatchAuthority::RecoverWrites(scope), Vec::new())
}

/// A submission request still needs a full scope and valid grants under the writer lease.
#[derive(Clone, Copy)]
pub enum WriteDispatchMode<'a> {
    RecoverOnly,
    SubmitIfAuthorized(&'a WriteDevice),
}

/// Shares the caller's workspace lease with the pull that follows writeback.
pub struct WriteDispatchJob<'a> {
    pub store: &'a Store,
    pub catalog: &'a Catalog,
    pub source: &'a Source,
    pub session: &'a Session,
    pub control: &'a PullControl,
    pub observe: WriteObserver<'a>,
}

impl WriteDispatchJob<'_> {
    fn run_next(&self, device: &WriteDevice) -> DispatchResult {
        if self.control.is_paused() {
            return Ok(Idle);
        }
        self.dispatch(DispatchAuthority::Device(device), self.submission_grants())
    }

    fn submission_grants(&self) -> Vec<WriteGrant> {
        grants_for_deployments(self.source, self.session, release_deployments(), || {
            self.session.write_release_evidence(true)
        })
    }

    /// Dispatch only the reviewed save. Keep the device, notebook and version gates of a full sync.
    pub fn run_reviewed_locked(
        &self,
        operation: &Operation,
        device: &WriteDevice,
        lease: &WriterLease,
    ) -> DispatchResult {
        self.run_authorized_locked(DispatchAuthority::Reviewed(device, operation), lease)
    }

    pub fn run_locked(
        &self,
        scope: &PullScope,
        mode: WriteDispatchMode<'_>,
        lease: &WriterLease,
    ) -> DispatchResult {
        let authority = match mode {
            WriteDispatchMode::SubmitIfAuthorized(device) if scope.is_full() => {
                DispatchAuthority::Device(device)
            }
            _ => DispatchAuthority::RecoverWrites(scope),
        };
        self.run_authorized_locked(authority, lease)
    }

    fn can_dispatch(&self) -> bool {
        !self.control.is_paused() && self.session.matches_write_source(self.source)
    }

    fn run_authorized_locked(
        &self,
        authority: DispatchAuthority<'_>,
        lease: &WriterLease,
    ) -> DispatchResult {
        if !self.can_dispatch() {
            return Ok(Idle);
        }
        self.store.require_writer_lease(lease)?;
        self.store.require_active(self.source)?;
        let grants = match authority {
            DispatchAuthority::Device(_) | DispatchAuthority::Reviewed(..) => {
                self.submission_grants()
            }
            _ => Vec::new(),
        };
        self.dispatch_locked(grants, authority, lease)
    }

    fn dispatch(
        &self,
        authority: DispatchAuthority<'_>,
        grants: Vec<WriteGrant>,
    ) -> DispatchResult {
        if !self.can_dispatch() {
            return Ok(Idle);
        }
        let lease = self.store.acquire_writer()?;
        self.store.require_active(self.source)?;
        self.dispatch_locked(grants, authority, &lease)
    }

    fn dispatch_locked(
        &self,
        grants: Vec<WriteGrant>,
        authority: DispatchAuthority<'_>,
        lease: &WriterLease,
    ) -> DispatchResult {
        let Self { store, source, session, control, .. } = *self;
        let mappings = store.mappings(source)?;
        let mut notebooks = None;
        let allowed =
            authorized_mappings(store, source, session, &mappings, &grants, &mut notebooks)?;
        if mappings.is_empty() || control.is_paused() {
            return Ok(Idle);
        }
        let write_permit =
            if allowed.is_empty() { None } else { authority.permit(store, source, lease) };
        WriteDispatch { job: self, lease, write_permit }.run(
            &mappings,
            &allowed,
            authority,
            &mut notebooks,
        )
    }
}

#[cfg(test)]
fn run_granted_write(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    session: &Session,
    control: &PullControl,
    grants: Vec<WriteGrant>,
) -> DispatchResult {
    WriteDispatchJob { store, catalog, source, session, control, observe: WriteObserver::Silent }
        .dispatch(DispatchAuthority::Fixture, grants)
}

#[derive(Clone, Copy)]
enum DispatchAuthority<'a> {
    Device(&'a WriteDevice),
    Reviewed(&'a WriteDevice, &'a Operation),
    RecoverCreates(&'a PullScope),
    RecoverWrites(&'a PullScope),
    #[cfg(test)]
    Fixture,
}

impl<'a> DispatchAuthority<'a> {
    fn permit(
        self,
        store: &Store,
        source: &Source,
        lease: &'a WriterLease,
    ) -> Option<WritePermit<'a>> {
        match self {
            Self::RecoverCreates(_) | Self::RecoverWrites(_) => None,
            Self::Device(device) | Self::Reviewed(device, _) => device
                .authorized_epoch(store, source, lease)
                .ok()
                .flatten()
                .map(|epoch| WritePermit::Device { device, epoch, lease }),
            #[cfg(test)]
            Self::Fixture => Some(WritePermit::Fixture),
        }
    }
}

#[derive(Clone, Copy)]
enum WritePermit<'a> {
    FirstCreate {
        operation_id: Uuid,
        activation: &'a store::SourceActivation,
        lease: &'a WriterLease,
    },
    Device {
        device: &'a WriteDevice,
        epoch: Uuid,
        lease: &'a WriterLease,
    },
    #[cfg(test)]
    Fixture,
}

impl WritePermit<'_> {
    fn permits_operation(self, operation: &Operation) -> bool {
        match self {
            Self::FirstCreate { operation_id, .. } => {
                operation.id == operation_id
                    && operation.change.kind == ChangeKind::Create
                    && operation.change.revision.attachments.is_empty()
            }
            Self::Device { epoch, .. } => operation.can_submit_in_epoch(epoch),
            #[cfg(test)]
            Self::Fixture => true,
        }
    }

    fn authorize_submission(self, store: &Store, source: &Source) -> bool {
        match self {
            Self::FirstCreate { activation, lease, .. } => {
                &activation.source == source
                    && store.require_writer_lease(lease).is_ok()
                    && store.require_activation(activation).is_ok()
                    && matches!(store.mappings_reviewed(source), Ok(false))
            }
            Self::Device { device, epoch, lease } => {
                device.authorize_submission(store, source, epoch, lease).unwrap_or(false)
            }
            #[cfg(test)]
            Self::Fixture => true,
        }
    }
}

#[derive(Clone, Copy)]
enum MappingAccess {
    Unavailable,
    ReadOnly,
    Writable,
}

#[derive(Clone, Copy)]
struct GrantedMapping<'a> {
    mapping: &'a Mapping,
    grant: &'a WriteGrant,
    access: MappingAccess,
}

fn authorized_mappings<'a>(
    store: &Store,
    source: &Source,
    session: &Session,
    mappings: &'a [Mapping],
    grants: &'a [WriteGrant],
    notebooks: &mut Option<Vec<Notebook>>,
) -> Result<Vec<GrantedMapping<'a>>, Error> {
    let path = session.note_write_path();
    let mut candidates = Vec::new();
    for mapping in mappings {
        if let Some(grant) = grants.iter().find(|grant| {
            grant.matches_session(session.write_session_identity())
                && grant.allows(source, &mapping.notebook_id, &path, WRITE_API_VERSION)
        }) {
            candidates.push(GrantedMapping { mapping, grant, access: MappingAccess::Unavailable });
        }
    }
    if candidates.is_empty() {
        return Ok(candidates);
    }
    let live = notebooks.insert(session.notebooks()?);
    for candidate in &mut candidates {
        let access = live
            .iter()
            .find(|notebook| {
                notebook.object_id == candidate.mapping.notebook_id
                    && notebook.kind == NotebookKind::Standard
            })
            .map(|notebook| notebook.access);
        candidate.access = match access {
            Some(NotebookAccess::ReadWrite)
                if store.writeback_enabled(source, candidate.mapping)? =>
            {
                MappingAccess::Writable
            }
            Some(NotebookAccess::ReadOnly | NotebookAccess::ReadWrite) => MappingAccess::ReadOnly,
            _ => MappingAccess::Unavailable,
        };
    }
    Ok(candidates)
}

struct WriteDispatch<'a> {
    job: &'a WriteDispatchJob<'a>,
    lease: &'a WriterLease,
    write_permit: Option<WritePermit<'a>>,
}

#[derive(Clone, Copy)]
enum Destination<'a> {
    Bound { baseline: &'a Baseline, mapping: &'a Mapping },
    New(&'a Mapping),
    Move { baseline: &'a Baseline, origin_grant: &'a WriteGrant },
}

impl WriteDispatch<'_> {
    fn report_progress(&self, operation: &Operation, stage: WriteStage) {
        self.job.observe.report(WriteProgress {
            notebook_id: &operation.change.notebook_id,
            title: &operation.change.revision.title,
            kind: operation.change.kind,
            stage,
        });
    }

    fn run(
        &self,
        mappings: &[Mapping],
        allowed: &[GrantedMapping<'_>],
        authority: DispatchAuthority<'_>,
        notebooks: &mut Option<Vec<Notebook>>,
    ) -> DispatchResult {
        let queue = Outbox::open(self.job.store)?;
        let baselines = self.job.store.baselines(self.job.source)?;
        let operations = queue.operations(self.job.source)?;
        let mut deferred = Idle;
        let mut changed_before_write = None;
        let mut readback_failure = None;
        let mut notes_waiting_for_checkpoint = HashSet::new();
        let readback_scope = match authority {
            DispatchAuthority::RecoverCreates(scope) | DispatchAuthority::RecoverWrites(scope) => {
                scope
            }
            _ => &PullScope::Full,
        };
        for operation in operations {
            if let DispatchAuthority::Reviewed(_, expected) = authority
                && &operation != expected
            {
                continue;
            }
            if self.job.control.is_paused() {
                return Ok(Idle);
            }
            let unsent = operation.is_unsent();
            if unsent && notes_waiting_for_checkpoint.contains(&operation.note_id) {
                continue;
            }
            let outcome = if let Some(receipt) = operation.create_receipt() {
                if !readback_scope.includes(&receipt.object_id) {
                    continue;
                }
                self.recover_create_receipt(&queue, mappings, &baselines, &operation, notebooks)
            } else if !matches!(authority, DispatchAuthority::RecoverCreates(_))
                && let Some(object_id) =
                    bound_write_readback_object(&operation, &baselines, mappings)
            {
                if !readback_scope.includes(object_id) {
                    continue;
                }
                self.recover_known_write(&queue, &operation, notebooks)
            } else {
                self.dispatch_with_grant(&queue, allowed, &baselines, &operation)
            };
            let outcome = match outcome {
                Err(error) if !unsent && error.is_unavailable_readback_target() => {
                    // The earlier submission did not consume this pass's write slot.
                    notes_waiting_for_checkpoint.insert(operation.note_id);
                    readback_failure.get_or_insert(error);
                    continue;
                }
                result => result?,
            };
            if !unsent && matches!(outcome, LocalPending { .. } | AwaitingReadBack(_)) {
                notes_waiting_for_checkpoint.insert(operation.note_id);
            }
            match outcome {
                Idle if !self.job.control.is_paused() => {}
                LocalPending {
                    reason:
                        CreateBindingUnavailable | EditBindingUnavailable | MoveBindingUnavailable,
                    ..
                } if unsent => return Ok(outcome),
                LocalPending { operation_id, reason: RemoteBaseChanged } => {
                    changed_before_write.get_or_insert(operation_id);
                }
                LocalPending { .. } => deferred = outcome,
                AwaitingReadBack(_) if !unsent => {
                    deferred = outcome;
                }
                outcome => return Ok(outcome),
            }
        }
        if let Some(operation_id) = changed_before_write {
            return Ok(RemoteChanged(operation_id));
        }
        readback_failure.map_or(Ok(deferred), Err)
    }

    fn recover_create_receipt(
        &self,
        queue: &Outbox<'_>,
        mappings: &[Mapping],
        baselines: &[Baseline],
        operation: &Operation,
        readable: &mut Option<Vec<Notebook>>,
    ) -> DispatchResult {
        if baselines.iter().any(|baseline| baseline.note_id == operation.note_id) {
            return Ok(Idle);
        }
        if !mappings.iter().any(|mapping| operation.matches_create_mapping(mapping)) {
            return Ok(WriteDispatchOutcome::local_pending(operation.id, CreateMappingChanged));
        }
        self.recover_known_write(queue, operation, readable)
    }

    fn recover_known_write(
        &self,
        queue: &Outbox<'_>,
        operation: &Operation,
        notebooks: &mut Option<Vec<Notebook>>,
    ) -> DispatchResult {
        if notebooks.is_none() {
            *notebooks = Some(self.job.session.notebooks()?);
        }
        if !notebooks.iter().flatten().any(|notebook| {
            notebook.object_id == operation.change.notebook_id
                && notebook.kind == NotebookKind::Standard
                && matches!(notebook.access, NotebookAccess::ReadOnly | NotebookAccess::ReadWrite)
        }) {
            return Ok(AwaitingReadBack(operation.id));
        }
        if matches!(operation.phase, Phase::Confirmed { .. }) {
            return self.checkpoint(operation);
        }
        self.reconcile(queue, operation)
    }

    fn dispatch_with_grant(
        &self,
        queue: &Outbox<'_>,
        allowed: &[GrantedMapping<'_>],
        baselines: &[Baseline],
        operation: &Operation,
    ) -> DispatchResult {
        let Some((grant, destination)) = self.scope(allowed, baselines, operation)? else {
            return Ok(Idle);
        };
        let unsent = operation.is_unsent();
        if unsent && self.write_permit.is_none_or(|permit| !permit.permits_operation(operation)) {
            return Ok(WriteDispatchOutcome::local_pending(operation.id, DeviceReviewRequired));
        }
        if let Destination::New(mapping) = destination
            && let Some(reason) = pending_create_reason(grant, mapping, operation)
        {
            return Ok(WriteDispatchOutcome::local_pending(operation.id, reason));
        }
        if matches!(destination, Destination::Bound { .. }) && unsent && !grant.allows_edit() {
            return Ok(WriteDispatchOutcome::local_pending(operation.id, EditCapability));
        }
        match &operation.phase {
            Phase::Confirmed { .. } if needs_checkpoint(destination, operation) => {
                self.checkpoint(operation)
            }
            Phase::Submitting { .. }
            | Phase::AwaitingReadBack { .. }
            | Phase::NeedsReconciliation { .. } => self.reconcile(queue, operation),
            Phase::Preparing => self.submit(queue, grant, destination, operation),
            Phase::Queued => {
                let next = queue.claim_matching(self.job.source, |next| next.id == operation.id)?;
                let Some(next) = next else { return Ok(Idle) };
                self.submit(queue, grant, destination, &next)
            }
            _ => Ok(Idle),
        }
    }

    fn scope<'a>(
        &self,
        allowed: &[GrantedMapping<'a>],
        baselines: &'a [Baseline],
        operation: &Operation,
    ) -> Result<Option<(&'a WriteGrant, Destination<'a>)>, Error> {
        let Some(destination) = allowed
            .iter()
            .copied()
            .find(|entry| entry.mapping.notebook_id == operation.change.notebook_id)
        else {
            return Ok(None);
        };
        if operation.change.kind == ChangeKind::Move {
            return self.move_scope(allowed, baselines, operation, destination);
        }
        let attachment_readback =
            matches!(operation.change.kind, ChangeKind::Edit | ChangeKind::Create)
                && !operation.change.revision.attachments.is_empty()
                && (operation.in_flight_submission().is_some()
                    || matches!(operation.phase, Phase::Confirmed { .. }));
        let permits_dispatch = match destination.access {
            MappingAccess::Writable => true,
            MappingAccess::ReadOnly => attachment_readback,
            MappingAccess::Unavailable => false,
        };
        if !permits_dispatch {
            return Ok(None);
        }
        let GrantedMapping { mapping, grant, .. } = destination;
        if operation.change.kind == ChangeKind::Create {
            let already_bound =
                baselines.iter().any(|baseline| baseline.note_id == operation.note_id);
            if already_bound
                || (operation.is_unsent() && self.create_path(operation, mapping)?.is_none())
            {
                return Ok(None);
            }
            return Ok(Some((grant, Destination::New(mapping))));
        }
        let unsent = operation.is_unsent();
        let baseline = if unsent {
            mapped_edit_baseline(operation, baselines, std::slice::from_ref(mapping))
        } else {
            bound_edit_baseline(operation, baselines)
        };
        let Some(baseline) = baseline else {
            return Ok(None);
        };
        if unsent && !plain_bound_note(self.job.catalog, self.job.store, baseline, operation)? {
            return Ok(None);
        }
        Ok(Some((grant, Destination::Bound { baseline, mapping })))
    }

    fn move_scope<'a>(
        &self,
        allowed: &[GrantedMapping<'a>],
        baselines: &'a [Baseline],
        operation: &Operation,
        destination: GrantedMapping<'a>,
    ) -> Result<Option<(&'a WriteGrant, Destination<'a>)>, Error> {
        let (Some(approval), Some(base)) = (&operation.move_approval, &operation.change.base)
        else {
            return Ok(None);
        };
        if !destination.grant.allows_move()
            || &approval.destination != destination.mapping
            || approval.origin.notebook_id != base.notebook_id
            || matches!(destination.access, MappingAccess::Unavailable)
        {
            return Ok(None);
        }
        let Some(origin) = allowed
            .iter()
            .copied()
            .find(|entry| entry.mapping == &approval.origin && entry.grant.allows_move())
        else {
            return Ok(None);
        };
        let Some(baseline) = baselines.iter().find(|baseline| {
            baseline.note_id == operation.note_id
                && baseline.notebook_id == base.notebook_id
                && baseline.object_id == base.object_id
                && approval.origin.contains_note_path(&baseline.relative_path)
        }) else {
            return Ok(None);
        };
        if operation.is_unsent()
            && (!matches!(origin.access, MappingAccess::Writable)
                || !matches!(destination.access, MappingAccess::Writable)
                || !plain_move_note(self.job.catalog, self.job.store, operation.note_id, approval)?)
        {
            return Ok(None);
        }
        Ok(Some((destination.grant, Destination::Move { baseline, origin_grant: origin.grant })))
    }

    fn submit(
        &self,
        queue: &Outbox<'_>,
        grant: &WriteGrant,
        destination: Destination<'_>,
        operation: &Operation,
    ) -> DispatchResult {
        use transport::WriteTarget;

        let pending = |reason| Ok(WriteDispatchOutcome::local_pending(operation.id, reason));
        if let Destination::Bound { baseline: base, .. } | Destination::Move { baseline: base, .. } =
            destination
            && operation
                .change
                .base
                .as_ref()
                .is_none_or(|revision| revision.version != base.version)
        {
            queue.mark_unsent_base_changed(self.job.source, operation.id)?;
            return pending(RemoteBaseChanged);
        }
        let target = match destination {
            Destination::Bound { baseline, mapping } => {
                if let Some(reason) = capability_view::edit_restriction(Some(grant), operation) {
                    return pending(reason);
                }
                WriteTarget::Edit { baseline, mapping }
            }
            Destination::New(mapping) => {
                let Some(path) = self.create_path(operation, mapping)? else {
                    return pending(NotReady);
                };
                WriteTarget::Create { mapping, path }
            }
            Destination::Move { baseline, origin_grant } => {
                let Some(approval) = &operation.move_approval else {
                    return pending(NotReady);
                };
                WriteTarget::Move { baseline, approval, origin: origin_grant }
            }
        };
        let submission = match target.project(self.job.store, operation) {
            Ok(Some(submission)) => submission,
            Ok(None) => {
                if let Destination::Bound { baseline, .. } = destination
                    && queue.settle_equivalent_edit(self.job.source, operation, baseline)?
                {
                    return Ok(Idle);
                }
                return pending(LocalPendingReason::UnchangedContent);
            }
            Err(error) => return pending(error.into()),
        };
        let (transport, expected) =
            SessionWriteTransport::prepare(self, operation, grant, target, submission)?;
        self.submit_prepared(queue, operation, expected, transport)
    }

    fn create_path(
        &self,
        operation: &Operation,
        mapping: &Mapping,
    ) -> Result<Option<std::path::PathBuf>, ConfirmedWriteError> {
        let WriteDispatchJob { store, catalog, source, .. } = *self.job;
        create_candidate_path(store, catalog, source, operation.note_id, mapping)
    }

    fn submit_prepared(
        &self,
        queue: &Outbox<'_>,
        operation: &Operation,
        expected: ExpectedReadBack,
        mut transport: SessionWriteTransport<'_, '_>,
    ) -> DispatchResult {
        let progress = |stage| self.report_progress(operation, stage);
        let result = Sender::new(queue)
            .with_progress(&progress)
            .dispatch(self.job.source, operation.id, Some(expected), &mut transport)
            .and_then(|outcome| {
                if matches!(outcome, SendOutcome::Waiting(_))
                    && let Some(error) = transport.take_unsent_error()
                {
                    return Err(Preflight(error));
                }
                Ok(outcome)
            });
        let outcome = match result {
            Err(Preflight(TransportError::Paused)) => {
                return Ok(Idle);
            }
            Err(Preflight(TransportError::WriteBlocked(reason))) => {
                return Ok(WriteDispatchOutcome::local_pending(operation.id, reason));
            }
            result => result?,
        };
        if self.job.control.is_paused() && matches!(outcome, SendOutcome::Waiting(_)) {
            return Ok(Idle);
        }
        self.finish(outcome)
    }

    fn reconcile(&self, queue: &Outbox<'_>, operation: &Operation) -> DispatchResult {
        let mut transport =
            SessionWriteTransport::read_only(self, operation, self.reconcile_path_tags(operation)?);
        let progress = |stage| self.report_progress(operation, stage);
        let outcome = Sender::new(queue).with_progress(&progress).reconcile(
            self.job.source,
            operation.id,
            &mut transport,
        )?;
        self.finish(outcome)
    }

    fn reconcile_path_tags(
        &self,
        operation: &Operation,
    ) -> Result<Option<Vec<String>>, store::Error> {
        if !matches!(operation.change.kind, ChangeKind::Edit | ChangeKind::Rename) {
            return Ok(None);
        }
        let mappings = self.job.store.mappings(self.job.source)?;
        let Some(mapping) = mappings.iter().find(|mapping| {
            mapping.notebook_id == operation.change.notebook_id
                && mapping.directory.as_os_str().is_empty()
        }) else {
            return Ok(None);
        };
        let baselines = self.job.store.baselines(self.job.source)?;
        let Some(baseline) = bound_edit_baseline(operation, &baselines).filter(|baseline| {
            operation.change.base.as_ref().is_some_and(|base| base.version == baseline.version)
        }) else {
            return Ok(None);
        };
        operation.expected_path_tags(self.job.store, baseline, mapping)
    }

    fn finish(&self, outcome: SendOutcome) -> DispatchResult {
        Ok(match outcome {
            SendOutcome::Confirmed(operation) => return self.checkpoint(&operation),
            SendOutcome::BaseChanged(operation) => {
                WriteDispatchOutcome::local_pending(operation.id, RemoteBaseChanged)
            }
            SendOutcome::BaseRejected(operation) => RemoteChanged(operation.id),
            SendOutcome::NeedsReconciliation(operation) => AwaitingReadBack(operation.id),
            SendOutcome::Waiting(operation) | SendOutcome::Unsupported(operation) => {
                WriteDispatchOutcome::local_pending(operation.id, NotReady)
            }
        })
    }

    fn checkpoint(&self, operation: &Operation) -> DispatchResult {
        let WriteDispatchJob { store, catalog, source, session, control, .. } = *self.job;
        if control.is_paused() {
            return Ok(AwaitingReadBack(operation.id));
        }
        let Phase::Confirmed { remote, content } = &operation.phase else {
            return Ok(WriteDispatchOutcome::local_pending(operation.id, NotReady));
        };
        if operation.change.kind == ChangeKind::Create {
            let mapping = store
                .mappings(source)?
                .into_iter()
                .find(|mapping| operation.matches_create_mapping(mapping));
            let Some(mapping) = mapping else {
                return Ok(WriteDispatchOutcome::local_pending(operation.id, CreateMappingChanged));
            };
            if self.create_path(operation, &mapping)?.is_none() {
                return Ok(WriteDispatchOutcome::local_pending(
                    operation.id,
                    CreateBindingUnavailable,
                ));
            }
        }
        self.report_progress(operation, WriteStage::Applying);
        let reader = SessionReader::new(session);
        let snapshot = if operation.change.kind == ChangeKind::Create
            && operation.change.revision.attachments.is_empty()
        {
            create_checkpoint::load(store, source, operation)?
        } else {
            load_verified_snapshot(store, source, operation)?
        };
        let use_archived_attachments = operation.change.kind != ChangeKind::Move
            && snapshot.is_some()
            && !content.attachments.is_empty();
        let detail = match snapshot {
            Some(snapshot) => snapshot,
            None => reader.detail(&checkpoint::listing(remote, content))?,
        };
        let applied = advance_confirmed_write_locked(
            &ConfirmedWrite {
                workspace: store.workspace(),
                catalog,
                store,
                source,
                operation_id: operation.id,
                reader: &reader,
                detail: &detail,
            },
            self.lease,
            use_archived_attachments,
            control,
        );
        match applied {
            Err(
                error @ (ConfirmedWriteError::BindingChanged
                | ConfirmedWriteError::PendingPull
                | ConfirmedWriteError::ReadBackMismatch
                | ConfirmedWriteError::EditorProtected),
            ) => {
                let reason = match operation.change.kind {
                    ChangeKind::Create => CreateBindingUnavailable,
                    ChangeKind::Edit | ChangeKind::Rename => EditBindingUnavailable,
                    ChangeKind::Move => MoveBindingUnavailable,
                    ChangeKind::Recycle => return Err(error.into()),
                };
                Ok(WriteDispatchOutcome::local_pending(operation.id, reason))
            }
            result => {
                result?;
                Ok(Advanced(operation.id))
            }
        }
    }
}

fn plain_bound_note(
    catalog: &Catalog,
    store: &Store,
    baseline: &Baseline,
    operation: &Operation,
) -> std::io::Result<bool> {
    baseline
        .current_edit_path(store.workspace(), catalog, operation.edit_path.as_deref())
        .map(|path| path.is_some())
        .map_err(std::io::Error::other)
}

fn plain_move_note(
    catalog: &Catalog,
    store: &Store,
    note_id: NoteId,
    approval: &MoveApproval,
) -> std::io::Result<bool> {
    crate::engine::checked_note_path(store.workspace(), catalog, note_id, |path| {
        path == approval.local_path && approval.destination.contains_note_path(path)
    })
    .map(|path| path.is_some())
    .map_err(std::io::Error::other)
}

fn needs_checkpoint(destination: Destination<'_>, operation: &Operation) -> bool {
    match destination {
        Destination::Bound { baseline, .. } => needs_edit_checkpoint(baseline, operation),
        Destination::New(_) => true,
        Destination::Move { baseline, .. } => {
            operation.change.base.as_ref().is_some_and(|base| baseline.version == base.version)
        }
    }
}

fn pending_create_reason(
    grant: &WriteGrant,
    mapping: &Mapping,
    operation: &Operation,
) -> Option<LocalPendingReason> {
    if !grant.allows_create() {
        return Some(LocalPendingReason::CreateCapability);
    }
    if !operation.matches_create_mapping(mapping) {
        return Some(CreateMappingChanged);
    }
    (operation.is_unsent()
        && !grant.allows_create_attachments()
        && !operation.change.revision.attachments.is_empty())
    .then_some(LocalPendingReason::AttachmentCapability)
}

fn needs_edit_checkpoint(baseline: &Baseline, operation: &Operation) -> bool {
    let Phase::Confirmed { remote, .. } = &operation.phase else { return false };
    if baseline.version != remote.version {
        return operation.change.base.as_ref().is_some_and(|base| baseline.version == base.version);
    }
    operation.change.revision.attachments.iter().enumerate().any(|(index, asset)| {
        let Some(path) = &asset.local_path else { return false };
        operation.confirmed_atomic_upload(index).is_some_and(|confirmed| {
            !baseline.local_attachment_aliases.iter().any(|alias| {
                &alias.local_path == path
                    && alias.digest == asset.digest
                    && alias.remote_reference == confirmed.reference
                    && alias.remote_file_id == confirmed.file_id
            })
        })
    })
}

/// Returns the object ID of a submitted write that can be read back under the current mappings.
pub fn bound_write_readback_object<'a>(
    operation: &Operation,
    baselines: &'a [Baseline],
    mappings: &[Mapping],
) -> Option<&'a str> {
    if operation.change.kind != ChangeKind::Move {
        let object_id = bound_edit_readback_object(operation, baselines)?;
        return mappings
            .iter()
            .any(|mapping| mapping.notebook_id == operation.change.notebook_id)
            .then_some(object_id);
    }

    let approval = operation.move_approval.as_ref()?;
    if !approval.matches_mappings(mappings) {
        return None;
    }
    bound_move_readback_object(operation, baselines)
}

/// Returns the bound object of a submitted move, even if its mapping has changed.
pub fn bound_move_readback_object<'a>(
    operation: &Operation,
    baselines: &'a [Baseline],
) -> Option<&'a str> {
    baselines.iter().find_map(|baseline| {
        pending_move(operation, baseline).then_some(baseline.object_id.as_str())
    })
}

/// Returns the object ID for an edit or rename whose saved submission can be read back.
pub fn bound_edit_readback_object<'a>(
    operation: &Operation,
    baselines: &'a [Baseline],
) -> Option<&'a str> {
    let baseline = bound_edit_baseline(operation, baselines)?;
    let pending = operation.in_flight_submission().is_some()
        || (matches!(operation.phase, Phase::Confirmed { .. })
            && needs_edit_checkpoint(baseline, operation));
    pending.then_some(baseline.object_id.as_str())
}

/// Resolves the original binding of an edit or rename within the current mapping scope.
pub fn mapped_edit_baseline<'a>(
    operation: &Operation,
    baselines: &'a [Baseline],
    mappings: &[Mapping],
) -> Option<&'a Baseline> {
    let baseline = bound_edit_baseline(operation, baselines)?;
    mappings
        .iter()
        .any(|mapping| {
            mapping.notebook_id == baseline.notebook_id
                && mapping.contains_note_path(&baseline.relative_path)
                && operation.edit_path.as_ref().is_none_or(|path| {
                    mapping.directory.as_os_str().is_empty() && mapping.contains_note_path(path)
                })
        })
        .then_some(baseline)
}

fn bound_edit_baseline<'a>(
    operation: &Operation,
    baselines: &'a [Baseline],
) -> Option<&'a Baseline> {
    if !matches!(operation.change.kind, ChangeKind::Edit | ChangeKind::Rename) {
        return None;
    }
    original_binding(operation, baselines)
}

fn original_binding<'a>(operation: &Operation, baselines: &'a [Baseline]) -> Option<&'a Baseline> {
    let base = operation.change.base.as_ref()?;
    baselines.iter().find(|baseline| {
        baseline.note_id == operation.note_id
            && baseline.notebook_id == base.notebook_id
            && baseline.object_id == base.object_id
    })
}

/// Checks whether an unsent operation already fails local projection or format validation.
pub fn projection_blocking_reason(
    store: &Store,
    source: &Source,
    baselines: &[Baseline],
    mappings: &[Mapping],
    operation: &Operation,
) -> Option<LocalPendingReason> {
    if !operation.is_unsent() {
        return None;
    }
    let result = match operation.change.kind {
        ChangeKind::Create => {
            let mapping =
                mappings.iter().find(|mapping| operation.matches_create_mapping(mapping))?;
            if operation.change.revision.attachments.is_empty() {
                return outbound_projection::prepare_create(store, operation)
                    .err()
                    .map(LocalPendingReason::from);
            }
            let catalog_path = store.workspace().metadata_directory().join("catalog.sqlite3");
            let catalog = catalog_path.is_file().then(|| Catalog::open(&catalog_path).ok())??;
            let path = create_candidate_path(store, &catalog, source, operation.note_id, mapping)
                .ok()??;
            outbound_projection::prepare_multipart_create(store, operation, &path).map(|_| ())
        }
        ChangeKind::Edit | ChangeKind::Rename => {
            let baseline = mapped_edit_baseline(operation, baselines, mappings)?;
            if operation
                .change
                .base
                .as_ref()
                .is_none_or(|revision| revision.version != baseline.version)
            {
                return Some(RemoteBaseChanged);
            }
            let mapping = mappings.iter().find(|mapping| {
                mapping.notebook_id == baseline.notebook_id
                    && mapping.contains_note_path(&baseline.relative_path)
            })?;
            outbound_projection::prepare_mapped_edit(store, baseline, operation, mapping)
                .map(|_| ())
        }
        ChangeKind::Move => {
            let baseline = original_binding(operation, baselines)?;
            outbound_projection::prepare_move(store, baseline, operation).map(|_| ())
        }
        ChangeKind::Recycle => return None,
    };
    result.err().map(LocalPendingReason::from)
}
