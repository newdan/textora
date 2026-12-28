use std::io::{self, Seek, SeekFrom};
use std::path::PathBuf;

use serde_json::Value;

use crate::engine::{Baseline, create_candidate_path};
use crate::outbound_projection::{PreparedSubmission, matches_path_tags};
use crate::outbox::{
    ChangeKind, ExpectedReadBack, MoveApproval, Observation, Operation, RemoteDisposition,
    RemoteRevision, UploadedAttachment,
};
use crate::send_engine::{Lookup, Submission, Transport, WriteCapability};
use crate::store::{self, Mapping, Source, Store};
use crate::synology::write_contract::{CandidateRequest, TAG_FIELD};
use crate::synology::{
    self, ErrorKind, NoteDetail, NoteDisposition, NotebookAccess, NotebookKind, WriteAttachment,
};

use super::{LocalPendingReason, WriteGrant, create_checkpoint, move_checkpoint, upload_progress};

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
    dispatch: &'session super::WriteDispatch<'session>,
    operation: &'session Operation,
    grant: Option<&'session WriteGrant>,
    prepared: Option<PreparedWrite<'session, 'revision>>,
    expected_tags: Option<Vec<String>>,
    unsent_error: Option<TransportError>,
}

#[derive(Clone, Copy)]
enum CheckpointKind {
    PlainCreate,
    Move,
    Repairable,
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

struct PreparedWrite<'session, 'revision> {
    target: PreparedTarget<'session>,
    request: CandidateRequest<'revision>,
    files: Vec<WriteAttachment>,
}

enum PreparedTarget<'a> {
    Edit { snapshot: Value, baseline: &'a Baseline },
    Move { snapshot: Value, approval: &'a MoveApproval, origin: &'a WriteGrant },
    Create { mapping: &'a Mapping, path: PathBuf },
}

impl<'session, 'revision> SessionWriteTransport<'session, 'revision> {
    pub(super) fn read_only(
        dispatch: &'session super::WriteDispatch<'session>,
        operation: &'session Operation,
        expected_tags: Option<Vec<String>>,
    ) -> Self {
        Self { dispatch, operation, grant: None, prepared: None, expected_tags, unsent_error: None }
    }

    pub(super) fn prepare(
        dispatch: &'session super::WriteDispatch<'session>,
        operation: &'session Operation,
        grant: &'session WriteGrant,
        target: WriteTarget<'session>,
        submission: PreparedSubmission<'revision>,
    ) -> Result<(Self, ExpectedReadBack), store::Error> {
        let store = dispatch.job.store;
        let PreparedSubmission { request, expected, file_digests } = submission;
        let expected_tags =
            request.parameters().get(TAG_FIELD).cloned().map(serde_json::from_value).transpose()?;
        let snapshot = |base: &Baseline| -> Result<Value, store::Error> {
            Ok(serde_json::from_slice(&store.object(&base.metadata)?)?)
        };
        let target = match target {
            WriteTarget::Edit { baseline, .. } => {
                PreparedTarget::Edit { snapshot: snapshot(baseline)?, baseline }
            }
            WriteTarget::Create { mapping, path } => PreparedTarget::Create { mapping, path },
            WriteTarget::Move { baseline, approval, origin } => {
                PreparedTarget::Move { snapshot: snapshot(baseline)?, approval, origin }
            }
        };
        let files = file_digests
            .into_iter()
            .map(|digest| stage_file(store, digest))
            .collect::<Result<_, _>>()?;
        let transport = Self {
            grant: Some(grant),
            prepared: Some(PreparedWrite { target, request, files }),
            ..Self::read_only(dispatch, operation, expected_tags)
        };
        Ok((transport, expected))
    }

    fn checkpoint(&self) -> Option<CheckpointKind> {
        let change = &self.operation.change;
        match change.kind {
            ChangeKind::Create if change.revision.attachments.is_empty() => {
                Some(CheckpointKind::PlainCreate)
            }
            ChangeKind::Move => Some(CheckpointKind::Move),
            ChangeKind::Edit | ChangeKind::Rename | ChangeKind::Create => {
                Some(CheckpointKind::Repairable)
            }
            _ => None,
        }
    }

    fn notebook_id(&self) -> &str {
        self.grant.map_or(&self.operation.change.notebook_id, |grant| &grant.notebook_id)
    }

    pub(super) fn take_unsent_error(&mut self) -> Option<TransportError> {
        self.unsent_error.take()
    }

    fn check_submission(
        &self,
        prepared: &PreparedWrite<'session, 'revision>,
        operation: &Operation,
    ) -> Result<(), TransportError> {
        let job = self.dispatch.job;
        let (store, catalog) = (job.store, job.catalog);
        let local_path_matches = match &prepared.target {
            PreparedTarget::Edit { baseline, .. } => {
                if !super::plain_bound_note(catalog, store, baseline, operation)? {
                    return Err(TransportError::WriteBlocked(LocalPendingReason::LocalNoteChanged));
                }
                true
            }
            PreparedTarget::Move { approval, .. } => {
                super::plain_move_note(catalog, store, operation.note_id, approval)?
            }
            PreparedTarget::Create { path, mapping } => {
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
                current.is_some_and(|path_now| {
                    prepared.files.is_empty() || path_now.parent() == path.parent()
                })
            }
        };
        if self.dispatch.job.control.is_paused() {
            return Err(TransportError::Paused);
        }
        if !local_path_matches {
            return Err(TransportError::WriteBlocked(LocalPendingReason::NotReady));
        }
        if self
            .dispatch
            .write_permit
            .is_none_or(|permit| !permit.authorize_submission(store, self.source()))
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
        match self.dispatch.job.session.note(object_id, notebook_id) {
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
        let notebooks = self.dispatch.job.session.notebooks()?;
        if self.dispatch.job.control.is_paused() {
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
        let store = self.dispatch.job.store;
        let mut missing = if matches!(self.checkpoint(), Some(CheckpointKind::Repairable)) {
            move_checkpoint::missing_submission_originals(
                store,
                self.source(),
                self.operation.id,
                &revision(note),
            )?
        } else {
            Default::default()
        };
        let mut attachments = Vec::with_capacity(note.attachments.len());
        for file in &note.attachments {
            if self.dispatch.job.control.is_paused() {
                return Ok(None);
            }
            let transfer = if !missing.is_empty() {
                let mut staged = store.stage_object()?;
                let transfer =
                    self.dispatch.job.session.download_attachment(note, file, &mut staged)?;
                // Only restore an immutable object with a digest from the durable submission.
                if missing.remove(&transfer.digest) {
                    let (digest, _) = store.commit_object(staged)?;
                    if digest != transfer.digest {
                        return Err(store::Error::InvalidObject.into());
                    }
                }
                transfer
            } else {
                self.dispatch.job.session.download_attachment(note, file, &mut io::sink())?
            };
            attachments.push(UploadedAttachment {
                file_id: file.file_id.clone(),
                reference: file.reference.clone(),
                digest: transfer.digest,
            });
        }
        Ok(Some(attachments))
    }
}

impl Transport for SessionWriteTransport<'_, '_> {
    type Failure = TransportError;

    fn source(&self) -> &Source {
        self.grant.map_or(self.dispatch.job.source, |grant| &grant.source)
    }

    fn capability(&self, operation: &Operation) -> WriteCapability {
        let Some(grant) = self.grant else {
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
        if self.dispatch.job.control.is_paused() {
            return Err(TransportError::Paused);
        }
        let (notebook_id, snapshot, move_destination) =
            match self.prepared.as_ref().map(|write| &write.target) {
                Some(PreparedTarget::Edit { snapshot, .. }) => (self.notebook_id(), snapshot, None),
                Some(PreparedTarget::Move { origin, snapshot, approval, .. }) => (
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
        if self.dispatch.job.control.is_paused() {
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
        if self.dispatch.job.control.is_paused() {
            return Ok(Submission::NotSent);
        }
        let (Some(grant), Some(prepared)) = (self.grant, self.prepared.take()) else {
            self.unsent_error = Some(TransportError::NoPreparedWrite);
            return Ok(Submission::NotSent);
        };
        if let Err(error) = self.check_submission(&prepared, operation) {
            self.unsent_error = Some(error);
            return Ok(Submission::NotSent);
        }
        let PreparedWrite { target, request, mut files } = prepared;
        let job = self.dispatch.job;
        if let Some(observe) = job.observe.upload_observer() {
            files = upload_progress::track(files, operation, observe);
        }
        let gate = || !job.control.is_paused();
        let sent = match target {
            PreparedTarget::Move { approval, origin, .. } => {
                let sent = job.session.submit_conditional_move_with_gate(
                    (origin, &approval.origin.notebook_id),
                    (grant, &approval.destination.notebook_id),
                    self.source(),
                    &request,
                    gate,
                )?;
                return Ok(if sent { Submission::Acknowledged } else { Submission::NotSent });
            }
            PreparedTarget::Create { mapping, .. } => {
                return Ok(job.session.submit_create_with_gate(
                    grant,
                    self.source(),
                    &mapping.notebook_id,
                    &request,
                    files,
                    gate,
                )?);
            }
            PreparedTarget::Edit { .. } => job.session.submit_conditional_edit_with_gate(
                grant,
                self.source(),
                &operation.change.notebook_id,
                &request,
                files,
                gate,
            ),
        };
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
        if self.dispatch.job.control.is_paused() {
            return Ok(None);
        }
        let Lookup::Object { notebook_id, object_id } = lookup else { return Ok(None) };
        let allowed_notebook = self.notebook_id();
        if notebook_id != allowed_notebook {
            return Ok(None);
        }
        let store = self.dispatch.job.store;
        let id = self.operation.id;
        let checkpoint = self.checkpoint();
        if let Some(kind) = checkpoint {
            let load = match kind {
                CheckpointKind::PlainCreate => create_checkpoint::pending_observation,
                CheckpointKind::Move | CheckpointKind::Repairable => {
                    move_checkpoint::pending_observation
                }
            };
            if let Some(cached) = load(store, self.source(), id, notebook_id, object_id)? {
                return Ok(Some(cached));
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
        if self.dispatch.job.control.is_paused() {
            return Ok(None);
        }
        self.dispatch.job.session.confirm_detail(&note)?;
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
        if let Some(kind) = checkpoint {
            let persist = match kind {
                CheckpointKind::PlainCreate if observation.content.attachments.is_empty() => {
                    create_checkpoint::persist_verified
                }
                CheckpointKind::PlainCreate => return Ok(Some(observation)),
                CheckpointKind::Move | CheckpointKind::Repairable => {
                    move_checkpoint::persist_verified
                }
            };
            persist(store, self.source(), id, &note.raw, &observation)?;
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
