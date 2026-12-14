use std::io::{self, Seek, SeekFrom};
use std::path::PathBuf;

use notora_core::Catalog;
use serde_json::Value;
use uuid::Uuid;

use crate::engine::{Baseline, PullControl, create_candidate_path};
use crate::outbound_projection::{PreparedSubmission, matches_path_tags};
use crate::outbox::{
    ChangeKind, ExpectedReadBack, MoveApproval, Observation, Operation, RemoteDisposition,
    RemoteRevision, UploadedAttachment,
};
use crate::send_engine::{Lookup, Submission, Transport, WriteCapability};
use crate::store::{self, Mapping, Source, Store};
use crate::synology::write_contract::TAG_FIELD;
use crate::synology::{
    self, ErrorKind, NoteDetail, NoteDisposition, NotebookAccess, NotebookKind, Session,
    WriteAttachment,
};

use super::{
    LocalPendingReason, SharedWriteObserver, WriteGrant, WritePermit, create_checkpoint,
    move_checkpoint, upload_progress,
};

#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error("{0}")]
    Session(#[from] synology::Error),
    #[error("发送前准备的请求已经失效")]
    NoPreparedWrite,
    #[error("无法复核当前本地笔记：{0}")]
    LocalCheck(#[from] io::Error),
    #[error("无法保存或载入已验证的远端操作快照：{0}")]
    ReadbackCheckpoint(#[from] store::Error),
    #[error("同步已暂停")]
    Paused,
    #[error("{0}")]
    WriteBlocked(LocalPendingReason),
}

pub(super) struct SessionWriteTransport<'session, 'revision> {
    session: &'session Session,
    scope: SessionScope<'session>,
    control: &'session PullControl,
    prepared: Option<PreparedWrite<'session, 'revision>>,
    readback_checkpoint: Option<(&'session Store, Uuid, CheckpointKind)>,
    expected_tags: Option<Vec<String>>,
    write_permit: Option<WritePermit<'session>>,
    upload_observer: Option<SharedWriteObserver>,
    unsent_error: Option<TransportError>,
}

#[derive(Clone, Copy)]
enum SessionScope<'a> {
    Write(&'a WriteGrant),
    ReadBack { source: &'a Source, notebook_id: &'a str },
}

impl<'a> SessionScope<'a> {
    fn notebook_id(self) -> &'a str {
        match self {
            Self::Write(grant) => &grant.notebook_id,
            Self::ReadBack { notebook_id, .. } => notebook_id,
        }
    }
}

#[derive(Clone, Copy)]
enum CheckpointKind {
    Create,
    MultipartCreate,
    Move,
    BoundEdit,
}

pub(super) enum WriteTarget<'a> {
    Edit { baseline: &'a Baseline, mapping: &'a Mapping },
    Move { baseline: &'a Baseline, approval: &'a MoveApproval, origin: &'a WriteGrant },
    Create { mapping: &'a Mapping, path: PathBuf },
}

impl WriteTarget<'_> {
    pub(super) fn project<'a>(
        &self,
        store: &Store,
        operation: &'a Operation,
    ) -> Result<Option<PreparedSubmission<'a>>, crate::outbound_projection::Error> {
        use crate::outbound_projection::*;
        match self {
            Self::Edit { baseline, mapping } => {
                prepare_mapped_edit(store, baseline, operation, mapping)
            }
            Self::Move { baseline, .. } => prepare_move(store, baseline, operation).map(Some),
            Self::Create { .. } if operation.change.revision.attachments.is_empty() => {
                prepare_create(store, operation).map(Some)
            }
            Self::Create { path, .. } => prepare_multipart_create(store, operation, path).map(Some),
        }
    }
}

enum PreparedWrite<'session, 'revision> {
    Edit(PreparedEdit<'session, 'revision>),
    Move {
        snapshot: Value,
        submission: PreparedSubmission<'revision>,
        store: &'session Store,
        catalog: &'session Catalog,
        approval: &'session MoveApproval,
        origin: &'session WriteGrant,
    },
    Create {
        submission: PreparedSubmission<'revision>,
        files: Vec<WriteAttachment>,
        path: PathBuf,
        store: &'session Store,
        catalog: &'session Catalog,
        mapping: &'session Mapping,
    },
}

struct PreparedEdit<'session, 'revision> {
    snapshot: Value,
    submission: PreparedSubmission<'revision>,
    files: Vec<WriteAttachment>,
    store: &'session Store,
    catalog: &'session Catalog,
    baseline: &'session Baseline,
}

impl<'session, 'revision> SessionWriteTransport<'session, 'revision> {
    pub(super) fn read_only(
        session: &'session Session,
        source: &'session Source,
        notebook_id: &'session str,
        control: &'session PullControl,
    ) -> Self {
        Self::new(session, SessionScope::ReadBack { source, notebook_id }, control)
    }

    fn new(
        session: &'session Session,
        scope: SessionScope<'session>,
        control: &'session PullControl,
    ) -> Self {
        Self {
            session,
            scope,
            control,
            prepared: None,
            readback_checkpoint: None,
            expected_tags: None,
            write_permit: None,
            upload_observer: None,
            unsent_error: None,
        }
    }

    pub(super) fn prepare(
        dispatch: &super::WriteDispatch<'session>,
        grant: &'session WriteGrant,
        target: WriteTarget<'session>,
        submission: PreparedSubmission<'revision>,
    ) -> Result<Self, store::Error> {
        let (store, catalog) = (dispatch.store, dispatch.catalog);
        let mut transport =
            Self::new(dispatch.session, SessionScope::Write(grant), dispatch.control);
        transport.expected_tags = submission
            .request
            .parameters()
            .get(TAG_FIELD)
            .cloned()
            .map(serde_json::from_value)
            .transpose()?;
        let snapshot = |base: &Baseline| -> Result<Value, store::Error> {
            Ok(serde_json::from_slice(&store.object(&base.metadata)?)?)
        };
        let files = || {
            submission
                .file_digests
                .iter()
                .map(|digest| stage_file(store, digest))
                .collect::<Result<Vec<_>, _>>()
        };
        transport.prepared = Some(match target {
            WriteTarget::Edit { baseline, .. } => PreparedWrite::Edit(PreparedEdit {
                snapshot: snapshot(baseline)?,
                files: files()?,
                submission,
                store,
                catalog,
                baseline,
            }),
            WriteTarget::Create { mapping, path } => {
                PreparedWrite::Create { files: files()?, submission, path, store, catalog, mapping }
            }
            WriteTarget::Move { baseline, approval, origin } => PreparedWrite::Move {
                snapshot: snapshot(baseline)?,
                submission,
                store,
                catalog,
                approval,
                origin,
            },
        });
        Ok(transport)
    }

    pub(super) fn with_readback_checkpoint(
        mut self,
        store: &'session Store,
        operation: &Operation,
    ) -> Self {
        let kind = match operation.change.kind {
            ChangeKind::Create if !operation.change.revision.attachments.is_empty() => {
                CheckpointKind::MultipartCreate
            }
            ChangeKind::Create => CheckpointKind::Create,
            ChangeKind::Move => CheckpointKind::Move,
            ChangeKind::Edit | ChangeKind::Rename => CheckpointKind::BoundEdit,
            _ => return self,
        };
        self.readback_checkpoint = Some((store, operation.id, kind));
        self
    }

    pub(super) fn with_expected_tags(mut self, expected_tags: Option<Vec<String>>) -> Self {
        self.expected_tags = expected_tags;
        self
    }

    pub(super) fn with_write_permit(mut self, permit: Option<WritePermit<'session>>) -> Self {
        self.write_permit = permit;
        self
    }

    pub(super) fn with_upload_observer(mut self, observe: Option<SharedWriteObserver>) -> Self {
        self.upload_observer = observe;
        self
    }

    pub(super) fn take_unsent_error(&mut self) -> Option<TransportError> {
        self.unsent_error.take()
    }

    fn check_submission(
        &self,
        prepared: &PreparedWrite<'session, 'revision>,
        operation: &Operation,
    ) -> Result<(), TransportError> {
        let (store, local_path_matches) = match prepared {
            PreparedWrite::Edit(edit) => {
                if !super::plain_bound_note(edit.catalog, edit.store, edit.baseline, operation)? {
                    return Err(TransportError::WriteBlocked(LocalPendingReason::LocalNoteChanged));
                }
                (edit.store, true)
            }
            PreparedWrite::Move { store, catalog, approval, .. } => {
                (*store, super::plain_move_note(catalog, store, operation.note_id, approval)?)
            }
            PreparedWrite::Create { files, path, store, catalog, mapping, .. } => {
                self.check_write_permissions(
                    &mapping.notebook_id,
                    None,
                    LocalPendingReason::CreatePermissionChanged,
                )?;
                let current = create_candidate_path(
                    store,
                    catalog,
                    self.source(),
                    operation.note_id,
                    mapping,
                )
                .map_err(io::Error::other)?;
                (
                    *store,
                    current.is_some_and(|path_now| {
                        files.is_empty() || path_now.parent() == path.parent()
                    }),
                )
            }
        };
        if self.control.is_paused() {
            return Err(TransportError::Paused);
        }
        if !local_path_matches {
            return Err(TransportError::WriteBlocked(LocalPendingReason::NotReady));
        }
        if self.write_permit.is_none_or(|permit| !permit.authorize_submission(store, self.source()))
        {
            return Err(TransportError::WriteBlocked(LocalPendingReason::DeviceReviewRequired));
        }
        Ok(())
    }

    fn active_detail(
        &self,
        allowed_notebook: &str,
        object_id: &str,
        notebook_id: &str,
    ) -> Result<Option<NoteDetail>, TransportError> {
        if notebook_id != allowed_notebook {
            return Ok(None);
        }
        match self.session.note(object_id, notebook_id) {
            Ok(note) if note.summary.disposition == NoteDisposition::Active => Ok(Some(note)),
            Ok(_) => Ok(None),
            Err(error) if error.kind() == ErrorKind::RemoteChanged => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn check_write_permissions(
        &self,
        notebook_id: &str,
        additional_notebook: Option<&str>,
        denied_reason: LocalPendingReason,
    ) -> Result<(), TransportError> {
        let notebooks = self.session.notebooks()?;
        if self.control.is_paused() {
            return Err(TransportError::Paused);
        }
        let writable = |notebook_id: &str| {
            notebooks.iter().any(|notebook| {
                notebook.object_id == notebook_id
                    && notebook.kind == NotebookKind::Standard
                    && notebook.access == NotebookAccess::ReadWrite
            })
        };
        if !writable(notebook_id) || additional_notebook.is_some_and(|id| !writable(id)) {
            return Err(TransportError::WriteBlocked(denied_reason));
        }
        Ok(())
    }

    fn download_readback_files(
        &self,
        note: &NoteDetail,
    ) -> Result<Option<Vec<UploadedAttachment>>, TransportError> {
        let mut repair = match self.readback_checkpoint {
            Some((store, id, CheckpointKind::BoundEdit | CheckpointKind::MultipartCreate)) => {
                Some((
                    store,
                    move_checkpoint::missing_submission_originals(
                        store,
                        self.source(),
                        id,
                        &revision(note),
                    )?,
                ))
            }
            _ => None,
        };
        let mut attachments = Vec::with_capacity(note.attachments.len());
        for file in &note.attachments {
            if self.control.is_paused() {
                return Ok(None);
            }
            let transfer = if let Some((store, missing)) = &mut repair
                && !missing.is_empty()
            {
                let mut staged = store.stage_object()?;
                let transfer = self.session.download_attachment(note, file, &mut staged)?;
                // Only restore an immutable object with a digest from the durable submission.
                if missing.remove(&transfer.digest) {
                    let (digest, _) = store.commit_object(staged)?;
                    if digest != transfer.digest {
                        return Err(store::Error::InvalidObject.into());
                    }
                }
                transfer
            } else {
                self.session.download_attachment(note, file, &mut io::sink())?
            };
            attachments.push(UploadedAttachment {
                file_id: file.file_id.clone(),
                reference: file.reference.clone(),
                digest: transfer.digest,
            });
        }
        Ok(Some(attachments))
    }

    fn track_files(
        &mut self,
        files: Vec<WriteAttachment>,
        operation: &Operation,
    ) -> Vec<WriteAttachment> {
        match self.upload_observer.take() {
            Some(observe) => upload_progress::track(files, operation, observe),
            None => files,
        }
    }
}

impl Transport for SessionWriteTransport<'_, '_> {
    type Failure = TransportError;

    fn source(&self) -> &Source {
        match self.scope {
            SessionScope::Write(grant) => &grant.source,
            SessionScope::ReadBack { source, .. } => source,
        }
    }

    fn capability(&self, operation: &Operation) -> WriteCapability {
        let SessionScope::Write(grant) = self.scope else {
            return WriteCapability::Unavailable;
        };
        if operation.change.notebook_id != grant.notebook_id {
            return WriteCapability::Unavailable;
        }
        match operation.change.kind {
            ChangeKind::Create
                if grant.allows_create() && operation.change.revision.attachments.is_empty() =>
            {
                WriteCapability::AcknowledgedCreate
            }
            ChangeKind::Create if grant.allows_create_attachments() => {
                WriteCapability::AcknowledgedMultipartCreate
            }
            ChangeKind::Edit | ChangeKind::Rename => grant
                .conditional_edit
                .map_or(WriteCapability::Unavailable, WriteCapability::ConditionalUpdate),
            ChangeKind::Move if grant.allows_move() => WriteCapability::ConditionalUpdate(
                crate::send_engine::AttachmentCapability::Unavailable,
            ),
            _ => WriteCapability::Unavailable,
        }
    }

    fn preflight(
        &mut self,
        baseline: &RemoteRevision,
    ) -> Result<Option<RemoteRevision>, Self::Failure> {
        if self.control.is_paused() {
            return Err(TransportError::Paused);
        }
        let (notebook_id, snapshot, move_destination) = match self.prepared.as_ref() {
            Some(PreparedWrite::Edit(edit)) => (self.scope.notebook_id(), &edit.snapshot, None),
            Some(PreparedWrite::Move { origin, snapshot, approval, .. }) => (
                origin.notebook_id.as_str(),
                snapshot,
                Some(approval.destination.notebook_id.as_str()),
            ),
            _ => return Err(TransportError::NoPreparedWrite),
        };
        let current =
            match self.active_detail(notebook_id, &baseline.object_id, &baseline.notebook_id) {
                Err(TransportError::Session(error))
                    if error.is_note_not_found()
                        || matches!(
                            error.kind(),
                            ErrorKind::AccessDenied | ErrorKind::InvalidNoteDetail
                        ) =>
                {
                    return Err(TransportError::WriteBlocked(
                        LocalPendingReason::PreflightNoteUnavailable,
                    ));
                }
                result => result?,
            };
        if self.control.is_paused() {
            return Err(TransportError::Paused);
        }
        let Some(current) = current else { return Ok(None) };
        let unchanged =
            ["object_id", "parent_id", "ver", "title", "content", "attachment", "attachments"]
                .iter()
                .all(|field| current.raw.get(field) == snapshot.get(field))
                && (self.expected_tags.is_none()
                    || current.raw.get(TAG_FIELD) == snapshot.get(TAG_FIELD));
        if unchanged {
            let denied_reason = if move_destination.is_some() {
                LocalPendingReason::MovePermissionChanged
            } else {
                LocalPendingReason::EditPermissionChanged
            };
            self.check_write_permissions(notebook_id, move_destination, denied_reason)?;
        }
        Ok(unchanged.then(|| revision(&current)))
    }

    fn submit(&mut self, operation: &Operation) -> Result<Submission, Self::Failure> {
        if self.control.is_paused() {
            return Ok(Submission::NotSent);
        }
        let (SessionScope::Write(grant), Some(prepared)) = (self.scope, self.prepared.take())
        else {
            self.unsent_error = Some(TransportError::NoPreparedWrite);
            return Ok(Submission::NotSent);
        };
        if let Err(error) = self.check_submission(&prepared, operation) {
            self.unsent_error = Some(error);
            return Ok(Submission::NotSent);
        }
        let edit = match prepared {
            PreparedWrite::Edit(edit) => edit,
            PreparedWrite::Move { submission, approval, origin, .. } => {
                let sent = self.session.submit_conditional_move_with_gate(
                    (origin, &approval.origin.notebook_id),
                    (grant, &approval.destination.notebook_id),
                    self.source(),
                    &submission.request,
                    || !self.control.is_paused(),
                )?;
                return Ok(if sent { Submission::Acknowledged } else { Submission::NotSent });
            }
            PreparedWrite::Create { submission, files, mapping, .. } => {
                if files.is_empty() {
                    return Ok(self.session.submit_create_with_gate(
                        grant,
                        self.source(),
                        &mapping.notebook_id,
                        &submission.request,
                        || !self.control.is_paused(),
                    )?);
                }
                let files = self.track_files(files, operation);
                return Ok(self.session.submit_multipart_create_with_gate(
                    grant,
                    self.source(),
                    &mapping.notebook_id,
                    &submission.request,
                    files,
                    || !self.control.is_paused(),
                )?);
            }
        };
        let files = self.track_files(edit.files, operation);
        let sent = self.session.submit_conditional_edit_with_gate(
            grant,
            self.source(),
            &operation.change.notebook_id,
            &edit.submission.request,
            files,
            || !self.control.is_paused(),
        );
        match sent {
            Ok(true) => Ok(Submission::Acknowledged),
            Ok(false) => Ok(Submission::NotSent),
            Err(error)
                if error.is_conditional_edit_conflict()
                    && operation.uploaded_attachments.is_empty() =>
            {
                Ok(Submission::BaseRejected)
            }
            Err(error) => Err(error.into()),
        }
    }

    fn read_back(&mut self, lookup: Lookup<'_>) -> Result<Option<Observation>, Self::Failure> {
        if self.control.is_paused() {
            return Ok(None);
        }
        let Lookup::Object { notebook_id, object_id } = lookup else { return Ok(None) };
        let allowed_notebook = self.scope.notebook_id();
        if notebook_id != allowed_notebook {
            return Ok(None);
        }
        if let Some((store, id, kind)) = self.readback_checkpoint {
            let cached = match kind {
                CheckpointKind::Create => create_checkpoint::pending_observation(
                    store,
                    self.source(),
                    id,
                    notebook_id,
                    object_id,
                )?,
                CheckpointKind::Move
                | CheckpointKind::BoundEdit
                | CheckpointKind::MultipartCreate => move_checkpoint::pending_observation(
                    store,
                    self.source(),
                    id,
                    notebook_id,
                    object_id,
                )?,
            };
            if cached.is_some() {
                return Ok(cached);
            }
        }
        let Some(note) = self.active_detail(allowed_notebook, object_id, notebook_id)? else {
            return Ok(None);
        };
        if self.expected_tags.as_ref().is_some_and(|tags| !matches_path_tags(&note.raw, tags)) {
            return Ok(None);
        }
        let attachment_names = synology::read_attachment_names(&note.raw)?;
        let Some(attachments) = self.download_readback_files(&note)? else { return Ok(None) };
        if self.control.is_paused() {
            return Ok(None);
        }
        self.session.confirm_detail(&note)?;
        let observation = Observation {
            remote: revision(&note),
            content: ExpectedReadBack {
                notebook_id: note.summary.parent_id.clone(),
                title: note.summary.title.clone(),
                body_digest: blake3::hash(note.html.as_bytes()).to_hex().to_string(),
                attachments,
                disposition: RemoteDisposition::Active,
            },
            located_by_operation: None,
            attachment_names,
        };
        if let Some((store, id, kind)) = self.readback_checkpoint {
            match kind {
                CheckpointKind::Create if observation.content.attachments.is_empty() => {
                    create_checkpoint::persist_verified(
                        store,
                        self.source(),
                        id,
                        &note.raw,
                        &observation,
                    )?;
                }
                CheckpointKind::Move
                | CheckpointKind::BoundEdit
                | CheckpointKind::MultipartCreate => move_checkpoint::persist_verified(
                    store,
                    self.source(),
                    id,
                    &note.raw,
                    &observation,
                )?,
                CheckpointKind::Create => {}
            }
        }
        Ok(Some(observation))
    }
}

fn revision(note: &NoteDetail) -> RemoteRevision {
    RemoteRevision {
        notebook_id: note.summary.parent_id.clone(),
        object_id: note.summary.object_id.clone(),
        version: note.summary.version.clone(),
    }
}

fn stage_file(store: &Store, digest: &str) -> Result<WriteAttachment, store::Error> {
    let mut file = store.stage_object()?;
    store.copy_object(digest, &mut file)?;
    let length = file.as_file().metadata()?.len();
    file.seek(SeekFrom::Start(0))?;
    Ok(WriteAttachment { reader: Box::new(file), length })
}
