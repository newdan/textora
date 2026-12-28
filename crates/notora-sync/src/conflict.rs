//! 读取不可变的三方快照，并按快照版本保存人工合并稿。

mod materialize;

pub use materialize::{CONFLICT_DIRECTORY, ConflictSide, conflict_image_resource_directory};

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use notora_core::scan::NOTE_STATION_RESOURCES_DIRECTORY;
use notora_core::{Catalog, CatalogError, NoteId, extract_markdown_path_references};
use rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;

use crate::engine::{Baseline, Conflict, ConflictRemoteState, Resource};
use crate::store::{Error as StoreError, Source, Store, valid_digest};

#[derive(Debug, thiserror::Error)]
pub enum ConflictError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("冲突快照包含无法读取的文本")]
    InvalidTextObject,
    #[error("当前冲突版本已更新，请先查看最新快照")]
    StaleConflict,
    #[error("合并稿已被其他编辑更新，请先读取最新草稿")]
    StaleDraft,
    #[error("找不到指定版本的冲突正文")]
    MissingDocument,
    #[error(transparent)]
    LocalTargetBlocked(#[from] ConflictResolutionBlock),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ConflictResolutionBlock {
    #[error("请先从本机回收站恢复笔记，再重新核对冲突。")]
    Recycled,
    #[error("原位置已有另一篇笔记。请先移开占用该路径的笔记，再重新核对冲突。")]
    PathOccupied,
}

/// 按连接绑定的版本标识。快照摘要也覆盖本地正文、标题和附件等同步字段。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictVersion {
    pub object_id: String,
    pub remote_version: String,
    pub snapshot_digest: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictDocument {
    pub title: Option<String>,
    pub markdown: String,
    pub original_html: Option<String>,
    pub relative_path: Option<PathBuf>,
    pub resources: Vec<Resource>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictSnapshot {
    pub version: ConflictVersion,
    pub note_id: NoteId,
    pub base: Option<ConflictDocument>,
    pub local: Option<ConflictDocument>,
    pub remote: ConflictDocument,
    pub remote_state: ConflictRemoteState,
}

impl ConflictSnapshot {
    pub fn local_resolution_block(
        &self,
        catalog: &Catalog,
    ) -> Result<Option<ConflictResolutionBlock>, CatalogError> {
        local_resolution_block(catalog, self.note_id, self.remote.relative_path.as_deref())
    }
}

pub(crate) fn local_resolution_block(
    catalog: &Catalog,
    note_id: NoteId,
    target_path: Option<&Path>,
) -> Result<Option<ConflictResolutionBlock>, CatalogError> {
    if catalog.trash_entry(note_id)?.is_some() {
        return Ok(Some(ConflictResolutionBlock::Recycled));
    }
    if let Some(path) = target_path
        && catalog.active_path_belongs_to_another_note(path, note_id)?
    {
        return Ok(Some(ConflictResolutionBlock::PathOccupied));
    }
    Ok(None)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeDraft {
    pub version: ConflictVersion,
    pub revision: Uuid,
    pub markdown: String,
}

struct DraftRecord {
    revision: Uuid,
    markdown_object: String,
}

impl Store {
    pub(crate) fn conflict(
        &self,
        source: &Source,
        object_id: &str,
    ) -> Result<Option<Conflict>, StoreError> {
        current_conflict(self.connection(), source, object_id)
    }

    pub(crate) fn reviewed_conflict(
        &self,
        source: &Source,
        expected: &ConflictVersion,
    ) -> Result<(Conflict, ConflictSnapshot), ConflictError> {
        self.require_active(source)?;
        let conflict =
            self.conflict(source, &expected.object_id)?.ok_or(ConflictError::StaleConflict)?;
        let snapshot =
            self.read_conflict_documents(conflict_version(&conflict)?, conflict.clone())?;
        if snapshot.version != *expected {
            return Err(ConflictError::StaleConflict);
        }
        Ok((conflict, snapshot))
    }

    pub fn conflict_snapshot(
        &self,
        source: &Source,
        object_id: &str,
    ) -> Result<Option<ConflictSnapshot>, ConflictError> {
        self.require_active(source)?;
        self.conflict(source, object_id)?
            .map(|conflict| self.read_conflict_documents(conflict_version(&conflict)?, conflict))
            .transpose()
    }

    pub fn conflict_history_ids(&self, source: &Source) -> Result<Vec<String>, ConflictError> {
        self.require_active(source)?;
        let mut statement = self.connection().prepare(
            "SELECT DISTINCT object_id FROM conflict_snapshots WHERE source_id = ?1 ORDER BY object_id",
        ).map_err(StoreError::from)?;
        let rows = statement
            .query_map([source.id.to_string()], |row| row.get(0))
            .map_err(StoreError::from)?;
        Ok(rows.collect::<Result<_, _>>().map_err(StoreError::from)?)
    }

    pub fn conflict_history(
        &self,
        source: &Source,
        object_id: &str,
    ) -> Result<Vec<ConflictVersion>, ConflictError> {
        self.require_active(source)?;
        let mut statement = self
            .connection()
            .prepare(
                "SELECT remote_version, snapshot_digest FROM conflict_snapshots
             WHERE source_id = ?1 AND object_id = ?2 ORDER BY rowid DESC",
            )
            .map_err(StoreError::from)?;
        let rows = statement
            .query_map(params![source.id.to_string(), object_id], |row| {
                Ok(ConflictVersion {
                    object_id: object_id.to_owned(),
                    remote_version: row.get(0)?,
                    snapshot_digest: row.get(1)?,
                })
            })
            .map_err(StoreError::from)?;
        let mut versions = rows.collect::<Result<Vec<_>, _>>().map_err(StoreError::from)?;
        if let Some(conflict) = self.conflict(source, object_id)? {
            let current = conflict_version(&conflict)?;
            // A conflict can become current again after a later snapshot was recorded.
            versions.retain(|version| version != &current);
            versions.insert(0, current);
        }
        Ok(versions)
    }

    pub fn conflict_snapshot_at(
        &self,
        source: &Source,
        version: &ConflictVersion,
    ) -> Result<Option<ConflictSnapshot>, ConflictError> {
        self.require_active(source)?;
        if let Some(conflict) = archived_conflict(self.connection(), source, version)? {
            return self.read_conflict_documents(version.clone(), conflict).map(Some);
        }
        let Some(conflict) = self.conflict(source, &version.object_id)? else {
            return Ok(None);
        };
        if conflict_version(&conflict)? != *version {
            return Ok(None);
        }
        self.read_conflict_documents(version.clone(), conflict).map(Some)
    }

    pub fn merge_draft(
        &self,
        source: &Source,
        version: &ConflictVersion,
    ) -> Result<Option<MergeDraft>, ConflictError> {
        self.require_active(source)?;
        let Some(draft) = draft_record(self.connection(), source, version)? else {
            return Ok(None);
        };
        Ok(Some(MergeDraft {
            version: version.clone(),
            revision: draft.revision,
            markdown: read_text_object(self, &draft.markdown_object)?,
        }))
    }

    /// `expected_draft` is None when the caller has observed that no draft exists.
    /// Historical drafts can be read and copied to the latest conflict using its own token.
    pub fn save_merge_draft(
        &self,
        source: &Source,
        expected: &ConflictVersion,
        expected_draft: Option<Uuid>,
        markdown: &str,
    ) -> Result<MergeDraft, ConflictError> {
        let _lease = self.acquire_writer()?;
        self.require_active(source)?;
        let transaction = self.connection().unchecked_transaction().map_err(StoreError::from)?;
        let conflict = current_conflict(&transaction, source, &expected.object_id)?
            .ok_or(ConflictError::StaleConflict)?;
        if conflict_version(&conflict)? != *expected {
            return Err(ConflictError::StaleConflict);
        }
        let previous = draft_record(&transaction, source, expected)?;
        if previous.as_ref().map(|draft| draft.revision) != expected_draft {
            return Err(ConflictError::StaleDraft);
        }
        archive_snapshot(&transaction, source, &conflict)?;
        let markdown_object = self.put_object(markdown.as_bytes())?;
        let revision = previous
            .filter(|draft| draft.markdown_object == markdown_object)
            .map_or_else(Uuid::new_v4, |draft| draft.revision);
        transaction.execute(
            "INSERT INTO conflict_drafts (source_id, object_id, snapshot_digest, revision, markdown_object)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(source_id, object_id, snapshot_digest) DO UPDATE SET
                revision = excluded.revision, markdown_object = excluded.markdown_object",
            params![source.id.to_string(), expected.object_id, expected.snapshot_digest, revision.to_string(), markdown_object],
        ).map_err(StoreError::from)?;
        transaction.commit().map_err(StoreError::from)?;
        Ok(MergeDraft { version: expected.clone(), revision, markdown: markdown.to_owned() })
    }

    fn read_conflict_documents(
        &self,
        version: ConflictVersion,
        conflict: Conflict,
    ) -> Result<ConflictSnapshot, ConflictError> {
        let Conflict {
            base,
            local,
            local_title,
            local_attachments,
            retained_merge_attachments,
            remote,
            remote_state,
        } = conflict;
        let local = local
            .map(|digest| {
                let path =
                    local_attachments.as_ref().or(retained_merge_attachments.as_ref()).map_or_else(
                        || remote.relative_path.clone(),
                        |snapshot| snapshot.note_path.clone(),
                    );
                let archived = local_attachments
                    .into_iter()
                    .chain(retained_merge_attachments)
                    .flat_map(|snapshot| snapshot.resources)
                    .collect();
                let markdown = read_text_object(self, &digest)?;
                let resources =
                    local_document_resources(&path, &markdown, archived, base.as_ref(), &remote);
                Ok::<_, ConflictError>(ConflictDocument {
                    title: local_title,
                    markdown,
                    original_html: None,
                    relative_path: Some(path),
                    resources,
                })
            })
            .transpose()?;
        let base = base.map(|baseline| document_from_baseline(self, baseline)).transpose()?;
        let note_id = remote.note_id;
        let remote = document_from_baseline(self, remote)?;
        Ok(ConflictSnapshot { version, note_id, base, local, remote, remote_state })
    }
}

pub(crate) fn retain_referenced_resources(
    note_path: &Path,
    markdown: &str,
    resources: &mut Vec<Resource>,
) {
    if resources.is_empty() {
        return;
    }
    let referenced = referenced_paths(note_path, markdown);
    resources.retain(|resource| referenced.contains(&resource.relative_path));
}

fn referenced_paths(note_path: &Path, markdown: &str) -> HashSet<PathBuf> {
    extract_markdown_path_references(note_path, markdown)
        .into_iter()
        .map(|reference| reference.target_relative_path)
        .collect()
}

pub(crate) fn local_document_resources(
    note_path: &Path,
    markdown: &str,
    mut captured: Vec<Resource>,
    base: Option<&Baseline>,
    remote: &Baseline,
) -> Vec<Resource> {
    let referenced = referenced_paths(note_path, markdown);
    let mut paths: HashSet<_> =
        captured.iter().map(|resource| resource.relative_path.clone()).collect();
    captured.extend(
        base.into_iter()
            .chain(std::iter::once(remote))
            .flat_map(immutable_baseline_resources)
            .filter(|resource| {
                referenced.contains(&resource.relative_path)
                    && paths.insert(resource.relative_path.clone())
            })
            .cloned(),
    );
    captured
}

pub(crate) fn immutable_baseline_resources(baseline: &Baseline) -> impl Iterator<Item = &Resource> {
    let directory = Path::new(NOTE_STATION_RESOURCES_DIRECTORY).join(baseline.note_id.to_string());
    baseline.resources.iter().filter(move |resource| {
        resource.relative_path.parent() == Some(directory.as_path())
            && valid_digest(&resource.digest)
            && resource.relative_path.file_name().and_then(|name| name.to_str()).is_some_and(
                |name| {
                    name.strip_prefix(&resource.digest)
                        .and_then(|suffix| suffix.strip_prefix('-'))
                        .is_some_and(|suffix| !suffix.is_empty())
                },
            )
    })
}

pub(crate) fn initialize_schema(connection: &Connection) -> Result<(), StoreError> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS conflict_snapshots (
            source_id TEXT NOT NULL, object_id TEXT NOT NULL, snapshot_digest TEXT NOT NULL,
            remote_version TEXT NOT NULL, record TEXT NOT NULL,
            PRIMARY KEY(source_id, object_id, snapshot_digest)
         );
         CREATE TABLE IF NOT EXISTS conflict_drafts (
            source_id TEXT NOT NULL, object_id TEXT NOT NULL, snapshot_digest TEXT NOT NULL,
            revision TEXT NOT NULL, markdown_object TEXT NOT NULL,
            PRIMARY KEY(source_id, object_id, snapshot_digest)
         );",
    )?;
    Ok(())
}

pub(crate) fn archive_current_snapshot(
    connection: &Connection,
    source: &Source,
    object_id: &str,
) -> Result<(), StoreError> {
    if let Some(conflict) = current_conflict(connection, source, object_id)? {
        archive_snapshot(connection, source, &conflict)?;
    }
    Ok(())
}

pub(crate) fn has_resolved_remote_change(
    connection: &Connection,
    source: &Source,
    current: &Baseline,
) -> Result<bool, StoreError> {
    let mut statement = connection.prepare(
        "SELECT record FROM conflict_snapshots
         WHERE source_id = ?1 AND object_id = ?2 AND remote_version = ?3",
    )?;
    let mut rows =
        statement.query(params![source.id.to_string(), current.object_id, current.version])?;
    while let Some(row) = rows.next()? {
        let record: String = row.get(0)?;
        let conflict: Conflict = serde_json::from_str(&record)?;
        let remote = conflict.remote;
        if conflict.remote_state == ConflictRemoteState::Active
            && remote.note_id == current.note_id
            && remote.notebook_id == current.notebook_id
            && remote_snapshot(&remote) == remote_snapshot(current)
            && conflict.base.as_ref().is_some_and(|base| {
                base.note_id == current.note_id
                    && base.object_id == current.object_id
                    && base.notebook_id == current.notebook_id
                    && base.version == current.version
                    && remote_snapshot(base) != remote_snapshot(current)
            })
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn remote_snapshot(baseline: &Baseline) -> (&str, &str, &str, &[Resource]) {
    (&baseline.title, &baseline.html, &baseline.metadata, &baseline.resources)
}

pub(crate) fn archive_snapshot(
    connection: &Connection,
    source: &Source,
    conflict: &Conflict,
) -> Result<(), StoreError> {
    let record = serde_json::to_string(conflict)?;
    let digest = record_digest(&record);
    connection.execute(
        "INSERT OR IGNORE INTO conflict_snapshots
            (source_id, object_id, snapshot_digest, remote_version, record)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            source.id.to_string(),
            conflict.remote.object_id,
            digest,
            conflict.remote.version,
            record
        ],
    )?;
    Ok(())
}

pub fn conflict_version(conflict: &Conflict) -> Result<ConflictVersion, StoreError> {
    let serialized = serde_json::to_string(conflict)?;
    Ok(ConflictVersion {
        object_id: conflict.remote.object_id.clone(),
        remote_version: conflict.remote.version.clone(),
        snapshot_digest: record_digest(&serialized),
    })
}

fn record_digest(record: &str) -> String {
    blake3::hash(record.as_bytes()).to_hex().to_string()
}

fn current_conflict(
    connection: &Connection,
    source: &Source,
    object_id: &str,
) -> Result<Option<Conflict>, StoreError> {
    let stored: Option<String> = connection
        .query_row(
            "SELECT record FROM conflicts WHERE source_id = ?1 AND object_id = ?2",
            params![source.id.to_string(), object_id],
            |row| row.get(0),
        )
        .optional()?;
    stored.map(|record| read_conflict_record(&record, object_id)).transpose()
}

fn archived_conflict(
    connection: &Connection,
    source: &Source,
    version: &ConflictVersion,
) -> Result<Option<Conflict>, StoreError> {
    let stored: Option<String> = connection
        .query_row(
            "SELECT record FROM conflict_snapshots
         WHERE source_id = ?1 AND object_id = ?2 AND snapshot_digest = ?3 AND remote_version = ?4",
            params![
                source.id.to_string(),
                version.object_id,
                version.snapshot_digest,
                version.remote_version
            ],
            |row| row.get(0),
        )
        .optional()?;
    let Some(record) = stored else { return Ok(None) };
    if record_digest(&record) != version.snapshot_digest {
        return Err(StoreError::InvalidObject);
    }
    let conflict = read_conflict_record(&record, &version.object_id)?;
    if conflict.remote.version != version.remote_version {
        return Err(StoreError::InvalidObject);
    }
    Ok(Some(conflict))
}

fn read_conflict_record(record: &str, object_id: &str) -> Result<Conflict, StoreError> {
    let conflict: Conflict = serde_json::from_str(record)?;
    if conflict.remote.object_id != object_id {
        return Err(StoreError::InvalidObject);
    }
    Ok(conflict)
}

fn draft_record(
    connection: &Connection,
    source: &Source,
    version: &ConflictVersion,
) -> Result<Option<DraftRecord>, StoreError> {
    let stored: Option<(String, String)> = connection
        .query_row(
            "SELECT draft.revision, draft.markdown_object FROM conflict_drafts AS draft
         JOIN conflict_snapshots AS snapshot USING (source_id, object_id, snapshot_digest)
         WHERE draft.source_id = ?1 AND draft.object_id = ?2 AND draft.snapshot_digest = ?3
           AND snapshot.remote_version = ?4",
            params![
                source.id.to_string(),
                version.object_id,
                version.snapshot_digest,
                version.remote_version
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    stored
        .map(|(revision, markdown_object)| {
            let revision = Uuid::parse_str(&revision).map_err(|_| StoreError::InvalidObject)?;
            Ok(DraftRecord { revision, markdown_object })
        })
        .transpose()
}

fn document_from_baseline(
    store: &Store,
    baseline: Baseline,
) -> Result<ConflictDocument, ConflictError> {
    Ok(ConflictDocument {
        title: Some(baseline.title),
        markdown: read_text_object(store, &baseline.markdown)?,
        original_html: Some(read_text_object(store, &baseline.html)?),
        relative_path: Some(baseline.relative_path),
        resources: baseline.resources,
    })
}

fn read_text_object(store: &Store, digest: &str) -> Result<String, ConflictError> {
    String::from_utf8(store.object(digest)?).map_err(|_| ConflictError::InvalidTextObject)
}

#[cfg(test)]
mod tests;
