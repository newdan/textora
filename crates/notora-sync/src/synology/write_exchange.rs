//! Authenticated submission of authorized Note Station writes.

use std::io::Read;
use std::sync::Arc;

use reqwest::blocking::Response;
use reqwest::blocking::multipart::{Form, Part};
use serde_json::Value;
use url::Url;

use crate::diagnostics::{DiagnosticCount, DiagnosticOperation};
use crate::outbox::RemoteRevision;
use crate::send_engine::Submission;
use crate::store::Source;
use crate::write_dispatch::WriteGrant;

use super::super::write_contract::{CandidateRequest, MTIME_FIELD, TAG_FIELD, valid_revision};
use super::super::{Call, Error, ErrorKind, decode_envelope, decode_json, parse_server};
use super::{NOTE_API, Session, SidFormat};

#[cfg(test)]
#[path = "write_exchange/create_tests.rs"]
mod create_tests;
#[cfg(test)]
#[path = "write_exchange/loopback.rs"]
pub(crate) mod loopback;
#[cfg(test)]
#[path = "write_exchange/move_tests.rs"]
mod move_tests;
#[cfg(test)]
#[path = "write_exchange/tests.rs"]
mod tests;

const EDIT_OPERATION: &str = "Note Station conditional edit";
const CREATE_OPERATION: &str = "Note Station note creation";
const MOVE_OPERATION: &str = "Note Station conditional move";
const NOTE_WRITE_VERSION: u16 = 3;
const EDIT_CONFLICT_CODE: i64 = 1064;
const CREATE_FIELD_COUNT: usize = 5;
const MOVE_FIELD_COUNT: usize = 5;
const EDIT_FIELDS: &[&str] = &[
    "object_id",
    "ver",
    "check_conflict",
    "commit_msg",
    "title",
    "content",
    "attachment",
    TAG_FIELD,
    MTIME_FIELD,
];

pub(crate) struct WriteAttachment {
    pub reader: Box<dyn Read + Send>,
    pub length: u64,
}

impl Error {
    pub(crate) fn is_conditional_edit_conflict(&self) -> bool {
        self.kind == ErrorKind::InvalidResponse
            && self.operation == EDIT_OPERATION
            && self.code == Some(EDIT_CONFLICT_CODE)
    }
}

impl Session {
    #[cfg(test)]
    pub(crate) fn create_acceptance_notebook(
        &self,
        source: &Source,
        title: &str,
    ) -> Result<String, Error> {
        use super::super::required_string;
        use super::NOTEBOOK_API;

        let call =
            Call::new(NOTEBOOK_API, 2, "create", "Note Station acceptance notebook creation");
        if !self.matches_write_source(source) || !title.starts_with("Notora 移动验收 ") {
            return Err(Error::new(
                ErrorKind::AccessDenied,
                call.operation,
                "expected a dedicated acceptance notebook",
            ));
        }
        let path = self.capabilities.notebook.routed_path(NOTEBOOK_API);
        let title = serde_json::json!(title).to_string();
        let commit = serde_json::json!({"device": "desktop"}).to_string();
        let reply = self.json_request(
            &path,
            call,
            &[("title", &title), ("commit_msg", &commit)],
            SidFormat::Plain,
        )?;
        Ok(required_string(&reply, "object_id", call.operation)?.to_owned())
    }

    #[cfg(test)]
    pub(crate) fn read_acceptance_recycled_note(
        &self,
        object_id: &str,
        expected_title: &str,
    ) -> Result<super::super::NoteDetail, Error> {
        use super::super::{NoteDisposition, required_string};

        let capability = &self.capabilities().note;
        let call = Call::new(
            NOTE_API,
            capability.selected_version,
            "get",
            "Note Station acceptance recycled detail",
        );
        let encoded_id = serde_json::json!(object_id).to_string();
        let path = capability.routed_path(NOTE_API);
        let raw =
            self.json_request(&path, call, &[("object_id", &encoded_id)], SidFormat::Plain)?;
        let parent = required_string(&raw, "parent_id", call.operation)?;
        let detail = self.read_note_detail(object_id, &parent)?;
        if detail.summary.disposition != NoteDisposition::Recycled
            || detail.summary.title != expected_title
            || !expected_title.starts_with("Notora 写入往返验收 ")
        {
            return Err(Error::new(
                ErrorKind::RemoteChanged,
                call.operation,
                "expected the known synthetic note in the recycle bin",
            ));
        }
        Ok(detail)
    }

    #[cfg(test)]
    pub(crate) fn submit_acceptance_trash_change(
        &self,
        grant: &WriteGrant,
        source: &Source,
        original_notebook: &str,
        note: &super::super::NoteDetail,
        candidate: &CandidateRequest<'_>,
    ) -> Result<(), Error> {
        use super::super::NoteDisposition;

        let parameters = candidate.parameters();
        let valid_transition = match (note.summary.disposition, candidate.method()) {
            (NoteDisposition::Active, "delete") => {
                parameters.len() == 2
                    && parameters.get("recycle") == Some(&Value::Bool(true))
                    && note.summary.parent_id == original_notebook
            }
            (NoteDisposition::Recycled, "restore") => parameters.len() == 1,
            _ => false,
        };
        let call = Call::new(
            NOTE_API,
            candidate.version(),
            candidate.method(),
            "Note Station acceptance trash change",
        );
        if !valid_transition
            || !candidate.files().is_empty()
            || !Arc::ptr_eq(&note.session_identity, &self.identity)
            || parameters.get("object_id").and_then(Value::as_str)
                != Some(note.summary.object_id.as_str())
            || !note.summary.title.starts_with("Notora 写入往返验收 ")
        {
            return Err(Error::new(
                ErrorKind::AccessDenied,
                call.operation,
                "expected a recoverable action on a synthetic acceptance note",
            ));
        }
        let path = self.authorized_write_path(
            grant,
            source,
            original_notebook,
            candidate.version(),
            call.operation,
        )?;
        self.send_write(
            &path,
            (call, None),
            candidate,
            vec![],
            || true,
            |response| decode_envelope(read_write_response(response, call)?, call).map(|_| ()),
        )?
        .ok_or_else(|| Error::protocol(call.operation, "trash change stopped before transmission"))
    }

    /// Both notebook grants must match this session before the parent-only request can start.
    pub(crate) fn submit_conditional_move_with_gate(
        &self,
        origin: (&WriteGrant, &str),
        destination: (&WriteGrant, &str),
        source: &Source,
        candidate: &CandidateRequest<'_>,
        may_start: impl FnOnce() -> bool,
    ) -> Result<bool, Error> {
        let (origin_grant, origin_notebook) = origin;
        let (destination_grant, destination_notebook) = destination;
        if !origin_grant.allows_move() || !destination_grant.allows_move() {
            return Err(Error::new(
                ErrorKind::AccessDenied,
                MOVE_OPERATION,
                "both notebook grants must authorize note moves",
            ));
        }
        let path = self.authorized_write_path(
            origin_grant,
            source,
            origin_notebook,
            candidate.version(),
            MOVE_OPERATION,
        )?;
        self.authorized_write_path(
            destination_grant,
            source,
            destination_notebook,
            candidate.version(),
            MOVE_OPERATION,
        )?;
        check_move_candidate(candidate, origin_notebook, destination_notebook)?;
        self.send_conditional_set(
            &path,
            (MOVE_OPERATION, DiagnosticOperation::NoteMove),
            candidate,
            vec![],
            may_start,
        )
    }

    /// Even a complete revision from the acknowledgement still requires read-back.
    pub(crate) fn submit_create_with_gate(
        &self,
        grant: &WriteGrant,
        source: &Source,
        notebook_id: &str,
        candidate: &CandidateRequest<'_>,
        may_start: impl FnOnce() -> bool,
    ) -> Result<Submission, Error> {
        self.submit_create_request(grant, source, notebook_id, candidate, Vec::new(), may_start)
    }

    pub(crate) fn submit_multipart_create_with_gate(
        &self,
        grant: &WriteGrant,
        source: &Source,
        notebook_id: &str,
        candidate: &CandidateRequest<'_>,
        files: Vec<WriteAttachment>,
        may_start: impl FnOnce() -> bool,
    ) -> Result<Submission, Error> {
        if !grant.allows_create_attachments() {
            return Err(Error::new(
                ErrorKind::AccessDenied,
                CREATE_OPERATION,
                "write grant does not authorize multipart creation",
            ));
        }
        if files.is_empty() {
            return Err(Error::protocol(CREATE_OPERATION, "multipart creation requires originals"));
        }
        self.submit_create_request(grant, source, notebook_id, candidate, files, may_start)
    }

    fn submit_create_request(
        &self,
        grant: &WriteGrant,
        source: &Source,
        notebook_id: &str,
        candidate: &CandidateRequest<'_>,
        files: Vec<WriteAttachment>,
        may_start: impl FnOnce() -> bool,
    ) -> Result<Submission, Error> {
        if !grant.allows_create() {
            return Err(Error::new(
                ErrorKind::AccessDenied,
                CREATE_OPERATION,
                "write grant does not authorize note creation",
            ));
        }
        let path = self.authorized_write_path(
            grant,
            source,
            notebook_id,
            candidate.version(),
            CREATE_OPERATION,
        )?;
        check_create_candidate(candidate, notebook_id, files.len())?;
        let call = Call::new(NOTE_API, candidate.version(), candidate.method(), CREATE_OPERATION);
        let outcome = self.send_write(
            &path,
            (call, Some(DiagnosticOperation::NoteCreate)),
            candidate,
            files,
            may_start,
            |response| self.read_create_reply(response, call, notebook_id),
        )?;
        Ok(outcome.unwrap_or(Submission::NotSent))
    }

    fn read_create_reply(
        &self,
        response: Response,
        call: Call,
        notebook_id: &str,
    ) -> Result<Submission, Error> {
        #[cfg(test)]
        if response.status().is_success()
            && self.discard_create_reply.swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            let mut failure = Error::new(
                ErrorKind::Network,
                CREATE_OPERATION,
                "acceptance test discarded the create response",
            );
            failure.retry_hint = Some(super::super::RetryHint::Network);
            return Err(failure);
        }
        let reply = read_write_response(response, call)?;
        if reply.get("success") != Some(&Value::Bool(true)) {
            return decode_envelope(reply, call).map(|_| Submission::Acknowledged);
        }
        Ok(reply
            .get("data")
            .and_then(|content| create_revision(content, notebook_id))
            .map_or(Submission::Acknowledged, Submission::Revision))
    }

    #[cfg(test)]
    pub(crate) fn probe_multipart_create_for_acceptance(
        &self,
        grant: &WriteGrant,
        source: &Source,
        notebook_id: &str,
        candidate: &CandidateRequest<'_>,
        files: Vec<WriteAttachment>,
    ) -> Result<Option<RemoteRevision>, Error> {
        self.submit_multipart_create_with_gate(grant, source, notebook_id, candidate, files, || {
            true
        })
        .and_then(|submission| match submission {
            Submission::Revision(receipt) => Ok(Some(receipt)),
            Submission::Acknowledged | Submission::NotSent => Ok(None),
            Submission::BaseRejected => Err(Error::protocol(
                CREATE_OPERATION,
                "creation cannot report a rejected edit base",
            )),
        })
    }

    #[cfg(test)]
    pub(crate) fn discard_next_create_reply_for_acceptance(&self) {
        self.discard_create_reply.store(true, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn write_session_identity(&self) -> &Arc<()> {
        &self.identity
    }

    pub(crate) fn note_write_path(&self) -> String {
        self.capabilities.note.routed_path(NOTE_API)
    }

    pub(crate) fn matches_write_source(&self, source: &Source) -> bool {
        let base = &self.client.connection.base;
        base.scheme() == "https"
            && source.account == self.authenticated_account
            && parse_server(&source.server).is_ok_and(|server| {
                server.origin() == base.origin()
                    && request_base_path(&server) == request_base_path(base)
            })
    }

    #[cfg(test)]
    pub(crate) fn submit_conditional_edit(
        &self,
        grant: &WriteGrant,
        source: &Source,
        notebook_id: &str,
        candidate: &CandidateRequest<'_>,
        files: Vec<WriteAttachment>,
    ) -> Result<(), Error> {
        self.submit_conditional_edit_with_gate(grant, source, notebook_id, candidate, files, || {
            true
        })
        .map(|_| ())
    }

    /// The gate is evaluated before handing the write request to the HTTP client.
    /// False means the request was never sent; an error does not establish this.
    pub(crate) fn submit_conditional_edit_with_gate(
        &self,
        grant: &WriteGrant,
        source: &Source,
        notebook_id: &str,
        candidate: &CandidateRequest<'_>,
        files: Vec<WriteAttachment>,
        may_start: impl FnOnce() -> bool,
    ) -> Result<bool, Error> {
        if !grant.allows_edit() {
            return Err(Error::new(
                ErrorKind::AccessDenied,
                EDIT_OPERATION,
                "write grant does not authorize edits",
            ));
        }
        if !candidate.files().is_empty() && !grant.allows_attachments() {
            return Err(Error::new(
                ErrorKind::AccessDenied,
                EDIT_OPERATION,
                "write grant does not authorize attachments",
            ));
        }
        if candidate.has_standalone_attachments() && !grant.allows_standalone_attachments() {
            return Err(Error::new(
                ErrorKind::AccessDenied,
                EDIT_OPERATION,
                "write grant does not authorize standalone attachments",
            ));
        }
        let path = self.authorized_write_path(
            grant,
            source,
            notebook_id,
            candidate.version(),
            EDIT_OPERATION,
        )?;
        check_edit_candidate(candidate, files.len())?;
        self.send_conditional_set(
            &path,
            (EDIT_OPERATION, DiagnosticOperation::NoteEdit),
            candidate,
            files,
            may_start,
        )
    }

    fn send_conditional_set(
        &self,
        path: &str,
        (operation, diagnostic): (&'static str, DiagnosticOperation),
        candidate: &CandidateRequest<'_>,
        files: Vec<WriteAttachment>,
        may_start: impl FnOnce() -> bool,
    ) -> Result<bool, Error> {
        let call = Call::new(NOTE_API, candidate.version(), candidate.method(), operation);
        self.send_write(path, (call, Some(diagnostic)), candidate, files, may_start, |response| {
            decode_envelope(read_write_response(response, call)?, call).map(|_| ())
        })
        .map(|sent| sent.is_some())
    }

    fn authorized_write_path(
        &self,
        grant: &WriteGrant,
        source: &Source,
        notebook_id: &str,
        version: u16,
        operation: &'static str,
    ) -> Result<String, Error> {
        let path = self.note_write_path();
        if !self.matches_write_source(source)
            || !grant.matches_session(self.write_session_identity())
            || !grant.allows(source, notebook_id, &path, version)
        {
            return Err(Error::new(
                ErrorKind::AccessDenied,
                operation,
                "write grant does not authorize this session or notebook",
            ));
        }
        let capability = &self.capabilities.note;
        let advertised_versions = capability.minimum_version..=capability.maximum_version;
        if !capability.advertised || !advertised_versions.contains(&version) {
            return Err(Error::new(
                ErrorKind::ApiUnavailable,
                operation,
                "DSM did not advertise the required write API version",
            ));
        }
        Ok(path)
    }

    fn send_write<T>(
        &self,
        location: &str,
        (call, diagnostic): (Call, Option<DiagnosticOperation>),
        candidate: &CandidateRequest<'_>,
        files: Vec<WriteAttachment>,
        may_start: impl FnOnce() -> bool,
        read_reply: impl FnOnce(Response) -> Result<T, Error>,
    ) -> Result<Option<T>, Error> {
        let mut url = self.client.endpoint(location, call.operation)?;
        let encoded = candidate
            .parameters()
            .iter()
            .map(|(name, value)| (name.as_str(), value.to_string()))
            .collect::<Vec<_>>();
        let fields =
            encoded.iter().map(|(name, value)| (*name, value.as_str())).collect::<Vec<_>>();
        let file_count = files.len();
        self.with_session_fields(call, &[], SidFormat::Plain, |session_fields, token| {
            let version = call.version.to_string();
            let base_fields =
                [("api", call.api), ("method", call.method), ("version", version.as_str())];
            let routing = base_fields.into_iter().chain(session_fields.iter().copied());
            let request = if files.is_empty() {
                let form = routing.chain(fields.iter().copied()).collect::<Vec<_>>();
                self.client.post(url, token).form(&form)
            } else {
                // DSM routes multipart uploads before reading their form body.
                url.query_pairs_mut()
                    .extend_pairs(routing.filter(|(name, _)| *name != "SynoToken"));
                let mut form = fields.into_iter().fold(Form::new(), |form, (key, value)| {
                    form.text(key.to_owned(), value.to_owned())
                });
                for (file, attachment) in candidate.files().iter().zip(files) {
                    let part = Part::reader_with_length(attachment.reader, attachment.length)
                        .file_name(file.filename.to_owned());
                    form = form.part(file.field.clone(), part);
                }
                self.client.post(url, token).multipart(form)
            };
            if !may_start() {
                return Ok(None);
            }
            let exchange = || {
                request
                    .send()
                    .map_err(|error| Error::network(call.operation, &error))
                    .and_then(read_reply)
            };
            match diagnostic {
                Some(diagnostic) => self.observe(diagnostic, exchange, |_| {
                    Some(DiagnosticCount::Attachments(file_count))
                }),
                None => exchange(),
            }
            .map(Some)
        })
    }
}

fn read_write_response(response: Response, call: Call) -> Result<Value, Error> {
    if !response.status().is_success() {
        return Err(Error::http(call.operation, "unconfirmed write HTTP response", &response));
    }
    decode_json(response, call)
}

fn check_create_candidate(
    candidate: &CandidateRequest<'_>,
    notebook_id: &str,
    file_count: usize,
) -> Result<(), Error> {
    let fields = candidate.parameters();
    let valid_attachments = if file_count == 0 {
        !fields.contains_key("attachment")
    } else {
        fields
            .get("attachment")
            .and_then(Value::as_array)
            .is_some_and(|attachments| attachments.len() == file_count)
    };
    let desktop_commit =
        fields.get("commit_msg").and_then(Value::as_object).is_some_and(|commit| {
            commit.len() == 3
                && commit.get("device").and_then(Value::as_str) == Some("desktop")
                && commit.get("listable") == Some(&Value::Bool(false))
                && commit.get("first_version") == Some(&Value::Bool(false))
        });
    if candidate.api() != NOTE_API
        || candidate.method() != "create"
        || candidate.version() != NOTE_WRITE_VERSION
        || candidate.files().len() != file_count
        || !valid_attachments
        || !valid_modification_time(fields)
        || fields.len()
            != CREATE_FIELD_COUNT
                + usize::from(file_count > 0)
                + usize::from(fields.contains_key(MTIME_FIELD))
        || fields.get("parent_id").and_then(Value::as_str) != Some(notebook_id)
        || !fields.get("title").is_some_and(Value::is_string)
        || !fields.get("content").is_some_and(Value::is_string)
        || fields.get("encrypt") != Some(&Value::Bool(false))
        || !desktop_commit
    {
        return Err(Error::protocol(CREATE_OPERATION, "unsupported note creation shape"));
    }
    Ok(())
}

fn create_revision(content: &Value, notebook_id: &str) -> Option<RemoteRevision> {
    if content.get("parent_id").is_some_and(|parent| parent.as_str() != Some(notebook_id)) {
        return None;
    }
    let object_id = content.get("object_id")?.as_str()?;
    let wire_version = content.get("ver")?;
    if !valid_revision(object_id, wire_version) {
        return None;
    }
    let version = match wire_version {
        Value::String(token) => token.clone(),
        number => number.to_string(),
    };
    Some(RemoteRevision {
        notebook_id: notebook_id.to_owned(),
        object_id: object_id.to_owned(),
        version,
    })
}

fn request_base_path(server: &Url) -> &str {
    // Client::endpoint consumes a single empty last segment before appending the API path.
    server.path().strip_suffix('/').unwrap_or(server.path())
}

fn valid_modification_time(fields: &serde_json::Map<String, Value>) -> bool {
    fields.get(MTIME_FIELD).is_none_or(|value| value.as_u64().is_some_and(|seconds| seconds > 0))
}

fn check_edit_candidate(candidate: &CandidateRequest<'_>, file_count: usize) -> Result<(), Error> {
    let fields = candidate.parameters();
    let has_attachments = !candidate.files().is_empty();
    if !has_conditional_identity(candidate)
        || !valid_modification_time(fields)
        || fields.keys().any(|key| !EDIT_FIELDS.contains(&key.as_str()))
        || !(fields.contains_key("title")
            || fields.contains_key("content")
            || fields.contains_key(TAG_FIELD))
        || fields.contains_key("attachment") != has_attachments
        || (has_attachments && !fields.contains_key("content"))
        || candidate.files().len() != file_count
    {
        return Err(Error::protocol(EDIT_OPERATION, "unsupported conditional edit shape"));
    }
    Ok(())
}

fn check_move_candidate(
    candidate: &CandidateRequest<'_>,
    origin: &str,
    destination: &str,
) -> Result<(), Error> {
    let fields = candidate.parameters();
    let desktop_commit =
        fields.get("commit_msg").and_then(Value::as_object).is_some_and(|commit| {
            commit.len() == 1 && commit.get("device").and_then(Value::as_str) == Some("desktop")
        });
    if origin == destination
        || !has_conditional_identity(candidate)
        || !candidate.files().is_empty()
        || fields.len() != MOVE_FIELD_COUNT
        || fields.get("parent_id").and_then(Value::as_str) != Some(destination)
        || !desktop_commit
    {
        return Err(Error::protocol(MOVE_OPERATION, "unsupported conditional move shape"));
    }
    Ok(())
}

fn has_conditional_identity(candidate: &CandidateRequest<'_>) -> bool {
    let fields = candidate.parameters();
    candidate.api() == NOTE_API
        && candidate.method() == "set"
        && candidate.version() == NOTE_WRITE_VERSION
        && fields.get("check_conflict") == Some(&Value::Bool(true))
        && fields
            .get("object_id")
            .and_then(Value::as_str)
            .zip(fields.get("ver"))
            .is_some_and(|(id, version)| valid_revision(id, version))
}
