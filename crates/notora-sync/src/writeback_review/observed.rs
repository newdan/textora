use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use notora_core::{Catalog, CatalogNote, NoteEncryption, NoteId};
use uuid::Uuid;

use super::{
    Error, Inspector, QueuedSelection, ReviewChange, ReviewEntry, ReviewState, ReviewedChange,
    SelectionOrigin, WritebackReview, is_mapped_note, latest_operations, preview, queue_changes,
};
use crate::engine::Baseline;
use crate::outbox::{
    self, Change, ChangeKind, Operation, Outbox, Phase, RemoteRevision, SavedRevision,
};
use crate::store::{self, Mapping, Source, SourceActivation, Store};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SavedObservation {
    /// The exact disk revision reported by a successful editor save.
    Editor { note_id: NoteId, relative_path: PathBuf, digest: String },
    /// The exact Catalog revision reported by a successful title save.
    Title { note_id: NoteId, relative_path: PathBuf, title_revision: u64 },
    /// A workspace relative path reported after the file monitor refreshed the index.
    Watcher(PathBuf),
}

impl SavedObservation {
    pub fn relative_path(&self) -> &Path {
        match self {
            Self::Editor { relative_path, .. }
            | Self::Title { relative_path, .. }
            | Self::Watcher(relative_path) => relative_path,
        }
    }

    fn matches(&self, note: &CatalogNote, digest: &str, title_revision: Option<u64>) -> bool {
        if self.relative_path() != note.relative_path {
            return false;
        }
        match self {
            Self::Editor { note_id, digest: saved, .. } => {
                *note_id == note.note_id && saved == digest
            }
            Self::Title { note_id, title_revision: saved, .. } => {
                *note_id == note.note_id
                    && Some(*saved) == title_revision
                    && indexed_body_matches(note, digest)
            }
            Self::Watcher(_) => indexed_body_matches(note, digest),
        }
    }
}

fn indexed_body_matches(note: &CatalogNote, digest: &str) -> bool {
    blake3::Hash::from_hex(digest).is_ok_and(|disk| disk.as_bytes().as_slice() == note.content_hash)
}

type ObservationsByPath<'a> = HashMap<&'a Path, Vec<&'a SavedObservation>>;

/// Captures only the saved revisions mentioned by the observations for currently enabled mappings.
pub fn capture_observed(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    observations: &[SavedObservation],
) -> Result<Vec<QueuedSelection>, Error> {
    capture(store, catalog, source, None, None, observations)
}

/// Checks the mapping again under the writer lease so observations cannot cross a remap.
pub fn capture_observed_in_mapping(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    mapping: &Mapping,
    observations: &[SavedObservation],
) -> Result<Vec<QueuedSelection>, Error> {
    capture(store, catalog, source, None, Some(mapping), observations)
}

/// Validate the connection activation and the mapping under the same lease used to queue saves.
pub fn capture_observed_for_activation(
    store: &Store,
    catalog: &Catalog,
    activation: &SourceActivation,
    mapping: &Mapping,
    observations: &[SavedObservation],
) -> Result<Vec<QueuedSelection>, Error> {
    capture(store, catalog, &activation.source, Some(activation), Some(mapping), observations)
}

fn capture(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    activation: Option<&SourceActivation>,
    expected_mapping: Option<&Mapping>,
    observations: &[SavedObservation],
) -> Result<Vec<QueuedSelection>, Error> {
    if observations.is_empty() {
        return Ok(Vec::new());
    }
    let _lease = store.acquire_writer()?;
    match activation {
        Some(activation) => store.require_activation(activation)?,
        None => store.require_active(source)?,
    }
    let approval_epoch = store.writeback_state(source)?.map(|state| state.approval_epoch);
    let mut mappings = Vec::new();
    for mapping in store.mappings(source)? {
        if expected_mapping.is_none_or(|expected| *expected == mapping)
            && store.writeback_enabled(source, &mapping)?
        {
            mappings.push(mapping);
        }
    }
    if mappings.is_empty() {
        return Ok(Vec::new());
    }
    let mut by_path = ObservationsByPath::new();
    for observation in observations {
        by_path.entry(observation.relative_path()).or_default().push(observation);
    }
    let notes = catalog.active_notes()?;
    let outbox = Outbox::open(store)?;
    let latest = latest_operations(&outbox, source)?;
    let captured = mappings
        .iter()
        .map(|mapping| {
            capture_mapping(store, catalog, source, mapping, &notes, &by_path, &latest)
                .map(|changes| (mapping, changes))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut queued = Vec::new();
    for (mapping, changes) in captured {
        queued.extend(queue_changes(
            &outbox,
            source,
            mapping,
            changes.saved,
            &latest,
            SelectionOrigin::ObservedSave,
            approval_epoch,
        ));
        queued.extend(
            changes
                .restored
                .into_iter()
                .filter_map(|restored| restored.enqueue(&outbox, source, mapping)),
        );
    }
    Ok(queued)
}

#[derive(Default)]
struct CapturedChanges {
    saved: Vec<super::StagedSave>,
    restored: Vec<RestoredBaseline>,
}

fn capture_mapping(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    mapping: &Mapping,
    notes: &[CatalogNote],
    by_path: &ObservationsByPath<'_>,
    latest: &HashMap<NoteId, Operation>,
) -> Result<CapturedChanges, Error> {
    let inspector = Inspector::new(store, catalog, source, mapping)?;
    let mut candidates = notes
        .iter()
        .filter(|note| is_mapped_note(mapping, &note.relative_path))
        .filter_map(|note| {
            let observations =
                by_path.get(note.relative_path.as_path()).map_or(&[][..], Vec::as_slice);
            let baseline = inspector.baselines.get(&note.note_id);
            let previous = latest.get(&note.note_id);
            let pending = pending_save(previous);
            let watched_attachments: BTreeSet<_> = baseline
                .into_iter()
                .flat_map(|baseline| &baseline.local_attachment_aliases)
                .map(|attachment| attachment.local_path.as_path())
                .chain(pending.into_iter().flat_map(|operation| {
                    operation
                        .change
                        .revision
                        .attachments
                        .iter()
                        .filter_map(|attachment| attachment.local_path.as_deref())
                }))
                .filter(|path| watcher_observed(by_path, path))
                .collect();
            (!observations.is_empty() || !watched_attachments.is_empty()).then_some((
                note,
                observations,
                baseline,
                previous,
                watched_attachments,
            ))
        })
        .peekable();
    if candidates.peek().is_none() {
        return Ok(CapturedChanges::default());
    }
    store.validate_mapping_path(&mapping.directory)?;
    let mut captured = CapturedChanges::default();
    for (note, observations, baseline, previous, watched_attachments) in candidates {
        let inspected = inspector.inspect(note.clone())?;
        let entry = inspected.entry;
        let change = match &entry.state {
            ReviewState::Changed(change) => change,
            ReviewState::Unchanged => {
                if let Some(restored) =
                    RestoredBaseline::observe(&inspector, note, previous, observations)?
                {
                    captured.restored.push(restored);
                }
                continue;
            }
            ReviewState::Skipped(_) => continue,
        };
        let saved_note = observations.iter().any(|observation| {
            observation.matches(note, &change.markdown_digest, Some(change.title_revision))
        });
        let saved_attachment = || {
            !watched_attachments.is_empty()
                && matches_attachment_save(
                    &watched_attachments,
                    mapping,
                    note,
                    baseline,
                    change,
                    pending_save(previous),
                )
        };
        if (!saved_note && !saved_attachment())
            || store.matches_existing_writeback(
                source,
                mapping,
                note.note_id,
                &fingerprint(&entry, change, previous)?,
            )?
        {
            continue;
        }
        match inspector.stage_reviewed_change(&entry) {
            Ok(change) => captured.saved.push(change),
            Err(Error::CandidateChanged(_)) => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(captured)
}

fn watcher_observed(observations: &ObservationsByPath<'_>, path: &Path) -> bool {
    observations.get(path).is_some_and(|observations| {
        observations.iter().any(|observation| matches!(observation, SavedObservation::Watcher(_)))
    })
}

fn pending_save(previous: Option<&Operation>) -> Option<&Operation> {
    previous.filter(|operation| !matches!(operation.phase, Phase::Confirmed { .. }))
}

fn pending_attachment_revision<'a>(
    mapping: &Mapping,
    change: &ReviewedChange,
    operation: &'a Operation,
) -> Option<&'a SavedRevision> {
    if operation.phase == Phase::BaseChanged
        || operation.change.notebook_id != mapping.notebook_id
        || operation.change.base != change.remote
    {
        return None;
    }
    let valid = match operation.change.kind {
        ChangeKind::Create => {
            change.kind == ReviewChange::Create
                && operation.create_directory.as_deref() == Some(mapping.directory.as_path())
        }
        ChangeKind::Edit | ChangeKind::Rename => change.kind == ReviewChange::Edit,
        _ => false,
    };
    valid.then_some(&operation.change.revision)
}

fn matches_attachment_save(
    watched_attachments: &BTreeSet<&Path>,
    mapping: &Mapping,
    note: &CatalogNote,
    baseline: Option<&Baseline>,
    change: &ReviewedChange,
    pending: Option<&Operation>,
) -> bool {
    if !indexed_body_matches(note, &change.markdown_digest) {
        return false;
    }
    let pending = match pending {
        Some(operation) => {
            let Some(revision) = pending_attachment_revision(mapping, change, operation) else {
                return false;
            };
            Some(revision)
        }
        None => None,
    };
    let saved_text = match pending {
        Some(revision) => Some((revision.markdown_digest.as_str(), revision.title.as_str())),
        None => baseline
            .map(|baseline| (baseline.expected_local_markdown(), baseline.expected_local_title())),
    };
    if saved_text != Some((&change.markdown_digest, &note.title)) {
        return false;
    }
    let watched = |path: &Path| watched_attachments.contains(path);
    if !change.attachments.iter().any(|attachment| watched(&attachment.relative_path)) {
        return false;
    }
    let unobserved_pending: BTreeSet<_> = pending
        .into_iter()
        .flat_map(|revision| &revision.attachments)
        .filter(|attachment| !attachment.local_path.as_deref().is_some_and(watched))
        .map(|attachment| {
            (attachment.local_path.as_deref(), &attachment.digest, &attachment.markdown_targets)
        })
        .collect();
    let unobserved_current: BTreeSet<_> = change
        .attachments
        .iter()
        .filter(|attachment| !watched(&attachment.relative_path))
        .map(|attachment| {
            (
                Some(attachment.relative_path.as_path()),
                &attachment.digest,
                &attachment.markdown_targets,
            )
        })
        .collect();
    unobserved_pending == unobserved_current
}

struct RestoredBaseline {
    note_id: NoteId,
    previous_id: Uuid,
    base: RemoteRevision,
    revision: SavedRevision,
}

impl RestoredBaseline {
    fn observe(
        inspector: &Inspector<'_>,
        note: &CatalogNote,
        previous: Option<&Operation>,
        observations: &[&SavedObservation],
    ) -> Result<Option<Self>, Error> {
        let Some(previous) = previous else { return Ok(None) };
        if !matches!(previous.change.kind, ChangeKind::Edit | ChangeKind::Rename)
            || matches!(previous.phase, Phase::BaseChanged | Phase::Confirmed { .. })
        {
            return Ok(None);
        }
        let Some(baseline) = inspector.baselines.get(&note.note_id) else { return Ok(None) };
        let Some(base) = previous.change.base.as_ref().filter(|base| {
            base.notebook_id == baseline.notebook_id
                && base.object_id == baseline.object_id
                && base.version == baseline.version
        }) else {
            return Ok(None);
        };
        let markdown_digest = baseline.expected_local_markdown();
        let title_changed = previous.change.revision.title != baseline.expected_local_title();
        let returned_to_directory = previous.edit_path.is_some()
            && matches!(previous.phase, Phase::Queued | Phase::Preparing)
            && note.relative_path.parent() == baseline.relative_path.parent()
            && observations.iter().any(|observation| {
                matches!(observation, SavedObservation::Watcher(_))
                    && observation.matches(note, markdown_digest, None)
            });
        if !returned_to_directory
            && !matches_reversion(
                inspector.catalog,
                note,
                observations,
                markdown_digest,
                title_changed,
            )?
        {
            return Ok(None);
        }
        let revision = SavedRevision {
            title: baseline.expected_local_title().to_owned(),
            markdown_digest: markdown_digest.to_owned(),
            attachments: Vec::new(),
        };
        Ok((returned_to_directory || previous.change.revision != revision).then_some(Self {
            note_id: note.note_id,
            previous_id: previous.id,
            base: base.clone(),
            revision,
        }))
    }

    fn enqueue(
        self,
        outbox: &Outbox<'_>,
        source: &Source,
        mapping: &Mapping,
    ) -> Option<QueuedSelection> {
        let operation = outbox.withdraw_unsent_edit(source, self.previous_id, &self.base).and_then(
            |withdrawn| {
                if let Some(id) = withdrawn {
                    return Ok(id);
                }
                let change = Change {
                    kind: ChangeKind::Edit,
                    notebook_id: self.base.notebook_id.clone(),
                    base: Some(self.base),
                    revision: self.revision,
                };
                outbox
                    .enqueue_observed_for_mapping(source, self.note_id, change, mapping)
                    .map(|queued| queued.id)
            },
        );
        if matches!(operation, Err(outbox::Error::ApprovalRequired)) {
            return None;
        }
        Some(QueuedSelection { note_id: self.note_id, operation })
    }
}

fn matches_reversion(
    catalog: &Catalog,
    note: &CatalogNote,
    observations: &[&SavedObservation],
    digest: &str,
    title_changed: bool,
) -> Result<bool, Error> {
    if observations.iter().any(|observation| {
        matches!(observation, SavedObservation::Editor { .. })
            && observation.matches(note, digest, None)
    }) {
        return Ok(true);
    }
    if !title_changed
        || !observations
            .iter()
            .any(|observation| matches!(observation, SavedObservation::Title { .. }))
    {
        return Ok(false);
    }
    let title_revision = verified_title_revision(catalog, note)?;
    Ok(observations.iter().any(|observation| {
        matches!(observation, SavedObservation::Title { .. })
            && observation.matches(note, digest, title_revision)
    }))
}

fn verified_title_revision(catalog: &Catalog, note: &CatalogNote) -> Result<Option<u64>, Error> {
    let Some(before) = catalog.note_editor_metadata(note.note_id)? else { return Ok(None) };
    let Some(current) = catalog.active_note(note.note_id)? else { return Ok(None) };
    let Some(after) = catalog.note_editor_metadata(note.note_id)? else { return Ok(None) };
    // The catalog reads the note and its title revision separately; reject a change between them.
    Ok((before.title_revision == after.title_revision
        && before.encryption == NoteEncryption::Unencrypted
        && after.encryption == before.encryption
        && current.title == note.title
        && current.relative_path == note.relative_path
        && current.content_hash == note.content_hash)
        .then_some(after.title_revision))
}

/// Records the current local differences before enabling observation of new saves.
pub fn enable_observed_writeback(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    mapping: &Mapping,
) -> Result<WritebackReview, Error> {
    let lease = store.acquire_writer()?;
    enable_observed_writeback_locked(store, catalog, source, mapping, &lease)
}

pub(crate) fn enable_observed_writeback_locked(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    mapping: &Mapping,
    lease: &store::WriterLease,
) -> Result<WritebackReview, Error> {
    store.require_writer_lease(lease)?;
    let enabled = store.writeback_enabled(source, mapping)?;
    let review = preview(store, catalog, source, &mapping.notebook_id)?;
    if enabled {
        return Ok(review);
    }
    let latest = latest_operations(&Outbox::open(store)?, source)?;
    let mut existing = Vec::new();
    for entry in review.entries() {
        if let ReviewState::Changed(change) = &entry.state {
            existing.push((entry.note_id, fingerprint(entry, change, latest.get(&entry.note_id))?));
        }
    }
    store.enable_writeback_with_existing_locked(source, mapping, &existing, lease)?;
    Ok(review)
}

fn fingerprint(
    entry: &ReviewEntry,
    change: &ReviewedChange,
    previous: Option<&Operation>,
) -> Result<String, store::Error> {
    let attachments = change
        .attachments
        .iter()
        .map(|attachment| (&attachment.relative_path, &attachment.digest))
        .collect::<Vec<_>>();
    let previous_save = previous.map(|operation| (operation.id, &operation.change.revision));
    let local_revision =
        (&entry.title, &change.markdown_digest, attachments, &change.remote, previous_save);
    Ok(blake3::hash(&serde_json::to_vec(&local_revision)?).to_hex().to_string())
}
