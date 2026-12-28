use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io;
use std::path::PathBuf;

use notora_core::NoteId;
use rusqlite::{Transaction, params};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::outbox::{Outbox, QueuedSaveProof, settle_conflict_adoption, settle_matching_save};
use crate::store::{Error, Source, Store, ensure_directory, sync_directory};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resource {
    pub name: String,
    pub relative_path: PathBuf,
    pub digest: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalAttachmentAlias {
    pub local_path: PathBuf,
    pub digest: String,
    pub remote_reference: String,
    pub remote_file_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentGuard {
    pub relative_path: PathBuf,
    pub digest: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalAttachmentSnapshot {
    pub note_path: PathBuf,
    pub resources: Vec<Resource>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Baseline {
    pub object_id: String,
    pub notebook_id: String,
    pub version: String,
    pub note_id: NoteId,
    pub relative_path: PathBuf,
    pub title: String,
    /// The accepted catalog title when a legacy file uses a different title from the server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_title: Option<String>,
    pub html: String,
    pub markdown: String,
    /// Confirmed local spelling when it differs from the remote Markdown projection.
    #[serde(default)]
    pub local_markdown: Option<String>,
    pub metadata: String,
    pub projection: String,
    pub converter_version: u32,
    #[serde(default)]
    pub format_limitations: usize,
    pub resources: Vec<Resource>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub local_attachment_aliases: Vec<LocalAttachmentAlias>,
}

impl Baseline {
    pub fn expected_local_title(&self) -> &str {
        self.local_title.as_deref().unwrap_or(&self.title)
    }

    pub fn expected_local_markdown(&self) -> &str {
        self.local_markdown.as_deref().unwrap_or(&self.markdown)
    }

    /// Archived originals are checked by resource publication. Their aliases still map links.
    pub(super) fn mutable_attachment_aliases(&self) -> impl Iterator<Item = &LocalAttachmentAlias> {
        self.local_attachment_aliases.iter().filter(|alias| {
            !self.resources.iter().any(|resource| {
                resource.relative_path == alias.local_path && resource.digest == alias.digest
            })
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conflict {
    pub base: Option<Baseline>,
    pub local: Option<String>,
    pub local_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_attachments: Option<LocalAttachmentSnapshot>,
    /// Immutable originals selected by an earlier merge and still referenced in the local body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retained_merge_attachments: Option<LocalAttachmentSnapshot>,
    pub remote: Baseline,
    #[serde(default)]
    pub remote_state: super::ConflictRemoteState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Intent {
    pub expected_body: Option<String>,
    pub expected_title: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expected_local_attachments: Vec<AttachmentGuard>,
    pub target: Baseline,
    #[serde(default)]
    pub merged: Option<MergedContent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) matched_queued_save: Option<QueuedSaveProof>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) discarded_queued_saves: Vec<QueuedSaveProof>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct MergedContent {
    pub markdown_digest: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub archived_resources: Vec<Resource>,
}

impl Intent {
    pub(super) fn new(target: Baseline) -> Self {
        Self {
            target,
            expected_body: None,
            expected_title: None,
            expected_local_attachments: Vec::new(),
            merged: None,
            matched_queued_save: None,
            discarded_queued_saves: Vec::new(),
        }
    }

    pub fn published_markdown(&self) -> &str {
        self.merged
            .as_ref()
            .map_or(self.target.expected_local_markdown(), |merged| &merged.markdown_digest)
    }

    pub fn published_title(&self) -> &str {
        self.merged.as_ref().map_or(self.target.expected_local_title(), |merged| &merged.title)
    }
}

impl Store {
    pub fn baselines(&self, source: &Source) -> Result<Vec<Baseline>, Error> {
        self.read_sync_records(
            [source.id.to_string()],
            "SELECT baseline FROM bindings WHERE source_id = ?1 ORDER BY object_id",
        )
    }

    pub(super) fn detached_attachment_baselines(
        &self,
        source: &Source,
    ) -> Result<Vec<Baseline>, Error> {
        self.require_active(source)?;
        self.read_sync_records(
            [source.id.to_string()],
            "SELECT detached.baseline FROM detached_bindings AS detached
             WHERE detached.source_id = ?1 AND NOT EXISTS (
                SELECT 1 FROM bindings WHERE bindings.note_id = detached.note_id
             ) ORDER BY detached.object_id",
        )
    }

    pub fn conflicts(&self, source: &Source) -> Result<Vec<Conflict>, Error> {
        self.read_sync_records(
            [source.id.to_string()],
            "SELECT record FROM conflicts WHERE source_id = ?1 ORDER BY object_id",
        )
    }

    pub fn export_conflict(&self, source: &Source, object_id: &str) -> Result<PathBuf, Error> {
        let _lease = self.acquire_writer()?;
        self.require_active(source)?;
        let conflict = self
            .conflict(source, object_id)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "找不到该项目的冲突快照"))?;
        let parent =
            self.workspace().root().join(notora_core::scan::NOTE_STATION_RESOURCES_DIRECTORY);
        ensure_directory(&parent)?;
        let destination = tempfile::Builder::new().prefix("冲突-").tempdir_in(&parent)?;
        let remote_html = conflict.remote.html.clone();
        self.write_conflict_markdown_export(destination.path(), conflict)?;
        let mut original = File::create_new(destination.path().join("远端原文.html.txt"))?;
        self.copy_object(&remote_html, &mut original)?;
        original.sync_all()?;
        sync_directory(destination.path())?;
        sync_directory(&parent)?;
        Ok(destination.keep())
    }

    pub(super) fn pending_intents(&self) -> Result<Vec<(Source, Intent)>, Error> {
        let mut statement = self.connection().prepare(
            "SELECT sources.id, sources.server, sources.account, intents.record
             FROM intents JOIN sources ON intents.source_id = sources.id ORDER BY intents.object_id",
        )?;
        let rows = statement
            .query_map([], |row| Ok((crate::store::read_source(row)?, row.get::<_, String>(3)?)))?;
        rows.map(|row| {
            let (source, record) = row?;
            Ok((source, serde_json::from_str(&record)?))
        })
        .collect()
    }

    pub(crate) fn pending_publication_note_ids(&self) -> Result<HashSet<NoteId>, Error> {
        Ok(self.pending_intents()?.into_iter().map(|(_, intent)| intent.target.note_id).collect())
    }

    pub(super) fn discard_intent(&self, source: &Source, object_id: &str) -> Result<(), Error> {
        self.connection().execute(
            "DELETE FROM intents WHERE source_id = ?1 AND object_id = ?2",
            params![source.id.to_string(), object_id],
        )?;
        Ok(())
    }

    pub(super) fn intent(&self, source: &Source, object_id: &str) -> Result<Option<Intent>, Error> {
        Ok(self
            .read_sync_records(
                params![source.id.to_string(), object_id],
                "SELECT record FROM intents WHERE source_id = ?1 AND object_id = ?2",
            )?
            .pop())
    }

    pub(super) fn stage(&self, source: &Source, intent: &Intent) -> Result<(), Error> {
        self.write_intent(
            source,
            intent,
            "INSERT INTO intents VALUES (?1, ?2, ?3)
             ON CONFLICT(source_id, object_id) DO UPDATE SET record = excluded.record",
        )
    }

    pub(super) fn write_intent(
        &self,
        source: &Source,
        intent: &Intent,
        sql: &'static str,
    ) -> Result<(), Error> {
        self.connection().execute(
            sql,
            params![source.id.to_string(), intent.target.object_id, serde_json::to_string(intent)?],
        )?;
        Ok(())
    }

    pub(super) fn complete(&self, source: &Source, baseline: &Baseline) -> Result<(), Error> {
        let transaction = self.connection().unchecked_transaction()?;
        Self::publish_baseline(&transaction, source, baseline)?;
        transaction.commit()?;
        Ok(())
    }

    pub(super) fn complete_publication(
        &self,
        source: &Source,
        intent: &Intent,
    ) -> Result<(), super::Error> {
        let restored = intent.merged.as_ref().map_or(&[][..], |merge| &merge.archived_resources);
        let settles_queue =
            intent.matched_queued_save.is_some() || !intent.discarded_queued_saves.is_empty();
        if restored.is_empty() && !settles_queue {
            return Ok(self.complete(source, &intent.target)?);
        }
        let transaction = self.connection().unchecked_transaction().map_err(Error::from)?;
        if settles_queue && Outbox::is_initialized(self)? {
            if let Some(proof) = &intent.matched_queued_save {
                let epoch = self.writeback_state(source)?.map(|state| state.approval_epoch);
                settle_matching_save(&transaction, source, intent.target.note_id, proof, epoch)?;
            }
            if !intent.discarded_queued_saves.is_empty() {
                settle_conflict_adoption(
                    &transaction,
                    source,
                    intent.target.note_id,
                    &intent.discarded_queued_saves,
                )?;
            }
        }
        Self::publish_baseline(&transaction, source, &intent.target)?;
        Self::record_restored_merge_resources(&transaction, source, &intent.target, restored)?;
        transaction.commit().map_err(Error::from)?;
        Ok(())
    }

    fn record_restored_merge_resources(
        transaction: &Transaction<'_>,
        source: &Source,
        baseline: &Baseline,
        resources: &[Resource],
    ) -> Result<(), Error> {
        for resource in resources {
            let path = resource.relative_path.to_str().ok_or(Error::InvalidObject)?;
            transaction.execute(
                "INSERT INTO restored_merge_resources VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(source_id, object_id, note_id, relative_path) DO NOTHING",
                params![
                    source.id.to_string(),
                    baseline.object_id,
                    baseline.note_id.to_string(),
                    path,
                    serde_json::to_string(resource)?
                ],
            )?;
        }
        Ok(())
    }

    pub(crate) fn restored_merge_resources(
        &self,
        source: &Source,
        baseline: &Baseline,
    ) -> Result<Vec<Resource>, Error> {
        self.read_sync_records(
            params![source.id.to_string(), baseline.object_id, baseline.note_id.to_string()],
            "SELECT record FROM restored_merge_resources
             WHERE source_id = ?1 AND object_id = ?2 AND note_id = ?3 ORDER BY relative_path",
        )
    }

    /// Local originals restored by an applied merge, grouped by their current binding.
    pub(super) fn bound_merge_resources(
        &self,
        source: &Source,
    ) -> Result<HashMap<NoteId, Vec<Resource>>, Error> {
        self.require_active(source)?;
        let mut statement = self.connection().prepare(
            "SELECT restored.note_id, restored.record FROM restored_merge_resources AS restored
             JOIN bindings USING (source_id, object_id, note_id)
             WHERE restored.source_id = ?1 ORDER BY restored.relative_path",
        )?;
        let mut rows = statement.query([source.id.to_string()])?;
        let mut resources: HashMap<_, Vec<_>> = HashMap::new();
        while let Some(row) = rows.next()? {
            let note_id: String = row.get(0)?;
            let note_id = uuid::Uuid::parse_str(&note_id).map_err(|_| Error::InvalidObject)?;
            resources
                .entry(NoteId::from(note_id))
                .or_default()
                .push(serde_json::from_str(&row.get::<_, String>(1)?)?);
        }
        Ok(resources)
    }

    pub(super) fn publish_baseline(
        transaction: &Transaction<'_>,
        source: &Source,
        baseline: &Baseline,
    ) -> Result<(), Error> {
        transaction.execute(
            "INSERT INTO bindings VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(source_id, object_id) DO UPDATE SET baseline = excluded.baseline",
            params![
                source.id.to_string(),
                baseline.object_id,
                baseline.note_id.to_string(),
                serde_json::to_string(baseline)?
            ],
        )?;
        Self::finish_sync_record(transaction, source, &baseline.object_id)
    }

    pub(super) fn finish_sync_record(
        transaction: &Transaction<'_>,
        source: &Source,
        object_id: &str,
    ) -> Result<(), Error> {
        let source_id = source.id.to_string();
        let key = [source_id.as_str(), object_id];
        transaction.execute("DELETE FROM intents WHERE source_id = ?1 AND object_id = ?2", key)?;
        crate::conflict::archive_current_snapshot(transaction, source, object_id)?;
        transaction
            .execute("DELETE FROM conflicts WHERE source_id = ?1 AND object_id = ?2", key)?;
        Ok(())
    }

    pub(crate) fn update_binding_metadata(
        &self,
        source: &Source,
        baseline: &Baseline,
    ) -> Result<bool, Error> {
        let updated = self.connection().execute(
            "UPDATE bindings SET baseline = ?4
             WHERE source_id = ?1 AND object_id = ?2 AND note_id = ?3",
            params![
                source.id.to_string(),
                baseline.object_id,
                baseline.note_id.to_string(),
                serde_json::to_string(baseline)?
            ],
        )?;
        Ok(updated == 1)
    }

    pub(crate) fn record_conflict(
        &self,
        source: &Source,
        conflict: &Conflict,
    ) -> Result<(), Error> {
        let transaction = self.connection().unchecked_transaction()?;
        crate::conflict::archive_current_snapshot(
            &transaction,
            source,
            &conflict.remote.object_id,
        )?;
        crate::conflict::archive_snapshot(&transaction, source, conflict)?;
        transaction.execute(
            "INSERT INTO conflicts VALUES (?1, ?2, ?3)
             ON CONFLICT(source_id, object_id) DO UPDATE SET record = excluded.record",
            params![
                source.id.to_string(),
                conflict.remote.object_id,
                serde_json::to_string(conflict)?
            ],
        )?;
        transaction.execute(
            "DELETE FROM intents WHERE source_id = ?1 AND object_id = ?2",
            params![source.id.to_string(), conflict.remote.object_id],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub(super) fn read_sync_records<T: DeserializeOwned>(
        &self,
        bindings: impl rusqlite::Params,
        sql: &'static str,
    ) -> Result<Vec<T>, Error> {
        let mut statement = self.connection().prepare(sql)?;
        let rows = statement.query_map(bindings, |row| row.get::<_, String>(0))?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }
}
