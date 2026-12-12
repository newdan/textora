use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::sync::Arc;

use reqwest::blocking::Response;
use reqwest::header::CONTENT_TYPE;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use super::notes::{Attachment, NoteDetail, NoteDisposition};
use super::session::{NOTE_API, Session, SidFormat};
use super::{Call, DiagnosticCount, DiagnosticOperation, Error, ErrorKind};

const DOWNLOAD: &str = "Note Station attachment download";
const CONFIRM_REVISION: &str = "Note Station attachment version check";
const CONTENT_PROBE_BYTES: u64 = 4096;
const TRANSFER_BUFFER_BYTES: usize = 64 * 1024;
const HTML_COMMENT_START: &[u8] = b"<!--";
const HTML_DOCTYPE: &[u8] = b"<!doctype html";
const HTML_SIGNATURE_BYTES: usize = HTML_DOCTYPE.len() + 1;
const ORIGINAL_DOWNLOAD_VERSION: u16 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentTransfer {
    pub bytes: u64,
    pub digest: String,
}

impl Session {
    /// Writes to caller-owned staging. The caller can publish the staged bytes after all
    /// downloads complete and `confirm_detail` rechecks the remote version.
    pub fn download_attachment(
        &self,
        note: &NoteDetail,
        attachment: &Attachment,
        destination: &mut impl Write,
    ) -> Result<AttachmentTransfer, Error> {
        self.observe(
            DiagnosticOperation::AttachmentDownload,
            || self.download_confirmed_attachment(note, attachment, destination),
            |transfer| Some(DiagnosticCount::Bytes(transfer.bytes)),
        )
    }

    fn download_confirmed_attachment(
        &self,
        note: &NoteDetail,
        attachment: &Attachment,
        destination: &mut impl Write,
    ) -> Result<AttachmentTransfer, Error> {
        self.check_detail_source(note, DOWNLOAD)?;
        if !note.attachments.contains(attachment) {
            return Err(Error::new(
                ErrorKind::RemoteChanged,
                DOWNLOAD,
                "attachment is absent from confirmed note",
            ));
        }

        let capability = &self.capabilities().note;
        let version = ORIGINAL_DOWNLOAD_VERSION.min(capability.maximum_version);
        let call = Call::new(NOTE_API, version, "download", DOWNLOAD);
        let object_id = json!(note.summary.object_id).to_string();
        let file_id = json!(attachment.file_id).to_string();
        let fields = [
            ("object_id", object_id.as_str()),
            ("ver", note.version_parameter.as_str()),
            ("file_id", file_id.as_str()),
            ("format", r#""raw""#),
            ("mode", r#""download""#),
        ];
        let response =
            self.send(&capability.routed_path(NOTE_API), call, &fields, SidFormat::Plain)?;
        stream_attachment(response, call, attachment, destination)
    }

    pub fn confirm_detail(&self, expected: &NoteDetail) -> Result<(), Error> {
        self.observe(
            DiagnosticOperation::AttachmentVersionCheck,
            || self.verify_detail(expected),
            |_| None,
        )
    }

    fn verify_detail(&self, expected: &NoteDetail) -> Result<(), Error> {
        self.check_detail_source(expected, CONFIRM_REVISION)?;
        let current =
            self.read_note_detail(&expected.summary.object_id, &expected.summary.parent_id)?;
        if current.summary != expected.summary
            || current.version_parameter != expected.version_parameter
            || current.html != expected.html
            || current.attachments != expected.attachments
        {
            return Err(Error::new(
                ErrorKind::RemoteChanged,
                CONFIRM_REVISION,
                "remote note changed during download",
            ));
        }
        Ok(())
    }

    fn check_detail_source(&self, note: &NoteDetail, operation: &'static str) -> Result<(), Error> {
        if !Arc::ptr_eq(&self.identity, &note.session_identity)
            || note.summary.disposition != NoteDisposition::Active
        {
            return Err(Error::new(
                ErrorKind::RemoteChanged,
                operation,
                "no active note detail for this session",
            ));
        }
        Ok(())
    }
}

fn stream_attachment(
    mut response: Response,
    call: Call,
    attachment: &Attachment,
    destination: &mut impl Write,
) -> Result<AttachmentTransfer, Error> {
    if response.status() != reqwest::StatusCode::OK {
        return Err(transfer_error("expected a complete HTTP response"));
    }
    let received_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(media_type)
        .map(str::to_ascii_lowercase);
    let declared_size = response.content_length();
    let mut prefix = Vec::new();
    (&mut response)
        .take(CONTENT_PROBE_BYTES)
        .read_to_end(&mut prefix)
        .map_err(attachment_read_error)?;
    let inspected = inspect_json_response(&prefix, &mut response, attachment, call)?;
    validate_content(&prefix, received_type.as_deref(), attachment)?;
    if attachment.size.zip(declared_size).is_some_and(|(expected, received)| expected != received) {
        return Err(transfer_error("HTTP attachment length differs from the manifest"));
    }
    let reader: Box<dyn Read> = match inspected {
        Some(staged) => Box::new(staged),
        None => match inspect_html_response(&prefix, &mut response, attachment)? {
            Some(staged) => Box::new(staged),
            None => Box::new(prefix.as_slice().chain(response)),
        },
    };
    transfer_original(reader, attachment.size.or(declared_size), attachment, destination)
}

fn transfer_original(
    mut reader: impl Read,
    expected_size: Option<u64>,
    attachment: &Attachment,
    destination: &mut impl Write,
) -> Result<AttachmentTransfer, Error> {
    let mut transfer = TransferState::new(expected_size, attachment);
    let mut buffer = vec![0; TRANSFER_BUFFER_BYTES];
    loop {
        let count = reader.read(&mut buffer).map_err(attachment_read_error)?;
        if count == 0 {
            break;
        }
        transfer.write_chunk(&buffer[..count], destination)?;
    }
    transfer.finish(attachment)
}

fn inspect_json_response(
    prefix: &[u8],
    response: &mut Response,
    attachment: &Attachment,
    call: Call,
) -> Result<Option<tempfile::SpooledTempFile>, Error> {
    let body = response_body_start(prefix);
    if !body.starts_with(b"{") {
        return Ok(None);
    }
    if (prefix.len() as u64) < CONTENT_PROBE_BYTES {
        if let Some(code) = api_error_code(serde_json::from_slice(body))? {
            return Err(Error::api(call, code));
        }
        return Ok(None);
    }

    // Keep an incomplete JSON response outside the workspace until its envelope is checked.
    let mut staged = stage_unclassified_response(prefix, response)?;
    let body_offset = (prefix.len() - body.len()) as u64;
    staged.seek(SeekFrom::Start(body_offset)).map_err(attachment_staging_error)?;
    let code = api_error_code(serde_json::from_reader(BufReader::new(&mut staged)))?;
    staged.rewind().map_err(attachment_staging_error)?;
    if let Some(code) = code {
        let verified = (attachment.sha256.is_some() || attachment.md5.is_some())
            && transfer_original(&mut staged, attachment.size, attachment, &mut io::sink()).is_ok();
        if !verified {
            return Err(Error::api(call, code));
        }
        staged.rewind().map_err(attachment_staging_error)?;
    }
    Ok(Some(staged))
}

#[derive(PartialEq, Eq)]
enum MarkupHead {
    Html,
    Other,
    Incomplete,
}

fn inspect_html_response(
    prefix: &[u8],
    response: &mut Response,
    attachment: &Attachment,
) -> Result<Option<tempfile::SpooledTempFile>, Error> {
    if is_verified_html_original(attachment) {
        return Ok(None);
    }
    let body = response_body_start(prefix);
    let head = markup_head(body.iter().copied().map(Ok)).map_err(attachment_staging_error)?;
    if head == MarkupHead::Html {
        return Err(html_response_error());
    }
    if head != MarkupHead::Incomplete || (prefix.len() as u64) < CONTENT_PROBE_BYTES {
        return Ok(None);
    }

    let mut staged = stage_unclassified_response(prefix, response)?;
    let body_offset = (prefix.len() - body.len()) as u64;
    staged.seek(SeekFrom::Start(body_offset)).map_err(attachment_staging_error)?;
    if markup_head(BufReader::new(&mut staged).bytes()).map_err(attachment_staging_error)?
        == MarkupHead::Html
    {
        return Err(html_response_error());
    }
    staged.rewind().map_err(attachment_staging_error)?;
    Ok(Some(staged))
}

fn markup_head(mut bytes: impl Iterator<Item = io::Result<u8>>) -> io::Result<MarkupHead> {
    loop {
        let first = bytes.by_ref().find(|byte| !byte.as_ref().is_ok_and(u8::is_ascii_whitespace));
        let Some(first) = first.transpose()? else { return Ok(MarkupHead::Incomplete) };
        if first != b'<' {
            return Ok(MarkupHead::Other);
        }
        let mut signature = [0; HTML_SIGNATURE_BYTES];
        signature[0] = first;
        let mut length = 1;
        for (slot, byte) in signature[1..HTML_COMMENT_START.len()].iter_mut().zip(bytes.by_ref()) {
            *slot = byte?;
            length += 1;
        }
        if signature.starts_with(HTML_COMMENT_START) {
            if !skip_html_comment(bytes.by_ref())? {
                return Ok(MarkupHead::Incomplete);
            }
            continue;
        }
        for (slot, byte) in signature[length..].iter_mut().zip(bytes.by_ref()) {
            *slot = byte?;
            length += 1;
        }
        return Ok(classify_markup_signature(&signature[..length]));
    }
}

fn skip_html_comment(bytes: impl Iterator<Item = io::Result<u8>>) -> io::Result<bool> {
    let mut previous = [0, b'-', b'-'];
    for byte in bytes {
        let byte = byte?;
        if byte == b'>' && (previous.ends_with(b"--") || previous == *b"--!") {
            return Ok(true);
        }
        previous.rotate_left(1);
        previous[2] = byte;
    }
    Ok(false)
}

fn classify_markup_signature(start: &[u8]) -> MarkupHead {
    let html_signatures =
        [HTML_DOCTYPE, b"<html", b"<head", b"<title", b"<body", b"<form", b"<meta"];
    for signature in html_signatures {
        if start.len() <= signature.len() && signature[..start.len()].eq_ignore_ascii_case(start) {
            return MarkupHead::Incomplete;
        }
        let Some((name, rest)) = start.split_at_checked(signature.len()) else { continue };
        if name.eq_ignore_ascii_case(signature)
            && rest
                .first()
                .is_some_and(|byte| byte.is_ascii_whitespace() || matches!(*byte, b'>' | b'/'))
        {
            return MarkupHead::Html;
        }
    }
    MarkupHead::Other
}

fn stage_unclassified_response(
    prefix: &[u8],
    response: &mut Response,
) -> Result<tempfile::SpooledTempFile, Error> {
    let mut staged = tempfile::spooled_tempfile(TRANSFER_BUFFER_BYTES);
    staged.write_all(prefix).map_err(attachment_staging_error)?;
    let mut buffer = vec![0; TRANSFER_BUFFER_BYTES];
    loop {
        let count = response.read(&mut buffer).map_err(attachment_read_error)?;
        if count == 0 {
            return Ok(staged);
        }
        staged.write_all(&buffer[..count]).map_err(attachment_staging_error)?;
    }
}

#[derive(Deserialize)]
struct JsonEnvelope {
    success: bool,
    error: Option<JsonApiError>,
}

#[derive(Deserialize)]
struct JsonApiError {
    code: i64,
}

fn api_error_code(reply: Result<JsonEnvelope, serde_json::Error>) -> Result<Option<i64>, Error> {
    match reply {
        Ok(JsonEnvelope { success: false, error: Some(error) }) => Ok(Some(error.code)),
        Err(error) if error.is_io() => Err(Error::new(
            ErrorKind::LocalWrite,
            DOWNLOAD,
            "could not inspect staged attachment bytes",
        )),
        _ => Ok(None),
    }
}

fn response_body_start(prefix: &[u8]) -> &[u8] {
    prefix.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(prefix).trim_ascii_start()
}

fn attachment_read_error(error: io::Error) -> Error {
    transfer_error("could not read attachment stream").for_response_read(&error)
}

fn attachment_staging_error(error: io::Error) -> Error {
    if error.kind() == io::ErrorKind::StorageFull {
        return Error::new(ErrorKind::StorageFull, DOWNLOAD, "local storage is full");
    }
    Error::new(ErrorKind::LocalWrite, DOWNLOAD, "could not stage attachment bytes")
}

fn validate_content(
    prefix: &[u8],
    received_type: Option<&str>,
    attachment: &Attachment,
) -> Result<(), Error> {
    let expected_type =
        attachment.content_type.as_deref().map(media_type).map(str::to_ascii_lowercase);
    if received_type == Some("text/html") && !is_verified_html_original(attachment) {
        return Err(html_response_error());
    }
    if let Some(expected_type) = expected_type.as_deref()
        && received_type.is_some_and(|received| {
            received != "application/octet-stream" && received != expected_type
        })
    {
        return Err(transfer_error("HTTP attachment content type differs from the manifest"));
    }
    let signature = match expected_type.as_deref().or(received_type) {
        Some("image/png") => Some(b"\x89PNG\r\n\x1a\n".as_slice()),
        Some("image/jpeg") => Some(b"\xff\xd8\xff".as_slice()),
        Some("application/pdf") => Some(b"%PDF-".as_slice()),
        _ => None,
    };
    if signature.is_some_and(|signature| !prefix.starts_with(signature)) {
        return Err(transfer_error("attachment bytes do not match the declared file type"));
    }
    Ok(())
}

fn is_verified_html_original(attachment: &Attachment) -> bool {
    attachment
        .content_type
        .as_deref()
        .map(media_type)
        .is_some_and(|mime| mime.eq_ignore_ascii_case("text/html"))
        && (attachment.sha256.is_some() || attachment.md5.is_some())
}

fn html_response_error() -> Error {
    transfer_error("received an HTML page instead of the original attachment")
}

fn media_type(value: &str) -> &str {
    value.split(';').next().unwrap_or_default().trim()
}

fn transfer_error(reason: &'static str) -> Error {
    Error::new(ErrorKind::Transfer, DOWNLOAD, reason)
}

struct TransferState {
    bytes: u64,
    expected_size: Option<u64>,
    digest: blake3::Hasher,
    sha256: Option<Sha256>,
    md5: Option<md5::Context>,
}

impl TransferState {
    fn new(expected_size: Option<u64>, attachment: &Attachment) -> Self {
        Self {
            bytes: 0,
            expected_size,
            digest: blake3::Hasher::new(),
            sha256: attachment.sha256.as_ref().map(|_| Sha256::new()),
            md5: attachment.md5.as_ref().map(|_| md5::Context::new()),
        }
    }

    fn write_chunk(&mut self, chunk: &[u8], destination: &mut impl Write) -> Result<(), Error> {
        self.bytes = self
            .bytes
            .checked_add(chunk.len() as u64)
            .ok_or_else(|| transfer_error("attachment byte count overflowed"))?;
        if self.expected_size.is_some_and(|expected| self.bytes > expected) {
            return Err(transfer_error("attachment exceeds the expected length"));
        }
        destination.write_all(chunk).map_err(attachment_staging_error)?;
        self.digest.update(chunk);
        if let Some(digest) = &mut self.sha256 {
            digest.update(chunk);
        }
        if let Some(digest) = &mut self.md5 {
            digest.consume(chunk);
        }
        Ok(())
    }

    fn finish(self, attachment: &Attachment) -> Result<AttachmentTransfer, Error> {
        if self.expected_size.is_some_and(|expected| self.bytes != expected) {
            return Err(transfer_error("attachment stream ended before the expected length"));
        }
        if let Some((digest, expected)) = self.sha256.zip(attachment.sha256.as_deref())
            && format!("{:x}", digest.finalize()) != expected
        {
            return Err(Error::new(
                ErrorKind::AttachmentDigestMismatch,
                DOWNLOAD,
                "attachment SHA-256 differs from the manifest",
            ));
        }
        if let Some((digest, expected)) = self.md5.zip(attachment.md5.as_deref())
            && format!("{:x}", digest.finalize()) != expected
        {
            return Err(Error::new(
                ErrorKind::AttachmentDigestMismatch,
                DOWNLOAD,
                "attachment MD5 differs from the manifest",
            ));
        }
        Ok(AttachmentTransfer {
            bytes: self.bytes,
            digest: self.digest.finalize().to_hex().to_string(),
        })
    }
}
