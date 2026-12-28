//! Advance the local checkpoint after a durable and independently verified remote write.

pub(super) mod move_links;

use std::collections::{BTreeMap, BTreeSet};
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
    RemoteRevision,
};
use crate::store::{self, Mapping, Source, Store};

use super::local_attachments;
use super::publication::{Local, prepare_snapshot, publication_started, publish_resource};
use ConfirmedWriteError::{BindingChanged, PendingPull, ReadBackMismatch};
use move_links::AttachmentPaths;

use super::{
    AttachmentGuard, Baseline, Detail, Disposition, Intent, ItemState, LocalAttachmentAlias,
    PullContext, PullControl, Reader, records::MergedContent,
};

type ConfirmationResult<T> = Result<T, ConfirmedWriteError>;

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
) -> ConfirmationResult<ConfirmedWriteOutcome> {
    let lease = request.store.acquire_writer()?;
    advance_confirmed_write_locked(request, &lease, false, &PullControl::default())
}

pub(crate) fn advance_confirmed_write_locked(
    request: &ConfirmedWrite<'_, impl Reader>,
    _lease: &store::WriterLease,
    use_archived_attachments: bool,
    control: &PullControl,
) -> ConfirmationResult<ConfirmedWriteOutcome> {
    request.store.require_active(request.source)?;
    request.store.require_workspace(request.workspace)?;
    let operation = Outbox::open(request.store)?
        .operations(request.source)?
        .into_iter()
        .find(|operation| operation.id == request.operation_id)
        .ok_or(outbox::Error::MissingOperation)?;
    let confirmation = Confirmation::read(&operation, request.detail)?;
    let mapping = request.mapping(&confirmation.remote.notebook_id)?;
    let binding = request.binding(&confirmation)?;
    match binding {
        Some(base) if operation.change.kind == ChangeKind::Move => {
            return request.advance_move(base, &confirmation, &mapping, control);
        }
        Some(base) if base.version == confirmation.remote.version => {
            request.reconcile_applied_binding(base, &confirmation, &mapping)?;
            return Ok(ConfirmedWriteOutcome::AlreadyApplied);
        }
        Some(ref base) if confirmation.base.is_none_or(|origin| base.version != origin.version) => {
            return Err(BindingChanged);
        }
        None if operation.change.kind != ChangeKind::Create => return Err(BindingChanged),
        _ => {}
    }
    request.advance_content(binding.as_ref(), &confirmation, &mapping, use_archived_attachments)?;
    Ok(ConfirmedWriteOutcome::Advanced)
}

pub(crate) fn create_candidate_path(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    note_id: NoteId,
    mapping: &Mapping,
) -> ConfirmationResult<Option<PathBuf>> {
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

enum WriteOrigin<'a> {
    Created(PathBuf),
    Bound(&'a Baseline),
}

struct Confirmation<'a> {
    operation: &'a Operation,
    base: Option<&'a RemoteRevision>,
    remote: &'a RemoteRevision,
    content: &'a ExpectedReadBack,
}

impl<'a> Confirmation<'a> {
    fn read(operation: &'a Operation, detail: &Detail) -> ConfirmationResult<Self> {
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
            || detail.listing.object_id != remote.object_id
            || detail.listing.notebook_id != remote.notebook_id
            || detail.listing.version != remote.version
            || detail.listing.disposition != Disposition::Active
            || detail.listing.title != content.title
            || blake3::hash(detail.html.as_bytes()).to_hex().as_str() != content.body_digest
            || (content.attachments.is_empty() && !detail.attachments.is_empty())
        {
            return Err(ReadBackMismatch);
        }
        Ok(Self { operation, remote, base, content })
    }

    fn verify_request(
        &self,
        store: &Store,
        origin: &WriteOrigin<'_>,
        mapping: &Mapping,
    ) -> ConfirmationResult<Option<String>> {
        let mut preparing = self.operation.clone();
        preparing.phase = Phase::Preparing;
        let prepared = match origin {
            WriteOrigin::Bound(base) if preparing.change.kind == ChangeKind::Move => {
                prepare_move(store, base, &preparing)?
            }
            WriteOrigin::Bound(base) => {
                prepare_mapped_edit(store, base, &preparing, mapping)?.ok_or(ReadBackMismatch)?
            }
            WriteOrigin::Created(_) if preparing.change.revision.attachments.is_empty() => {
                prepare_create(store, &preparing)?
            }
            WriteOrigin::Created(path) => prepare_multipart_create(store, &preparing, path)
                .map_err(|error| match error {
                    outbound_projection::Error::UnverifiedAttachment => BindingChanged,
                    cause => cause.into(),
                })?,
        };
        let matches = if prepared.file_digests.is_empty() {
            &prepared.expected == self.content
        } else {
            outbox::matches_atomic_readback(self.operation, &prepared.expected, self.content)
        };
        if !matches {
            return Err(ReadBackMismatch);
        }
        Ok(prepared
            .request
            .parameters()
            .contains_key("title")
            .then(|| preparing.change.revision.title.clone()))
    }

    fn attachment_aliases(
        &self,
        binding: Option<&Baseline>,
    ) -> ConfirmationResult<Vec<LocalAttachmentAlias>> {
        let operation = self.operation;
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
                .ok_or(ReadBackMismatch)?;
            if path.as_os_str().is_empty()
                || path.components().any(|part| !matches!(part, Component::Normal(_)))
                || !updated_paths.insert(path)
            {
                return Err(ReadBackMismatch);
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

impl<R: Reader> ConfirmedWrite<'_, R> {
    fn mapping(&self, notebook_id: &str) -> ConfirmationResult<Mapping> {
        let mapping = self
            .store
            .mappings(self.source)?
            .into_iter()
            .find(|mapping| mapping.notebook_id == notebook_id)
            .ok_or(BindingChanged)?;
        self.store.validate_mapping_path(&mapping.directory)?;
        Ok(mapping)
    }

    fn binding(&self, confirmation: &Confirmation<'_>) -> ConfirmationResult<Option<Baseline>> {
        let operation = confirmation.operation;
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
            return Err(BindingChanged);
        }
        Ok(binding)
    }

    fn ensure_available(&self, object_id: &str, kind: ChangeKind) -> ConfirmationResult<()> {
        if (kind != ChangeKind::Move && self.store.intent(self.source, object_id)?.is_some())
            || self.store.conflict(self.source, object_id)?.is_some()
        {
            return Err(PendingPull);
        }
        Ok(())
    }

    fn advance_move(
        &self,
        binding: Baseline,
        confirmation: &Confirmation<'_>,
        destination: &Mapping,
        control: &PullControl,
    ) -> ConfirmationResult<ConfirmedWriteOutcome> {
        let operation = confirmation.operation;
        let base = confirmation.base.ok_or(BindingChanged)?;
        let approval = self.current_move_approval(operation, base, destination)?;
        if binding.notebook_id == destination.notebook_id
            && binding.version == confirmation.remote.version
        {
            self.check_applied(&binding, confirmation)?;
            return Ok(ConfirmedWriteOutcome::AlreadyApplied);
        }
        if binding.notebook_id != base.notebook_id
            || binding.version != base.version
            || !approval.origin.contains_note_path(&binding.relative_path)
        {
            return Err(BindingChanged);
        }
        self.ensure_available(&binding.object_id, ChangeKind::Move)?;
        let local_path = self.confirmed_move_path(binding.note_id, approval)?;
        confirmation.verify_request(self.store, &WriteOrigin::Bound(&binding), destination)?;
        let mut target = self.prepare_target(confirmation, local_path, true, &binding.resources)?;
        target.local_attachment_aliases.clone_from(&binding.local_attachment_aliases);
        target.title.clone_from(&binding.title);
        target.local_title.clone_from(&binding.local_title);
        if self.confirmed_move_path(target.note_id, approval)? != target.relative_path {
            return Err(BindingChanged);
        }
        self.complete_moved_binding(&binding, target, control)?;
        Ok(ConfirmedWriteOutcome::Advanced)
    }

    fn complete_moved_binding(
        &self,
        binding: &Baseline,
        mut target: Baseline,
        control: &PullControl,
    ) -> ConfirmationResult<()> {
        let staged = self.store.intent(self.source, &binding.object_id)?;
        let old_markdown = binding.expected_local_markdown();
        let archived = self.store.restored_merge_resources(self.source, binding)?;
        let paths = AttachmentPaths::for_binding(binding, &archived);
        if let Some(intent) = self.move_link_intent(binding, &target, &paths)? {
            if self.publish_moved_links(binding, &intent, staged.as_ref(), control, &paths)? {
                return Ok(());
            }
        } else if staged.is_some() {
            return Err(PendingPull);
        }
        if old_markdown != target.markdown {
            target.local_markdown = Some(old_markdown.to_owned());
        }
        if eligible_path(self.catalog, target.note_id, |path| !is_workspace_resource_path(path))
            .map_err(super::Error::from)?
            .as_ref()
            != Some(&target.relative_path)
        {
            return Err(BindingChanged);
        }
        self.store.complete(self.source, &target)?;
        Ok(())
    }

    fn move_link_intent(
        &self,
        binding: &Baseline,
        target: &Baseline,
        paths: &AttachmentPaths<'_>,
    ) -> ConfirmationResult<Option<Intent>> {
        if paths.is_empty() || binding.relative_path.parent() == target.relative_path.parent() {
            return Ok(None);
        }
        let old_markdown = binding.expected_local_markdown();
        let original = self.store.text_object(old_markdown)?;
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
        let mut intent = Intent::new(target);
        intent.expected_body = Some(old_markdown.to_owned());
        intent.expected_title = Some(binding.expected_local_title().to_owned());
        intent.expected_local_attachments = expected_local_attachments;
        Ok(Some(intent))
    }

    fn publish_moved_links(
        &self,
        binding: &Baseline,
        plan: &Intent,
        staged: Option<&Intent>,
        control: &PullControl,
        paths: &AttachmentPaths<'_>,
    ) -> ConfirmationResult<bool> {
        let staged = self.current_move_link_intent(binding, plan, staged, paths)?;
        let mut intent = staged.unwrap_or(plan).clone();
        let advanced =
            staged.is_some() && publication_started(self.workspace, self.catalog, &intent)?;
        let local = Local::read(self.workspace, self.catalog, Some(&intent.target))?;
        if local.path.as_ref() != Some(&intent.target.relative_path) {
            return Err(BindingChanged);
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
            let saved = local_attachments::verified_markdown(
                self.workspace,
                &intent.target.relative_path,
                digest,
            )
            .map_err(super::Error::from)?;
            let Some(relocated) =
                plan.clone().relocate_save(self.store, binding, &saved, title, paths, |path| {
                    move_links::has_current_link_target(self.workspace, path)
                })?
            else {
                return Ok(false);
            };
            intent = relocated;
        }
        if !advanced
            && !local_attachments::verify(self.workspace, &intent.expected_local_attachments)
                .map_err(super::Error::from)?
        {
            let Some(observed) = local_attachments::capture_present_guards(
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
        let Self { workspace, catalog, store, source, reader, .. } = *self;
        let context = PullContext::silent(workspace, catalog, store, source, reader, control);
        match context.apply_staged(&intent, Some(binding))? {
            ItemState::Applied => Ok(true),
            ItemState::Deferred => Err(ConfirmedWriteError::EditorProtected),
            _ => Err(PendingPull),
        }
    }

    fn current_move_link_intent<'a>(
        &self,
        binding: &Baseline,
        intent: &Intent,
        staged: Option<&'a Intent>,
        paths: &AttachmentPaths<'_>,
    ) -> ConfirmationResult<Option<&'a Intent>> {
        let Some(staged) = staged else { return Ok(None) };
        let planned_paths =
            intent.expected_local_attachments.iter().map(|guard| &guard.relative_path);
        let staged_paths =
            staged.expected_local_attachments.iter().map(|guard| &guard.relative_path);
        if !planned_paths.eq(staged_paths) {
            return Err(PendingPull);
        }
        let mut previous = if staged.merged.is_some() {
            let digest = staged.expected_body.as_deref().ok_or(PendingPull)?;
            let title = staged.expected_title.as_deref().ok_or(PendingPull)?;
            let saved = self.store.text_object(digest)?;
            intent
                .clone()
                .relocate_save(self.store, binding, &saved, title, paths, |_| false)?
                .ok_or(PendingPull)?
        } else {
            intent.clone()
        };
        previous.expected_local_attachments.clone_from(&staged.expected_local_attachments);
        if &previous == staged {
            return Ok(Some(staged));
        }
        let old_path = &staged.target.relative_path;
        if old_path.parent() != intent.target.relative_path.parent() {
            return Err(PendingPull);
        }
        previous.target.relative_path.clone_from(old_path);
        if &previous != staged || publication_started(self.workspace, self.catalog, staged)? {
            return Err(PendingPull);
        }
        Ok(None)
    }

    fn current_move_approval<'a>(
        &self,
        operation: &'a Operation,
        base: &RemoteRevision,
        destination: &Mapping,
    ) -> ConfirmationResult<&'a MoveApproval> {
        let approval = operation.move_approval.as_ref().ok_or(BindingChanged)?;
        if approval.origin != self.mapping(&base.notebook_id)?
            || approval.destination != *destination
            || !destination.contains_note_path(&approval.local_path)
        {
            return Err(BindingChanged);
        }
        Ok(approval)
    }

    fn confirmed_move_path(
        &self,
        note_id: NoteId,
        approval: &MoveApproval,
    ) -> ConfirmationResult<PathBuf> {
        checked_note_path(self.workspace, self.catalog, note_id, |path| {
            !is_workspace_resource_path(path) && path.parent() == approval.local_path.parent()
        })
        .map_err(super::Error::from)?
        .ok_or(BindingChanged)
    }

    fn reconcile_applied_binding(
        &self,
        mut baseline: Baseline,
        confirmation: &Confirmation<'_>,
        mapping: &Mapping,
    ) -> ConfirmationResult<()> {
        let operation = confirmation.operation;
        self.check_applied(&baseline, confirmation)?;
        let aliases = confirmation.attachment_aliases(Some(&baseline))?;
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
                return Err(BindingChanged);
            }
        }
        Ok(())
    }

    fn check_applied(
        &self,
        base: &Baseline,
        confirmation: &Confirmation<'_>,
    ) -> ConfirmationResult<()> {
        if base.html != confirmation.content.body_digest
            || (confirmation.operation.change.kind == ChangeKind::Move
                && base.title != super::publication::note_title(&self.detail.listing.title))
            || self.store.object(&base.html)? != self.detail.html.as_bytes()
        {
            return Err(BindingChanged);
        }
        self.check_snapshot(base, confirmation.content)
    }

    fn advance_content(
        &self,
        base: Option<&Baseline>,
        confirmation: &Confirmation<'_>,
        mapping: &Mapping,
        archived: bool,
    ) -> ConfirmationResult<()> {
        let operation = confirmation.operation;
        let kind = operation.change.kind;
        let Self { store, source, catalog, .. } = *self;
        self.ensure_available(&confirmation.remote.object_id, kind)?;
        if let Some(base) = base
            && let Some(tags) = operation.expected_path_tags(store, base, mapping)?
            && !outbound_projection::matches_path_tags(&self.detail.metadata, &tags)
        {
            return Err(ReadBackMismatch);
        }
        let current_path = || match base {
            Some(base) => self
                .bound_note_path(base, mapping, operation.edit_path.as_deref())?
                .ok_or(BindingChanged),
            None => create_candidate_path(store, catalog, source, operation.note_id, mapping)?
                .ok_or(BindingChanged),
        };
        let origin = match base {
            Some(base) => WriteOrigin::Bound(base),
            None => WriteOrigin::Created(current_path()?),
        };
        let title = confirmation.verify_request(store, &origin, mapping)?;
        let aliases = confirmation.attachment_aliases(base)?;
        if let Some(base) = base {
            let mut identity = base.clone();
            identity.version.clone_from(&confirmation.remote.version);
            self.check_metadata(&identity)?;
        }
        let path = match origin {
            WriteOrigin::Bound(_) => current_path()?,
            WriteOrigin::Created(path) => path,
        };
        let retained = base.map_or(&[][..], |base| base.resources.as_slice());
        let mut target = self.prepare_target(confirmation, path, archived, retained)?;
        for resource in &target.resources {
            publish_resource(self.workspace, store, resource, target.note_id)?;
        }
        if current_path()? != target.relative_path {
            return Err(BindingChanged);
        }
        target.local_attachment_aliases = aliases;
        if let Some(title) = title {
            target.title = title;
        } else {
            let base = base.ok_or(ReadBackMismatch)?;
            target.title.clone_from(&base.title);
            target.local_title.clone_from(&base.local_title);
        }
        if kind == ChangeKind::Rename {
            let base = base.ok_or(BindingChanged)?;
            target.markdown.clone_from(&base.markdown);
            target.local_markdown.clone_from(&base.local_markdown);
        } else {
            target.local_markdown = Some(operation.change.revision.markdown_digest.clone());
        }
        if base.is_none() && operation.expected_path_tags(store, &target, mapping)?.is_some() {
            let transaction =
                store.connection().unchecked_transaction().map_err(store::Error::from)?;
            Store::publish_baseline(&transaction, source, &target)?;
            Outbox::enqueue_created_path_tag(&transaction, source, operation)?;
            transaction.commit().map_err(store::Error::from)?;
        } else {
            store.complete(source, &target)?;
        }
        Ok(())
    }

    fn bound_note_path(
        &self,
        binding: &Baseline,
        mapping: &Mapping,
        approved_path: Option<&Path>,
    ) -> ConfirmationResult<Option<PathBuf>> {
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

    fn prepare_target(
        &self,
        confirmation: &Confirmation<'_>,
        path: PathBuf,
        archived: bool,
        retained: &[super::Resource],
    ) -> ConfirmationResult<Baseline> {
        let Self { workspace, catalog, store, source, reader, detail, .. } = *self;
        let control = PullControl::default();
        let context = PullContext::silent(workspace, catalog, store, source, reader, &control);
        let archive = if archived {
            let expected = &confirmation.content.attachments;
            let archive = expected
                .iter()
                .map(|a| ((&a.file_id, &a.reference), a.digest.as_str()))
                .collect::<BTreeMap<_, _>>();
            let listed = detail
                .attachments
                .iter()
                .map(|a| (&a.file_id, &a.reference))
                .collect::<BTreeSet<_>>();
            if archive.len() != expected.len() || !archive.keys().copied().eq(listed) {
                return Err(ReadBackMismatch);
            }
            Some(archive)
        } else {
            None
        };
        let target = prepare_snapshot(
            &context,
            detail,
            confirmation.operation.note_id,
            path,
            &[],
            archive.as_ref(),
        )?;
        self.check_snapshot(&target, confirmation.content)?;
        if (confirmation.operation.change.kind == ChangeKind::Move
            && target.resources.len() != retained.len())
            || retained.iter().any(|entry| !target.resources.contains(entry))
        {
            return Err(ReadBackMismatch);
        }
        Ok(target)
    }

    fn check_snapshot(
        &self,
        baseline: &Baseline,
        content: &ExpectedReadBack,
    ) -> ConfirmationResult<()> {
        self.check_metadata(baseline)?;
        let manifest =
            Manifest::load(&self.detail.metadata, baseline).map_err(|_| ReadBackMismatch)?;
        if manifest.retained != content.attachments {
            return Err(ReadBackMismatch);
        }
        Ok(())
    }

    fn check_metadata(&self, baseline: &Baseline) -> ConfirmationResult<()> {
        let (title, _) = remote_identity(&self.detail.metadata, baseline, &self.detail.html)
            .map_err(|_| ReadBackMismatch)?;
        if title != self.detail.listing.title {
            return Err(ReadBackMismatch);
        }
        Ok(())
    }
}

impl Intent {
    pub(in crate::engine) fn relocate_save(
        mut self,
        store: &Store,
        base: &Baseline,
        saved: &str,
        title: &str,
        paths: &AttachmentPaths<'_>,
        preserve: impl Fn(&Path) -> bool,
    ) -> Result<Option<Self>, store::Error> {
        let original = store.text_object(base.expected_local_markdown())?;
        let Some(markdown) = move_links::relocate_later_save(
            &original,
            saved,
            &base.relative_path,
            &self.target.relative_path,
            paths,
            preserve,
        )?
        else {
            return Ok(None);
        };
        self.expected_body = Some(store.put_object(saved.as_bytes())?);
        self.expected_title = Some(title.to_owned());
        self.merged = Some(MergedContent {
            markdown_digest: store.put_object(markdown.as_bytes())?,
            title: title.to_owned(),
            archived_resources: Vec::new(),
        });
        Ok(Some(self))
    }
}
