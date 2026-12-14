//! Advance the local checkpoint after a durable and independently verified remote write.

pub(super) mod move_links;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};

use notora_core::scan::is_workspace_resource_path;
use notora_core::{Catalog, CatalogError, DocumentKind, NoteEncryption, NoteId, Workspace};
use uuid::Uuid;

use crate::outbound_projection::{
    self, Manifest, prepare_create, prepare_mapped_edit, prepare_move, prepare_multipart_create,
    remote_identity,
};
use crate::outbox::{
    self, ChangeKind, ExpectedReadBack, MoveApproval, Operation, Outbox, Phase, RemoteDisposition,
    RemoteRevision, UploadedAttachment,
};
use crate::store::{self, Mapping, Source, Store};

use super::publication::{prepare_at, publication_started, publish_resource};
use super::{
    Attachment, AttachmentGuard, Baseline, Detail, Disposition, Intent, ItemState, Listing,
    LocalAttachmentAlias, PullContext, PullControl, Reader, records::MergedContent,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmedWriteOutcome {
    Advanced,
    AlreadyApplied,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfirmedWriteError {
    #[error(transparent)]
    Store(#[from] store::Error),
    #[error(transparent)]
    Outbox(#[from] outbox::Error),
    #[error(transparent)]
    Projection(#[from] outbound_projection::Error),
    #[error("{0}")]
    Pull(#[from] super::Error),
    #[error("发送结果尚未经过可信回读确认")]
    Unconfirmed,
    #[error("远端回读与确认结果不一致")]
    ReadBackMismatch,
    #[error("当前笔记绑定已变化")]
    BindingChanged,
    #[error("该笔记已有待处理的同步变更")]
    PendingPull,
    #[error("编辑中的笔记等待发布移动后的附件链接")]
    EditorProtected,
    #[error("尚不支持推进此类远端操作的基线")]
    Unsupported,
}

pub struct ConfirmedWrite<'a, R> {
    pub workspace: &'a Workspace,
    pub catalog: &'a Catalog,
    pub store: &'a Store,
    pub source: &'a Source,
    pub operation_id: Uuid,
    pub reader: &'a R,
    pub detail: &'a Detail,
}

/// Apply the read-back checkpoint without publishing a new local note file or catalog title.
pub fn advance_confirmed_write(
    request: &ConfirmedWrite<'_, impl Reader>,
) -> Result<ConfirmedWriteOutcome, ConfirmedWriteError> {
    let lease = request.store.acquire_writer()?;
    advance_confirmed_write_locked(request, &lease, false, &PullControl::default())
}

pub(crate) fn advance_confirmed_write_locked(
    request: &ConfirmedWrite<'_, impl Reader>,
    _lease: &store::WriterLease,
    use_archived_attachments: bool,
    control: &PullControl,
) -> Result<ConfirmedWriteOutcome, ConfirmedWriteError> {
    request.store.require_active(request.source)?;
    if request.store.workspace().descriptor() != request.workspace.descriptor() {
        return Err(store::Error::ForeignStore.into());
    }
    let operation = Outbox::open(request.store)?
        .operations(request.source)?
        .into_iter()
        .find(|operation| operation.id == request.operation_id)
        .ok_or(outbox::Error::MissingOperation)?;
    let confirmation = Confirmation::read(&operation)?;
    confirmation.check_detail(request.detail)?;
    let mapping = request.mapping(&confirmation.remote.notebook_id)?;

    let Some(binding) = request.binding(&confirmation, &operation)? else {
        if operation.change.kind != ChangeKind::Create {
            return Err(ConfirmedWriteError::BindingChanged);
        }
        return request.bind_created_note(
            &confirmation,
            &operation,
            &mapping,
            use_archived_attachments,
        );
    };
    if operation.change.kind == ChangeKind::Move {
        return request.advance_move(binding, &operation, &confirmation, &mapping, control);
    }
    if binding.version == confirmation.remote.version {
        request.reconcile_applied_binding(binding, &confirmation, &operation, &mapping)?;
        return Ok(ConfirmedWriteOutcome::AlreadyApplied);
    }
    if confirmation.base.is_none_or(|base| binding.version != base.version) {
        return Err(ConfirmedWriteError::BindingChanged);
    }
    request.ensure_no_pending_pull(&binding.object_id)?;
    if operation.expected_path_tags(request.store, &binding, &mapping)?.is_some_and(|tags| {
        !outbound_projection::matches_path_tags(&request.detail.metadata, &tags)
    }) {
        return Err(ConfirmedWriteError::ReadBackMismatch);
    }
    let prepared = confirmation.rebuild_candidate(
        request.store,
        ConfirmedOrigin::Bound(&binding),
        &operation,
        &mapping,
    )?;
    request.advance_binding(&binding, prepared, &confirmation, &mapping, use_archived_attachments)
}

pub(crate) fn create_candidate_path(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    note_id: NoteId,
    mapping: &Mapping,
) -> Result<Option<PathBuf>, ConfirmedWriteError> {
    let has_sync_history: bool = store
        .connection()
        .query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM bindings WHERE note_id = ?1
                 UNION ALL
                 SELECT 1 FROM detached_bindings WHERE note_id = ?1
             )",
            [note_id.to_string()],
            |row| row.get(0),
        )
        .map_err(store::Error::from)?;
    if has_sync_history || store.copy_blocks_create(source, note_id)? {
        return Ok(None);
    }
    let path = eligible_path(catalog, note_id, |path| mapping.contains_note_path(path))
        .map_err(super::Error::from)?;
    Ok(path.filter(|path| {
        crate::writeback_review::files::read_markdown(store.workspace(), path).is_ok()
    }))
}

impl Baseline {
    /// A filename change within the same directory preserves the snapshot's relative links.
    pub(crate) fn current_edit_path(
        &self,
        workspace: &Workspace,
        catalog: &Catalog,
        approved_path: Option<&Path>,
    ) -> Result<Option<PathBuf>, CatalogError> {
        checked_note_path(workspace, catalog, self.note_id, |path| {
            !is_workspace_resource_path(path)
                && path.parent() == approved_path.unwrap_or(&self.relative_path).parent()
        })
    }
}

/// The catalog can change during the file read. Recheck identity and eligibility afterwards.
pub(crate) fn checked_note_path(
    workspace: &Workspace,
    catalog: &Catalog,
    note_id: NoteId,
    accepts: impl Fn(&Path) -> bool,
) -> Result<Option<PathBuf>, CatalogError> {
    let lookup = || eligible_path(catalog, note_id, &accepts);
    let Some(path) = lookup()? else { return Ok(None) };
    if crate::writeback_review::files::read_markdown(workspace, &path).is_err()
        || lookup()?.as_ref() != Some(&path)
    {
        return Ok(None);
    }
    Ok(Some(path))
}

fn eligible_path(
    catalog: &Catalog,
    note_id: NoteId,
    accepts: impl Fn(&Path) -> bool,
) -> Result<Option<PathBuf>, CatalogError> {
    let Some(note) = catalog.active_note(note_id)? else { return Ok(None) };
    if note.kind != DocumentKind::Markdown
        || DocumentKind::from_path(&note.relative_path) != Some(DocumentKind::Markdown)
        || !accepts(&note.relative_path)
        || catalog
            .note_editor_metadata(note_id)?
            .is_none_or(|metadata| metadata.encryption != NoteEncryption::Unencrypted)
        || catalog
            .unfinished_note_path_operations()?
            .iter()
            .any(|operation| operation.note_id == note_id)
    {
        return Ok(None);
    }
    Ok(Some(note.relative_path))
}

struct Confirmation<'a> {
    base: Option<&'a RemoteRevision>,
    remote: &'a RemoteRevision,
    content: &'a ExpectedReadBack,
}

enum ConfirmedOrigin<'a> {
    Bound(&'a Baseline),
    Created(&'a Path),
}

impl<'a> Confirmation<'a> {
    fn read(operation: &'a Operation) -> Result<Self, ConfirmedWriteError> {
        let Phase::Confirmed { remote, content } = &operation.phase else {
            return Err(ConfirmedWriteError::Unconfirmed);
        };
        if !matches!(
            operation.change.kind,
            ChangeKind::Create | ChangeKind::Edit | ChangeKind::Rename | ChangeKind::Move
        ) || !operation.uploaded_attachments.is_empty()
            || (!matches!(operation.change.kind, ChangeKind::Create | ChangeKind::Edit)
                && !operation.change.revision.attachments.is_empty())
        {
            return Err(ConfirmedWriteError::Unsupported);
        }
        let base = operation.change.base.as_ref();
        let valid_base = match (operation.change.kind, base) {
            (ChangeKind::Create, None) => true,
            (ChangeKind::Move, Some(base)) => {
                remote.object_id == base.object_id && remote.notebook_id != base.notebook_id
            }
            (ChangeKind::Edit | ChangeKind::Rename, Some(base)) => {
                remote.object_id == base.object_id
                    && remote.notebook_id == base.notebook_id
                    && remote.version != base.version
            }
            _ => false,
        };
        if !valid_base
            || remote.notebook_id != operation.change.notebook_id
            || content.notebook_id != remote.notebook_id
            || content.disposition != RemoteDisposition::Active
        {
            return Err(ConfirmedWriteError::ReadBackMismatch);
        }
        Ok(Self { remote, base, content })
    }

    fn check_detail(&self, detail: &Detail) -> Result<(), ConfirmedWriteError> {
        if detail.listing.object_id != self.remote.object_id
            || detail.listing.notebook_id != self.remote.notebook_id
            || detail.listing.version != self.remote.version
            || detail.listing.disposition != Disposition::Active
            || detail.listing.title != self.content.title
            || blake3::hash(detail.html.as_bytes()).to_hex().as_str() != self.content.body_digest
            || (self.content.attachments.is_empty() && !detail.attachments.is_empty())
        {
            return Err(ConfirmedWriteError::ReadBackMismatch);
        }
        Ok(())
    }

    fn rebuild_candidate(
        &self,
        store: &Store,
        origin: ConfirmedOrigin<'_>,
        operation: &Operation,
        mapping: &Mapping,
    ) -> Result<ConfirmedCandidate, ConfirmedWriteError> {
        let mut preparing = operation.clone();
        preparing.phase = Phase::Preparing;
        let (prepared, binding) = match origin {
            ConfirmedOrigin::Bound(binding) => (
                prepare_mapped_edit(store, binding, &preparing, mapping)?
                    .ok_or(ConfirmedWriteError::ReadBackMismatch)?,
                Some(binding),
            ),
            ConfirmedOrigin::Created(_) if preparing.change.revision.attachments.is_empty() => {
                (prepare_create(store, &preparing)?, None)
            }
            ConfirmedOrigin::Created(path) => (
                prepare_multipart_create(store, &preparing, path).map_err(|error| match error {
                    outbound_projection::Error::UnverifiedAttachment => {
                        ConfirmedWriteError::BindingChanged
                    }
                    cause => cause.into(),
                })?,
                None,
            ),
        };
        let matches = if prepared.file_digests.is_empty() {
            &prepared.expected == self.content
        } else {
            outbox::matches_atomic_readback(operation, &prepared.expected, self.content)
        };
        if !matches {
            return Err(ConfirmedWriteError::ReadBackMismatch);
        }
        Ok(ConfirmedCandidate {
            edit_path: operation.edit_path.clone(),
            kind: operation.change.kind,
            title: prepared
                .request
                .parameters()
                .contains_key("title")
                .then(|| operation.change.revision.title.clone()),
            local_attachment_aliases: self.attachment_aliases(binding, operation)?,
            markdown_digest: preparing.change.revision.markdown_digest,
        })
    }

    fn attachment_aliases(
        &self,
        binding: Option<&Baseline>,
        operation: &Operation,
    ) -> Result<Vec<LocalAttachmentAlias>, ConfirmedWriteError> {
        let mut aliases = BTreeMap::new();
        if let Some(binding) = binding {
            for alias in &binding.local_attachment_aliases {
                if self.content.attachments.iter().any(|remote| {
                    remote.reference == alias.remote_reference
                        && remote.file_id == alias.remote_file_id
                        && remote.digest == alias.digest
                }) {
                    aliases.insert(alias.local_path.clone(), alias.clone());
                }
            }
        }
        let mut updated_paths = BTreeSet::new();
        for (index, asset) in operation.change.revision.attachments.iter().enumerate() {
            let Some(path) = &asset.local_path else { continue };
            let remote = operation
                .confirmed_atomic_upload(index)
                .filter(|remote| {
                    self.content.attachments.contains(remote) && remote.digest == asset.digest
                })
                .ok_or(ConfirmedWriteError::ReadBackMismatch)?;
            if path.as_os_str().is_empty()
                || path.components().any(|part| !matches!(part, Component::Normal(_)))
                || !updated_paths.insert(path)
            {
                return Err(ConfirmedWriteError::ReadBackMismatch);
            }
            aliases.insert(
                path.clone(),
                LocalAttachmentAlias {
                    local_path: path.clone(),
                    digest: remote.digest.clone(),
                    remote_reference: remote.reference.clone(),
                    remote_file_id: remote.file_id.clone(),
                },
            );
        }
        Ok(aliases.into_values().collect())
    }
}

struct ConfirmedCandidate {
    edit_path: Option<PathBuf>,
    kind: ChangeKind,
    title: Option<String>,
    markdown_digest: String,
    local_attachment_aliases: Vec<LocalAttachmentAlias>,
}

struct ArchivedAttachmentReader<'a> {
    store: &'a Store,
    detail: &'a Detail,
    attachment_digests: BTreeMap<(&'a str, &'a str), &'a str>,
}

impl<'a> ArchivedAttachmentReader<'a> {
    fn new(
        store: &'a Store,
        detail: &'a Detail,
        expected: &'a [UploadedAttachment],
    ) -> Result<Self, ConfirmedWriteError> {
        let attachment_digests = expected
            .iter()
            .map(|attachment| {
                (
                    (attachment.file_id.as_str(), attachment.reference.as_str()),
                    attachment.digest.as_str(),
                )
            })
            .collect::<BTreeMap<_, _>>();
        let listed = detail.attachments.iter().map(attachment_identity).collect::<BTreeSet<_>>();
        if attachment_digests.len() != expected.len()
            || !attachment_digests.keys().copied().eq(listed)
        {
            return Err(ConfirmedWriteError::ReadBackMismatch);
        }
        Ok(Self { store, detail, attachment_digests })
    }
}

impl Reader for ArchivedAttachmentReader<'_> {
    fn list(&self) -> io::Result<Vec<Listing>> {
        Ok(vec![self.detail.listing.clone()])
    }

    fn detail(&self, listing: &Listing) -> io::Result<Detail> {
        if *listing != self.detail.listing {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "写入检查点的远端身份不一致"));
        }
        Ok(self.detail.clone())
    }

    fn download(
        &self,
        note: &Detail,
        attachment: &Attachment,
        mut output: &mut dyn Write,
    ) -> io::Result<()> {
        if note.listing != self.detail.listing {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "写入检查点的远端身份不一致"));
        }
        let digest =
            self.attachment_digests.get(&attachment_identity(attachment)).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "写入检查点缺少已核对的附件")
            })?;
        self.store.copy_object(digest, &mut output).map_err(io::Error::other)
    }
}

fn attachment_identity(attachment: &Attachment) -> (&str, &str) {
    (&attachment.file_id, &attachment.reference)
}

impl<R: Reader> ConfirmedWrite<'_, R> {
    fn mapping(&self, notebook_id: &str) -> Result<Mapping, ConfirmedWriteError> {
        let mapping = self
            .store
            .mappings(self.source)?
            .into_iter()
            .find(|mapping| mapping.notebook_id == notebook_id)
            .ok_or(ConfirmedWriteError::BindingChanged)?;
        self.store.validate_mapping_path(&mapping.directory)?;
        Ok(mapping)
    }

    fn binding(
        &self,
        confirmation: &Confirmation<'_>,
        operation: &Operation,
    ) -> Result<Option<Baseline>, ConfirmedWriteError> {
        let binding = self.store.baselines(self.source)?.into_iter().find(|binding| {
            binding.object_id == confirmation.remote.object_id
                || binding.note_id == operation.note_id
        });
        if binding.as_ref().is_some_and(|binding| {
            binding.object_id != confirmation.remote.object_id
                || binding.note_id != operation.note_id
                || (binding.notebook_id != confirmation.remote.notebook_id
                    && !(operation.change.kind == ChangeKind::Move
                        && confirmation
                            .base
                            .is_some_and(|base| base.notebook_id == binding.notebook_id)))
        }) {
            return Err(ConfirmedWriteError::BindingChanged);
        }
        Ok(binding)
    }

    fn ensure_no_pending_pull(&self, object_id: &str) -> Result<(), ConfirmedWriteError> {
        if self.store.intent(self.source, object_id)?.is_some() {
            return Err(ConfirmedWriteError::PendingPull);
        }
        self.ensure_no_conflict(object_id)
    }

    fn ensure_no_conflict(&self, object_id: &str) -> Result<(), ConfirmedWriteError> {
        if self
            .store
            .conflicts(self.source)?
            .iter()
            .any(|conflict| conflict.remote.object_id == object_id)
        {
            return Err(ConfirmedWriteError::PendingPull);
        }
        Ok(())
    }

    fn advance_move(
        &self,
        binding: Baseline,
        operation: &Operation,
        confirmation: &Confirmation<'_>,
        destination: &Mapping,
        control: &PullControl,
    ) -> Result<ConfirmedWriteOutcome, ConfirmedWriteError> {
        let base = confirmation.base.ok_or(ConfirmedWriteError::BindingChanged)?;
        let approval = self.current_move_approval(operation, base, destination)?;
        if binding.notebook_id == destination.notebook_id
            && binding.version == confirmation.remote.version
        {
            if binding.html != confirmation.content.body_digest
                || binding.title != super::publication::note_title(&self.detail.listing.title)
                || self.store.object(&binding.html)? != self.detail.html.as_bytes()
            {
                return Err(ConfirmedWriteError::BindingChanged);
            }
            self.check_snapshot(&binding, confirmation.content)?;
            return Ok(ConfirmedWriteOutcome::AlreadyApplied);
        }
        if binding.notebook_id != base.notebook_id
            || binding.version != base.version
            || !approval.origin.contains_note_path(&binding.relative_path)
        {
            return Err(ConfirmedWriteError::BindingChanged);
        }
        self.ensure_no_conflict(&binding.object_id)?;
        let local_path = self.confirmed_move_path(binding.note_id, approval)?;
        let mut preparing = operation.clone();
        preparing.phase = Phase::Preparing;
        let prepared = prepare_move(self.store, &binding, &preparing)?;
        if &prepared.expected != confirmation.content {
            return Err(ConfirmedWriteError::ReadBackMismatch);
        }
        let reader =
            ArchivedAttachmentReader::new(self.store, self.detail, &prepared.expected.attachments)?;
        let mut target = self.prepare_target(&reader, binding.note_id, local_path, confirmation)?;
        if target.resources.len() != binding.resources.len()
            || binding.resources.iter().any(|resource| !target.resources.contains(resource))
        {
            return Err(ConfirmedWriteError::ReadBackMismatch);
        }
        target.local_attachment_aliases.clone_from(&binding.local_attachment_aliases);
        target.title.clone_from(&binding.title);
        target.local_title.clone_from(&binding.local_title);
        if self.confirmed_move_path(target.note_id, approval)? != target.relative_path {
            return Err(ConfirmedWriteError::BindingChanged);
        }
        self.complete_moved_binding(&binding, target, control)?;
        Ok(ConfirmedWriteOutcome::Advanced)
    }

    fn complete_moved_binding(
        &self,
        binding: &Baseline,
        mut target: Baseline,
        control: &PullControl,
    ) -> Result<(), ConfirmedWriteError> {
        let staged = self.store.intent(self.source, &binding.object_id)?;
        let old_markdown = binding.expected_local_markdown();
        let archived = self.store.restored_merge_resources(self.source, binding)?;
        let paths = move_links::AttachmentPaths::for_binding(binding, &archived);
        if let Some(intent) = self.move_link_intent(binding, &target, &paths)? {
            if self.publish_moved_links(binding, &intent, staged.as_ref(), control, &paths)? {
                return Ok(());
            }
        } else if staged.is_some() {
            return Err(ConfirmedWriteError::PendingPull);
        }
        if old_markdown != target.markdown {
            target.local_markdown = Some(old_markdown.to_owned());
        }
        if eligible_path(self.catalog, target.note_id, |path| !is_workspace_resource_path(path))
            .map_err(super::Error::from)?
            .as_ref()
            != Some(&target.relative_path)
        {
            return Err(ConfirmedWriteError::BindingChanged);
        }
        self.store.complete(self.source, &target)?;
        Ok(())
    }

    fn move_link_intent(
        &self,
        binding: &Baseline,
        target: &Baseline,
        paths: &move_links::AttachmentPaths<'_>,
    ) -> Result<Option<Intent>, ConfirmedWriteError> {
        if paths.is_empty() || binding.relative_path.parent() == target.relative_path.parent() {
            return Ok(None);
        }
        let old_markdown = binding.expected_local_markdown();
        let original = String::from_utf8(self.store.object(old_markdown)?)
            .map_err(|_| store::Error::InvalidObject)?;
        let rebased = move_links::relocate(
            &original,
            &binding.relative_path,
            &target.relative_path,
            &paths.confirmed,
        )?;
        if rebased.is_none() && paths.archived.is_empty() {
            return Ok(None);
        }
        let digest = match &rebased {
            Some(rebased) => self.store.put_object(rebased.markdown.as_bytes())?,
            None => old_markdown.to_owned(),
        };
        let expected_local_attachments = binding
            .mutable_attachment_aliases()
            .filter(|alias| {
                rebased.as_ref().is_some_and(|rebased| rebased.targets.contains(&alias.local_path))
            })
            .map(|alias| AttachmentGuard {
                relative_path: alias.local_path.clone(),
                digest: Some(alias.digest.clone()),
            })
            .collect();
        let mut target = target.clone();
        target.local_markdown = (digest != target.markdown).then_some(digest);
        Ok(Some(Intent {
            expected_body: Some(old_markdown.to_owned()),
            expected_title: Some(binding.expected_local_title().to_owned()),
            expected_local_attachments,
            target,
            merged: None,
            matched_queued_save: None,
            discarded_queued_saves: Vec::new(),
        }))
    }

    fn move_link_intent_for_saved_body(
        &self,
        binding: &Baseline,
        intent: &Intent,
        saved: &str,
        saved_title: &str,
        paths: &move_links::AttachmentPaths<'_>,
        preserve_target: impl Fn(&Path) -> bool,
    ) -> Result<Option<Intent>, ConfirmedWriteError> {
        let original = String::from_utf8(self.store.object(binding.expected_local_markdown())?)
            .map_err(|_| store::Error::InvalidObject)?;
        let Some(relocated) = move_links::relocate_later_save(
            &original,
            saved,
            &binding.relative_path,
            &intent.target.relative_path,
            paths,
            preserve_target,
        )?
        else {
            return Ok(None);
        };
        let mut intent = intent.clone();
        intent.expected_body = Some(self.store.put_object(saved.as_bytes())?);
        intent.expected_title = Some(saved_title.to_owned());
        intent.merged = Some(MergedContent {
            markdown_digest: self.store.put_object(relocated.as_bytes())?,
            title: saved_title.to_owned(),
            archived_resources: Vec::new(),
        });
        Ok(Some(intent))
    }

    fn publish_moved_links(
        &self,
        binding: &Baseline,
        plan: &Intent,
        staged: Option<&Intent>,
        control: &PullControl,
        paths: &move_links::AttachmentPaths<'_>,
    ) -> Result<bool, ConfirmedWriteError> {
        let staged = self.current_move_link_intent(binding, plan, staged, paths)?;
        let mut intent = staged.unwrap_or(plan).clone();
        let advanced =
            staged.is_some() && publication_started(self.workspace, self.catalog, &intent)?;
        let local =
            super::publication::Local::read(self.workspace, self.catalog, Some(&intent.target))?;
        if local.path.as_ref() != Some(&intent.target.relative_path) {
            return Err(ConfirmedWriteError::BindingChanged);
        }
        if !advanced && local.digest.as_deref() == Some(intent.published_markdown()) {
            self.store.complete(self.source, &intent.target)?;
            return Ok(true);
        }
        if !advanced
            && (local.digest != intent.expected_body
                || local.title != intent.expected_title
                || intent.merged.is_some())
        {
            let (Some(digest), Some(title)) = (local.digest.as_deref(), local.title.as_deref())
            else {
                return Ok(false);
            };
            let saved = super::local_attachments::verified_markdown(
                self.workspace,
                &intent.target.relative_path,
                digest,
            )
            .map_err(super::Error::from)?;
            let Some(relocated) = self.move_link_intent_for_saved_body(
                binding,
                plan,
                &saved,
                title,
                paths,
                |path| move_links::has_current_link_target(self.workspace, path),
            )?
            else {
                return Ok(false);
            };
            intent = relocated;
        }
        if !advanced
            && !super::local_attachments::verify(self.workspace, &intent.expected_local_attachments)
                .map_err(super::Error::from)?
        {
            let Some(observed) = super::local_attachments::capture_present_guards(
                self.workspace,
                &intent.expected_local_attachments,
            )
            .map_err(super::Error::from)?
            else {
                self.store.complete(self.source, &intent.target)?;
                return Ok(true);
            };
            // The path-only rewrite is guarded by the bytes currently on disk.
            // The target baseline still records the confirmed remote attachment digest.
            intent.expected_local_attachments = observed;
        }
        if staged != Some(&intent) {
            self.store.stage(self.source, &intent)?;
        }
        let context = PullContext {
            workspace: self.workspace,
            catalog: self.catalog,
            store: self.store,
            source: self.source,
            reader: self.reader,
            control,
            emit: &|_| {},
            attachment_hints: None,
        };
        match context.apply_staged(&intent, Some(binding))? {
            ItemState::Applied => Ok(true),
            ItemState::Deferred => Err(ConfirmedWriteError::EditorProtected),
            _ => Err(ConfirmedWriteError::PendingPull),
        }
    }

    fn current_move_link_intent<'a>(
        &self,
        binding: &Baseline,
        intent: &Intent,
        staged: Option<&'a Intent>,
        paths: &move_links::AttachmentPaths<'_>,
    ) -> Result<Option<&'a Intent>, ConfirmedWriteError> {
        let Some(staged) = staged else { return Ok(None) };
        let planned_paths =
            intent.expected_local_attachments.iter().map(|guard| &guard.relative_path);
        let staged_paths =
            staged.expected_local_attachments.iter().map(|guard| &guard.relative_path);
        if !planned_paths.eq(staged_paths) {
            return Err(ConfirmedWriteError::PendingPull);
        }
        let mut previous = if staged.merged.is_some() {
            let digest = staged.expected_body.as_deref().ok_or(ConfirmedWriteError::PendingPull)?;
            let title = staged.expected_title.as_deref().ok_or(ConfirmedWriteError::PendingPull)?;
            let saved = String::from_utf8(self.store.object(digest)?)
                .map_err(|_| store::Error::InvalidObject)?;
            self.move_link_intent_for_saved_body(binding, intent, &saved, title, paths, |_| false)?
                .ok_or(ConfirmedWriteError::PendingPull)?
        } else {
            intent.clone()
        };
        previous.expected_local_attachments.clone_from(&staged.expected_local_attachments);
        if &previous == staged {
            return Ok(Some(staged));
        }
        let old_path = &staged.target.relative_path;
        if old_path.parent() != intent.target.relative_path.parent() {
            return Err(ConfirmedWriteError::PendingPull);
        }
        previous.target.relative_path.clone_from(old_path);
        if &previous != staged || publication_started(self.workspace, self.catalog, staged)? {
            return Err(ConfirmedWriteError::PendingPull);
        }
        Ok(None)
    }

    fn current_move_approval<'a>(
        &self,
        operation: &'a Operation,
        base: &RemoteRevision,
        destination: &Mapping,
    ) -> Result<&'a MoveApproval, ConfirmedWriteError> {
        let approval =
            operation.move_approval.as_ref().ok_or(ConfirmedWriteError::BindingChanged)?;
        if approval.origin != self.mapping(&base.notebook_id)?
            || approval.destination != *destination
            || !destination.contains_note_path(&approval.local_path)
        {
            return Err(ConfirmedWriteError::BindingChanged);
        }
        Ok(approval)
    }

    fn confirmed_move_path(
        &self,
        note_id: NoteId,
        approval: &MoveApproval,
    ) -> Result<PathBuf, ConfirmedWriteError> {
        checked_note_path(self.workspace, self.catalog, note_id, |path| {
            !is_workspace_resource_path(path) && path.parent() == approval.local_path.parent()
        })
        .map_err(super::Error::from)?
        .ok_or(ConfirmedWriteError::BindingChanged)
    }

    fn reconcile_applied_binding(
        &self,
        mut baseline: Baseline,
        confirmation: &Confirmation<'_>,
        operation: &Operation,
        mapping: &Mapping,
    ) -> Result<(), ConfirmedWriteError> {
        if baseline.html != confirmation.content.body_digest
            || self.store.object(&baseline.html)? != self.detail.html.as_bytes()
        {
            return Err(ConfirmedWriteError::BindingChanged);
        }
        self.check_snapshot(&baseline, confirmation.content)?;
        let aliases = confirmation.attachment_aliases(Some(&baseline), operation)?;
        let current_path =
            self.bound_note_path(&baseline, mapping, operation.edit_path.as_deref())?;
        let path_changed =
            current_path.as_ref().is_some_and(|path| *path != baseline.relative_path);
        if baseline.local_attachment_aliases != aliases || path_changed {
            baseline.local_attachment_aliases = aliases;
            if let Some(path) = current_path {
                baseline.relative_path = path;
            }
            if !self.store.update_binding_metadata(self.source, &baseline)? {
                return Err(ConfirmedWriteError::BindingChanged);
            }
        }
        Ok(())
    }

    fn advance_binding(
        &self,
        binding: &Baseline,
        prepared: ConfirmedCandidate,
        confirmation: &Confirmation<'_>,
        mapping: &Mapping,
        use_archived_attachments: bool,
    ) -> Result<ConfirmedWriteOutcome, ConfirmedWriteError> {
        let mut baseline_for_identity = binding.clone();
        baseline_for_identity.version.clone_from(&confirmation.remote.version);
        self.check_metadata(&baseline_for_identity)?;
        let current_path = self
            .bound_note_path(binding, mapping, prepared.edit_path.as_deref())?
            .ok_or(ConfirmedWriteError::BindingChanged)?;
        let mut target = self.publish_target(
            binding.note_id,
            current_path,
            confirmation,
            use_archived_attachments,
            &binding.resources,
        )?;
        target.local_attachment_aliases = prepared.local_attachment_aliases;
        if let Some(title) = prepared.title {
            target.title = title;
        } else {
            target.title.clone_from(&binding.title);
            target.local_title.clone_from(&binding.local_title);
        }
        if prepared.kind == ChangeKind::Rename {
            target.markdown.clone_from(&binding.markdown);
            target.local_markdown.clone_from(&binding.local_markdown);
        } else {
            target.local_markdown = Some(prepared.markdown_digest);
        }
        if self.bound_note_path(binding, mapping, prepared.edit_path.as_deref())?.as_ref()
            != Some(&target.relative_path)
        {
            return Err(ConfirmedWriteError::BindingChanged);
        }
        self.store.complete(self.source, &target)?;
        Ok(ConfirmedWriteOutcome::Advanced)
    }

    fn bound_note_path(
        &self,
        binding: &Baseline,
        mapping: &Mapping,
        approved_path: Option<&Path>,
    ) -> Result<Option<PathBuf>, ConfirmedWriteError> {
        if approved_path.is_some_and(|path| {
            !mapping.directory.as_os_str().is_empty() || !mapping.contains_note_path(path)
        }) || binding.notebook_id != mapping.notebook_id
            || !mapping.contains_note_path(&binding.relative_path)
        {
            return Ok(None);
        }
        Ok(binding
            .current_edit_path(self.workspace, self.catalog, approved_path)
            .map_err(super::Error::from)?)
    }

    fn bind_created_note(
        &self,
        confirmation: &Confirmation<'_>,
        operation: &Operation,
        mapping: &Mapping,
        use_archived_attachments: bool,
    ) -> Result<ConfirmedWriteOutcome, ConfirmedWriteError> {
        self.ensure_no_pending_pull(&confirmation.remote.object_id)?;
        let path = self.created_note_path(operation.note_id, mapping)?;
        let prepared = confirmation.rebuild_candidate(
            self.store,
            ConfirmedOrigin::Created(&path),
            operation,
            mapping,
        )?;
        let mut target = self.publish_target(
            operation.note_id,
            path,
            confirmation,
            use_archived_attachments,
            &[],
        )?;
        if self.created_note_path(operation.note_id, mapping)? != target.relative_path {
            return Err(ConfirmedWriteError::BindingChanged);
        }
        target.title = prepared.title.ok_or(ConfirmedWriteError::ReadBackMismatch)?;
        target.local_markdown = Some(prepared.markdown_digest);
        target.local_attachment_aliases = prepared.local_attachment_aliases;
        if operation.expected_path_tags(self.store, &target, mapping)?.is_some() {
            let transaction =
                self.store.connection().unchecked_transaction().map_err(store::Error::from)?;
            Store::publish_baseline(&transaction, self.source, &target)?;
            Outbox::enqueue_created_path_tag(&transaction, self.source, operation)?;
            transaction.commit().map_err(store::Error::from)?;
        } else {
            self.store.complete(self.source, &target)?;
        }
        Ok(ConfirmedWriteOutcome::Advanced)
    }

    fn created_note_path(
        &self,
        note_id: NoteId,
        mapping: &Mapping,
    ) -> Result<PathBuf, ConfirmedWriteError> {
        create_candidate_path(self.store, self.catalog, self.source, note_id, mapping)?
            .ok_or(ConfirmedWriteError::BindingChanged)
    }

    fn publish_target(
        &self,
        note_id: NoteId,
        path: PathBuf,
        confirmation: &Confirmation<'_>,
        use_archived_attachments: bool,
        retained: &[super::Resource],
    ) -> Result<Baseline, ConfirmedWriteError> {
        let target = if use_archived_attachments {
            let reader = ArchivedAttachmentReader::new(
                self.store,
                self.detail,
                &confirmation.content.attachments,
            )?;
            self.prepare_target(&reader, note_id, path, confirmation)?
        } else {
            self.prepare_target(self.reader, note_id, path, confirmation)?
        };
        if retained.iter().any(|entry| !target.resources.contains(entry)) {
            return Err(ConfirmedWriteError::ReadBackMismatch);
        }
        for resource in &target.resources {
            publish_resource(self.workspace, self.store, resource, target.note_id)?;
        }
        Ok(target)
    }

    fn prepare_target(
        &self,
        reader: &impl Reader,
        note_id: NoteId,
        path: PathBuf,
        confirmation: &Confirmation<'_>,
    ) -> Result<Baseline, ConfirmedWriteError> {
        let control = PullControl::default();
        let context = PullContext {
            workspace: self.workspace,
            catalog: self.catalog,
            store: self.store,
            source: self.source,
            reader,
            control: &control,
            emit: &|_| {},
            attachment_hints: None,
        };
        let target = prepare_at(&context, self.detail, note_id, path)?;
        self.check_snapshot(&target, confirmation.content)?;
        Ok(target)
    }

    fn check_snapshot(
        &self,
        baseline: &Baseline,
        content: &ExpectedReadBack,
    ) -> Result<(), ConfirmedWriteError> {
        self.check_metadata(baseline)?;
        let manifest = Manifest::load(&self.detail.metadata, baseline)
            .map_err(|_| ConfirmedWriteError::ReadBackMismatch)?;
        if manifest.retained != content.attachments {
            return Err(ConfirmedWriteError::ReadBackMismatch);
        }
        Ok(())
    }

    fn check_metadata(&self, baseline: &Baseline) -> Result<(), ConfirmedWriteError> {
        let (title, _) = remote_identity(&self.detail.metadata, baseline, &self.detail.html)
            .map_err(|_| ConfirmedWriteError::ReadBackMismatch)?;
        if title != self.detail.listing.title {
            return Err(ConfirmedWriteError::ReadBackMismatch);
        }
        Ok(())
    }
}
