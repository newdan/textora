//! Prepare a bound note's candidate submission from immutable local and remote snapshots.

mod attachment_convergence;
pub(crate) use attachment_convergence::equivalent_attachment_aliases;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use notora_core::scan::NOTE_STATION_RESOURCES_DIRECTORY;
use notora_core::{MarkdownPathReferenceKind, extract_markdown_path_references};
use pulldown_cmark::{Event, Parser, Tag};
use serde_json::Value;
use uuid::Uuid;

use crate::conversion::writeback::{
    FormatBlock, WritebackError, markdown_options, rebuild_html, rebuild_html_with_attachments,
};
use crate::conversion::{CONVERTER_VERSION, Projection, project_html};
use crate::engine::{Baseline, Resource, relative_link};
use crate::outbox::{
    AttachmentIntent, ChangeKind, ExpectedReadBack, Operation, Phase, RemoteDisposition,
    UploadedAttachment, inline_attachment_reference,
};
use crate::store::{self, Mapping, Store, valid_digest};
use crate::synology::write_contract::{
    self, CandidateRequest, EditAttachmentPart, InvalidRequest, NoteEdit, NoteRevision,
};
use crate::synology::{Attachment, note_tag_names, read_attachments};

#[derive(Debug)]
pub struct PreparedSubmission<'a> {
    pub request: CandidateRequest<'a>,
    pub expected: ExpectedReadBack,
    /// In multipart field order, the immutable objects to stream into the candidate request.
    pub file_digests: Vec<&'a str>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Storage(#[from] crate::store::Error),
    #[error("发送修订与现有笔记绑定不一致")]
    BaseMismatch,
    #[error("远端基线快照无法验证")]
    InvalidSnapshot,
    #[error("新增附件缺少已验证的提交形状")]
    UnverifiedAttachment,
    #[error("此发送步骤不适用于已绑定笔记的正文更新")]
    UnsupportedChange,
    #[error("旧导入正文与远端投影不同，需要先确认差异")]
    LegacyProjection,
    #[error(transparent)]
    Writeback(#[from] WritebackError),
    #[error(transparent)]
    Protocol(#[from] InvalidRequest),
}

/// Build a version-conditioned request without sending it. A semantic no-op needs no submission.
pub fn prepare_bound_edit<'a>(
    store: &Store,
    baseline: &Baseline,
    operation: &'a Operation,
) -> Result<Option<PreparedSubmission<'a>>, Error> {
    prepare_bound_edit_with_tags(store, baseline, operation, None)
}

pub(crate) fn prepare_mapped_edit<'a>(
    store: &Store,
    baseline: &Baseline,
    operation: &'a Operation,
    mapping: &Mapping,
) -> Result<Option<PreparedSubmission<'a>>, Error> {
    let tags = operation.expected_path_tags(store, baseline, mapping)?;
    prepare_bound_edit_with_tags(store, baseline, operation, tags.as_deref())
}

impl Operation {
    pub(crate) fn expected_path_tags(
        &self,
        store: &Store,
        baseline: &Baseline,
        mapping: &Mapping,
    ) -> Result<Option<Vec<String>>, store::Error> {
        let path = self.edit_path.as_deref().unwrap_or(&baseline.relative_path);
        expected_path_tags(store, baseline, &mapping.directory, path)
    }
}

pub(crate) fn expected_path_tags(
    store: &Store,
    baseline: &Baseline,
    directory: &Path,
    path: &Path,
) -> Result<Option<Vec<String>>, store::Error> {
    if !directory.as_os_str().is_empty() {
        return Ok(None);
    }
    let metadata = serde_json::from_slice(&store.object(&baseline.metadata)?)?;
    let desired = crate::path_tag::for_note(path);
    if desired.is_none() && path.parent().is_some_and(|parent| !parent.as_os_str().is_empty()) {
        return Ok(None);
    }
    Ok(replacement_path_tags(&metadata, desired))
}

fn replacement_path_tags(metadata: &Value, desired: Option<String>) -> Option<Vec<String>> {
    let existing = note_tag_names(metadata)?;
    let mut path_tags =
        existing.iter().copied().filter(|tag| tag.starts_with(crate::path_tag::PREFIX));
    if path_tags.next() == desired.as_deref() && path_tags.next().is_none() {
        return None;
    }
    let mut replacement: Vec<_> = existing
        .into_iter()
        .filter(|tag| !tag.starts_with(crate::path_tag::PREFIX))
        .map(ToOwned::to_owned)
        .collect();
    replacement.extend(desired);
    Some(replacement)
}

pub(crate) fn matches_path_tags(metadata: &Value, expected: &[String]) -> bool {
    let Some(mut actual) = note_tag_names(metadata) else { return false };
    let mut expected: Vec<_> = expected.iter().map(String::as_str).collect();
    actual.sort_unstable();
    expected.sort_unstable();
    actual == expected
}

fn prepare_bound_edit_with_tags<'a>(
    store: &Store,
    baseline: &Baseline,
    operation: &'a Operation,
    tags: Option<&[String]>,
) -> Result<Option<PreparedSubmission<'a>>, Error> {
    check_operation(baseline, operation)?;
    let saved = load_text(store, &operation.change.revision.markdown_digest)?;
    let saved_paths = SavedPaths::parse(
        operation.edit_path.as_deref().unwrap_or(&baseline.relative_path),
        &saved,
    );
    let uploads = AttachmentUploads::prepare(store, operation, &saved_paths)?;
    let original = Snapshot::load(store, baseline)?;
    let title = &operation.change.revision.title;
    let title_update = (title != baseline.expected_local_title()
        && title != &baseline.title
        && title != &original.title)
        .then_some(title.as_str());
    let html_update = original.updated_body(
        baseline,
        operation.change.kind,
        &operation.change.revision.markdown_digest,
        &saved,
        &saved_paths,
        &uploads,
    )?;
    let content = html_update
        .as_deref()
        .or_else(|| (!uploads.files.is_empty()).then_some(original.html.as_str()));
    if title_update.is_none() && content.is_none() && tags.is_none() {
        return Ok(None);
    }
    let request = write_contract::edit_with_tags(
        &NoteRevision::new(&baseline.object_id, original.version.clone())?,
        NoteEdit { title: title_update, html: content, parent_id: None },
        &uploads.parts(),
        tags,
    )?
    .with_modification_time(operation.modified_seconds);
    let remote_body = content.unwrap_or(&original.html);
    let expected = ExpectedReadBack {
        notebook_id: baseline.notebook_id.clone(),
        title: title_update.map_or(original.title, str::to_owned),
        body_digest: digest(remote_body),
        attachments: original.manifest.retained,
        disposition: RemoteDisposition::Active,
    };
    let file_digests = uploads.files.iter().map(|file| file.digest).collect();
    Ok(Some(PreparedSubmission { request, expected, file_digests }))
}

/// Locate a complex block from the same dry-run conversion used for writeback.
/// Review attachments have already been inspected, so this reads only the baseline objects.
pub(crate) fn find_format_block(
    store: &Store,
    baseline: &Baseline,
    markdown: &str,
    revision_digest: &str,
    attachments: &[AttachmentIntent],
) -> Option<FormatBlock> {
    let original = Snapshot::load(store, baseline).ok()?;
    let paths = SavedPaths::parse(&baseline.relative_path, markdown);
    let uploads = AttachmentUploads::from_intents(Uuid::nil(), attachments, &paths).ok()?;
    match original.updated_body(
        baseline,
        ChangeKind::Edit,
        revision_digest,
        markdown,
        &paths,
        &uploads,
    ) {
        Err(Error::Writeback(WritebackError::FormatOverlap(block))) => Some(block),
        _ => None,
    }
}

/// The saved Markdown expresses the confirmed remote body without changing its source HTML.
pub(crate) fn matches_archived_body(
    store: &Store,
    baseline: &Baseline,
    markdown: &str,
    digest: &str,
) -> bool {
    if digest == baseline.markdown {
        return true;
    }
    let Ok(original) = Snapshot::load(store, baseline) else { return false };
    let paths = SavedPaths::parse(&baseline.relative_path, markdown);
    let Ok(uploads) = AttachmentUploads::from_intents(Uuid::nil(), &[], &paths) else {
        return false;
    };
    original
        .updated_body(baseline, ChangeKind::Edit, digest, markdown, &paths, &uploads)
        .is_ok_and(|body| body.is_none())
}

/// Change only the remote notebook, preserving the source revision's complete content.
pub fn prepare_move(
    store: &Store,
    baseline: &Baseline,
    operation: &Operation,
) -> Result<PreparedSubmission<'static>, Error> {
    let change = &operation.change;
    if change.kind != ChangeKind::Move
        || !matches!(operation.phase, Phase::Queued | Phase::Preparing)
    {
        return Err(Error::UnsupportedChange);
    }
    if !baseline_binding_matches(baseline, operation)
        || change.notebook_id == baseline.notebook_id
        || change.revision.title != baseline.title
        || change.revision.markdown_digest != baseline.markdown
    {
        return Err(Error::BaseMismatch);
    }
    if !change.revision.attachments.is_empty() || !operation.uploaded_attachments.is_empty() {
        return Err(Error::UnverifiedAttachment);
    }
    store.copy_object(&baseline.markdown, &mut std::io::sink())?;
    let original = Snapshot::load(store, baseline)?;
    let request = write_contract::edit(
        &NoteRevision::new(&baseline.object_id, original.version)?,
        NoteEdit { parent_id: Some(&change.notebook_id), ..NoteEdit::default() },
        &[],
    )?;
    let expected = ExpectedReadBack {
        notebook_id: change.notebook_id.clone(),
        title: original.title,
        body_digest: digest(&original.html),
        attachments: original.manifest.retained,
        disposition: RemoteDisposition::Active,
    };
    Ok(PreparedSubmission { request, expected, file_digests: vec![] })
}

fn check_operation(baseline: &Baseline, operation: &Operation) -> Result<(), Error> {
    if !matches!(operation.change.kind, ChangeKind::Edit | ChangeKind::Rename)
        || !matches!(operation.phase, Phase::Queued | Phase::Preparing)
    {
        return Err(Error::UnsupportedChange);
    }
    if operation.change.notebook_id != baseline.notebook_id
        || !baseline_binding_matches(baseline, operation)
    {
        return Err(Error::BaseMismatch);
    }
    let attachments = &operation.change.revision.attachments;
    if !operation.uploaded_attachments.is_empty()
        || (operation.change.kind == ChangeKind::Rename && !attachments.is_empty())
        || attachments
            .iter()
            .any(|asset| asset.markdown_targets.is_empty() && asset.local_path.is_none())
    {
        return Err(Error::UnverifiedAttachment);
    }
    Ok(())
}

fn baseline_binding_matches(baseline: &Baseline, operation: &Operation) -> bool {
    operation.note_id == baseline.note_id
        && operation.change.base.as_ref().is_some_and(|remote| {
            remote.notebook_id == baseline.notebook_id
                && remote.object_id == baseline.object_id
                && remote.version == baseline.version
        })
}

#[derive(Default)]
struct AttachmentUploads<'a> {
    files: Vec<FileUpload<'a>>,
    image_targets: BTreeMap<String, String>,
    paths: HashSet<&'a Path>,
}

struct FileUpload<'a> {
    filename: &'a str,
    reference: Option<String>,
    digest: &'a str,
}

impl<'a> AttachmentUploads<'a> {
    fn prepare(store: &Store, operation: &'a Operation, paths: &SavedPaths) -> Result<Self, Error> {
        let uploads =
            Self::from_intents(operation.id, &operation.change.revision.attachments, paths)?;
        for file in &uploads.files {
            store.copy_object(file.digest, &mut std::io::sink())?;
        }
        Ok(uploads)
    }

    fn from_intents(
        operation_id: Uuid,
        attachments: &'a [AttachmentIntent],
        paths: &SavedPaths,
    ) -> Result<Self, Error> {
        let mut uploads = Self::default();
        for (index, asset) in attachments.iter().enumerate() {
            if let Some(path) = asset.local_path.as_deref()
                && !uploads.paths.insert(path)
            {
                return Err(Error::UnverifiedAttachment);
            }
            let reference = if asset.markdown_targets.is_empty() {
                if !asset
                    .local_path
                    .as_ref()
                    .is_some_and(|path| paths.links.values().any(|target| target == path))
                {
                    return Err(Error::UnverifiedAttachment);
                }
                None
            } else {
                let reference = inline_attachment_reference(operation_id, index);
                for target in &asset.markdown_targets {
                    if uploads.image_targets.insert(target.clone(), reference.clone()).is_some() {
                        return Err(Error::UnverifiedAttachment);
                    }
                }
                Some(reference)
            };
            uploads.files.push(FileUpload {
                filename: &asset.name,
                reference,
                digest: &asset.digest,
            });
        }
        Ok(uploads)
    }

    fn parts(&self) -> Vec<EditAttachmentPart<'a, '_>> {
        self.files
            .iter()
            .map(|file| EditAttachmentPart {
                filename: file.filename,
                reference: file.reference.as_deref(),
            })
            .collect()
    }

    fn file_links(&self, saved: &SavedPaths) -> BTreeSet<String> {
        saved
            .links
            .iter()
            .filter(|(_, path)| self.paths.contains(path.as_path()))
            .map(|(target, _)| target.clone())
            .collect()
    }
}

struct Snapshot {
    html: String,
    title: String,
    version: Value,
    projection: Projection,
    manifest: Manifest,
}

impl Snapshot {
    fn load(store: &Store, baseline: &Baseline) -> Result<Self, Error> {
        if baseline.converter_version != CONVERTER_VERSION || !valid_digest(&baseline.markdown) {
            return Err(Error::InvalidSnapshot);
        }
        let html = load_text(store, &baseline.html)?;
        let metadata: Value = serde_json::from_slice(&store.object(&baseline.metadata)?)
            .map_err(|_| Error::InvalidSnapshot)?;
        let (title, version) = remote_identity(&metadata, baseline, &html)?;
        let manifest = Manifest::load(&metadata, baseline)?;
        let projection: Projection = serde_json::from_slice(&store.object(&baseline.projection)?)
            .map_err(|_| Error::InvalidSnapshot)?;
        if project_html(&html, &manifest.references) != projection {
            return Err(Error::InvalidSnapshot);
        }
        Ok(Self { html, title: title.into(), version: version.clone(), projection, manifest })
    }

    fn updated_body(
        &self,
        baseline: &Baseline,
        kind: ChangeKind,
        revision_digest: &str,
        saved: &str,
        saved_paths: &SavedPaths,
        uploads: &AttachmentUploads<'_>,
    ) -> Result<Option<String>, Error> {
        if kind == ChangeKind::Rename {
            return Ok(None);
        }
        if uploads.files.is_empty()
            && (baseline.markdown == revision_digest
                || baseline.expected_local_markdown() == revision_digest)
        {
            return Ok(None);
        }
        if baseline.markdown != digest(&self.projection.markdown) {
            return Err(Error::LegacyProjection);
        }
        let local = self.manifest.local_references(baseline, saved_paths, uploads)?;
        let html = rebuild_html_with_attachments(
            &self.html,
            &self.projection,
            saved,
            &self.manifest.references,
            &local.images,
            &uploads.image_targets,
            &local.file_links,
        )?;
        Ok((html != self.html).then_some(html))
    }
}

pub(crate) fn remote_identity<'a>(
    metadata: &'a Value,
    baseline: &Baseline,
    html: &str,
) -> Result<(&'a str, &'a Value), Error> {
    let field = |key| metadata.get(key).and_then(Value::as_str);
    let title = field("title").ok_or(Error::InvalidSnapshot)?;
    let version = metadata.get("ver").ok_or(Error::InvalidSnapshot)?;
    if field("object_id") != Some(&baseline.object_id)
        || field("parent_id") != Some(&baseline.notebook_id)
        || field("content") != Some(html)
        || !is_inactive_marker(metadata.get("encrypt"))
        || !is_inactive_marker(metadata.get("recycle"))
        || !matches_version(version, &baseline.version)
    {
        return Err(Error::InvalidSnapshot);
    }
    Ok((title, version))
}

fn is_inactive_marker(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null | Value::Bool(false)) => true,
        Some(Value::String(value)) => matches!(value.as_str(), "0" | "false"),
        Some(Value::Number(value)) => value.as_u64() == Some(0),
        _ => false,
    }
}

fn matches_version(value: &Value, expected: &str) -> bool {
    match value {
        Value::String(version) => !version.is_empty() && version == expected,
        Value::Number(version) if version.is_i64() || version.is_u64() => {
            version.to_string() == expected
        }
        _ => false,
    }
}

pub(crate) struct Manifest {
    references: BTreeMap<String, String>,
    pub(crate) retained: Vec<UploadedAttachment>,
}

#[derive(Default)]
struct LocalReferences {
    images: BTreeMap<String, String>,
    file_links: BTreeSet<String>,
}

impl Manifest {
    pub(crate) fn load(metadata: &Value, baseline: &Baseline) -> Result<Self, Error> {
        let attachments = read_attachments(metadata).map_err(|_| Error::InvalidSnapshot)?;
        Self::from_attachments(&attachments, baseline)
    }

    fn from_attachments(attachments: &[Attachment], baseline: &Baseline) -> Result<Self, Error> {
        let note_directory = baseline.relative_path.parent().ok_or(Error::InvalidSnapshot)?;
        let resource_directory =
            PathBuf::from(NOTE_STATION_RESOURCES_DIRECTORY).join(baseline.note_id.to_string());
        let mut references = BTreeMap::new();
        let mut retained = Vec::new();
        let mut by_file_id = HashMap::new();
        let mut resources = baseline.resources.iter();
        // Pull adds a resource for the first occurrence of each file_id in this same
        // ordered remote manifest. The two lists can be joined without comparing names.
        for attachment in attachments {
            let resource = match by_file_id.entry(attachment.file_id.as_str()) {
                std::collections::hash_map::Entry::Occupied(existing) => *existing.get(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let resource = resources.next().ok_or(Error::InvalidSnapshot)?;
                    if resource.name != attachment.name
                        || resource.relative_path.parent() != Some(resource_directory.as_path())
                        || !resource_filename_matches(resource)
                    {
                        return Err(Error::InvalidSnapshot);
                    }
                    *entry.insert(resource)
                }
            };
            if attachment.size.is_some_and(|size| size != resource.size) {
                return Err(Error::InvalidSnapshot);
            }
            if !attachment.reference.is_empty() {
                let destination = relative_link(note_directory, &resource.relative_path)?;
                references.insert(attachment.reference.clone(), destination);
            }
            retained.push(UploadedAttachment {
                file_id: attachment.file_id.clone(),
                reference: attachment.reference.clone(),
                digest: resource.digest.clone(),
            });
        }
        if resources.next().is_some() {
            return Err(Error::InvalidSnapshot);
        }
        retained.sort();
        retained.dedup();
        Ok(Self { references, retained })
    }

    fn local_references(
        &self,
        baseline: &Baseline,
        saved: &SavedPaths,
        uploads: &AttachmentUploads<'_>,
    ) -> Result<LocalReferences, Error> {
        let mut local =
            LocalReferences { file_links: uploads.file_links(saved), ..LocalReferences::default() };
        if baseline.local_attachment_aliases.is_empty() {
            return Ok(local);
        }
        let mut by_path = HashMap::new();
        for alias in &baseline.local_attachment_aliases {
            if by_path.insert(&alias.local_path, alias).is_some_and(|previous| previous != alias) {
                return Err(Error::InvalidSnapshot);
            }
        }
        let identities: HashSet<_> = self
            .retained
            .iter()
            .map(|asset| (asset.file_id.as_str(), asset.reference.as_str(), asset.digest.as_str()))
            .collect();
        for (target, path) in &saved.images {
            if uploads.image_targets.contains_key(target) {
                continue;
            }
            if uploads.paths.contains(path.as_path()) {
                return Err(Error::UnverifiedAttachment);
            }
            let Some(alias) = by_path.get(path) else { continue };
            if !identities.contains(&alias_identity(alias))
                || !self.references.contains_key(&alias.remote_reference)
            {
                return Err(Error::InvalidSnapshot);
            }
            local.images.insert(target.clone(), alias.remote_reference.clone());
        }
        for (target, path) in &saved.links {
            if local.file_links.contains(target) {
                continue;
            }
            let Some(alias) = by_path.get(path) else { continue };
            if !identities.contains(&alias_identity(alias)) {
                return Err(Error::InvalidSnapshot);
            }
            local.file_links.insert(target.clone());
        }
        Ok(local)
    }
}

fn alias_identity(alias: &crate::engine::LocalAttachmentAlias) -> (&str, &str, &str) {
    (&alias.remote_file_id, &alias.remote_reference, &alias.digest)
}

#[derive(Default)]
struct SavedPaths {
    images: BTreeMap<String, PathBuf>,
    links: BTreeMap<String, PathBuf>,
}

impl SavedPaths {
    fn parse(note_path: &Path, saved: &str) -> Self {
        let resolved: HashMap<_, _> = extract_markdown_path_references(note_path, saved)
            .into_iter()
            .map(|reference| {
                (reference.source_byte_range, (reference.kind, reference.target_relative_path))
            })
            .collect();
        let mut paths = Self::default();
        for (event, range) in Parser::new_ext(saved, markdown_options()).into_offset_iter() {
            let Some((kind, path)) = resolved.get(&range) else { continue };
            match (event, kind) {
                (Event::Start(Tag::Image { dest_url, .. }), MarkdownPathReferenceKind::Image) => {
                    paths.images.insert(dest_url.into_string(), path.clone());
                }
                (Event::Start(Tag::Link { dest_url, .. }), MarkdownPathReferenceKind::Link) => {
                    paths.links.insert(dest_url.into_string(), path.clone());
                }
                _ => {}
            }
        }
        paths
    }
}

fn resource_filename_matches(resource: &Resource) -> bool {
    valid_digest(&resource.digest)
        && resource
            .relative_path
            .file_name()
            .and_then(|filename| filename.to_str())
            .and_then(|name| name.strip_prefix(&resource.digest))
            .is_some_and(|suffix| suffix.starts_with('-'))
}

fn load_text(store: &Store, hash: &str) -> Result<String, Error> {
    String::from_utf8(store.object(hash)?).map_err(|_| Error::InvalidSnapshot)
}

fn digest(body: &str) -> String {
    blake3::hash(body.as_bytes()).to_hex().to_string()
}

pub(crate) fn copy_attachment_intents(
    note_path: &Path,
    markdown: &str,
    resources: &[Resource],
) -> Result<Vec<AttachmentIntent>, store::Error> {
    let saved = SavedPaths::parse(note_path, markdown);
    let mut paths = HashSet::new();
    resources
        .iter()
        .filter(|file| paths.insert(&file.relative_path))
        .map(|file| {
            let markdown_targets = saved
                .images
                .iter()
                .filter(|(_, path)| **path == file.relative_path)
                .map(|(target, _)| target.clone())
                .collect::<Vec<_>>();
            if markdown_targets.is_empty()
                && !saved.links.values().any(|path| *path == file.relative_path)
            {
                return Err(store::Error::InvalidObject);
            }
            Ok(AttachmentIntent {
                name: file.name.clone(),
                digest: file.digest.clone(),
                markdown_targets,
                local_path: Some(file.relative_path.clone()),
            })
        })
        .collect()
}

pub(crate) fn plain_create_html(markdown: &str) -> Result<String, WritebackError> {
    rebuild_html("", &Projection::default(), markdown, &BTreeMap::new())
}

/// Builds a candidate for a new note from the approved, immutable local save.
pub fn prepare_create(
    store: &Store,
    operation: &Operation,
) -> Result<PreparedSubmission<'static>, Error> {
    check_create_approval(operation)?;
    let change = &operation.change;
    if !change.revision.attachments.is_empty() {
        return Err(Error::UnverifiedAttachment);
    }
    let markdown = load_text(store, &change.revision.markdown_digest)?;
    let html = plain_create_html(&markdown)?;
    let request = write_contract::create(&change.notebook_id, &change.revision.title, &html)?
        .with_modification_time(operation.modified_seconds);
    Ok(PreparedSubmission {
        request,
        expected: expected_create(operation, &html),
        file_digests: vec![],
    })
}

/// Builds a single multipart create from the approved save and its workspace-relative file paths.
pub fn prepare_multipart_create<'a>(
    store: &Store,
    operation: &'a Operation,
    note_path: &Path,
) -> Result<PreparedSubmission<'a>, Error> {
    check_create_approval(operation)?;
    let change = &operation.change;
    if change.revision.attachments.is_empty() {
        return Err(Error::UnverifiedAttachment);
    }
    let markdown = load_text(store, &change.revision.markdown_digest)?;
    let saved = SavedPaths::parse(note_path, &markdown);
    if change.revision.attachments.iter().any(|part| {
        part.local_path.as_ref().is_none_or(|path| {
            part.markdown_targets.iter().any(|target| saved.images.get(target) != Some(path))
        })
    }) {
        return Err(Error::UnverifiedAttachment);
    }
    let uploads = AttachmentUploads::prepare(store, operation, &saved)?;
    let html = rebuild_html_with_attachments(
        "",
        &Projection::default(),
        &markdown,
        &BTreeMap::new(),
        &BTreeMap::new(),
        &uploads.image_targets,
        &uploads.file_links(&saved),
    )?;
    let request = write_contract::create_with_attachments(
        &change.notebook_id,
        &change.revision.title,
        &html,
        &uploads.parts(),
    )?
    .with_modification_time(operation.modified_seconds);
    Ok(PreparedSubmission {
        request,
        expected: expected_create(operation, &html),
        file_digests: uploads.files.iter().map(|part| part.digest).collect(),
    })
}

fn check_create_approval(operation: &Operation) -> Result<(), Error> {
    let change = &operation.change;
    if change.kind != ChangeKind::Create
        || change.base.is_some()
        || !matches!(operation.phase, Phase::Queued | Phase::Preparing)
    {
        return Err(Error::UnsupportedChange);
    }
    if !operation.uploaded_attachments.is_empty() {
        return Err(Error::UnverifiedAttachment);
    }
    Ok(())
}

fn expected_create(operation: &Operation, html: &str) -> ExpectedReadBack {
    ExpectedReadBack {
        notebook_id: operation.change.notebook_id.clone(),
        title: operation.change.revision.title.clone(),
        body_digest: digest(html),
        attachments: vec![],
        disposition: RemoteDisposition::Active,
    }
}

#[cfg(test)]
mod path_tag_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn path_tag_edit_preserves_ordinary_tags_and_omits_unchanged_tag_sets() {
        let desired = "Notora:path/目录";
        let obsolete = "Notora:path/旧目录";
        let tags = json!({"tag": ["work", obsolete, "协作"]});
        assert_eq!(
            replacement_path_tags(&tags, Some(desired.to_owned())),
            Some(vec!["work".into(), "协作".into(), desired.into()])
        );
        assert_eq!(replacement_path_tags(&tags, None), Some(vec!["work".into(), "协作".into()]));
        assert_eq!(replacement_path_tags(&json!({"tag": ["work"]}), None), None);
        assert_eq!(replacement_path_tags(&json!({}), Some(desired.to_owned())), None);
        assert_eq!(
            replacement_path_tags(&json!({"tag": [desired, "work"]}), Some(desired.to_owned())),
            None
        );
    }
}
