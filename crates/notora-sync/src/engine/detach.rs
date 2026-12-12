//! Preserve a detached binding without rediscovering it as a new remote note.

mod links;

use std::collections::HashSet;

use notora_core::NoteId;
use rusqlite::{OptionalExtension, Transaction, params};

use crate::outbox::Outbox;
use crate::store::{Error as StoreError, Source, Store, read_note_id};
use crate::writeback_lifecycle::{Decision, DetachIntent, LifecycleRequest, plan};

use super::PullControl;

pub(super) use links::recover as recover_detach_link_repairs;

#[derive(Debug, PartialEq, Eq)]
pub enum DetachOutcome {
    Detached,
    AlreadyDetached,
}

#[derive(Debug, thiserror::Error)]
pub enum DetachError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Lifecycle(#[from] crate::writeback_lifecycle::Error),
    #[error(transparent)]
    Outbox(#[from] crate::outbox::Error),
    #[error(transparent)]
    Publication(#[from] super::Error),
    #[error("解除绑定的确认已过期，请重新预览笔记位置")]
    StaleConfirmation,
    #[error("笔记仍有无法安全归档的写入，请先核对提交结果再解除绑定")]
    PendingWrite,
    #[error("笔记仍有未完成的本地发布，请重试此项后再解除绑定")]
    PendingPublication,
    #[error("编辑中的笔记暂缓调整附件链接，请保存后重新确认解除绑定")]
    EditorProtected,
}

pub fn confirm_detach(
    request: LifecycleRequest<'_>,
    expected: &DetachIntent,
) -> Result<DetachOutcome, DetachError> {
    confirm_detach_with_control(request, expected, &PullControl::default())
        .map(|(outcome, _)| outcome)
}

/// Confirm detachment and return the exact saved Markdown digest if links were published.
pub fn confirm_detach_with_control(
    request: LifecycleRequest<'_>,
    expected: &DetachIntent,
    control: &PullControl,
) -> Result<(DetachOutcome, Option<String>), DetachError> {
    let store = request.store;
    let source = request.source;
    let baseline = request.baseline;
    let catalog = request.catalog;
    let _lease = store.acquire_writer()?;
    store.require_active(source)?;
    let relative_path = expected.local_path.to_str().ok_or(DetachError::StaleConfirmation)?;
    if &expected.source != source
        || expected.note_id != baseline.note_id
        || expected.expected.object_id != baseline.object_id
        || expected.expected.notebook_id != baseline.notebook_id
        || expected.expected.version != baseline.version
    {
        return Err(DetachError::StaleConfirmation);
    }
    match store.detached_receipt(source, &baseline.object_id)? {
        Some((stored_note, stored_version, stored_path))
            if stored_note == baseline.note_id.to_string()
                && stored_version == baseline.version
                && stored_path == relative_path =>
        {
            return Ok((DetachOutcome::AlreadyDetached, None));
        }
        Some(_) => return Err(DetachError::StaleConfirmation),
        None => {}
    }
    if plan(request)? != Decision::Detach(expected.clone()) {
        return Err(DetachError::StaleConfirmation);
    }
    if let Some(intent) = store.intent(source, &baseline.object_id)?
        && (intent.target.object_id != baseline.object_id
            || intent.target.note_id != baseline.note_id
            || super::publication::publication_started(store.workspace(), catalog, &intent)?)
    {
        return Err(DetachError::PendingPublication);
    }
    Outbox::open(store)?;
    let repair = links::prepare(store, catalog, source, baseline, expected)?;
    let transaction = store.connection().unchecked_transaction().map_err(StoreError::from)?;
    if !Outbox::archive_detached_writes(&transaction, source, baseline)? {
        return Err(DetachError::PendingWrite);
    }
    let changed = transaction.execute(
        "INSERT INTO detached_bindings (source_id, object_id, note_id, version, local_path, baseline)
         SELECT source_id, object_id, note_id, ?4, ?5, baseline FROM bindings
         WHERE source_id = ?1 AND object_id = ?2 AND note_id = ?3",
        params![source.id.to_string(), baseline.object_id, baseline.note_id.to_string(), baseline.version, relative_path],
    ).map_err(StoreError::from)?;
    if changed != 1 {
        return Err(DetachError::StaleConfirmation);
    }
    archive_staged_publication(&transaction, source, &baseline.object_id)?;
    crate::conflict::archive_current_snapshot(&transaction, source, &baseline.object_id)?;
    transaction
        .execute(
            "DELETE FROM conflicts WHERE source_id = ?1 AND object_id = ?2",
            params![source.id.to_string(), baseline.object_id],
        )
        .map_err(StoreError::from)?;
    transaction
        .execute(
            "DELETE FROM bindings WHERE source_id = ?1 AND object_id = ?2",
            params![source.id.to_string(), baseline.object_id],
        )
        .map_err(StoreError::from)?;
    links::finish(
        store,
        &transaction,
        catalog,
        source,
        &baseline.object_id,
        repair.as_ref(),
        control,
    )?;
    transaction.commit().map_err(StoreError::from)?;
    Ok((
        DetachOutcome::Detached,
        repair.as_ref().map(|intent| intent.published_markdown().to_owned()),
    ))
}

fn archive_staged_publication(
    transaction: &Transaction<'_>,
    source: &Source,
    object_id: &str,
) -> Result<(), StoreError> {
    let source_id = source.id.to_string();
    transaction.execute(
        "INSERT INTO detached_publications (source_id, object_id, record)
         SELECT source_id, object_id, record FROM intents WHERE source_id = ?1 AND object_id = ?2",
        params![source_id, object_id],
    )?;
    transaction.execute(
        "DELETE FROM intents WHERE source_id = ?1 AND object_id = ?2",
        params![source_id, object_id],
    )?;
    Ok(())
}

impl Store {
    pub(crate) fn detached_note_ids(&self, source: &Source) -> Result<HashSet<NoteId>, StoreError> {
        let mut statement = self
            .connection()
            .prepare("SELECT note_id FROM detached_bindings WHERE source_id = ?1")?;
        let rows = statement.query_map([source.id.to_string()], |row| read_note_id(row, 0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Remote object IDs explicitly detached from the supplied source.
    pub fn detached_ids(&self, source: &Source) -> Result<HashSet<String>, StoreError> {
        let mut statement = self
            .connection()
            .prepare("SELECT object_id FROM detached_bindings WHERE source_id = ?1")?;
        let rows = statement.query_map([source.id.to_string()], |row| row.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    fn detached_receipt(
        &self,
        source: &Source,
        object_id: &str,
    ) -> Result<Option<(String, String, String)>, StoreError> {
        Ok(self.connection().query_row(
            "SELECT note_id, version, local_path FROM detached_bindings WHERE source_id = ?1 AND object_id = ?2",
            params![source.id.to_string(), object_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).optional()?)
    }
}
