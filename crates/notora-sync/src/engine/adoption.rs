use std::path::Path;

use notora_core::{Catalog, CatalogNote, NoteId, Workspace};

use crate::legacy_import::{self, LegacyError, LegacyPreview, ManualLegacyCandidate};
use crate::store::{Error as StoreError, Source, Store};

use super::publication::{prepare_at, publish_resource};
use super::{Baseline, Error, Listing, PullContext, PullControl, Reader, verify_listing};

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
    let LegacyPreview::Exact { path, digest, .. } = request.expected else {
        return Err(LegacyError::StalePreview.into());
    };
    adopt_candidate(request, Selection::Exact { path, digest })
}

/// Associate the user's selected note with a remote object from an unresolved preview.
pub fn adopt_legacy_manually(
    request: &LegacyAdoption<'_, impl Reader>,
    candidate: &ManualLegacyCandidate,
) -> Result<NoteId, Error> {
    if !matches!(request.expected, LegacyPreview::Review { .. }) {
        return Err(LegacyError::StalePreview.into());
    }
    adopt_candidate(request, Selection::Manual(candidate))
}

#[derive(Clone, Copy)]
enum Selection<'a> {
    Exact { path: &'a Path, digest: &'a str },
    Manual(&'a ManualLegacyCandidate),
}

impl<'a> Selection<'a> {
    fn file(self) -> (&'a Path, &'a str) {
        match self {
            Self::Exact { path, digest } => (path, digest),
            Self::Manual(candidate) => (&candidate.path, &candidate.digest),
        }
    }

    fn expected_baseline_digest(self) -> Option<&'a str> {
        match self {
            Self::Exact { digest, .. } => Some(digest),
            Self::Manual(_) => None,
        }
    }
}

fn adopt_candidate(
    request: &LegacyAdoption<'_, impl Reader>,
    selection: Selection<'_>,
) -> Result<NoteId, Error> {
    let _lease = request.store.acquire_writer()?;
    request.store.require_active(request.source)?;
    if request.store.workspace().descriptor() != request.workspace.descriptor() {
        return Err(StoreError::ForeignStore.into());
    }
    let (path, digest) = selection.file();
    request.check_mapping(path)?;
    let note = legacy_import::indexed_note(request.catalog, path, digest)?;
    if let Selection::Manual(candidate) = selection {
        candidate.recheck(request.workspace, note.note_id)?;
    }
    if request.store.local_conflict_copy_note_ids()?.contains(&note.note_id) {
        return Err(LegacyError::LocalConflictCopy.into());
    }
    if request.store.detached_ids(request.source)?.contains(&request.listing.object_id)
        || request.store.detached_note_ids(request.source)?.contains(&note.note_id)
    {
        return Err(LegacyError::AlreadyBound.into());
    }
    request.check_available(note.note_id)?;
    let detail = request.reader.detail(request.listing)?;
    verify_listing(request.listing, &detail.listing)?;
    request.confirm_preview(&detail)?;
    if request.already_adopted(&note, selection.expected_baseline_digest())? {
        return Ok(note.note_id);
    }

    let context = PullContext {
        workspace: request.workspace,
        catalog: request.catalog,
        store: request.store,
        source: request.source,
        reader: request.reader,
        control: request.control,
        emit: &|_| {},
        attachment_hints: None,
    };
    let target = prepare_at(&context, &detail, note.note_id, path.to_owned())?;
    request.publish_resources(&target)?;
    request.confirm_preview(&detail)?;
    request.commit(target, &note, selection)?;
    Ok(note.note_id)
}

impl<R: Reader> LegacyAdoption<'_, R> {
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

    fn check_available(&self, note_id: NoteId) -> Result<(), Error> {
        let protected = self.control.protected.read().unwrap_or_else(|error| error.into_inner());
        if self.control.is_paused() || protected.contains(&note_id) {
            return Err(LegacyError::CandidateBusy.into());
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
            || self
                .store
                .conflicts(self.source)?
                .iter()
                .any(|conflict| conflict.remote.object_id == self.listing.object_id)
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
        selection: Selection<'_>,
    ) -> Result<(), Error> {
        let protected = self.control.protected.read().unwrap_or_else(|error| error.into_inner());
        if self.control.is_paused() || protected.contains(&note.note_id) {
            return Err(LegacyError::CandidateBusy.into());
        }
        if self.catalog.active_note(note.note_id)?.as_ref() != Some(note) {
            return Err(LegacyError::StalePreview.into());
        }
        match selection {
            Selection::Exact { .. } => {
                target.markdown = self.store.put_object(&legacy_import::confirmed_contents(
                    self.workspace,
                    self.expected,
                )?)?;
                target.local_title = (target.title != note.title).then(|| note.title.clone());
            }
            Selection::Manual(candidate) => {
                // Keep the remote digest so later pulls can detect the existing local edits.
                candidate.recheck(self.workspace, note.note_id)?;
            }
        }
        self.store.complete(self.source, &target)?;
        Ok(())
    }
}
