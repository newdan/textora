//! Request shapes observed in the desktop client. Building a candidate does not send it.

use std::collections::HashSet;

use serde_json::{Map, Value, json};

const NOTE_API: &str = "SYNO.NoteStation.Note";
const NOTE_WRITE_VERSION: u16 = 3;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum InvalidRequest {
    #[error("缺少远端对象标识或版本")]
    MissingIdentity,
    #[error("笔记没有可提交的变更")]
    EmptyEdit,
    #[error("附件文件名或引用无效")]
    InvalidAttachment,
}

pub struct NoteRevision<'a> {
    object_id: &'a str,
    version: Value,
}

impl<'a> NoteRevision<'a> {
    pub fn new(object_id: &'a str, version: Value) -> Result<Self, InvalidRequest> {
        if !valid_revision(object_id, &version) {
            return Err(InvalidRequest::MissingIdentity);
        }
        Ok(Self { object_id, version })
    }
}

#[derive(Default)]
pub struct NoteEdit<'a> {
    pub title: Option<&'a str>,
    pub html: Option<&'a str>,
    pub parent_id: Option<&'a str>,
}

pub struct AttachmentPart<'filename, 'reference> {
    pub filename: &'filename str,
    pub reference: &'reference str,
}

#[derive(Clone, Copy)]
pub struct EditAttachmentPart<'filename, 'reference> {
    pub filename: &'filename str,
    /// Inline reference, or absent for an ordinary attachment.
    pub reference: Option<&'reference str>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct UploadPart<'a> {
    pub field: String,
    pub filename: &'a str,
}

#[derive(Debug)]
pub struct CandidateRequest<'a> {
    method: &'static str,
    parameters: Map<String, Value>,
    files: Vec<UploadPart<'a>>,
}

impl<'a> CandidateRequest<'a> {
    pub fn api(&self) -> &'static str {
        NOTE_API
    }

    pub fn version(&self) -> u16 {
        NOTE_WRITE_VERSION
    }

    pub fn method(&self) -> &'static str {
        self.method
    }

    pub fn parameters(&self) -> &Map<String, Value> {
        &self.parameters
    }

    pub fn files(&self) -> &[UploadPart<'a>] {
        &self.files
    }

    pub(crate) fn has_standalone_attachments(&self) -> bool {
        self.parameters
            .get("attachment")
            .and_then(Value::as_array)
            .is_some_and(|parts| parts.iter().any(|part| part.get("ref").is_none()))
    }
}

pub fn create(
    parent_id: &str,
    title: &str,
    html: &str,
) -> Result<CandidateRequest<'static>, InvalidRequest> {
    require_identity(parent_id)?;
    Ok(CandidateRequest {
        method: "create",
        parameters: Map::from_iter([
            ("parent_id".into(), json!(parent_id)),
            ("title".into(), json!(title)),
            ("content".into(), json!(html)),
            ("encrypt".into(), json!(false)),
            (
                "commit_msg".into(),
                json!({"device": "desktop", "listable": false, "first_version": false}),
            ),
        ]),
        files: Vec::new(),
    })
}

pub(crate) fn create_with_attachments<'a>(
    parent_id: &str,
    title: &str,
    html: &str,
    attachments: &[EditAttachmentPart<'a, '_>],
) -> Result<CandidateRequest<'a>, InvalidRequest> {
    let mut request = create(parent_id, title, html)?;
    let files = append_attachments(&mut request.parameters, attachments)?;
    Ok(CandidateRequest { method: request.method, parameters: request.parameters, files })
}

pub fn edit<'a>(
    revision: &NoteRevision<'_>,
    note_edit: NoteEdit<'_>,
    attachments: &[AttachmentPart<'a, '_>],
) -> Result<CandidateRequest<'a>, InvalidRequest> {
    let parts = attachments
        .iter()
        .map(|part| EditAttachmentPart { filename: part.filename, reference: Some(part.reference) })
        .collect::<Vec<_>>();
    edit_with_attachments(revision, note_edit, &parts)
}

pub fn edit_with_attachments<'a>(
    revision: &NoteRevision<'_>,
    edit: NoteEdit<'_>,
    attachments: &[EditAttachmentPart<'a, '_>],
) -> Result<CandidateRequest<'a>, InvalidRequest> {
    if edit.title.is_none()
        && edit.html.is_none()
        && edit.parent_id.is_none()
        && attachments.is_empty()
    {
        return Err(InvalidRequest::EmptyEdit);
    }
    if let Some(parent_id) = edit.parent_id {
        require_identity(parent_id)?;
    }
    let mut parameters = Map::from_iter([
        ("object_id".into(), json!(revision.object_id)),
        ("ver".into(), revision.version.clone()),
        ("check_conflict".into(), json!(true)),
        ("commit_msg".into(), json!({"device": "desktop"})),
    ]);
    for (key, value) in
        [("title", edit.title), ("content", edit.html), ("parent_id", edit.parent_id)]
    {
        if let Some(value) = value {
            parameters.insert(key.into(), json!(value));
        }
    }
    let files = append_attachments(&mut parameters, attachments)?;
    Ok(CandidateRequest { method: "set", parameters, files })
}

fn append_attachments<'a>(
    parameters: &mut Map<String, Value>,
    attachments: &[EditAttachmentPart<'a, '_>],
) -> Result<Vec<UploadPart<'a>>, InvalidRequest> {
    let mut references = HashSet::new();
    let mut fields = Vec::with_capacity(attachments.len());
    let mut files = Vec::with_capacity(attachments.len());
    for (index, part) in attachments.iter().enumerate() {
        if part.filename.is_empty()
            || part.filename.contains(['/', '\\'])
            || part.filename.chars().any(char::is_control)
        {
            return Err(InvalidRequest::InvalidAttachment);
        }
        let field = format!("attachment_{index}");
        let mut descriptor = Map::from_iter([
            ("action".into(), json!("create")),
            ("format".into(), json!("raw")),
            ("name".into(), json!(field)),
        ]);
        if let Some(reference) = part.reference {
            if reference.trim().is_empty()
                || reference.chars().any(char::is_control)
                || !references.insert(reference)
            {
                return Err(InvalidRequest::InvalidAttachment);
            }
            descriptor.insert("ref".into(), json!(reference));
        }
        fields.push(Value::Object(descriptor));
        files.push(UploadPart { field, filename: part.filename });
    }
    if !fields.is_empty() {
        parameters.insert("attachment".into(), Value::Array(fields));
    }
    Ok(files)
}

pub fn recycle(object_id: &str) -> Result<CandidateRequest<'static>, InvalidRequest> {
    require_identity(object_id)?;
    Ok(CandidateRequest {
        method: "delete",
        parameters: Map::from_iter([
            ("object_id".into(), json!(object_id)),
            ("recycle".into(), json!(true)),
        ]),
        files: Vec::new(),
    })
}

pub fn restore(object_id: &str) -> Result<CandidateRequest<'static>, InvalidRequest> {
    require_identity(object_id)?;
    Ok(CandidateRequest {
        method: "restore",
        parameters: Map::from_iter([("object_id".into(), json!(object_id))]),
        files: Vec::new(),
    })
}

fn require_identity(identity: &str) -> Result<(), InvalidRequest> {
    if identity.trim().is_empty() || identity.chars().any(char::is_control) {
        return Err(InvalidRequest::MissingIdentity);
    }
    Ok(())
}

pub(super) fn valid_revision(object_id: &str, version: &Value) -> bool {
    require_identity(object_id).is_ok()
        && match version {
            Value::Number(number) => number.is_i64() || number.is_u64(),
            Value::String(token) => require_identity(token).is_ok(),
            _ => false,
        }
}
