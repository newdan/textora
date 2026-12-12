use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};

use notora_core::{
    Catalog, CatalogNote, MarkdownPathReferenceKind, NoteEncryption, NoteId,
    extract_markdown_path_references,
};

use crate::conflict::{immutable_baseline_resources, local_document_resources};
use crate::conversion::attachment_markdown_link;
use crate::engine::conflict_copy::{
    LocalCopyDraft, ReviewedCopyKind, ReviewedCopyPublication, preserve_reviewed_copy_locked,
};
use crate::engine::{Baseline, ConflictCopy, Resource, relative_link};
use crate::outbox::{Change, ChangeKind, Outbox};
use crate::send_engine::AttachmentCapability;
use crate::store::{self, Source, Store};

use super::{Error, Inspector, ReviewedChange, WritebackReview, files, is_mapped_note};

/// Preserve a saved edit that overlaps protected source formatting as an independent local note.
pub fn preserve_simplified_copy(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    review: &WritebackReview,
    note_id: NoteId,
) -> Result<ConflictCopy, Error> {
    save_reviewed_copy(store, catalog, source, review, note_id, CopyTarget::Local)
}

/// Queue the reviewed revision as a new Note Station object, retaining the original edit and binding.
pub fn enqueue_reviewed_copy(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    review: &WritebackReview,
    note_id: NoteId,
    attachments: AttachmentCapability,
) -> Result<ConflictCopy, Error> {
    save_reviewed_copy(store, catalog, source, review, note_id, CopyTarget::Queue(attachments))
}

#[derive(Clone, Copy)]
enum CopyTarget {
    Local,
    Queue(AttachmentCapability),
}

impl CopyTarget {
    fn change(self, entry: &super::ReviewEntry) -> Option<&ReviewedChange> {
        match self {
            Self::Local => entry.format_edit.as_ref(),
            Self::Queue(_) => entry.copy_change(),
        }
    }
}

fn save_reviewed_copy(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    review: &WritebackReview,
    note_id: NoteId,
    target: CopyTarget,
) -> Result<ConflictCopy, Error> {
    let _lease = store.acquire_writer()?;
    store.require_active(source)?;
    validate_scope(store, source, review)?;
    if matches!(target, CopyTarget::Queue(_)) {
        require_current_copy_approval(store, source, review)?;
    }
    let selected = review
        .entries
        .iter()
        .find(|entry| entry.note_id == note_id && target.change(entry).is_some())
        .ok_or(Error::InvalidCopySelection(note_id))?;
    let changed = || Error::CandidateChanged(note_id);
    let note = catalog
        .active_note(note_id)?
        .filter(|note| is_mapped_note(&review.mapping, &note.relative_path))
        .ok_or_else(changed)?;
    let inspector = Inspector::for_explicit_review(
        store,
        catalog,
        source,
        &review.mapping,
        review.approval_epoch,
    )?;
    let current = inspector.inspect(note.clone())?;
    if current.entry != *selected {
        return Err(changed());
    }
    let markdown = current.markdown.ok_or_else(changed)?;
    let change = target.change(&current.entry).ok_or_else(changed)?;
    let baseline = inspector.baselines.get(&note_id).ok_or_else(changed)?;
    let restored = store.restored_merge_resources(source, baseline)?;
    let (markdown, revision_digest) =
        copy_body_and_revision(store, &note, baseline, markdown, change)?;
    let resources = copy_resources(&note.relative_path, baseline, &markdown, change)?;
    if matches!(target, CopyTarget::Queue(AttachmentCapability::Unavailable))
        && !resources.is_empty()
    {
        return Err(Error::CopyAttachmentsUnavailable);
    }
    files::stage_attachments(store, change.attachments.clone())?.ok_or_else(changed)?;
    let draft = LocalCopyDraft {
        note: &note,
        markdown,
        resources,
        matches_disk: &|| {
            Ok(matches_reviewed_note(catalog, &note, change)?
                && matches_saved_copy(
                    store,
                    &review.mapping.directory,
                    &note,
                    baseline,
                    &restored,
                    change,
                ))
        },
    };
    let kind = match target {
        CopyTarget::Local => ReviewedCopyKind::Local,
        CopyTarget::Queue(_) => ReviewedCopyKind::Outbound(&review.mapping),
    };
    let publication = preserve_reviewed_copy_locked(
        store,
        catalog,
        source,
        &baseline.object_id,
        &revision_digest,
        kind,
        draft,
    )?;
    match (target, publication) {
        (CopyTarget::Queue(_), publication) => {
            queue_copy(store, catalog, source, review, publication)
        }
        (
            CopyTarget::Local,
            ReviewedCopyPublication::Published(copy) | ReviewedCopyPublication::Resumed(copy),
        ) => Ok(copy),
    }
}

fn require_current_copy_approval(
    store: &Store,
    source: &Source,
    review: &WritebackReview,
) -> Result<(), Error> {
    let epoch = store.writeback_state(source)?.map(|state| state.approval_epoch);
    if epoch.is_none() || review.approval_epoch != epoch {
        return Err(Error::StaleReview);
    }
    if !store.writeback_enabled(source, &review.mapping)? {
        return Err(Error::CopyWritebackUnavailable);
    }
    Ok(())
}

fn queue_copy(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    review: &WritebackReview,
    publication: ReviewedCopyPublication,
) -> Result<ConflictCopy, Error> {
    let copy = match publication {
        ReviewedCopyPublication::Published(copy) => copy,
        ReviewedCopyPublication::Resumed(copy) => {
            let already_approved =
                Outbox::existing_operations(store, source)?.iter().any(|operation| {
                    operation.note_id == copy.note_id
                        && operation.matches_create_mapping(&review.mapping)
                        && !operation.needs_approval_in_epoch(review.approval_epoch)
                });
            return already_approved.then_some(copy).ok_or(Error::CopyReviewRequired);
        }
    };
    let queue = Outbox::open(store)?;
    let revision = store.reviewed_copy_revision(catalog, source, &copy)?.saved;
    queue.enqueue_for_mapping(
        source,
        copy.note_id,
        Change {
            kind: ChangeKind::Create,
            notebook_id: review.mapping.notebook_id.clone(),
            base: None,
            revision,
        },
        &review.mapping,
    )?;
    Ok(copy)
}

fn copy_body_and_revision(
    store: &Store,
    note: &CatalogNote,
    baseline: &Baseline,
    markdown: String,
    change: &ReviewedChange,
) -> Result<(String, String), store::Error> {
    let revision = copy_revision(note, change)?;
    match project_copy_markdown(store, &note.relative_path, baseline, &markdown)? {
        Cow::Borrowed(_) => Ok((markdown, revision)),
        Cow::Owned(enriched) => {
            // Preserve prior copies as separate documents when the projection adds links.
            let revision = format!("{revision}:{}", blake3::hash(enriched.as_bytes()).to_hex());
            Ok((enriched, revision))
        }
    }
}

pub(super) fn requires_copy_attachments(
    store: &Store,
    note_path: &Path,
    baseline: &Baseline,
    markdown: &str,
    change: &ReviewedChange,
) -> Result<bool, Error> {
    if !change.attachments.is_empty() {
        return Ok(true);
    }
    if baseline.resources.is_empty() && baseline.local_attachment_aliases.is_empty() {
        return Ok(false);
    }
    let markdown = project_copy_markdown(store, note_path, baseline, markdown)?;
    Ok(!copy_resources(note_path, baseline, &markdown, change)?.is_empty())
}

fn project_copy_markdown<'a>(
    store: &Store,
    note_path: &Path,
    baseline: &Baseline,
    markdown: &'a str,
) -> Result<Cow<'a, str>, store::Error> {
    if baseline.resources.is_empty() {
        return Ok(Cow::Borrowed(markdown));
    }
    let archived = String::from_utf8(store.object(&baseline.markdown)?)
        .map_err(|_| store::Error::InvalidObject)?;
    let original_images: BTreeSet<_> =
        extract_markdown_path_references(&baseline.relative_path, &archived)
            .into_iter()
            .filter(|link| link.kind == MarkdownPathReferenceKind::Image)
            .map(|link| link.target_relative_path)
            .collect();
    let current_links = referenced_paths(note_path, markdown);
    let linked_aliases = linked_archive_aliases(baseline, &current_links);
    let standalone = immutable_baseline_resources(baseline)
        .filter(|file| {
            !original_images.contains(&file.relative_path)
                && !current_links.contains(&file.relative_path)
                && !linked_aliases.contains(file.digest.as_str())
        })
        .collect::<Vec<_>>();
    if standalone.is_empty() {
        return Ok(Cow::Borrowed(markdown));
    }
    include_standalone_links(note_path, markdown, &standalone).map(Cow::Owned)
}

fn linked_archive_aliases<'a>(
    baseline: &'a Baseline,
    current_links: &BTreeSet<PathBuf>,
) -> BTreeSet<&'a str> {
    let mut linked: BTreeSet<_> = baseline
        .local_attachment_aliases
        .iter()
        .filter(|alias| current_links.contains(&alias.local_path))
        .map(|alias| alias.digest.as_str())
        .collect();
    if linked.is_empty() {
        return linked;
    }
    let mut known = BTreeSet::new();
    for resource in &baseline.resources {
        let digest = resource.digest.as_str();
        if !known.insert(digest) {
            // One local alias does not identify which of several same-content files it replaces.
            linked.remove(digest);
        }
    }
    linked
}

fn referenced_paths(note_path: &Path, markdown: &str) -> BTreeSet<PathBuf> {
    extract_markdown_path_references(note_path, markdown)
        .into_iter()
        .map(|link| link.target_relative_path)
        .collect()
}

fn include_standalone_links(
    note_path: &Path,
    markdown: &str,
    standalone: &[&Resource],
) -> Result<String, store::Error> {
    let parent = note_path.parent().ok_or(store::Error::InvalidDirectory)?;
    let mut section = String::from("## 附件\n\n");
    for file in standalone {
        let target = relative_link(parent, &file.relative_path)?;
        section.push_str("- ");
        section.push_str(&attachment_markdown_link(&file.name, &target));
        section.push('\n');
    }
    let appended = format!("{markdown}\n\n{section}");
    let paths = referenced_paths(note_path, &appended);
    if standalone.iter().all(|file| paths.contains(&file.relative_path)) {
        return Ok(appended);
    }
    // An unterminated code fence or HTML block can absorb appended text.
    Ok(format!("{section}\n{markdown}"))
}

fn matches_reviewed_note(
    catalog: &Catalog,
    note: &CatalogNote,
    change: &ReviewedChange,
) -> io::Result<bool> {
    let current = catalog.active_note(note.note_id).map_err(io::Error::other)?;
    let metadata = catalog.note_editor_metadata(note.note_id).map_err(io::Error::other)?;
    Ok(current.is_some_and(|current| {
        current.relative_path == note.relative_path && current.kind == note.kind
    }) && metadata.is_some_and(|metadata| {
        metadata.encryption == NoteEncryption::Unencrypted
            && metadata.title_revision == change.title_revision
    }))
}

fn validate_scope(store: &Store, source: &Source, review: &WritebackReview) -> Result<(), Error> {
    if review.workspace_id != store.workspace().manifest().workspace_id
        || review.source_id != source.id
        || !store.mappings(source)?.contains(&review.mapping)
    {
        return Err(Error::StaleReview);
    }
    store.validate_mapping_path(&review.mapping.directory)?;
    Ok(())
}

fn copy_resources(
    note_path: &Path,
    baseline: &Baseline,
    markdown: &str,
    change: &ReviewedChange,
) -> Result<Vec<Resource>, Error> {
    let mut captured = change
        .attachments
        .iter()
        .map(|file| Resource {
            name: file.name.clone(),
            relative_path: file.relative_path.clone(),
            digest: file.digest.clone(),
            size: file.size,
        })
        .collect::<Vec<_>>();
    let referenced = referenced_paths(note_path, markdown);
    let changed: BTreeSet<_> = captured.iter().map(|file| file.relative_path.clone()).collect();
    let archived: BTreeMap<_, _> =
        baseline.resources.iter().map(|file| (file.digest.as_str(), file)).collect();
    for alias in &baseline.local_attachment_aliases {
        if referenced.contains(&alias.local_path) && !changed.contains(&alias.local_path) {
            let file = archived.get(alias.digest.as_str()).ok_or(store::Error::InvalidObject)?;
            captured.push(Resource { relative_path: alias.local_path.clone(), ..(*file).clone() });
        }
    }
    Ok(local_document_resources(note_path, markdown, captured, None, baseline))
}

fn copy_revision(note: &CatalogNote, change: &ReviewedChange) -> Result<String, store::Error> {
    let attachments = change
        .attachments
        .iter()
        .map(|file| (&file.relative_path, &file.digest))
        .collect::<Vec<_>>();
    let revision = serde_json::to_vec(&(
        note.note_id.to_string(),
        &note.relative_path,
        &note.title,
        change.title_revision,
        &change.baseline_digest,
        &change.markdown_digest,
        attachments,
    ))?;
    Ok(blake3::hash(&revision).to_hex().to_string())
}

fn matches_saved_copy(
    store: &Store,
    folder: &Path,
    note: &CatalogNote,
    baseline: &Baseline,
    restored: &[Resource],
    change: &ReviewedChange,
) -> bool {
    let Ok(markdown) = files::read_markdown(store.workspace(), &note.relative_path) else {
        return false;
    };
    if blake3::hash(markdown.as_bytes()).to_hex().as_str() != change.markdown_digest {
        return false;
    }
    let inspected = files::inspect_attachments(
        store.workspace(),
        folder,
        &note.relative_path,
        &markdown,
        Some(baseline),
        restored,
        baseline.expected_local_markdown() != change.markdown_digest,
    );
    inspected.is_ok_and(|files| files == change.attachments)
        && files::read_markdown(store.workspace(), &note.relative_path)
            .is_ok_and(|latest| latest == markdown)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standalone_links_remain_openable_before_an_unterminated_code_fence() {
        let path = Path::new("会议/副本.md");
        let markdown = "编辑稿\n\n```text\n仍在编辑的代码\n";
        let attachment = Resource {
            name: "附件 [材料] #1.pdf".to_owned(),
            relative_path: "Note Station 资源/附件 [材料] #1.pdf".into(),
            digest: blake3::hash(b"fixture").to_hex().to_string(),
            size: 7,
        };
        let copy = include_standalone_links(path, markdown, &[&attachment])
            .expect("生成可独立打开的附件链接");

        assert!(copy.ends_with(markdown), "布置附件时保留原保存正文");
        assert!(copy.contains(r"[附件 \[材料\] \#1.pdf]"));
        assert_eq!(referenced_paths(path, &copy), BTreeSet::from([attachment.relative_path]));
    }
}
