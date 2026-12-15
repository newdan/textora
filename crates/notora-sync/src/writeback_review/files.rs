use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{File, Metadata};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

use notora_core::scan::is_workspace_resource_path;
use notora_core::{
    DocumentKind, MarkdownPathReferenceKind, Workspace, extract_markdown_path_references,
};
use pulldown_cmark::{Event, Options, Parser, Tag};
use textora_encryption::{EncryptionError, inspect_encrypted_markdown};
use url::Url;

use super::{ReviewedAttachment, SkipReason};
use crate::engine::{Baseline, LocalAttachmentAlias, Resource};
use crate::outbox::AttachmentIntent;
use crate::store::{self, PathKind, Store, digest_reader, ensure_plain_path};

// DSM uses the same limit on decoded JSON responses containing a single note.
const MAX_REVIEW_MARKDOWN_BYTES: u64 = 32 * 1024 * 1024;
const ENCRYPTION_HEADER_PROBE_BYTES: u64 = 128;

impl ReviewedAttachment {
    /// Whether the selected file will appear as an image in the remote note body.
    pub fn is_inline_image(&self) -> bool {
        !self.markdown_targets.is_empty()
    }
}

pub(crate) fn read_markdown(workspace: &Workspace, relative: &Path) -> Result<String, SkipReason> {
    Ok(read_markdown_snapshot(workspace, relative)?.markdown)
}

pub(super) struct MarkdownSnapshot {
    pub markdown: String,
    pub modified_at: Option<std::time::SystemTime>,
}

pub(super) fn read_markdown_snapshot(
    workspace: &Workspace,
    relative: &Path,
) -> Result<MarkdownSnapshot, SkipReason> {
    let (mut file, before) = open_workspace_file(workspace, relative)?;
    if before.len() > MAX_REVIEW_MARKDOWN_BYTES {
        return Err(SkipReason::TooLarge);
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(MAX_REVIEW_MARKDOWN_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(read_failure)?;
    if bytes.len() as u64 > MAX_REVIEW_MARKDOWN_BYTES {
        return Err(SkipReason::TooLarge);
    }
    verify_snapshot(workspace, relative, &file, &before, bytes.len() as u64)?;
    ensure_unencrypted(&bytes)?;
    let markdown = String::from_utf8(bytes).map_err(|_| SkipReason::UnreadableFile)?;
    Ok(MarkdownSnapshot { markdown, modified_at: before.modified().ok() })
}

pub(super) fn inspect_attachments(
    workspace: &Workspace,
    mapped_directory: &Path,
    note_path: &Path,
    markdown: &str,
    baseline: Option<&Baseline>,
    restored: &[Resource],
    include_new: bool,
) -> Result<Vec<ReviewedAttachment>, SkipReason> {
    let retained = baseline.map_or(&[][..], |baseline| baseline.resources.as_slice());
    let aliases: HashMap<_, _> = baseline
        .into_iter()
        .flat_map(|baseline| &baseline.local_attachment_aliases)
        .map(|alias| (alias.local_path.as_path(), alias))
        .collect();
    if !include_new && aliases.is_empty() {
        return Ok(Vec::new());
    }
    let restored: HashMap<_, _> =
        restored.iter().map(|resource| (resource.relative_path.as_path(), resource)).collect();
    let attachments = attachment_targets(
        mapped_directory,
        note_path,
        markdown,
        retained,
        &aliases,
        &restored,
        include_new,
    )?;
    attachments
        .into_iter()
        .filter_map(|(relative_path, targets)| {
            let confirmed_digest = aliases
                .get(relative_path.as_path())
                .filter(|alias| targets.is_empty() || !alias.remote_reference.is_empty())
                .map(|alias| alias.digest.as_str());
            let archived = restored.get(relative_path.as_path()).copied();
            inspect_attachment(workspace, relative_path, targets, confirmed_digest, archived)
                .transpose()
        })
        .collect()
}

fn inspect_attachment(
    workspace: &Workspace,
    relative_path: PathBuf,
    markdown_targets: BTreeSet<String>,
    confirmed_digest: Option<&str>,
    archived: Option<&Resource>,
) -> Result<Option<ReviewedAttachment>, SkipReason> {
    let (digest, size) = match capture_attachment(workspace, &relative_path, &mut io::sink()) {
        Ok((digest, _)) if Some(digest.as_str()) == confirmed_digest => return Ok(None),
        Ok(snapshot) => snapshot,
        Err(SkipReason::MissingFile) if confirmed_digest.is_some() => return Ok(None),
        Err(SkipReason::MissingFile) => return Err(SkipReason::AttachmentReview),
        Err(reason) => return Err(reason),
    };
    let name = match archived {
        Some(resource) if resource.digest == digest && resource.size == size => {
            resource.name.clone()
        }
        Some(_) => return Err(SkipReason::AttachmentReview),
        None => relative_path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(SkipReason::UnsafePath)?
            .to_owned(),
    };
    Ok(Some(ReviewedAttachment {
        name,
        relative_path,
        size,
        digest,
        markdown_targets: markdown_targets.into_iter().collect(),
    }))
}

pub(super) fn stage_attachments(
    store: &Store,
    attachments: Vec<ReviewedAttachment>,
) -> Result<Option<Vec<AttachmentIntent>>, store::Error> {
    let mut intents = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        let mut pending = store.stage_object()?;
        let Ok((digest, size)) =
            capture_attachment(store.workspace(), &attachment.relative_path, &mut pending)
        else {
            return Ok(None);
        };
        if digest != attachment.digest || size != attachment.size {
            return Ok(None);
        }
        let (stored_digest, stored_size) = store.commit_object(pending)?;
        if stored_digest != digest || stored_size != size {
            return Err(store::Error::InvalidObject);
        }
        intents.push(attachment.into());
    }
    Ok(Some(intents))
}

fn attachment_targets(
    mapped_directory: &Path,
    note_path: &Path,
    markdown: &str,
    retained: &[Resource],
    aliases: &HashMap<&Path, &LocalAttachmentAlias>,
    restored: &HashMap<&Path, &Resource>,
    include_new: bool,
) -> Result<BTreeMap<PathBuf, BTreeSet<String>>, SkipReason> {
    let resolved: HashMap<_, _> = extract_markdown_path_references(note_path, markdown)
        .into_iter()
        .map(|reference| (reference.source_byte_range, reference.target_relative_path))
        .collect();
    let retained: BTreeSet<_> =
        retained.iter().map(|asset| asset.relative_path.as_path()).collect();
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_HEADING_ATTRIBUTES;
    let mut attachments: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
    for (event, range) in Parser::new_ext(markdown, options).into_offset_iter() {
        let (destination, kind) = match event {
            Event::Start(Tag::Image { dest_url, .. }) => {
                (dest_url, MarkdownPathReferenceKind::Image)
            }
            Event::Start(Tag::Link { dest_url, .. }) => (dest_url, MarkdownPathReferenceKind::Link),
            _ => continue,
        };
        let Some(target) = resolved.get(&range) else {
            if !include_new || allowed_non_file_reference(&destination, kind) {
                continue;
            }
            return Err(SkipReason::UnsafePath);
        };
        if retained.contains(target.as_path()) || is_note_link(target, kind) {
            continue;
        }
        if !include_new && !aliases.contains_key(target.as_path()) {
            continue;
        }
        if !restored.contains_key(target.as_path())
            && !allowed_attachment_path(mapped_directory, note_path, target)
        {
            return Err(SkipReason::UnsafePath);
        }
        let inline_targets = attachments.entry(target.clone()).or_default();
        if kind == MarkdownPathReferenceKind::Image {
            inline_targets.insert(destination.into_string());
        }
    }
    Ok(attachments)
}

fn allowed_non_file_reference(destination: &str, kind: MarkdownPathReferenceKind) -> bool {
    let link = kind == MarkdownPathReferenceKind::Link;
    if link && (destination.is_empty() || destination.starts_with('#')) {
        return true;
    }
    if destination.chars().any(char::is_control) {
        return false;
    }
    Url::parse(destination).is_ok_and(|url| {
        (matches!(url.scheme(), "http" | "https") || link && url.scheme() == "mailto")
            && url.username().is_empty()
            && url.password().is_none()
    })
}

pub(crate) fn is_note_link(target: &Path, kind: MarkdownPathReferenceKind) -> bool {
    kind == MarkdownPathReferenceKind::Link
        && !is_workspace_resource_path(target)
        && DocumentKind::from_path(target).is_some()
}

pub(crate) fn allowed_attachment_path(
    mapped_directory: &Path,
    note_path: &Path,
    target: &Path,
) -> bool {
    target != note_path
        && target.starts_with(mapped_directory)
        && !is_workspace_resource_path(target)
        && target.components().all(|component| {
            matches!(component, Component::Normal(name) if name.to_str().is_some_and(|name| {
                !name.starts_with('.') && !name.contains(['\\', ':']) && !name.chars().any(char::is_control)
            }))
        })
}

pub(crate) fn capture_attachment(
    workspace: &Workspace,
    relative: &Path,
    destination: &mut impl Write,
) -> Result<(String, u64), SkipReason> {
    let (mut file, before) = open_workspace_file(workspace, relative)?;
    let mut bounded = (&mut file).take(before.len().saturating_add(1));
    let mut prefix = Vec::new();
    (&mut bounded)
        .take(ENCRYPTION_HEADER_PROBE_BYTES)
        .read_to_end(&mut prefix)
        .map_err(read_failure)?;
    ensure_unencrypted(&prefix)?;
    let (digest, size) =
        digest_reader(&mut prefix.as_slice().chain(bounded), destination).map_err(read_failure)?;
    verify_snapshot(workspace, relative, &file, &before, size)?;
    Ok((digest, size))
}

fn ensure_unencrypted(bytes: &[u8]) -> Result<(), SkipReason> {
    if !matches!(inspect_encrypted_markdown(bytes), Err(EncryptionError::NotEncryptedDocument)) {
        return Err(SkipReason::Encrypted);
    }
    Ok(())
}

fn open_workspace_file(
    workspace: &Workspace,
    relative: &Path,
) -> Result<(File, Metadata), SkipReason> {
    let absolute = workspace.resolve_relative_path(relative).map_err(|_| SkipReason::UnsafePath)?;
    if absolute != workspace.root().join(relative) {
        return Err(SkipReason::UnsafePath);
    }
    ensure_plain_path(&absolute, PathKind::File).map_err(|_| SkipReason::UnsafePath)?;
    let file = open_regular_file(workspace.root(), relative).map_err(read_failure)?;
    let metadata = file.metadata().map_err(read_failure)?;
    if !metadata.is_file() {
        return Err(SkipReason::UnsafePath);
    }
    Ok((file, metadata))
}

fn verify_snapshot(
    workspace: &Workspace,
    relative: &Path,
    file: &File,
    before: &Metadata,
    bytes_read: u64,
) -> Result<(), SkipReason> {
    let after = file.metadata().map_err(read_failure)?;
    let (_, current) = open_workspace_file(workspace, relative)?;
    if bytes_read != before.len()
        || !same_snapshot(before, &after)
        || !same_snapshot(before, &current)
    {
        return Err(SkipReason::LocalTransition);
    }
    Ok(())
}

fn same_snapshot(before: &Metadata, after: &Metadata) -> bool {
    before.len() == after.len()
        && before.modified().ok() == after.modified().ok()
        && same_identity(before, after)
}

#[cfg(unix)]
fn same_identity(first: &Metadata, second: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    first.dev() == second.dev()
        && first.ino() == second.ino()
        && first.ctime() == second.ctime()
        && first.ctime_nsec() == second.ctime_nsec()
}

#[cfg(not(unix))]
fn same_identity(first: &Metadata, second: &Metadata) -> bool {
    first.created().ok() == second.created().ok()
}

fn read_failure(error: io::Error) -> SkipReason {
    match error.kind() {
        io::ErrorKind::NotFound => SkipReason::MissingFile,
        _ => SkipReason::UnreadableFile,
    }
}

#[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android"))]
fn open_regular_file(root: &Path, relative: &Path) -> io::Result<File> {
    use std::path::Component;

    use rustix::fs::{Mode, OFlags, open, openat};

    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let mut directory = open(root, flags | OFlags::DIRECTORY, Mode::empty())?;
    let mut components = relative.components().peekable();
    while let Some(Component::Normal(name)) = components.next() {
        if components.peek().is_none() {
            return openat(directory, name, flags | OFlags::NONBLOCK, Mode::empty())
                .map(File::from)
                .map_err(Into::into);
        }
        directory = openat(directory, name, flags | OFlags::DIRECTORY, Mode::empty())?;
    }
    Err(io::Error::from(io::ErrorKind::InvalidInput))
}

#[cfg(not(any(target_vendor = "apple", target_os = "linux", target_os = "android")))]
fn open_regular_file(root: &Path, relative: &Path) -> io::Result<File> {
    File::open(root.join(relative))
}
