use std::path::Path;

use notora_core::{Catalog, CatalogNote, NoteId, Workspace};

use crate::legacy_import::{self, LegacyError, LegacyPreview, ManualLegacyCandidate};
use crate::store::{Error as StoreError, Source, Store};

use super::publication::{prepare_at, publish_resource};
use super::{Baseline, Error, Listing, PullContext, PullControl, Reader};

pub struct LegacyAdoption<'a, R> {
    pub workspace: &'a Workspace,
    pub catalog: &'a Catalog,
    pub store: &'a Store,
    pub source: &'a Source,
    pub reader: &'a R,
    pub control: &'a PullControl,
    pub listing: &'a Listing,
    pub expected: &'a LegacyPreview,
}

/// Bind a confirmed prototype import to its current catalog identity.
pub fn adopt_legacy(request: &LegacyAdoption<'_, impl Reader>) -> Result<NoteId, Error> {
    request.adopt(None)
}

/// Associate the user's selected note with a remote object from an unresolved preview.
pub fn adopt_legacy_manually(
    request: &LegacyAdoption<'_, impl Reader>,
    candidate: &ManualLegacyCandidate,
) -> Result<NoteId, Error> {
    request.adopt(Some(candidate))
}

impl<R: Reader> LegacyAdoption<'_, R> {
    fn adopt(&self, manual: Option<&ManualLegacyCandidate>) -> Result<NoteId, Error> {
        let (path, digest) = match (self.expected, manual) {
            (LegacyPreview::Exact { path, digest, .. }, None) => (path, digest),
            (LegacyPreview::Review { .. }, Some(candidate)) => (&candidate.path, &candidate.digest),
            _ => return Err(LegacyError::StalePreview.into()),
        };
        let _lease = self.store.acquire_writer()?;
        self.store.require_active(self.source)?;
        self.store.require_workspace(self.workspace)?;
        self.check_mapping(path)?;
        let note = legacy_import::indexed_note(self.catalog, path, digest)?;
        if let Some(candidate) = manual {
            candidate.recheck(self.workspace, note.note_id)?;
        }
        if self.store.local_conflict_copy_note_ids()?.contains(&note.note_id) {
            return Err(LegacyError::LocalConflictCopy.into());
        }
        if self.store.detached_ids(self.source)?.contains(&self.listing.object_id)
            || self.store.detached_note_ids(self.source)?.contains(&note.note_id)
        {
            return Err(LegacyError::AlreadyBound.into());
        }
        drop(self.control.publication_guard(note.note_id).ok_or(LegacyError::CandidateBusy)?);
        let context = PullContext::silent(
            self.workspace,
            self.catalog,
            self.store,
            self.source,
            self.reader,
            self.control,
        );
        let detail = context.read_detail(self.listing)?;
        self.confirm_preview(&detail)?;
        if self.already_adopted(&note, manual.is_none().then_some(digest.as_str()))? {
            return Ok(note.note_id);
        }

        let target = prepare_at(&context, &detail, note.note_id, path.to_owned())?;
        self.publish_resources(&target)?;
        self.confirm_preview(&detail)?;
        self.commit(target, &note, manual)?;
        Ok(note.note_id)
    }

    fn check_mapping(&self, path: &Path) -> Result<(), Error> {
        let mappings = self.store.mappings(self.source)?;
        let Some(mapping) =
            mappings.iter().find(|mapping| mapping.notebook_id == self.listing.notebook_id)
        else {
            return Err(LegacyError::MappingChanged.into());
        };
        self.store.validate_mapping_path(&mapping.directory)?;
        let folded_path = path.to_string_lossy().to_lowercase();
        if mappings.iter().any(|other| {
            other.notebook_id != mapping.notebook_id
                && Path::new(&folded_path)
                    .starts_with(other.directory.to_string_lossy().to_lowercase())
        }) {
            return Err(LegacyError::MappingChanged.into());
        }
        Ok(())
    }

    fn confirm_preview(&self, detail: &super::Detail) -> Result<(), Error> {
        let current = legacy_import::preview(self.workspace, self.source, detail)?;
        if &current != self.expected {
            return Err(LegacyError::StalePreview.into());
        }
        Ok(())
    }

    fn already_adopted(&self, note: &CatalogNote, digest: Option<&str>) -> Result<bool, Error> {
        if let Some(bound) = self
            .store
            .baselines(self.source)?
            .into_iter()
            .find(|base| base.object_id == self.listing.object_id)
        {
            if bound.note_id == note.note_id
                && bound.relative_path == note.relative_path
                && bound.notebook_id == self.listing.notebook_id
                && bound.version == self.listing.version
                && digest.is_none_or(|expected| bound.markdown == expected)
            {
                self.publish_resources(&bound)?;
                return Ok(true);
            }
            return Err(LegacyError::AlreadyBound.into());
        }
        let local_bound: bool = self
            .store
            .connection()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM bindings WHERE note_id = ?1)",
                [note.note_id.to_string()],
                |row| row.get(0),
            )
            .map_err(StoreError::from)?;
        if local_bound
            || self.store.intent(self.source, &self.listing.object_id)?.is_some()
            || self.store.conflict(self.source, &self.listing.object_id)?.is_some()
        {
            return Err(LegacyError::AlreadyBound.into());
        }
        Ok(false)
    }

    fn publish_resources(&self, target: &Baseline) -> Result<(), Error> {
        for resource in &target.resources {
            if self.control.is_paused() {
                return Err(LegacyError::CandidateBusy.into());
            }
            publish_resource(self.workspace, self.store, resource, target.note_id)?;
        }
        Ok(())
    }

    fn commit(
        &self,
        mut target: Baseline,
        note: &CatalogNote,
        manual: Option<&ManualLegacyCandidate>,
    ) -> Result<(), Error> {
        let _guard =
            self.control.publication_guard(note.note_id).ok_or(LegacyError::CandidateBusy)?;
        if self.catalog.active_note(note.note_id)?.as_ref() != Some(note) {
            return Err(LegacyError::StalePreview.into());
        }
        match manual {
            None => {
                target.markdown = self.store.put_object(&legacy_import::confirmed_contents(
                    self.workspace,
                    self.expected,
                )?)?;
                target.local_title = (target.title != note.title).then(|| note.title.clone());
            }
            Some(candidate) => {
                // Keep the remote digest so later pulls can detect the existing local edits.
                candidate.recheck(self.workspace, note.note_id)?;
            }
        }
        self.store.complete(self.source, &target)?;
        Ok(())
    }
}
