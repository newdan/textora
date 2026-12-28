use std::collections::{BTreeMap, BTreeSet};

use notora_core::NoteId;
use rusqlite::{Connection, Transaction};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::engine::Baseline;

use super::{ChangeKind, Error, Journal, Operation, Outbox, Phase, Source, Store};

/// Pins the entire queued save, since a later save can reuse the same operation ID.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct QueuedSaveProof {
    operation_id: Uuid,
    record_digest: String,
}

impl QueuedSaveProof {
    fn capture(operation: Operation) -> Result<Self, Error> {
        Ok(Self { operation_id: operation.id, record_digest: digest(&operation)? })
    }

    fn matches(&self, operation: &Operation) -> Result<bool, Error> {
        Ok(self.operation_id == operation.id && self.record_digest == digest(operation)?)
    }
}

pub(crate) fn prove_matching_save(
    store: &Store,
    source: &Source,
    base: &Baseline,
    target: &Baseline,
) -> Result<Option<QueuedSaveProof>, Error> {
    if !Outbox::is_initialized(store)? {
        return Ok(None);
    }
    let epoch = store.writeback_state(source)?.map(|state| state.approval_epoch);
    let Some(operation) =
        eligible_head(store.connection(), &source.id.to_string(), base.note_id, epoch)?
    else {
        return Ok(None);
    };
    let revision = &operation.change.revision;
    let origin_matches = operation.change.base.as_ref().is_some_and(|origin| {
        origin.notebook_id == base.notebook_id
            && origin.object_id == base.object_id
            && origin.version == base.version
    });
    if !origin_matches
        || operation.change.notebook_id != target.notebook_id
        || revision.title != target.expected_local_title()
        || revision.markdown_digest != target.expected_local_markdown()
        || !attachments_match(&operation, base, target)
    {
        return Ok(None);
    }
    Ok(Some(QueuedSaveProof::capture(operation)?))
}

pub(crate) fn settle_matching_save(
    transaction: &Transaction<'_>,
    source: &Source,
    note_id: NoteId,
    proof: &QueuedSaveProof,
    epoch: Option<Uuid>,
) -> Result<(), Error> {
    let source_id = source.id.to_string();
    if let Some(operation) = eligible_head(transaction, &source_id, note_id, epoch)?
        && proof.matches(&operation)?
    {
        Journal::withdraw_in(transaction, &source_id, &operation)?;
    }
    Ok(())
}

pub(crate) fn prove_conflict_adoption(
    store: &Store,
    source: &Source,
    base: &Baseline,
) -> Result<Vec<QueuedSaveProof>, Error> {
    if !Outbox::is_initialized(store)? {
        return Ok(Vec::new());
    }
    Journal::pending_for_note_in(store.connection(), &source.id.to_string(), base.note_id)?
        .into_iter()
        .filter(|operation| {
            discardable_edit(operation)
                && operation.change.base.as_ref().is_some_and(|origin| {
                    origin.object_id == base.object_id && origin.notebook_id == base.notebook_id
                })
        })
        .map(QueuedSaveProof::capture)
        .collect()
}

pub(crate) fn settle_conflict_adoption(
    transaction: &Transaction<'_>,
    source: &Source,
    note_id: NoteId,
    proofs: &[QueuedSaveProof],
) -> Result<(), Error> {
    let source_id = source.id.to_string();
    for operation in Journal::pending_for_note_in(transaction, &source_id, note_id)? {
        if discardable_edit(&operation)
            && let Some(proof) = proofs.iter().find(|proof| proof.operation_id == operation.id)
            && proof.matches(&operation)?
        {
            Journal::withdraw_in(transaction, &source_id, &operation)?;
        }
    }
    Ok(())
}

fn discardable_edit(operation: &Operation) -> bool {
    matches!(operation.change.kind, ChangeKind::Edit | ChangeKind::Rename)
        && matches!(operation.phase, Phase::Queued | Phase::Preparing | Phase::BaseChanged)
        && operation.uploaded_attachments.is_empty()
}

/// A metadata-only revision may move an unsent edit forward without renewing approval.
pub(crate) fn advance_unchanged_content(
    transaction: &Transaction<'_>,
    source: &Source,
    base: &Baseline,
    latest: &Baseline,
) -> Result<(), Error> {
    let source_id = source.id.to_string();
    for mut operation in Journal::pending_for_note_in(transaction, &source_id, base.note_id)? {
        if !discardable_edit(&operation) || operation.change.notebook_id != base.notebook_id {
            continue;
        }
        let Some(origin) = &mut operation.change.base else { continue };
        if origin.object_id != base.object_id
            || origin.notebook_id != base.notebook_id
            || origin.version != base.version
        {
            continue;
        }
        origin.version.clone_from(&latest.version);
        operation.phase = Phase::Queued;
        Journal::update_in(transaction, &source_id, &operation)?;
    }
    Ok(())
}

fn eligible_head(
    connection: &Connection,
    source_id: &str,
    note_id: NoteId,
    epoch: Option<Uuid>,
) -> Result<Option<Operation>, Error> {
    let (latest, previous) = Journal::latest_for_note(connection, source_id, note_id)?;
    if previous.is_some_and(|operation| !matches!(operation.phase, Phase::Confirmed { .. })) {
        return Ok(None);
    }
    Ok(latest.filter(|operation| {
        discardable_edit(operation)
            && epoch.is_none_or(|epoch| operation.reviewed_epoch == Some(epoch))
    }))
}

fn attachments_match(operation: &Operation, base: &Baseline, target: &Baseline) -> bool {
    let prior: BTreeMap<_, _> =
        base.local_attachment_aliases.iter().map(|alias| (&alias.local_path, alias)).collect();
    let new: Vec<_> = target
        .local_attachment_aliases
        .iter()
        .filter(|alias| prior.get(&alias.local_path).copied() != Some(*alias))
        .collect();
    let requested = &operation.change.revision.attachments;
    let paths: BTreeSet<_> = requested.iter().filter_map(|file| file.local_path.as_ref()).collect();
    new.len() == requested.len()
        && paths.len() == requested.len()
        && requested.iter().all(|file| {
            new.iter().any(|alias| {
                file.local_path.as_ref() == Some(&alias.local_path)
                    && file.digest == alias.digest
                    && alias.local_path.file_name().and_then(|name| name.to_str())
                        == Some(file.name.as_str())
                    && file.markdown_targets.is_empty() == alias.remote_reference.is_empty()
            })
        })
}

fn digest(operation: &Operation) -> Result<String, Error> {
    Ok(blake3::hash(&serde_json::to_vec(operation)?).to_hex().to_string())
}
