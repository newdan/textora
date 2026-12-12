use notora_core::{Catalog, DocumentKind};
use rusqlite::{Connection, OptionalExtension, params};

use crate::store::{Error as StoreError, Source, Store};
use crate::writeback_lifecycle::DetachIntent;
use crate::writeback_review::files::read_markdown;

use super::super::confirmed_write::move_links::{
    AttachmentPaths, has_current_link_target, relocate_later_save,
};
use super::super::publication::{publication_started, publish_local_links};
use super::super::records::{Baseline, Intent, MergedContent};
use super::super::{Error, ItemState, PullControl};
use super::DetachError;

pub(super) fn prepare(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    baseline: &Baseline,
    expected: &DetachIntent,
) -> Result<Option<Intent>, DetachError> {
    if let Some(intent) = pending(store.connection(), source, &baseline.object_id)?
        && publication_started(store.workspace(), catalog, &intent)?
    {
        if intent.target.note_id != expected.note_id
            || intent.target.relative_path != expected.local_path
        {
            return Err(DetachError::StaleConfirmation);
        }
        return Ok(Some(intent));
    }
    let Some(intent) = new_repair(store, catalog, source, baseline, expected)? else {
        return Ok(None);
    };
    let record = serde_json::to_string(&intent).map_err(StoreError::from)?;
    store
        .connection()
        .execute(
            "INSERT INTO detach_link_repairs VALUES (?1, ?2, ?3)
         ON CONFLICT(source_id, object_id) DO UPDATE SET record = excluded.record",
            params![source.id.to_string(), baseline.object_id, record],
        )
        .map_err(StoreError::from)?;
    Ok(Some(intent))
}

fn new_repair(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    baseline: &Baseline,
    expected: &DetachIntent,
) -> Result<Option<Intent>, DetachError> {
    if baseline.relative_path.parent() == expected.local_path.parent() {
        return Ok(None);
    }
    let archived = store.restored_merge_resources(source, baseline)?;
    let paths = AttachmentPaths::for_binding(baseline, &archived);
    if paths.is_empty() {
        return Ok(None);
    }
    let note = catalog
        .active_note(expected.note_id)
        .map_err(Error::from)?
        .filter(|note| {
            note.relative_path == expected.local_path && note.kind == DocumentKind::Markdown
        })
        .ok_or(DetachError::StaleConfirmation)?;
    let Ok(saved) = read_markdown(store.workspace(), &note.relative_path) else {
        return Ok(None);
    };
    let original = String::from_utf8(store.object(baseline.expected_local_markdown())?)
        .map_err(|_| StoreError::InvalidObject)?;
    let Some(markdown) = relocate_later_save(
        &original,
        &saved,
        &baseline.relative_path,
        &note.relative_path,
        &paths,
        |path| has_current_link_target(store.workspace(), path),
    )?
    else {
        return Ok(None);
    };
    let mut target = baseline.clone();
    target.relative_path = note.relative_path;
    Ok(Some(Intent {
        expected_body: Some(store.put_object(saved.as_bytes())?),
        expected_title: Some(note.title.clone()),
        expected_local_attachments: Vec::new(),
        target,
        merged: Some(MergedContent {
            markdown_digest: store.put_object(markdown.as_bytes())?,
            title: note.title,
            archived_resources: Vec::new(),
        }),
        matched_queued_save: None,
        discarded_queued_saves: Vec::new(),
    }))
}

pub(super) fn finish(
    store: &Store,
    connection: &Connection,
    catalog: &Catalog,
    source: &Source,
    object_id: &str,
    repair: Option<&Intent>,
    control: &PullControl,
) -> Result<(), DetachError> {
    if let Some(intent) = repair
        && publish_local_links(store, catalog, control, intent)? != ItemState::Applied
    {
        return Err(DetachError::EditorProtected);
    }
    discard(connection, &source.id.to_string(), object_id)?;
    Ok(())
}

pub(in crate::engine) fn recover(store: &Store, catalog: &Catalog) -> Result<usize, Error> {
    let control = PullControl::default();
    let mut completed = 0;
    for (source_id, object_id, intent) in pending_repairs(store)? {
        // The file exchange can survive a rolled-back detachment transaction.
        // Recover the local document without applying the rolled-back detachment.
        if publication_started(store.workspace(), catalog, &intent)? {
            if catalog
                .active_note(intent.target.note_id)?
                .is_none_or(|note| note.relative_path != intent.target.relative_path)
            {
                continue;
            }
            match publish_local_links(store, catalog, &control, &intent) {
                Ok(ItemState::Applied) => completed += 1,
                Ok(_) | Err(Error::ConcurrentReplacement { .. }) => continue,
                Err(error) => return Err(error),
            }
        }
        discard(store.connection(), &source_id, &object_id)?;
    }
    Ok(completed)
}

fn pending_repairs(store: &Store) -> Result<Vec<(String, String, Intent)>, StoreError> {
    let mut statement = store
        .connection()
        .prepare("SELECT source_id, object_id, record FROM detach_link_repairs")?;
    let rows =
        statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get::<_, String>(2)?)))?;
    rows.map(|row| {
        let (source, object, record) = row?;
        Ok((source, object, serde_json::from_str(&record)?))
    })
    .collect()
}

fn pending(
    connection: &Connection,
    source: &Source,
    object_id: &str,
) -> Result<Option<Intent>, StoreError> {
    let record: Option<String> = connection
        .query_row(
            "SELECT record FROM detach_link_repairs WHERE source_id = ?1 AND object_id = ?2",
            params![source.id.to_string(), object_id],
            |row| row.get(0),
        )
        .optional()?;
    record.map(|record| serde_json::from_str(&record).map_err(StoreError::from)).transpose()
}

fn discard(connection: &Connection, source_id: &str, object_id: &str) -> Result<(), StoreError> {
    connection.execute(
        "DELETE FROM detach_link_repairs WHERE source_id = ?1 AND object_id = ?2",
        params![source_id, object_id],
    )?;
    Ok(())
}
