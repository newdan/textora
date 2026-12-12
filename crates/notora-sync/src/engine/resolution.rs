//! Local resolution of an explicitly selected, still-current conflict.

use std::collections::HashSet;
use std::io;

use notora_core::{Catalog, Workspace};
use uuid::Uuid;

use crate::conflict::{
    ConflictError, ConflictVersion, local_document_resources, local_resolution_block,
    retain_referenced_resources,
};
use crate::conversion::CONVERTER_VERSION;
use crate::store::{Error as StoreError, Source, Store};

use super::conflict_copy::{ConflictCopy, preserve_checked_copy};
use super::publication::{Local, note_title};
use super::records::{Intent, MergedContent};
use super::{
    Conflict, ConflictRemoteState, Detail, Disposition, Error, ItemState, Listing, PullContext,
    PullControl, Reader, Resource, verify_listing,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictResolution {
    AdoptRemote,
    UseLocalSnapshot,
    UseMergeDraft(Uuid),
}

pub struct ConflictResolutionJob<'a, R> {
    pub workspace: &'a Workspace,
    pub catalog: &'a Catalog,
    pub store: &'a Store,
    pub source: &'a Source,
    pub reader: &'a R,
    pub control: &'a PullControl,
}

impl<R: Reader> ConflictResolutionJob<'_, R> {
    /// Recheck the selected remote state before publishing a new, local-only sibling.
    pub fn preserve_copy(&self, expected: &ConflictVersion) -> Result<ConflictCopy, Error> {
        self.require_workspace()?;
        preserve_checked_copy(self.store, self.catalog, self.source, expected, None, |conflict| {
            self.require_unpaused()?;
            self.require_current_scope(conflict)?;
            match conflict.remote_state {
                ConflictRemoteState::Active => self.verify_remote(&self.context(), conflict)?,
                ConflictRemoteState::Recycled => self.verify_recycled(conflict)?,
            }
            self.require_unpaused()
        })
    }

    pub(crate) fn publish_outbound_copy(
        &self,
        expected: &ConflictVersion,
        mapping: &crate::store::Mapping,
    ) -> Result<ConflictCopy, Error> {
        self.require_workspace()?;
        preserve_checked_copy(
            self.store,
            self.catalog,
            self.source,
            expected,
            Some(mapping),
            |conflict| {
                self.require_unpaused()?;
                self.require_current_scope(conflict)?;
                if conflict.remote_state != ConflictRemoteState::Active
                    || conflict.remote.notebook_id != mapping.notebook_id
                    || !conflict.remote.relative_path.starts_with(&mapping.directory)
                    || !self.store.writeback_enabled(self.source, mapping)?
                {
                    return Err(Error::ConflictOutsideMapping);
                }
                self.verify_remote(&self.context(), conflict)?;
                self.require_unpaused()
            },
        )
    }

    pub fn resolve(
        &self,
        expected: &ConflictVersion,
        choice: ConflictResolution,
    ) -> Result<ItemState, Error> {
        self.require_workspace()?;
        let _lease = self.store.acquire_writer()?;
        let conflict = self.current_conflict(expected)?;
        let remote = &conflict.remote;
        let protected = self.control.protected.read().unwrap_or_else(|error| error.into_inner());
        if self.control.is_paused() || protected.contains(&remote.note_id) {
            return Ok(ItemState::Deferred);
        }
        drop(protected);

        if let Some(block) =
            local_resolution_block(self.catalog, remote.note_id, Some(&remote.relative_path))?
        {
            return Err(ConflictError::from(block).into());
        }

        let context = self.context();
        if let Err(error) = self.verify_remote(&context, &conflict) {
            if self.control.is_paused() {
                return Ok(ItemState::Deferred);
            }
            return Err(error);
        }
        let local =
            Local::read(self.workspace, self.catalog, conflict.base.as_ref().or(Some(remote)))?;
        let captured = local.digest == conflict.local
            && local.title == conflict.local_title
            && local.path.as_ref().is_none_or(|path| path == &remote.relative_path)
            && local.matches_attachment_snapshot(conflict.local_attachments.as_ref());
        if !captured && (conflict.local_attachments.is_some() || !local.matches(remote)) {
            return Err(Error::ConflictLocalChanged);
        }
        if choice == ConflictResolution::UseLocalSnapshot && !captured {
            return Err(Error::ConflictLocalChanged);
        }
        let merged = self.merge_content(expected, choice, &conflict)?;
        let discarded_queued_saves = match (choice, conflict.base.as_ref()) {
            (
                ConflictResolution::AdoptRemote | ConflictResolution::UseLocalSnapshot,
                Some(base),
            ) => crate::outbox::prove_conflict_adoption(self.store, self.source, base)?,
            _ => Vec::new(),
        };
        let intent = Intent {
            expected_local_attachments: local.attachment_guards().to_vec(),
            expected_body: local.digest,
            expected_title: local.title,
            target: conflict.remote,
            merged,
            matched_queued_save: None,
            discarded_queued_saves,
        };
        self.store.stage(self.source, &intent)?;
        let state = context.apply_staged(&intent, conflict.base.as_ref())?;
        if state == ItemState::Deferred {
            self.store.discard_intent(self.source, &intent.target.object_id)?;
        }
        Ok(state)
    }

    fn require_workspace(&self) -> Result<(), Error> {
        if self.workspace.descriptor() != self.store.workspace().descriptor() {
            return Err(StoreError::ForeignStore.into());
        }
        Ok(())
    }

    fn require_unpaused(&self) -> Result<(), Error> {
        if self.control.is_paused() {
            return Err(
                io::Error::new(io::ErrorKind::Interrupted, "请恢复同步后再复核远端版本").into()
            );
        }
        Ok(())
    }

    fn context(&self) -> PullContext<'_, R> {
        PullContext {
            workspace: self.workspace,
            catalog: self.catalog,
            store: self.store,
            source: self.source,
            reader: self.reader,
            control: self.control,
            emit: &|_| {},
            attachment_hints: None,
        }
    }

    fn current_conflict(&self, expected: &ConflictVersion) -> Result<Conflict, Error> {
        self.store.require_active(self.source)?;
        let snapshot = self
            .store
            .conflict_snapshot(self.source, &expected.object_id)?
            .filter(|snapshot| snapshot.version == *expected)
            .ok_or(ConflictError::StaleConflict)?;
        if snapshot.remote_state != ConflictRemoteState::Active {
            return Err(Error::RemoteChanged);
        }
        let conflict = self
            .store
            .conflicts(self.source)?
            .into_iter()
            .find(|conflict| conflict.remote.object_id == expected.object_id)
            .ok_or(ConflictError::StaleConflict)?;
        if conflict.remote.converter_version != CONVERTER_VERSION {
            return Err(ConflictError::StaleConflict.into());
        }
        self.require_current_scope(&conflict)?;
        Ok(conflict)
    }

    fn require_current_scope(&self, conflict: &Conflict) -> Result<(), Error> {
        let object_id = &conflict.remote.object_id;
        if self.store.detached_ids(self.source)?.contains(object_id) {
            return Err(ConflictError::StaleConflict.into());
        }
        let notebook = match conflict.remote_state {
            ConflictRemoteState::Active => Some(&conflict.remote.notebook_id),
            ConflictRemoteState::Recycled => conflict.base.as_ref().map(|base| &base.notebook_id),
        };
        if !self.store.mappings(self.source)?.iter().any(|mapping| {
            notebook.map_or_else(
                || conflict.remote.relative_path.starts_with(&mapping.directory),
                |notebook| notebook == &mapping.notebook_id,
            )
        }) {
            return Err(Error::ConflictOutsideMapping);
        }
        if let Some(intent) = self.store.intent(self.source, object_id)?
            && super::publication::publication_started(self.workspace, self.catalog, &intent)?
        {
            return Err(ConflictError::StaleConflict.into());
        }
        Ok(())
    }

    fn verify_recycled(&self, conflict: &Conflict) -> Result<(), Error> {
        let remote = &conflict.remote;
        let current = self.reader.recycled_listing(&remote.object_id)?;
        if !current.is_some_and(|listing| {
            listing.object_id == remote.object_id
                && listing.notebook_id == remote.notebook_id
                && listing.version == remote.version
                && listing.disposition == Disposition::Recycled
        }) {
            return Err(Error::RemoteChanged);
        }
        Ok(())
    }

    fn verify_remote(
        &self,
        context: &PullContext<'_, R>,
        conflict: &Conflict,
    ) -> Result<(), Error> {
        let remote = &conflict.remote;
        let expected = Listing {
            object_id: remote.object_id.clone(),
            notebook_id: remote.notebook_id.clone(),
            version: remote.version.clone(),
            title: remote.title.clone(),
            disposition: Disposition::Active,
        };
        let detail = context.read_detail(&expected)?;
        verify_listing(&expected, &detail.listing)?;
        let metadata: serde_json::Value =
            serde_json::from_slice(&self.store.object(&remote.metadata)?)
                .map_err(StoreError::from)?;
        if !matches_snapshot_header(&detail, &expected.title, &metadata)
            || blake3::hash(detail.html.as_bytes()).to_hex().as_str() != remote.html
        {
            return Err(Error::RemoteChanged);
        }
        verify_attachment_contents(context, &detail, &remote.resources)?;
        if !remote.resources.is_empty() {
            let confirmed = context.confirm_downloaded_version(&detail)?;
            if !matches_snapshot_header(&confirmed, &expected.title, &metadata) {
                return Err(Error::RemoteChanged);
            }
        }
        Ok(())
    }

    fn merge_content(
        &self,
        expected: &ConflictVersion,
        choice: ConflictResolution,
        conflict: &Conflict,
    ) -> Result<Option<MergedContent>, Error> {
        let markdown = match choice {
            ConflictResolution::AdoptRemote => return Ok(None),
            ConflictResolution::UseLocalSnapshot => {
                let digest = conflict.local.as_deref().ok_or(Error::ConflictLocalChanged)?;
                String::from_utf8(self.store.object(digest)?)
                    .map_err(|_| ConflictError::InvalidTextObject)?
            }
            ConflictResolution::UseMergeDraft(revision) => {
                let draft = self
                    .store
                    .merge_draft(self.source, expected)?
                    .filter(|draft| draft.revision == revision)
                    .ok_or(ConflictError::StaleDraft)?;
                draft.markdown
            }
        };
        let markdown_digest = self.store.put_object(markdown.as_bytes())?;
        let title = conflict.local_title.clone().unwrap_or_else(|| conflict.remote.title.clone());
        let base = conflict.base.as_ref().filter(|base| base.note_id == conflict.remote.note_id);
        let mut retained = conflict
            .retained_merge_attachments
            .as_ref()
            .map_or_else(Vec::new, |snapshot| snapshot.resources.clone());
        retain_referenced_resources(&conflict.remote.relative_path, &markdown, &mut retained);
        let archived_resources = local_document_resources(
            &conflict.remote.relative_path,
            &markdown,
            retained,
            base,
            &conflict.remote,
        )
        .into_iter()
        .filter(|resource| !conflict.remote.resources.contains(resource))
        .collect();
        Ok(Some(MergedContent { markdown_digest, title, archived_resources }))
    }
}

fn matches_snapshot_header(detail: &Detail, title: &str, metadata: &serde_json::Value) -> bool {
    note_title(&detail.listing.title) == title
        && detail.metadata.get("attachment") == metadata.get("attachment")
        && detail.metadata.get("attachments") == metadata.get("attachments")
}

fn verify_attachment_contents(
    context: &PullContext<'_, impl Reader>,
    detail: &Detail,
    captured: &[Resource],
) -> Result<(), Error> {
    let mut seen = HashSet::new();
    let mut resources = captured.iter();
    for attachment in detail.attachments.iter().filter(|file| seen.insert(&file.file_id)) {
        let resource = resources.next().ok_or(Error::RemoteChanged)?;
        if attachment.name != resource.name
            || attachment.size.is_some_and(|size| size != resource.size)
        {
            return Err(Error::RemoteChanged);
        }
        let mut contents = blake3::Hasher::new();
        context.download_attachment(detail, attachment, &mut contents)?;
        if contents.count() != resource.size
            || contents.finalize().to_hex().as_str() != resource.digest
        {
            return Err(Error::RemoteChanged);
        }
    }
    if resources.next().is_some() {
        return Err(Error::RemoteChanged);
    }
    Ok(())
}
