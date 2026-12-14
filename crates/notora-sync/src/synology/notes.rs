use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::session::{NOTE_API, NOTEBOOK_API, Session, SidFormat};
use super::write_contract::TAG_FIELD;
use super::{Call, DiagnosticCount, DiagnosticOperation, Error, ErrorKind, required_string};

mod attachment_hint;
pub(crate) use attachment_hint::ArchiveEvidence;
pub use attachment_hint::AttachmentManifestHint;

const PAGE_SIZE: usize = 100;
const MAX_LIST_ROWS: usize = 1_000_000;
const NOTEBOOK_LIST: &str = "Note Station notebook list";
const NOTE_LIST: &str = "Note Station note list";
const NOTE_DETAIL: &str = "Note Station note detail";
const OBJECT_NOT_FOUND: i64 = 1008;
const NOTE_STATION_OBJECT_NOT_FOUND: i64 = 1048;
const NOTE_NOT_FOUND: i64 = 1054;

impl Error {
    fn invalid_note_detail(self) -> Self {
        Self { kind: ErrorKind::InvalidNoteDetail, ..self }
    }

    pub(crate) fn is_note_not_found(&self) -> bool {
        self.operation() == NOTE_DETAIL
            && matches!(
                self.code(),
                Some(OBJECT_NOT_FOUND | NOTE_STATION_OBJECT_NOT_FOUND | NOTE_NOT_FOUND)
            )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotebookKind {
    Standard,
    Smart,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotebookAccess {
    Unknown,
    ReadOnly,
    ReadWrite,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notebook {
    pub object_id: String,
    pub title: String,
    pub kind: NotebookKind,
    pub access: NotebookAccess,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteDisposition {
    Active,
    Encrypted,
    Recycled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteSummary {
    pub object_id: String,
    pub parent_id: String,
    pub version: String,
    pub title: String,
    pub disposition: NoteDisposition,
}

#[derive(Debug)]
pub struct NoteDetail {
    pub summary: NoteSummary,
    pub html: String,
    pub attachments: Vec<Attachment>,
    pub raw: Value,
    pub(super) version_parameter: String,
    pub(super) session_identity: Arc<()>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub file_id: String,
    pub reference: String,
    pub name: String,
    pub size: Option<u64>,
    pub content_type: Option<String>,
    pub sha256: Option<String>,
    pub md5: Option<String>,
}

impl Notebook {
    fn read(record: &Value) -> Result<Self, Error> {
        let smart = optional_boolean(record, "is_smart", NOTEBOOK_LIST)?
            || optional_boolean(record, "smart", NOTEBOOK_LIST)?
            || record.get("type").and_then(Value::as_str) == Some("smart");
        let permissions = record.get("perm").or_else(|| record.get("permission"));
        let access = match permissions.and_then(Value::as_str) {
            Some("ro" | "read" | "read_only" | "readonly") => NotebookAccess::ReadOnly,
            Some("rw" | "write" | "read_write" | "readwrite" | "owner") => {
                NotebookAccess::ReadWrite
            }
            _ => NotebookAccess::Unknown,
        };
        Ok(Self {
            object_id: required_string(record, "object_id", NOTEBOOK_LIST)?,
            title: title(record, NOTEBOOK_LIST)?,
            kind: if smart { NotebookKind::Smart } else { NotebookKind::Standard },
            access,
        })
    }
}

impl NoteSummary {
    fn read(record: &Value, operation: &'static str) -> Result<Self, Error> {
        let disposition = if optional_boolean(record, "encrypt", operation)? {
            NoteDisposition::Encrypted
        } else if optional_boolean(record, "recycle", operation)? {
            NoteDisposition::Recycled
        } else {
            NoteDisposition::Active
        };
        Ok(Self {
            object_id: required_string(record, "object_id", operation)?,
            parent_id: required_string(record, "parent_id", operation)?,
            version: version(record, operation)?,
            title: title(record, operation)?,
            disposition,
        })
    }
}

fn optional_boolean(
    record: &Value,
    field: &'static str,
    operation: &'static str,
) -> Result<bool, Error> {
    match record.get(field) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(Value::String(value)) if value == "true" || value == "1" => Ok(true),
        Some(Value::String(value)) if value == "false" || value == "0" => Ok(false),
        Some(Value::Number(value)) if value.as_u64() == Some(1) => Ok(true),
        Some(Value::Number(value)) if value.as_u64() == Some(0) => Ok(false),
        _ => Err(Error::protocol(operation, field)),
    }
}

fn title(record: &Value, operation: &'static str) -> Result<String, Error> {
    record
        .get("title")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .ok_or_else(|| Error::protocol(operation, "missing title"))
}

fn version(record: &Value, operation: &'static str) -> Result<String, Error> {
    match record.get("ver") {
        Some(Value::String(value)) if !value.is_empty() => Ok(value.clone()),
        Some(Value::Number(value)) if value.is_i64() || value.is_u64() => Ok(value.to_string()),
        _ => Err(Error::protocol(operation, "missing or invalid note version")),
    }
}

impl Session {
    pub fn notebooks(&self) -> Result<Vec<Notebook>, Error> {
        let version = self.capabilities().notebook.selected_version;
        let call = Call::new(NOTEBOOK_API, version, "list", NOTEBOOK_LIST);
        self.observe(
            DiagnosticOperation::NotebookList,
            || self.list(call, "notebooks", Notebook::read),
            |notebooks| Some(notebook_access_counts(notebooks)),
        )
    }

    pub fn notes(&self) -> Result<Vec<NoteSummary>, Error> {
        self.list_notes(|row| NoteSummary::read(row, NOTE_LIST))
    }

    pub(crate) fn notes_with_attachment_hints(
        &self,
    ) -> Result<Vec<(NoteSummary, Option<AttachmentManifestHint>)>, Error> {
        self.list_notes(|row| {
            let summary = NoteSummary::read(row, NOTE_LIST)?;
            let hint = if summary.disposition == NoteDisposition::Active {
                AttachmentManifestHint::from_listing(row)
            } else {
                None
            };
            Ok((summary, hint))
        })
    }

    fn list_notes<Row>(
        &self,
        parse_row: impl Fn(&Value) -> Result<Row, Error>,
    ) -> Result<Vec<Row>, Error> {
        let version = self.capabilities().note.selected_version;
        let call = Call::new(NOTE_API, version, "list", NOTE_LIST);
        self.observe(
            DiagnosticOperation::NoteList,
            || self.list(call, "notes", parse_row),
            |notes| Some(DiagnosticCount::Notes(notes.len())),
        )
    }

    pub fn note(&self, object_id: &str, parent_id: &str) -> Result<NoteDetail, Error> {
        self.observe(
            DiagnosticOperation::NoteDetail,
            || self.read_note_detail(object_id, parent_id),
            |detail| Some(DiagnosticCount::Attachments(detail.attachments.len())),
        )
    }

    /// A missing list entry is only confirmed as recycled by an explicit detail response.
    pub(crate) fn recycled_summary(&self, object_id: &str) -> Result<Option<NoteSummary>, Error> {
        self.observe(
            DiagnosticOperation::NoteDetail,
            || {
                let raw = match self.request_note_detail(object_id) {
                    Ok(raw) => raw,
                    Err(error)
                        if error.kind() == ErrorKind::AccessDenied || error.is_note_not_found() =>
                    {
                        return Ok(None);
                    }
                    Err(error) => return Err(error),
                };
                let summary =
                    NoteSummary::read(&raw, NOTE_DETAIL).map_err(Error::invalid_note_detail)?;
                if summary.object_id != object_id {
                    return Err(Error::new(
                        ErrorKind::RemoteChanged,
                        NOTE_DETAIL,
                        "note identity changed",
                    ));
                }
                Ok((summary.disposition == NoteDisposition::Recycled).then_some(summary))
            },
            |_| None,
        )
    }

    pub(super) fn read_note_detail(
        &self,
        object_id: &str,
        parent_id: &str,
    ) -> Result<NoteDetail, Error> {
        let raw = self.request_note_detail(object_id)?;
        let summary = NoteSummary::read(&raw, NOTE_DETAIL).map_err(Error::invalid_note_detail)?;
        if summary.object_id != object_id || summary.parent_id != parent_id {
            return Err(Error::new(
                ErrorKind::RemoteChanged,
                NOTE_DETAIL,
                "note identity or notebook changed",
            ));
        }
        let version_parameter = raw
            .get("ver")
            .ok_or_else(|| {
                Error::new(ErrorKind::InvalidNoteDetail, NOTE_DETAIL, "missing note version")
            })?
            .to_string();
        let session_identity = self.identity.clone();
        if summary.disposition != NoteDisposition::Active {
            return Ok(NoteDetail {
                summary,
                html: String::new(),
                attachments: vec![],
                raw: Value::Null,
                session_identity,
                version_parameter,
            });
        }
        let html = raw
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                Error::new(ErrorKind::InvalidNoteDetail, NOTE_DETAIL, "missing HTML content")
            })?
            .to_owned();
        let attachments = read_attachments(&raw).map_err(Error::invalid_note_detail)?;
        Ok(NoteDetail { summary, html, attachments, raw, session_identity, version_parameter })
    }

    fn request_note_detail(&self, object_id: &str) -> Result<Value, Error> {
        let capability = &self.capabilities().note;
        let call = Call::new(NOTE_API, capability.selected_version, "get", NOTE_DETAIL);
        let encoded_id = json!(object_id).to_string();
        let path = capability.routed_path(NOTE_API);
        self.json_request(&path, call, &[("object_id", &encoded_id)], SidFormat::Plain)
    }

    fn list<Row>(
        &self,
        call: Call,
        collection: &str,
        parse_row: impl Fn(&Value) -> Result<Row, Error>,
    ) -> Result<Vec<Row>, Error> {
        let mut result = Vec::new();
        let mut seen = HashSet::new();
        let mut expected_total = None;
        loop {
            let offset = result.len();
            let page = self.list_page(call, offset, PAGE_SIZE)?;
            let (total, rows) = read_page(&page, call, collection)?;
            if *expected_total.get_or_insert(total) != total
                || offset + rows.len() > total
                || (rows.is_empty() && offset < total)
            {
                return Err(Error::protocol(call.operation, "incomplete or unstable pagination"));
            }
            for row in rows {
                if !seen.insert(required_string(row, "object_id", call.operation)?) {
                    return Err(Error::protocol(call.operation, "object repeated across pages"));
                }
                result.push(parse_row(row)?);
            }
            if result.len() == total {
                return Ok(result);
            }
        }
    }
}

fn notebook_access_counts(notebooks: &[Notebook]) -> DiagnosticCount {
    let mut read_only = 0;
    let mut read_write = 0;
    let mut unknown = 0;
    for notebook in notebooks {
        match notebook.access {
            NotebookAccess::ReadOnly => read_only += 1,
            NotebookAccess::ReadWrite => read_write += 1,
            NotebookAccess::Unknown => unknown += 1,
        }
    }
    DiagnosticCount::Notebooks { total: notebooks.len(), read_only, read_write, unknown }
}

fn read_page<'a>(
    page: &'a Value,
    call: Call,
    collection: &str,
) -> Result<(usize, &'a [Value]), Error> {
    let total = page
        .get("total")
        .and_then(Value::as_u64)
        .and_then(|total| usize::try_from(total).ok())
        .filter(|total| *total <= MAX_LIST_ROWS)
        .ok_or_else(|| Error::protocol(call.operation, "missing or invalid list total"))?;
    let rows = match page.get(collection) {
        Some(Value::Array(rows)) => rows.as_slice(),
        None if total == 0 => &[],
        _ => return Err(Error::protocol(call.operation, "missing or malformed list rows")),
    };
    Ok((total, rows))
}

/// The official client uses this field for the complete list of tag names.
pub(crate) fn note_tag_names(detail: &Value) -> Option<Vec<&str>> {
    detail
        .get(TAG_FIELD)?
        .as_array()?
        .iter()
        .map(|tag| tag.as_str().filter(|name| !name.is_empty()))
        .collect()
}

pub(crate) fn read_attachments(detail: &Value) -> Result<Vec<Attachment>, Error> {
    let mut references = HashSet::new();
    let rows = attachment_rows(detail.get("attachment").or_else(|| detail.get("attachments")))?;
    let mut attachments = Vec::with_capacity(rows.len());
    for (file_id, row) in rows {
        let attachment = Attachment::read(file_id, row)?;
        if !attachment.reference.is_empty() && !references.insert(attachment.reference.clone()) {
            return Err(Error::protocol(NOTE_DETAIL, "repeated attachment reference"));
        }
        attachments.push(attachment);
    }
    Ok(attachments)
}

/// Read only filenames explicitly supplied by the server for an attachment ID.
pub(crate) fn read_attachment_names(detail: &Value) -> Result<BTreeMap<String, String>, Error> {
    let primary = detail.get("attachment");
    let alternate = detail.get("attachments");
    let read_names = |manifest| reported_names(manifest).map_err(Error::invalid_note_detail);
    let names = read_names(primary.or(alternate))?;
    if primary.is_some() && alternate.is_some() && read_names(alternate)? != names {
        return Err(Error::new(
            ErrorKind::InvalidNoteDetail,
            NOTE_DETAIL,
            "contradictory attachment names",
        ));
    }
    Ok(names)
}

fn reported_names(manifest: Option<&Value>) -> Result<BTreeMap<String, String>, Error> {
    let mut names = BTreeMap::new();
    for (file_id, row) in attachment_rows(manifest)? {
        let file_id = attachment_id(file_id, row)?;
        if let Some(name) = reported_name(row)
            && names.insert(file_id, name.to_owned()).is_some_and(|previous| previous != name)
        {
            return Err(Error::protocol(NOTE_DETAIL, "contradictory attachment names"));
        }
    }
    Ok(names)
}

fn attachment_rows(manifest: Option<&Value>) -> Result<Vec<(Option<&str>, &Value)>, Error> {
    match manifest {
        None | Some(Value::Null) => Ok(vec![]),
        Some(Value::Array(rows)) => Ok(rows.iter().map(|row| (None, row)).collect()),
        Some(Value::Object(by_file)) => {
            Ok(by_file.iter().map(|(id, row)| (Some(id.as_str()), row)).collect())
        }
        _ => Err(Error::protocol(NOTE_DETAIL, "invalid attachment list")),
    }
}

fn reported_name(row: &Value) -> Option<&str> {
    row.get("name")
        .or_else(|| row.get("file_name"))
        .or_else(|| row.get("filename"))
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
}

impl Attachment {
    fn read(file_id: Option<&str>, row: &Value) -> Result<Self, Error> {
        let file_id = attachment_id(file_id, row)?;
        let name = reported_name(row).unwrap_or(&file_id).to_owned();
        let reference = row.get("ref").and_then(Value::as_str).unwrap_or_default().to_owned();
        let size = match row.get("size") {
            None | Some(Value::Null) => None,
            Some(value) => Some(
                value
                    .as_u64()
                    .or_else(|| value.as_str()?.parse().ok())
                    .ok_or_else(|| Error::protocol(NOTE_DETAIL, "invalid attachment size"))?,
            ),
        };
        let content_type = row
            .get("content_type")
            .or_else(|| row.get("mime_type"))
            .or_else(|| row.get("type"))
            .and_then(Value::as_str)
            .filter(|value| value.contains('/'))
            .map(ToOwned::to_owned);
        let sha256 = read_digest(row, "sha256", 64)?;
        let md5 = read_digest(row, "md5", 32)?;
        Ok(Self { file_id, reference, name, size, content_type, sha256, md5 })
    }
}

fn attachment_id(file_id: Option<&str>, row: &Value) -> Result<String, Error> {
    match file_id {
        Some(id)
            if row.is_object()
                && !id.is_empty()
                && row.get("file_id").is_none_or(|value| value.as_str() == Some(id)) =>
        {
            Ok(id.to_owned())
        }
        Some(_) => Err(Error::protocol(NOTE_DETAIL, "invalid keyed attachment")),
        None => required_string(row, "file_id", NOTE_DETAIL),
    }
}

fn read_digest(
    row: &Value,
    field: &'static str,
    hex_characters: usize,
) -> Result<Option<String>, Error> {
    match row.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if value.is_empty() => Ok(None),
        Some(Value::String(value))
            if value.len() == hex_characters
                && value.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
        {
            Ok(Some(value.to_ascii_lowercase()))
        }
        _ => Err(Error::protocol(NOTE_DETAIL, "invalid attachment digest")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn note_tags_distinguish_unreported_names_from_an_explicit_empty_list() {
        let ordinary = json!({"tag": ["工作", "协作@外部"]});
        assert_eq!(note_tag_names(&ordinary), Some(vec!["工作", "协作@外部"]));
        assert_eq!(note_tag_names(&json!({"tag": []})), Some(vec![]));
        assert_eq!(note_tag_names(&json!({"tag": ["工作", {"title": "协作"}]})), None);
        assert_eq!(note_tag_names(&json!({"tag": null})), None);
        assert_eq!(note_tag_names(&json!({})), None);
    }
}
