//! Journal separately indexed local copies of sync revisions.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use notora_core::{
    Catalog, CatalogNote, DocumentKind, NoteEncryption, NoteId, Workspace,
    allocate_title_bound_file_name, normalize_title_file_stem, parse_note_text_summary,
};
use rusqlite::{Connection, OptionalExtension, Row, params, types::Type};
use textora_encryption::{EncryptionError, inspect_encrypted_markdown};

use crate::conflict::{ConflictDocument, ConflictError, ConflictVersion};
use crate::outbox::SavedRevision;
use crate::store::{Error as StoreError, Mapping, Source, Store, read_note_id, sync_directory};

use super::confirmed_write::move_links;
use super::publication::{Local, attachment_path, body_digest, publish_resource};
use super::{Conflict, Resource, local_attachments};

const LOCAL_COPY_SUFFIX: &str = "（本地副本）";
const SIMPLIFIED_COPY_SUFFIX: &str = "（简化副本）";
const OUTBOUND_COPY_PREFIX: &str = "outbound-copy:";
const OUTBOUND_COPY_SUFFIX: &str = "（同步副本）";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictCopy {
    pub note_id: NoteId,
    pub relative_path: PathBuf,
}

pub(crate) struct ReviewedCopyRevision {
    pub saved: SavedRevision,
    pub resources: Vec<Resource>,
}

#[derive(Debug, thiserror::Error)]
pub enum ConflictCopyError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Conflict(#[from] ConflictError),
    #[error(transparent)]
    Catalog(#[from] notora_core::CatalogError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("此版本没有可另存的普通 Markdown 本地正文")]
    NoLocalMarkdown,
    #[error("磁盘上的原笔记或附件已变化，请重新核对后再创建副本")]
    LocalChanged,
    #[error("副本路径已被占用，请检查该目录后重试")]
    DestinationOccupied,
    #[error("此前创建的本地副本已不在活动笔记中")]
    CopyUnavailable,
    #[error("找不到可用的本地副本文件名")]
    NoFileName,
}

/// Copy the confirmed local Markdown into a new sibling. Keep the conflict and both originals
/// available for the separate resolution action.
pub fn preserve_local_conflict_copy(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    expected: &ConflictVersion,
) -> Result<ConflictCopy, ConflictCopyError> {
    preserve_checked_copy(store, catalog, source, expected, None, |_| Ok(()))
}

pub(super) fn preserve_checked_copy<E: From<ConflictCopyError>>(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    expected: &ConflictVersion,
    outbound: Option<&Mapping>,
    verify_remote: impl FnOnce(&Conflict) -> Result<(), E>,
) -> Result<ConflictCopy, E> {
    let _lease = store.acquire_writer().map_err(ConflictCopyError::from)?;
    store.require_active(source).map_err(ConflictCopyError::from)?;
    let mut key = CopyKey::new(source, expected);
    if outbound.is_some() {
        key.snapshot_digest =
            format!("{OUTBOUND_COPY_PREFIX}conflict:{}", expected.snapshot_digest);
    }
    let recorded = store.conflict_copy(&key).map_err(ConflictCopyError::from)?;
    if let Some(record) = &recorded
        && let Some(copy) = resume_copy(store, catalog, &key, record)?
    {
        return Ok(copy);
    }
    let (conflict, document) = current_local_snapshot(store, source, expected)?;
    let digest = conflict.local.as_deref().ok_or(ConflictCopyError::NoLocalMarkdown)?;
    let original = confirm_original(store.workspace(), catalog, &conflict, digest)?;
    if document.relative_path.as_ref() != Some(&original.note.relative_path) {
        return Err(ConflictCopyError::LocalChanged.into());
    }
    verify_remote(&conflict)?;
    let draft = LocalCopyDraft {
        note: &original.note,
        markdown: document.markdown,
        resources: document.resources,
        matches_disk: &|| original.matches_disk(store.workspace()),
    };
    let suffix = if outbound.is_some() { OUTBOUND_COPY_SUFFIX } else { LOCAL_COPY_SUFFIX };
    Ok(publish_checked_copy(store, catalog, &key, recorded, draft, suffix, outbound)?)
}

pub(crate) struct LocalCopyDraft<'a> {
    pub note: &'a CatalogNote,
    pub markdown: String,
    pub resources: Vec<Resource>,
    pub matches_disk: &'a dyn Fn() -> io::Result<bool>,
}

#[derive(Clone, Copy)]
pub(crate) enum ReviewedCopyKind<'a> {
    Local,
    Outbound(&'a Mapping),
}

pub(crate) enum ReviewedCopyPublication {
    Published(ConflictCopy),
    Resumed(ConflictCopy),
}

/// Publish a reviewed copy while the caller holds the store writer lease.
pub(crate) fn preserve_reviewed_copy_locked(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    object_id: &str,
    revision_digest: &str,
    kind: ReviewedCopyKind<'_>,
    draft: LocalCopyDraft<'_>,
) -> Result<ReviewedCopyPublication, ConflictCopyError> {
    let (prefix, suffix, outbound_mapping) = match kind {
        ReviewedCopyKind::Local => ("simplified:", SIMPLIFIED_COPY_SUFFIX, None),
        ReviewedCopyKind::Outbound(mapping) => {
            (OUTBOUND_COPY_PREFIX, OUTBOUND_COPY_SUFFIX, Some(mapping))
        }
    };
    let key = CopyKey {
        source_id: source.id.to_string(),
        object_id: object_id.to_owned(),
        // Conflict snapshot digests are bare hexadecimal strings.
        snapshot_digest: format!("{prefix}{revision_digest}"),
    };
    let recorded = store.conflict_copy(&key)?;
    if let Some(record) = &recorded
        && let Some(copy) = resume_copy(store, catalog, &key, record)?
    {
        return Ok(ReviewedCopyPublication::Resumed(copy));
    }
    publish_checked_copy(store, catalog, &key, recorded, draft, suffix, outbound_mapping)
        .map(ReviewedCopyPublication::Published)
}

fn resume_copy(
    store: &Store,
    catalog: &Catalog,
    key: &CopyKey,
    record: &CopyRecord,
) -> Result<Option<ConflictCopy>, ConflictCopyError> {
    if let Some(note) = catalog.active_note(record.copy.note_id)? {
        if !record.completed {
            store.complete_conflict_copy(key)?;
        }
        return Ok(Some(ConflictCopy { note_id: note.note_id, relative_path: note.relative_path }));
    }
    if record.completed {
        return Err(ConflictCopyError::CopyUnavailable);
    }
    if restore_published_copy(store, catalog, record)? {
        store.complete_conflict_copy(key)?;
        return Ok(Some(record.copy.clone()));
    }
    Ok(None)
}

fn publish_checked_copy(
    store: &Store,
    catalog: &Catalog,
    key: &CopyKey,
    recorded: Option<CopyRecord>,
    draft: LocalCopyDraft<'_>,
    title_suffix: &str,
    outbound_mapping: Option<&Mapping>,
) -> Result<ConflictCopy, ConflictCopyError> {
    let matches_disk = draft.matches_disk;
    let record = match recorded {
        Some(record) => record,
        None => {
            let record = plan_copy(store, catalog, draft, title_suffix)?;
            store.record_conflict_copy(key, &record, outbound_mapping)?;
            record
        }
    };
    let markdown = copy_markdown(store, &record)?;
    publish_copy_resources(store, &record)?;
    publish_copy(store.workspace(), catalog, &record, markdown, Some(matches_disk))?;
    store.complete_conflict_copy(key)?;
    Ok(record.copy)
}

pub(super) fn recover_published_copies(
    store: &Store,
    catalog: &Catalog,
) -> Result<usize, ConflictCopyError> {
    let mut completed = 0;
    for (key, record) in store.pending_conflict_copies()? {
        if catalog.active_note(record.copy.note_id)?.is_none() {
            match restore_published_copy(store, catalog, &record) {
                Ok(false) | Err(ConflictCopyError::DestinationOccupied) => continue,
                Ok(true) => {}
                Err(error) => return Err(error),
            }
        }
        store.complete_conflict_copy(&key)?;
        completed += 1;
    }
    Ok(completed)
}

fn restore_published_copy(
    store: &Store,
    catalog: &Catalog,
    record: &CopyRecord,
) -> Result<bool, ConflictCopyError> {
    let Some(digest) = body_digest(store.workspace(), &record.copy.relative_path)? else {
        return Ok(false);
    };
    if digest != record.markdown_digest
        || catalog
            .active_notes()?
            .iter()
            .any(|note| note.relative_path == record.copy.relative_path)
    {
        return Err(ConflictCopyError::DestinationOccupied);
    }
    let markdown = copy_markdown(store, record)?;
    publish_copy_resources(store, record)?;
    publish_copy(store.workspace(), catalog, record, markdown, None)?;
    Ok(true)
}

fn current_local_snapshot(
    store: &Store,
    source: &Source,
    expected: &ConflictVersion,
) -> Result<(Conflict, ConflictDocument), ConflictCopyError> {
    let current = store
        .conflict_snapshot(source, &expected.object_id)?
        .filter(|snapshot| snapshot.version == *expected)
        .ok_or(ConflictError::StaleConflict)?;
    let document = current.local.ok_or(ConflictCopyError::NoLocalMarkdown)?;
    if !matches!(
        inspect_encrypted_markdown(document.markdown.as_bytes()),
        Err(EncryptionError::NotEncryptedDocument)
    ) {
        return Err(ConflictCopyError::NoLocalMarkdown);
    }
    let conflict = store
        .conflicts(source)?
        .into_iter()
        .find(|conflict| conflict.remote.object_id == expected.object_id)
        .ok_or(ConflictError::StaleConflict)?;
    Ok((conflict, document))
}

fn copy_markdown(store: &Store, record: &CopyRecord) -> Result<String, ConflictCopyError> {
    String::from_utf8(store.object(&record.markdown_digest)?)
        .map_err(|_| ConflictCopyError::NoLocalMarkdown)
}

fn publish_copy_resources(store: &Store, record: &CopyRecord) -> Result<(), ConflictCopyError> {
    for resource in &record.resources {
        publish_copy_resource(store, record.copy.note_id, resource)?;
    }
    Ok(())
}

pub(crate) fn publish_copy_resource(
    store: &Store,
    note_id: NoteId,
    resource: &Resource,
) -> Result<(), ConflictCopyError> {
    publish_resource(store.workspace(), store, resource, note_id).map(|_| ()).map_err(|error| {
        match error {
            super::Error::Io(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::AlreadyExists
                        | io::ErrorKind::InvalidData
                        | io::ErrorKind::InvalidInput
                ) =>
            {
                ConflictCopyError::DestinationOccupied
            }
            super::Error::Store(error) => ConflictCopyError::Store(error),
            super::Error::Io(error) => ConflictCopyError::Io(error),
            other => ConflictCopyError::Io(io::Error::other(other)),
        }
    })
}

struct OriginalRevision {
    note: CatalogNote,
    local: Local,
}

impl OriginalRevision {
    fn matches_disk(&self, workspace: &Workspace) -> io::Result<bool> {
        Ok(body_digest(workspace, &self.note.relative_path)? == self.local.digest
            && local_attachments::verify(workspace, self.local.attachment_guards())?)
    }
}

fn confirm_original(
    workspace: &Workspace,
    catalog: &Catalog,
    conflict: &Conflict,
    digest: &str,
) -> Result<OriginalRevision, ConflictCopyError> {
    let original =
        catalog.active_note(conflict.remote.note_id)?.ok_or(ConflictCopyError::LocalChanged)?;
    let unencrypted = catalog
        .note_editor_metadata(original.note_id)?
        .is_some_and(|metadata| metadata.encryption == NoteEncryption::Unencrypted);
    if original.kind != DocumentKind::Markdown || !unencrypted {
        return Err(ConflictCopyError::NoLocalMarkdown);
    }
    let base = conflict.base.as_ref().unwrap_or(&conflict.remote);
    let local = Local::read(workspace, catalog, Some(base)).map_err(|error| match error {
        super::Error::Catalog(error) => ConflictCopyError::Catalog(error),
        super::Error::Io(error) if error.kind() == io::ErrorKind::Interrupted => {
            ConflictCopyError::LocalChanged
        }
        super::Error::Io(error) => ConflictCopyError::Io(error),
        other => ConflictCopyError::Io(io::Error::other(other)),
    })?;
    if local.path.as_ref() != Some(&conflict.remote.relative_path)
        || local.title != conflict.local_title
        || local.digest.as_deref() != Some(digest)
        || !local.matches_attachment_snapshot(conflict.local_attachments.as_ref())
    {
        return Err(ConflictCopyError::LocalChanged);
    }
    Ok(OriginalRevision { note: original, local })
}

struct CopyRecord {
    copy: ConflictCopy,
    title: String,
    completed: bool,
    markdown_digest: String,
    resources: Vec<Resource>,
}

struct CopyKey {
    source_id: String,
    object_id: String,
    snapshot_digest: String,
}

impl CopyKey {
    fn new(source: &Source, version: &ConflictVersion) -> Self {
        Self {
            source_id: source.id.to_string(),
            object_id: version.object_id.clone(),
            snapshot_digest: version.snapshot_digest.clone(),
        }
    }
}

fn plan_copy(
    store: &Store,
    catalog: &Catalog,
    draft: LocalCopyDraft<'_>,
    title_suffix: &str,
) -> Result<CopyRecord, ConflictCopyError> {
    let directory = draft.note.relative_path.parent().ok_or(StoreError::InvalidDirectory)?;
    let title = format!("{}{title_suffix}", draft.note.title);
    let occupied =
        catalog.active_notes()?.into_iter().map(|note| note.relative_path).collect::<Vec<_>>();
    let name = allocate_title_bound_file_name(
        &store.workspace().root().join(directory),
        directory,
        &normalize_title_file_stem(&title),
        DocumentKind::Markdown,
        None,
        &occupied,
    )?
    .ok_or(ConflictCopyError::NoFileName)?;
    let copy =
        ConflictCopy { note_id: NoteId::generate(), relative_path: directory.join(name.file_name) };
    let (markdown, resources) = prepare_copy_resources(draft, &copy)?;
    let markdown_digest = store.put_object(markdown.as_bytes())?;
    Ok(CopyRecord { copy, title, completed: false, markdown_digest, resources })
}

fn prepare_copy_resources(
    draft: LocalCopyDraft<'_>,
    copy: &ConflictCopy,
) -> Result<(String, Vec<Resource>), ConflictCopyError> {
    if draft.resources.is_empty() {
        return Ok((draft.markdown, Vec::new()));
    }
    let mut targets = HashMap::new();
    let mut resources = draft.resources;
    for resource in &mut resources {
        let destination = attachment_path(copy.note_id, &resource.digest, &resource.name);
        let original = std::mem::replace(&mut resource.relative_path, destination.clone());
        if targets.insert(original, destination).is_some() {
            return Err(StoreError::InvalidObject.into());
        }
    }
    let markdown = move_links::retarget(
        &draft.markdown,
        &draft.note.relative_path,
        &copy.relative_path,
        &targets,
    )?;
    Ok((markdown, resources))
}

fn publish_copy(
    workspace: &Workspace,
    catalog: &Catalog,
    record: &CopyRecord,
    markdown: String,
    matches_disk: Option<&dyn Fn() -> io::Result<bool>>,
) -> Result<(), ConflictCopyError> {
    let target =
        workspace.resolve_relative_path(&record.copy.relative_path).map_err(io::Error::other)?;
    if target != workspace.root().join(&record.copy.relative_path) {
        return Err(ConflictCopyError::DestinationOccupied);
    }
    let directory = target.parent().ok_or(StoreError::InvalidDirectory)?;
    let new_file = matches_disk
        .map(|matches_disk| prepare_file(directory, &markdown).map(|file| (matches_disk, file)))
        .transpose()?;
    let modified_at = new_file
        .as_ref()
        .map_or_else(|| fs::metadata(&target), |(_, pending)| pending.as_file().metadata())?
        .modified()
        .unwrap_or_else(|_| SystemTime::now());
    let hash = blake3::hash(markdown.as_bytes());
    let digest = hash.to_hex();
    let note = CatalogNote {
        note_id: record.copy.note_id,
        relative_path: record.copy.relative_path.clone(),
        kind: DocumentKind::Markdown,
        title: record.title.clone(),
        excerpt: parse_note_text_summary(DocumentKind::Markdown, &record.title, &markdown).excerpt,
        modified_at,
        file_size: markdown.len() as u64,
        content_hash: hash.as_bytes().to_vec(),
        starred: false,
    };
    let publish = catalog.publish_markdown_projection(&note, markdown, None, || {
        match new_file {
            Some((matches_disk, pending)) => {
                if !matches_disk()? {
                    return Err(io::Error::from(io::ErrorKind::Interrupted));
                }
                pending.persist_noclobber(&target).map_err(|error| error.error)?;
            }
            // The prior attempt can have placed the file before its catalog commit.
            None if body_digest(workspace, &note.relative_path)?.as_deref()
                == Some(digest.as_str()) => {}
            None => return Err(io::Error::from(io::ErrorKind::AlreadyExists)),
        }
        sync_directory(directory)
    });
    match publish {
        Err(error) if error.kind() == io::ErrorKind::Interrupted => {
            Err(ConflictCopyError::LocalChanged)
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            Err(ConflictCopyError::DestinationOccupied)
        }
        result => Ok(result?),
    }
}

fn prepare_file(directory: &Path, markdown: &str) -> io::Result<tempfile::NamedTempFile> {
    let mut pending = tempfile::NamedTempFile::new_in(directory)?;
    pending.write_all(markdown.as_bytes())?;
    pending.as_file().sync_all()?;
    Ok(pending)
}

impl Store {
    /// Exclude local copies and unpublished outbound copies from discovery and automatic capture.
    pub fn local_conflict_copy_note_ids(&self) -> Result<HashSet<NoteId>, StoreError> {
        let mut statement = self.connection().prepare(
            "SELECT copy.note_id FROM local_conflict_copies AS copy
             WHERE instr(copy.snapshot_digest, ?1) <> 1
                OR NOT EXISTS (SELECT 1 FROM bindings WHERE note_id = copy.note_id)",
        )?;
        let rows = statement.query_map([OUTBOUND_COPY_PREFIX], |row| read_note_id(row, 0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub(crate) fn copy_blocks_create(
        &self,
        source: &Source,
        note_id: NoteId,
    ) -> Result<bool, StoreError> {
        Ok(self.connection().query_row(
            "SELECT EXISTS (SELECT 1 FROM local_conflict_copies WHERE note_id = ?1
                AND (source_id <> ?2 OR instr(snapshot_digest, ?3) <> 1 OR completed = 0))",
            params![note_id.to_string(), source.id.to_string(), OUTBOUND_COPY_PREFIX],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn published_outbound_copy_ids(
        &self,
        source: &Source,
        mapping: &Mapping,
    ) -> Result<HashSet<NoteId>, StoreError> {
        let mut statement = self.connection().prepare(
            "SELECT copy.note_id FROM local_conflict_copies AS copy
             WHERE source_id = ?1 AND outbound_mapping = ?2 AND completed = 1
                AND instr(snapshot_digest, ?3) = 1
                AND NOT EXISTS (SELECT 1 FROM bindings WHERE note_id = copy.note_id)",
        )?;
        let rows = statement.query_map(
            params![source.id.to_string(), serde_json::to_string(mapping)?, OUTBOUND_COPY_PREFIX],
            |row| read_note_id(row, 0),
        )?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub(crate) fn reviewed_copy_revision(
        &self,
        catalog: &Catalog,
        source: &Source,
        copy: &ConflictCopy,
    ) -> Result<ReviewedCopyRevision, ConflictCopyError> {
        let record = self
            .connection()
            .query_row(
                "SELECT note_id, relative_path, title, completed, markdown_digest, resources
             FROM local_conflict_copies WHERE note_id = ?1 AND source_id = ?2
                AND instr(snapshot_digest, ?3) = 1 AND completed = 1",
                params![copy.note_id.to_string(), source.id.to_string(), OUTBOUND_COPY_PREFIX],
                |row| read_copy_record(row, 0),
            )
            .optional()
            .map_err(StoreError::from)?
            .ok_or(ConflictCopyError::CopyUnavailable)?;
        if record.copy != *copy
            || catalog.active_note(copy.note_id)?.is_none_or(|note| note.title != record.title)
            || body_digest(self.workspace(), &copy.relative_path)?.as_deref()
                != Some(&record.markdown_digest)
        {
            return Err(ConflictCopyError::LocalChanged);
        }
        let markdown = copy_markdown(self, &record)?;
        let attachments = crate::outbound_projection::copy_attachment_intents(
            &copy.relative_path,
            &markdown,
            &record.resources,
        )?;
        Ok(ReviewedCopyRevision {
            saved: SavedRevision {
                title: record.title,
                markdown_digest: record.markdown_digest,
                attachments,
            },
            resources: record.resources,
        })
    }

    fn conflict_copy(&self, key: &CopyKey) -> Result<Option<CopyRecord>, StoreError> {
        Ok(self
            .connection()
            .query_row(
                "SELECT note_id, relative_path, title, completed, markdown_digest, resources FROM local_conflict_copies
             WHERE source_id = ?1 AND object_id = ?2 AND snapshot_digest = ?3",
                params![key.source_id, key.object_id, key.snapshot_digest],
                |row| read_copy_record(row, 0),
            )
            .optional()?)
    }

    fn pending_conflict_copies(&self) -> Result<Vec<(CopyKey, CopyRecord)>, StoreError> {
        let mut statement = self.connection().prepare(
            "SELECT source_id, object_id, snapshot_digest, note_id, relative_path,
                    title, completed, markdown_digest, resources
             FROM local_conflict_copies WHERE completed = 0",
        )?;
        let rows = statement.query_map([], |row| {
            let key = CopyKey {
                source_id: row.get(0)?,
                object_id: row.get(1)?,
                snapshot_digest: row.get(2)?,
            };
            Ok((key, read_copy_record(row, 3)?))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    fn record_conflict_copy(
        &self,
        key: &CopyKey,
        record: &CopyRecord,
        outbound_mapping: Option<&Mapping>,
    ) -> Result<(), StoreError> {
        let path = record.copy.relative_path.to_str().ok_or(StoreError::InvalidDirectory)?;
        self.connection().execute(
            "INSERT INTO local_conflict_copies
             (source_id, object_id, snapshot_digest, note_id, relative_path, title, completed, markdown_digest, resources, outbound_mapping)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, ?8, ?9)",
            params![
                key.source_id,
                key.object_id,
                key.snapshot_digest,
                record.copy.note_id.to_string(),
                path,
                record.title,
                record.markdown_digest,
                serde_json::to_string(&record.resources)?,
                outbound_mapping.map(serde_json::to_string).transpose()?,
            ],
        )?;
        Ok(())
    }

    fn complete_conflict_copy(&self, key: &CopyKey) -> Result<(), StoreError> {
        self.connection().execute(
            "UPDATE local_conflict_copies SET completed = 1
             WHERE source_id = ?1 AND object_id = ?2 AND snapshot_digest = ?3",
            params![key.source_id, key.object_id, key.snapshot_digest],
        )?;
        Ok(())
    }
}

fn read_copy_record(row: &Row<'_>, start: usize) -> rusqlite::Result<CopyRecord> {
    let resources = row.get::<_, String>(start + 5)?;
    Ok(CopyRecord {
        copy: ConflictCopy {
            note_id: read_note_id(row, start)?,
            relative_path: PathBuf::from(row.get::<_, String>(start + 1)?),
        },
        title: row.get(start + 2)?,
        completed: row.get(start + 3)?,
        markdown_digest: row.get(start + 4)?,
        resources: serde_json::from_str(&resources).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(start + 5, Type::Text, Box::new(error))
        })?,
    })
}

pub(crate) fn initialize_schema(connection: &Connection) -> Result<(), StoreError> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS local_conflict_copies (
            source_id TEXT NOT NULL, object_id TEXT NOT NULL, snapshot_digest TEXT NOT NULL,
            note_id TEXT NOT NULL UNIQUE, relative_path TEXT NOT NULL, title TEXT NOT NULL,
            completed INTEGER NOT NULL, markdown_digest TEXT NOT NULL,
            resources TEXT NOT NULL DEFAULT '[]', outbound_mapping TEXT,
            PRIMARY KEY(source_id, object_id, snapshot_digest)
        );",
    )?;
    let columns = {
        let mut statement = connection.prepare("PRAGMA table_info(local_conflict_copies)")?;
        let columns = statement.query_map([], |row| row.get::<_, String>(1))?;
        columns.collect::<Result<HashSet<_>, _>>()?
    };
    if !columns.contains("resources") {
        connection.execute(
            "ALTER TABLE local_conflict_copies ADD COLUMN resources TEXT NOT NULL DEFAULT '[]'",
            [],
        )?;
    }
    if !columns.contains("outbound_mapping") {
        connection
            .execute("ALTER TABLE local_conflict_copies ADD COLUMN outbound_mapping TEXT", [])?;
    }
    Ok(())
}
