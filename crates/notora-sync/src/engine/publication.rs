use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use notora_core::scan::NOTE_STATION_RESOURCES_DIRECTORY;
use notora_core::{
    Catalog, CatalogNote, DocumentKind, NoteEncryption, NoteId, Workspace,
    allocate_title_bound_file_name, normalize_title_file_stem, parse_note_text_summary,
};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};

use crate::conversion::{CONVERTER_VERSION, Projection, project_html};
use crate::store::{
    Error as StoreError, Mapping, PathKind, Source, Store, digest_reader, ensure_directory,
    ensure_plain_path, sync_directory,
};

use super::local_attachments::{self, LocalAttachmentObservations};
use super::{
    Attachment, AttachmentGuard, Baseline, Conflict, Detail, Error, Intent, ItemState,
    LocalAttachmentAlias, LocalAttachmentSnapshot, PullContext, Reader, Resource,
};

mod plain_attachment_links;

#[derive(Default)]
pub(super) struct Local {
    pub path: Option<PathBuf>,
    pub title: Option<String>,
    pub digest: Option<String>,
    attachments: Option<LocalAttachmentObservations>,
}

impl Local {
    pub fn read(
        workspace: &Workspace,
        catalog: &Catalog,
        base: Option<&Baseline>,
    ) -> Result<Self, Error> {
        let Some(base) = base else { return Ok(Self::default()) };
        let path = catalog
            .active_note(base.note_id)?
            .map(|note| note.relative_path)
            .unwrap_or_else(|| base.relative_path.clone());
        Self::read_path(workspace, catalog, base.note_id, &path, Some(base))
    }

    pub fn read_after_conflict(
        workspace: &Workspace,
        catalog: &Catalog,
        intent: &Intent,
        path: &Path,
        base: Option<&Baseline>,
        cause: &Error,
    ) -> Result<Self, Error> {
        let mut local = Self::read_path(workspace, catalog, intent.target.note_id, path, base)?;
        if local.digest == intent.expected_body
            && (path != intent.target.relative_path
                || matches!(cause, Error::ConcurrentAttachmentEdit { .. }))
        {
            local.title.clone_from(&intent.expected_title);
        }
        Ok(local)
    }

    fn read_path(
        workspace: &Workspace,
        catalog: &Catalog,
        note_id: NoteId,
        relative: &Path,
        base: Option<&Baseline>,
    ) -> Result<Self, Error> {
        let note = catalog.active_note(note_id)?;
        if note.is_none() && catalog.trash_entry(note_id)?.is_some() {
            return Ok(Self::default());
        }
        if note.as_ref().is_none_or(|note| note.relative_path != relative)
            && catalog.active_path_belongs_to_another_note(relative, note_id)?
        {
            return Ok(Self::default());
        }
        let editor = catalog.note_editor_metadata(note_id)?;
        let title = note.as_ref().map(|note| note.title.clone());
        let digest = if editor.is_some_and(|editor| editor.encryption == NoteEncryption::Encrypted)
        {
            None
        } else {
            body_digest(workspace, relative)?
        };
        let mut aliases =
            base.into_iter().flat_map(Baseline::mutable_attachment_aliases).peekable();
        let expected_markdown = base.map(Baseline::expected_local_markdown);
        let attachments = match digest.as_deref() {
            Some(digest) if aliases.peek().is_some() || expected_markdown != Some(digest) => {
                let include_new = expected_markdown != Some(digest);
                Some(local_attachments::observe(workspace, relative, digest, aliases, include_new)?)
            }
            _ => None,
        };
        let path = (note.is_some() || digest.is_some()).then(|| relative.to_owned());
        Ok(Self { path, title, digest, attachments })
    }

    pub fn matches(&self, baseline: &Baseline) -> bool {
        self.path.as_ref() == Some(&baseline.relative_path)
            && self.title.as_deref() == Some(baseline.expected_local_title())
            && self.digest.as_deref() == Some(baseline.expected_local_markdown())
            && self.attachments.as_ref().is_none_or(|observed| !observed.has_changes)
    }

    pub fn attachment_guards(&self) -> &[AttachmentGuard] {
        self.attachments.as_ref().map_or(&[], |observed| observed.guards.as_slice())
    }

    pub fn matches_attachment_snapshot(&self, snapshot: Option<&LocalAttachmentSnapshot>) -> bool {
        match &self.attachments {
            Some(observed) => observed.matches_snapshot(snapshot),
            None => snapshot.is_none(),
        }
    }
}

pub(super) fn prepare<R: Reader>(
    context: &PullContext<'_, R>,
    detail: &Detail,
    mapping: &Mapping,
    base: Option<&Baseline>,
    local: &Local,
) -> Result<Baseline, Error> {
    let (note_id, relative_path) = if let Some(base) = base {
        (base.note_id, local.path.clone().unwrap_or_else(|| base.relative_path.clone()))
    } else {
        (NoteId::generate(), allocate_path(context, mapping, detail)?)
    };
    let aliases = base
        .filter(|base| base.object_id == detail.listing.object_id)
        .map_or(&[][..], |base| base.local_attachment_aliases.as_slice());
    let mut target = prepare_snapshot(context, detail, note_id, relative_path, aliases)?;
    if let Some(base) = base.filter(|base| local.matches(base)) {
        target.local_markdown = restore_plain_attachment_links(context.store, base, &target)?;
        if base.title == target.title {
            target.local_title.clone_from(&base.local_title);
        }
    }
    Ok(target)
}

/// Verify a concurrent saved edit against the entire remote revision before accepting it.
pub(super) fn adopt_matching_save(
    store: &Store,
    mapped_directory: &Path,
    base: &Baseline,
    target: &mut Baseline,
    local: &Local,
    allow_new_attachment_bindings: bool,
) -> Result<bool, Error> {
    let (Some(saved_digest), Some(saved_title)) = (local.digest.as_deref(), local.title.as_deref())
    else {
        return Ok(false);
    };
    let title_matches = saved_title == target.title
        || (base.title == target.title && saved_title == base.expected_local_title());
    if !title_matches
        || base.notebook_id != target.notebook_id
        || local.path.as_ref() != Some(&target.relative_path)
    {
        return Ok(false);
    }
    let saved = local_attachments::verified_markdown(
        store.workspace(),
        &target.relative_path,
        saved_digest,
    )?;
    let Some(aliases) = crate::outbound_projection::equivalent_attachment_aliases(
        store,
        mapped_directory,
        base,
        target,
        &saved,
        local.attachment_guards(),
    ) else {
        return Ok(false);
    };
    if !allow_new_attachment_bindings && aliases != target.local_attachment_aliases {
        return Ok(false);
    }
    let mut candidate = target.clone();
    candidate.local_attachment_aliases = aliases;
    if !crate::outbound_projection::matches_archived_body(store, &candidate, &saved, saved_digest) {
        return Ok(false);
    }
    candidate.local_markdown = (saved_digest != target.markdown)
        .then(|| store.put_object(saved.as_bytes()))
        .transpose()?;
    candidate.local_title = (saved_title != target.title).then(|| saved_title.to_owned());
    *target = candidate;
    Ok(true)
}

fn restore_plain_attachment_links(
    store: &Store,
    base: &Baseline,
    target: &Baseline,
) -> Result<Option<String>, Error> {
    let Some(local) = base.local_markdown.as_deref() else { return Ok(None) };
    if base.relative_path != target.relative_path
        || base.markdown == local
        || target.local_attachment_aliases.is_empty()
    {
        return Ok(None);
    }
    let Some(local) = store.object(local).ok().and_then(|bytes| String::from_utf8(bytes).ok())
    else {
        return Ok(None);
    };
    let Some(previous) = load_projection(store, base) else { return Ok(None) };
    let Some(current) = load_projection(store, target) else { return Ok(None) };
    plain_attachment_links::restore(
        &target.relative_path,
        &local,
        &previous,
        &current,
        &target.local_attachment_aliases,
    )
    .map(|restored| store.put_object(restored.as_bytes()).map_err(Error::from))
    .transpose()
}

fn load_projection(store: &Store, baseline: &Baseline) -> Option<Projection> {
    let projection: Projection =
        serde_json::from_slice(&store.object(&baseline.projection).ok()?).ok()?;
    (blake3::hash(projection.markdown.as_bytes()).to_hex().as_str() == baseline.markdown)
        .then_some(projection)
}

pub(super) fn prepare_at<R: Reader>(
    context: &PullContext<'_, R>,
    detail: &Detail,
    note_id: NoteId,
    relative_path: PathBuf,
) -> Result<Baseline, Error> {
    prepare_snapshot(context, detail, note_id, relative_path, &[])
}

fn prepare_snapshot<R: Reader>(
    context: &PullContext<'_, R>,
    detail: &Detail,
    note_id: NoteId,
    relative_path: PathBuf,
    aliases: &[LocalAttachmentAlias],
) -> Result<Baseline, Error> {
    let target_directory = relative_path.parent().ok_or(StoreError::InvalidDirectory)?;
    let staged = stage_resources(context, detail, note_id, target_directory, aliases)?;
    let projection = project_html(&detail.html, &staged.links);
    Ok(Baseline {
        object_id: detail.listing.object_id.clone(),
        notebook_id: detail.listing.notebook_id.clone(),
        version: detail.listing.version.clone(),
        note_id,
        relative_path,
        title: note_title(&detail.listing.title),
        html: context.store.put_object(detail.html.as_bytes())?,
        markdown: context.store.put_object(projection.markdown.as_bytes())?,
        local_markdown: None,
        local_title: None,
        metadata: context
            .store
            .put_object(&serde_json::to_vec(&detail.metadata).map_err(StoreError::from)?)?,
        projection: context
            .store
            .put_object(&serde_json::to_vec(&projection).map_err(StoreError::from)?)?,
        converter_version: CONVERTER_VERSION,
        format_limitations: projection.limitations.len(),
        resources: staged.resources,
        local_attachment_aliases: staged.aliases,
    })
}

fn allocate_path<R: Reader>(
    context: &PullContext<'_, R>,
    mapping: &Mapping,
    detail: &Detail,
) -> Result<PathBuf, Error> {
    let relative = initial_directory(mapping, &detail.metadata);
    let directory = context.store.validate_mapping_path(&relative)?;
    create_workspace_directories(context.workspace, &relative)?;
    let occupied = context
        .catalog
        .active_notes()?
        .into_iter()
        .map(|note| note.relative_path)
        .collect::<Vec<_>>();
    let allocation = allocate_title_bound_file_name(
        &directory,
        &relative,
        &normalize_title_file_stem(&detail.listing.title),
        DocumentKind::Markdown,
        None,
        &occupied,
    )?
    .ok_or(Error::NoFileName)?;
    Ok(relative.join(allocation.file_name))
}

fn initial_directory(mapping: &Mapping, metadata: &serde_json::Value) -> PathBuf {
    if mapping.directory.as_os_str().is_empty() {
        return crate::path_tag::directory(metadata).unwrap_or_default();
    }
    mapping.directory.clone()
}

pub(super) fn matches_initial_directory(
    store: &Store,
    mapping: &Mapping,
    target: &Baseline,
) -> Result<bool, Error> {
    let parent = target.relative_path.parent();
    if !mapping.directory.as_os_str().is_empty() {
        return Ok(parent == Some(&mapping.directory));
    }
    let metadata =
        serde_json::from_slice(&store.object(&target.metadata)?).map_err(StoreError::from)?;
    Ok(parent == Some(initial_directory(mapping, &metadata).as_path()))
}

pub(super) fn note_title(title: &str) -> String {
    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    if title.is_empty() { notora_core::DEFAULT_NOTE_TITLE.to_owned() } else { title }
}

struct StagedResources {
    resources: Vec<Resource>,
    links: BTreeMap<String, String>,
    aliases: Vec<LocalAttachmentAlias>,
}

fn stage_resources<R: Reader>(
    context: &PullContext<'_, R>,
    detail: &Detail,
    note_id: NoteId,
    note_directory: &Path,
    aliases: &[LocalAttachmentAlias],
) -> Result<StagedResources, Error> {
    let mut resources = Vec::new();
    let mut links = BTreeMap::new();
    let mut by_file = BTreeMap::<&str, Resource>::new();
    for attachment in &detail.attachments {
        if context.control.is_paused() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "同步已暂停").into());
        }
        let resource = if let Some(resource) = by_file.get(attachment.file_id.as_str()) {
            resource.clone()
        } else {
            let mut pending = context.store.stage_object()?;
            context.download_attachment(detail, attachment, &mut pending)?;
            let (digest, size) = context.store.commit_object(pending)?;
            let resource = Resource {
                name: attachment.name.clone(),
                relative_path: attachment_path(note_id, &digest, &attachment.name),
                digest,
                size,
            };
            by_file.insert(&attachment.file_id, resource.clone());
            resources.push(resource.clone());
            resource
        };
        let link = relative_link(note_directory, &resource.relative_path)?;
        if !attachment.reference.is_empty()
            && links
                .insert(attachment.reference.clone(), link.clone())
                .is_some_and(|prior| prior != link)
        {
            return Err(Error::RemoteChanged);
        }
    }
    if !resources.is_empty() {
        context.confirm_downloaded_version(detail).map_err(|error| match error {
            Error::RemoteChanged => Error::AttachmentRevisionChanged,
            other => other,
        })?;
        if let Some(hint) =
            context.attachment_hints.and_then(|hints| hints.get(&detail.listing.object_id))
            && !hint.matches_new_archive(&detail.metadata, |index, evidence| {
                context.verify_archived_attachment(&resources, index, evidence)
            })
        {
            return Err(Error::RemoteChanged);
        }
    }
    let aliases = verified_attachment_aliases(detail, aliases, &by_file);
    Ok(StagedResources { resources, links, aliases })
}

impl<R: Reader> PullContext<'_, R> {
    pub(super) fn download_attachment(
        &self,
        detail: &Detail,
        attachment: &Attachment,
        destination: &mut dyn Write,
    ) -> io::Result<()> {
        if self.control.is_paused() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "同步已暂停"));
        }
        let mut output = AttachmentOutput {
            destination,
            listing: &detail.listing,
            received: 0,
            size: attachment.size,
            control: self.control,
            emit: self.emit,
        };
        output.report_progress();
        self.reader.download(detail, attachment, &mut output)
    }

    pub(super) fn confirm_downloaded_version(&self, detail: &Detail) -> Result<Detail, Error> {
        let confirmed = self.read_detail(&detail.listing)?;
        if detail.listing != confirmed.listing
            || detail.attachments != confirmed.attachments
            || detail.html != confirmed.html
        {
            return Err(Error::RemoteChanged);
        }
        Ok(confirmed)
    }
}

fn verified_attachment_aliases(
    detail: &Detail,
    aliases: &[LocalAttachmentAlias],
    by_file: &BTreeMap<&str, Resource>,
) -> Vec<LocalAttachmentAlias> {
    if aliases.is_empty() {
        return Vec::new();
    }
    let present: HashSet<_> = detail
        .attachments
        .iter()
        .map(|asset| (asset.file_id.as_str(), asset.reference.as_str()))
        .collect();
    aliases
        .iter()
        .filter(|alias| {
            present.contains(&(alias.remote_file_id.as_str(), alias.remote_reference.as_str()))
                && by_file
                    .get(alias.remote_file_id.as_str())
                    .is_some_and(|resource| resource.digest == alias.digest)
        })
        .cloned()
        .collect()
}

struct AttachmentOutput<'a> {
    destination: &'a mut dyn Write,
    listing: &'a super::Listing,
    received: u64,
    size: Option<u64>,
    control: &'a super::PullControl,
    emit: &'a dyn Fn(super::Progress<'_>),
}

impl AttachmentOutput<'_> {
    fn report_progress(&self) {
        (self.emit)(super::Progress::Note {
            notebook_id: &self.listing.notebook_id,
            title: &self.listing.title,
            stage: super::NoteStage::Attachment { received: self.received, size: self.size },
        });
    }
}

impl Write for AttachmentOutput<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.control.is_paused() {
            return Err(io::Error::other("同步已暂停"));
        }
        let written = self.destination.write(bytes)?;
        self.received += written as u64;
        self.report_progress();
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.destination.flush()
    }
}

pub(super) fn attachment_path(note_id: NoteId, digest: &str, name: &str) -> PathBuf {
    const MAXIMUM_NAME_BYTES: usize = 120;
    let name = normalize_title_file_stem(name);
    let end = name.floor_char_boundary(MAXIMUM_NAME_BYTES.min(name.len()));
    Path::new(NOTE_STATION_RESOURCES_DIRECTORY)
        .join(note_id.to_string())
        .join(format!("{digest}-{}", name[..end].trim_end_matches(['.', ' '])))
}

pub(crate) fn relative_link(parent: &Path, resource: &Path) -> Result<String, StoreError> {
    let mut link = String::new();
    for _ in parent.components() {
        link.push_str("../");
    }
    for (index, component) in resource.components().enumerate() {
        if index > 0 {
            link.push('/');
        }
        let Component::Normal(component) = component else {
            return Err(StoreError::InvalidDirectory);
        };
        let component = component.to_str().ok_or(StoreError::InvalidDirectory)?;
        link.push_str(&utf8_percent_encode(component, NON_ALPHANUMERIC).to_string());
    }
    Ok(link)
}

pub(super) fn resources_available(workspace: &Workspace, base: &Baseline) -> bool {
    base.resources.iter().all(|resource| {
        plain_workspace_file(workspace, &resource.relative_path)
            .ok()
            .and_then(|path| fs::metadata(path).ok())
            .is_some_and(|metadata| metadata.len() == resource.size)
            && body_digest(workspace, &resource.relative_path)
                .is_ok_and(|digest| digest.as_ref() == Some(&resource.digest))
    })
}

pub(super) fn restore_missing_resources(
    workspace: &Workspace,
    store: &Store,
    baseline: &Baseline,
    published: &dyn Fn(NoteId),
) -> Result<(), Error> {
    for resource in &baseline.resources {
        let path = plain_workspace_file(workspace, &resource.relative_path)?;
        if !path.try_exists()? && publish_resource(workspace, store, resource, baseline.note_id)? {
            published(baseline.note_id);
        }
    }
    Ok(())
}

/// Restore a verified original from an active or explicitly detached note of this source.
pub fn restore_cached_attachment(
    store: &Store,
    source: &Source,
    relative_path: &Path,
) -> Result<(), Error> {
    let _lease = store.acquire_writer()?;
    store.require_active(source)?;
    let remote_resource = store.baselines(source)?.into_iter().find_map(|baseline| {
        baseline
            .resources
            .into_iter()
            .find(|resource| resource.relative_path == relative_path)
            .map(|resource| (baseline.note_id, resource))
    });
    let bound_resource = match remote_resource {
        Some(found) => Some(found),
        None => {
            store.bound_merge_resources(source)?.into_iter().find_map(|(note_id, resources)| {
                resources
                    .into_iter()
                    .find(|resource| resource.relative_path == relative_path)
                    .map(|resource| (note_id, resource))
            })
        }
    };
    let (note_id, resource) = match bound_resource {
        Some(found) => found,
        None => detached_attachment(store, source, relative_path)?
            .ok_or(Error::AttachmentOutsideSource)?,
    };
    if !store.object_is_cached(&resource.digest, resource.size) {
        return Err(Error::CachedAttachmentUnavailable);
    }
    publish_resource(store.workspace(), store, &resource, note_id).map(|_| ())
}

fn detached_attachment(
    store: &Store,
    source: &Source,
    relative_path: &Path,
) -> Result<Option<(NoteId, Resource)>, Error> {
    let owner_directory = Path::new(NOTE_STATION_RESOURCES_DIRECTORY);
    let baseline = store.detached_attachment_baselines(source)?.into_iter().find(|baseline| {
        relative_path.parent() == Some(owner_directory.join(baseline.note_id.to_string()).as_path())
    });
    let Some(baseline) = baseline else { return Ok(None) };
    let archived = store.restored_merge_resources(source, &baseline)?;
    Ok(baseline
        .resources
        .into_iter()
        .chain(archived)
        .find(|resource| resource.relative_path == relative_path)
        .map(|resource| (baseline.note_id, resource)))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DetachedNoteAttachments {
    pub title: String,
    pub resources: Vec<Resource>,
}

impl Store {
    /// Local attachments for active notes that were explicitly detached from this source.
    pub fn detached_note_attachments(
        &self,
        source: &Source,
        catalog: &Catalog,
    ) -> Result<HashMap<NoteId, DetachedNoteAttachments>, Error> {
        let mut detached = HashMap::new();
        for baseline in self.detached_attachment_baselines(source)? {
            let Some(note) = catalog.active_note(baseline.note_id)? else { continue };
            let mut archived = self.restored_merge_resources(source, &baseline)?;
            self.retain_saved_merge_resources(&note.relative_path, &mut archived);
            let mut resources = baseline.resources;
            archived.retain(|resource| {
                !resources.iter().any(|confirmed| confirmed.relative_path == resource.relative_path)
            });
            resources.extend(archived);
            if !resources.is_empty() {
                detached
                    .insert(note.note_id, DetachedNoteAttachments { title: note.title, resources });
            }
        }
        Ok(detached)
    }

    /// Originals kept by an applied merge that the active saved Markdown still links to.
    pub fn referenced_merge_resources(
        &self,
        source: &Source,
        catalog: &Catalog,
    ) -> Result<HashMap<NoteId, Vec<Resource>>, Error> {
        let mut referenced = HashMap::new();
        for (note_id, mut resources) in self.bound_merge_resources(source)? {
            let Some(note) = catalog.active_note(note_id)? else { continue };
            self.retain_saved_merge_resources(&note.relative_path, &mut resources);
            if !resources.is_empty() {
                referenced.insert(note_id, resources);
            }
        }
        Ok(referenced)
    }

    fn retain_saved_merge_resources(&self, note_path: &Path, resources: &mut Vec<Resource>) {
        if resources.is_empty() {
            return;
        }
        match crate::writeback_review::files::read_markdown(self.workspace(), note_path) {
            Ok(markdown) => {
                crate::conflict::retain_referenced_resources(note_path, &markdown, resources)
            }
            Err(_) => resources.clear(),
        }
    }
}

struct PublicationChecks<'a> {
    check_attachments: &'a dyn Fn() -> io::Result<bool>,
    published: &'a dyn Fn(NoteId),
}

pub(super) fn apply_intent(
    workspace: &Workspace,
    catalog: &Catalog,
    store: &Store,
    source: &Source,
    control: &super::PullControl,
    intent: &Intent,
    published: &dyn Fn(NoteId),
) -> Result<ItemState, Error> {
    apply_intent_checked(
        workspace,
        catalog,
        store,
        source,
        control,
        intent,
        PublicationChecks {
            check_attachments: &|| attachments_match(workspace, intent),
            published,
        },
    )
}

fn apply_intent_checked(
    workspace: &Workspace,
    catalog: &Catalog,
    store: &Store,
    source: &Source,
    control: &super::PullControl,
    intent: &Intent,
    checks: PublicationChecks<'_>,
) -> Result<ItemState, Error> {
    let PublicationChecks { check_attachments, published } = checks;
    let target = &intent.target;
    if control.is_paused() {
        return Ok(ItemState::Deferred);
    }
    let initial_check = check_attachments();
    if !matches!(initial_check, Ok(true)) {
        let rollback = !catalog_has_published(catalog, intent)?;
        check_attachments_before_swap(workspace, intent, initial_check, rollback)?;
    }
    let merged_resources = intent.merged.iter().flat_map(|merged| &merged.archived_resources);
    for resource in target.resources.iter().chain(merged_resources) {
        if publish_resource(workspace, store, resource, target.note_id)? {
            published(target.note_id);
        }
    }
    let body = store.object(intent.published_markdown())?;
    let body = String::from_utf8(body).map_err(io::Error::other)?;
    let state = publish_note(workspace, catalog, control, intent, body, &check_attachments)?;
    if state == ItemState::Applied {
        check_attachments_after_swap(workspace, intent, check_attachments(), false)?;
        store.complete_publication(source, intent)?;
    }
    Ok(state)
}

pub(super) fn publish_resource(
    workspace: &Workspace,
    store: &Store,
    resource: &Resource,
    note_id: NoteId,
) -> Result<bool, Error> {
    let directory = Path::new(NOTE_STATION_RESOURCES_DIRECTORY).join(note_id.to_string());
    if resource.relative_path.parent() != Some(directory.as_path()) {
        return Err(StoreError::InvalidDirectory.into());
    }
    create_workspace_directories(workspace, &directory)?;
    let path = plain_workspace_file(workspace, &resource.relative_path)?;
    if path.exists() {
        if body_digest(workspace, &resource.relative_path)?.as_ref() == Some(&resource.digest) {
            return Ok(false);
        }
        return Err(io::Error::new(io::ErrorKind::InvalidData, "附件路径已有不同内容").into());
    }
    let parent = path.parent().ok_or(StoreError::InvalidDirectory)?;
    let mut pending = tempfile::NamedTempFile::new_in(parent)?;
    store.copy_object(&resource.digest, &mut pending)?;
    pending.as_file().sync_all()?;
    pending.persist_noclobber(&path).map_err(|error| error.error)?;
    sync_directory(parent)?;
    Ok(true)
}

pub(super) fn publication_started(
    workspace: &Workspace,
    catalog: &Catalog,
    intent: &Intent,
) -> Result<bool, Error> {
    let target = &intent.target;
    let recovery = recovery_path(intent)?;
    if let Some(displaced) = body_digest(workspace, &recovery)?
        && (displaced != intent.published_markdown()
            || !attachments_match(workspace, intent).is_ok_and(|matches| matches))
    {
        return Ok(true);
    }
    if body_digest(workspace, &target.relative_path)?.as_deref()
        != Some(intent.published_markdown())
    {
        return Ok(false);
    }
    if intent.expected_body.as_deref() != Some(intent.published_markdown()) {
        return Ok(true);
    }
    // With no change to the active body, only a committed title or a displaced
    // file can distinguish publication from a merely staged attachment update.
    if intent.expected_title.as_deref() == Some(intent.published_title()) {
        return Ok(false);
    }
    Ok(catalog
        .active_note(target.note_id)?
        .is_some_and(|note| note.title == intent.published_title()))
}

fn attachments_match(workspace: &Workspace, intent: &Intent) -> io::Result<bool> {
    if intent.expected_local_attachments.is_empty() {
        return Ok(true);
    }
    super::local_attachments::verify(workspace, &intent.expected_local_attachments)
}

fn catalog_has_published(catalog: &Catalog, intent: &Intent) -> Result<bool, Error> {
    let digest = blake3::Hash::from_hex(intent.published_markdown())
        .map_err(|_| StoreError::InvalidObject)?;
    Ok(catalog.active_note(intent.target.note_id)?.is_some_and(|note| {
        note.relative_path == intent.target.relative_path && note.content_hash == digest.as_bytes()
    }))
}

fn check_attachments_before_swap(
    workspace: &Workspace,
    intent: &Intent,
    checked: io::Result<bool>,
    rollback: bool,
) -> Result<(), Error> {
    match checked {
        Ok(true) => Ok(()),
        Err(error) if body_digest(workspace, &recovery_path(intent)?)?.is_none() => {
            Err(error.into())
        }
        Ok(false) | Err(_) => attachment_conflict(workspace, intent, rollback),
    }
}

fn check_attachments_after_swap(
    workspace: &Workspace,
    intent: &Intent,
    checked: io::Result<bool>,
    rollback: bool,
) -> Result<(), Error> {
    if matches!(checked, Ok(true)) {
        return Ok(());
    }
    attachment_conflict(workspace, intent, rollback)
}

fn attachment_conflict(
    workspace: &Workspace,
    intent: &Intent,
    rollback: bool,
) -> Result<(), Error> {
    let target = &intent.target.relative_path;
    let recovery = recovery_path(intent)?;
    let staged = intent.published_markdown();
    let local_path = if body_digest(workspace, &recovery)?.is_none_or(|body| body == staged)
        || body_digest(workspace, target)?.as_deref() == intent.expected_body.as_deref()
        || (rollback
            && super::replace::restore_uncommitted(
                &workspace.root().join(target),
                &workspace.root().join(&recovery),
                staged,
            )?) {
        target.clone()
    } else {
        recovery
    };
    Err(Error::ConcurrentAttachmentEdit { local_path })
}

fn recovery_path(intent: &Intent) -> Result<PathBuf, StoreError> {
    let target = &intent.target;
    let digest = intent.published_markdown();
    if !crate::store::valid_digest(digest) {
        return Err(StoreError::InvalidObject);
    }
    let parent = target.relative_path.parent().ok_or(StoreError::InvalidDirectory)?;
    if intent.expected_local_attachments.is_empty() {
        return Ok(parent.join(format!(".notora-sync-{}-{digest}.tmp", target.note_id)));
    }
    let identity = (
        &target.object_id,
        &target.notebook_id,
        &target.version,
        &intent.expected_body,
        &intent.expected_title,
        digest,
        intent.published_title(),
        &intent.expected_local_attachments,
    );
    let checkpoint = blake3::hash(&serde_json::to_vec(&identity)?).to_hex();
    // The numeric suffix also excludes this durable checkpoint from the file monitor.
    Ok(parent.join(format!(".notora-sync-{}-{checkpoint}.guard.0.0.tmp", target.note_id)))
}

pub(super) fn publish_local_links(
    store: &Store,
    catalog: &Catalog,
    control: &super::PullControl,
    intent: &Intent,
) -> Result<ItemState, Error> {
    let body = String::from_utf8(store.object(intent.published_markdown())?)
        .map_err(|_| StoreError::InvalidObject)?;
    publish_note(store.workspace(), catalog, control, intent, body, &|| Ok(true))
}

fn publish_note(
    workspace: &Workspace,
    catalog: &Catalog,
    control: &super::PullControl,
    intent: &Intent,
    body: String,
    check_attachments: &impl Fn() -> io::Result<bool>,
) -> Result<ItemState, Error> {
    let target = &intent.target;
    let recovery = workspace.root().join(recovery_path(intent)?);
    let path = plain_workspace_file(workspace, &target.relative_path)?;
    let directory = path.parent().ok_or(StoreError::InvalidDirectory)?;
    let mut pending = tempfile::NamedTempFile::new_in(directory)?;
    pending.write_all(body.as_bytes())?;
    pending.as_file().sync_all()?;
    let file_size = body.len() as u64;
    let note = CatalogNote {
        note_id: target.note_id,
        relative_path: target.relative_path.clone(),
        kind: DocumentKind::Markdown,
        title: intent.published_title().to_owned(),
        excerpt: parse_note_text_summary(DocumentKind::Markdown, intent.published_title(), &body)
            .excerpt,
        modified_at: pending.as_file().metadata()?.modified().unwrap_or_else(|_| SystemTime::now()),
        file_size,
        content_hash: blake3::hash(body.as_bytes()).as_bytes().to_vec(),
        starred: false,
    };
    let mut publication_error = None;
    let mut deferred = false;
    let rollback =
        !intent.expected_local_attachments.is_empty() && !catalog_has_published(catalog, intent)?;
    let outcome =
        catalog.publish_markdown_projection(&note, body, intent.expected_title.as_deref(), || {
            let protected = control.protected.read().unwrap_or_else(|error| error.into_inner());
            if protected.contains(&target.note_id) || control.is_paused() {
                deferred = true;
                return Err(io::Error::other("编辑中的笔记等待后续同步"));
            }
            if let Err(error) =
                check_attachments_before_swap(workspace, intent, check_attachments(), rollback)
                    .and_then(|()| publish_note_file(workspace, intent, &path, &recovery, pending))
                    .and_then(|()| {
                        check_attachments_after_swap(
                            workspace,
                            intent,
                            check_attachments(),
                            rollback,
                        )
                    })
            {
                publication_error = Some(error);
                return Err(io::Error::other("写入笔记正文时检测到变化"));
            }
            Ok(())
        });
    if deferred {
        return Ok(ItemState::Deferred);
    }
    if let Some(error) = publication_error {
        return Err(error);
    }
    outcome?;
    Ok(ItemState::Applied)
}

fn publish_note_file(
    workspace: &Workspace,
    intent: &Intent,
    path: &Path,
    recovery: &Path,
    pending: tempfile::NamedTempFile,
) -> Result<(), Error> {
    let staged = intent.published_markdown();
    let Some(expected) = &intent.expected_body else {
        if body_digest(workspace, &intent.target.relative_path)?.as_deref() != Some(staged) {
            pending.persist_noclobber(path).map_err(|error| error.error)?;
            sync_directory(path.parent().ok_or(StoreError::InvalidDirectory)?)?;
        }
        return Ok(());
    };
    if !recovery.exists()
        && body_digest(workspace, &intent.target.relative_path)?.as_deref() == Some(staged)
    {
        return Ok(());
    }
    let retention = if intent.expected_local_attachments.is_empty() {
        super::replace::Original::Archive
    } else {
        super::replace::Original::KeepAtCheckpoint
    };
    match super::replace::replace_existing(path, recovery, pending, expected, staged, retention)? {
        super::replace::ReplaceOutcome::Published => Ok(()),
        super::replace::ReplaceOutcome::Conflict { local_path } => {
            let local_path = local_path
                .strip_prefix(workspace.root())
                .map_err(|_| StoreError::InvalidDirectory)?
                .to_owned();
            Err(Error::ConcurrentReplacement { local_path })
        }
    }
}

#[cfg(all(
    test,
    any(windows, target_vendor = "apple", target_os = "linux", target_os = "android")
))]
#[path = "publication/tests.rs"]
mod tests;

pub(super) fn capture_conflict(
    store: &Store,
    source: &Source,
    base: Option<&Baseline>,
    local: &Local,
    mut remote: Baseline,
    remote_state: super::ConflictRemoteState,
) -> Result<(), Error> {
    remote.local_markdown = None;
    let local_title = local.title.clone();
    let mut local_attachments = local
        .attachments
        .as_ref()
        .filter(|observed| !observed.guards.is_empty())
        .map(|observed| local_attachments::capture(store, observed))
        .transpose()?;
    if let Some(snapshot) = &mut local_attachments {
        snapshot.note_path =
            conflict_note_path(&snapshot.note_path, &remote.relative_path).to_owned();
    }
    let (local, retained_merge_attachments) = match (&local.digest, &local.path) {
        (Some(expected), Some(relative)) => {
            let path = plain_workspace_file(store.workspace(), relative)?;
            let bytes = fs::read(path)?;
            let digest = store.put_object(&bytes)?;
            if &digest != expected {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "本地内容正在变化，请重试同步",
                )
                .into());
            }
            let same_binding = base.filter(|base| {
                base.note_id == remote.note_id && base.object_id == remote.object_id
            });
            let note_path = conflict_note_path(relative, &remote.relative_path);
            let retained = retained_merge_snapshot(store, source, same_binding, note_path, &bytes)?;
            (Some(digest), retained)
        }
        _ => (None, None),
    };
    store.record_conflict(
        source,
        &Conflict {
            base: base.cloned(),
            local,
            local_title,
            local_attachments,
            retained_merge_attachments,
            remote,
            remote_state,
        },
    )?;
    Ok(())
}

fn retained_merge_snapshot(
    store: &Store,
    source: &Source,
    base: Option<&Baseline>,
    note_path: &Path,
    bytes: &[u8],
) -> Result<Option<LocalAttachmentSnapshot>, Error> {
    let (Some(base), Ok(markdown)) = (base, std::str::from_utf8(bytes)) else { return Ok(None) };
    let mut resources = store.restored_merge_resources(source, base)?;
    crate::conflict::retain_referenced_resources(note_path, markdown, &mut resources);
    Ok((!resources.is_empty())
        .then(|| LocalAttachmentSnapshot { note_path: note_path.to_owned(), resources }))
}

fn conflict_note_path<'a>(local_path: &'a Path, remote_path: &'a Path) -> &'a Path {
    if DocumentKind::from_path(local_path) != Some(DocumentKind::Markdown)
        && local_path.parent() == remote_path.parent()
    {
        return remote_path;
    }
    local_path
}

pub(super) fn body_digest(workspace: &Workspace, relative: &Path) -> io::Result<Option<String>> {
    let path = plain_workspace_file(workspace, relative)?;
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(Some(digest_reader(&mut file, &mut io::sink())?.0))
}

fn plain_workspace_file(workspace: &Workspace, relative: &Path) -> io::Result<PathBuf> {
    let absolute = workspace.resolve_relative_path(relative).map_err(io::Error::other)?;
    if absolute != workspace.root().join(relative) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "同步路径不得经过符号链接"));
    }
    ensure_plain_path(&absolute, PathKind::File)?;
    Ok(absolute)
}

fn create_workspace_directories(workspace: &Workspace, relative: &Path) -> Result<(), Error> {
    let mut path = workspace.root().to_path_buf();
    for component in relative.components() {
        let Component::Normal(component) = component else {
            return Err(StoreError::InvalidDirectory.into());
        };
        path.push(component);
        ensure_directory(&path)?;
    }
    Ok(())
}
