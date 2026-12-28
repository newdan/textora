use notora_core::NoteId;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use uuid::Uuid;

use crate::engine::Baseline;

use super::{ChangeKind, Error, Operation, Phase, Reconciliation, RemoteRevision, Source, Store};

const CREATE_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS outbox_operations (
        sequence INTEGER PRIMARY KEY,
        operation_id TEXT NOT NULL UNIQUE,
        source_id TEXT NOT NULL,
        note_id TEXT NOT NULL,
        state TEXT NOT NULL CHECK (state IN ('queued', 'active', 'confirmed')),
        record TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS outbox_note_order ON outbox_operations(source_id, note_id, sequence);
    CREATE INDEX IF NOT EXISTS outbox_source_state ON outbox_operations(source_id, state, sequence);
    CREATE UNIQUE INDEX IF NOT EXISTS outbox_active_note ON outbox_operations(source_id, note_id)
        WHERE state = 'active';
    CREATE TABLE IF NOT EXISTS outbox_move_predecessors (
        sequence INTEGER PRIMARY KEY,
        source_id TEXT NOT NULL,
        move_operation_id TEXT NOT NULL,
        operation_id TEXT NOT NULL UNIQUE,
        record TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS outbox_archived_move_order
        ON outbox_move_predecessors(source_id, move_operation_id, sequence);
    CREATE TABLE IF NOT EXISTS outbox_move_review_holds (
        source_id TEXT NOT NULL,
        note_id TEXT NOT NULL,
        PRIMARY KEY (source_id, note_id)
    );
    CREATE TABLE IF NOT EXISTS outbox_detached_writes (
        operation_id TEXT PRIMARY KEY,
        source_id TEXT NOT NULL,
        object_id TEXT NOT NULL,
        record TEXT NOT NULL
    );
";

pub(super) fn initialize(connection: &Connection) -> Result<(), Error> {
    connection.execute_batch(CREATE_SCHEMA)?;
    Ok(())
}

pub(super) enum SourceScope {
    Active,
    Known,
}

pub(super) struct Journal<'a> {
    transaction: Transaction<'a>,
    source_id: String,
}

impl<'a> Journal<'a> {
    pub(super) fn begin(
        store: &'a Store,
        source: &Source,
        scope: SourceScope,
    ) -> Result<Self, Error> {
        let transaction =
            Transaction::new_unchecked(store.connection(), TransactionBehavior::Immediate)?;
        match scope {
            SourceScope::Active => store.require_active(source)?,
            SourceScope::Known => require_known(&transaction, source)?,
        }
        Ok(Self { transaction, source_id: source.id.to_string() })
    }

    pub(super) fn read_all(
        connection: &Connection,
        source: &Source,
    ) -> Result<Vec<Operation>, Error> {
        require_known(connection, source)?;
        let mut statement = connection.prepare(
            "SELECT record FROM outbox_operations WHERE source_id = ?1 ORDER BY sequence",
        )?;
        let rows = statement.query_map([source.id.to_string()], |row| row.get::<_, String>(0))?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }

    pub(super) fn archived_move_edits(
        connection: &Connection,
        source: &Source,
        move_id: Uuid,
    ) -> Result<Vec<Operation>, Error> {
        require_known(connection, source)?;
        let mut statement = connection.prepare(
            "SELECT record FROM outbox_move_predecessors
             WHERE source_id = ?1 AND move_operation_id = ?2 ORDER BY sequence",
        )?;
        let rows = statement
            .query_map(params![source.id.to_string(), move_id.to_string()], |row| {
                row.get::<_, String>(0)
            })?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }

    pub(super) fn open_operations(&self) -> Result<Vec<Operation>, Error> {
        let mut statement = self.transaction.prepare(
            "SELECT record FROM outbox_operations WHERE source_id = ?1 AND state = 'active' ORDER BY sequence",
        )?;
        let rows = statement.query_map([&self.source_id], |row| row.get::<_, String>(0))?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }

    pub(super) fn latest_operations(
        &self,
        note_id: NoteId,
    ) -> Result<(Option<Operation>, Option<Operation>), Error> {
        Self::latest_for_note(&self.transaction, &self.source_id, note_id)
    }

    pub(super) fn latest_for_note(
        connection: &Connection,
        source_id: &str,
        note_id: NoteId,
    ) -> Result<(Option<Operation>, Option<Operation>), Error> {
        let mut statement = connection.prepare(
            "SELECT record FROM outbox_operations
             WHERE source_id = ?1 AND note_id = ?2 ORDER BY sequence DESC LIMIT 2",
        )?;
        let mut rows = statement.query(params![source_id, note_id.to_string()])?;
        let latest = decode(rows.next()?.map(|row| row.get(0)).transpose()?)?;
        let previous = decode(rows.next()?.map(|row| row.get(0)).transpose()?)?;
        Ok((latest, previous))
    }

    pub(super) fn pending_for_note(&self, note_id: NoteId) -> Result<Vec<Operation>, Error> {
        Self::pending_for_note_in(&self.transaction, &self.source_id, note_id)
    }

    pub(super) fn pending_for_note_in(
        connection: &Connection,
        source_id: &str,
        note_id: NoteId,
    ) -> Result<Vec<Operation>, Error> {
        let mut statement = connection.prepare(
            "SELECT record FROM outbox_operations WHERE source_id = ?1 AND note_id = ?2
               AND state IN ('queued', 'active') ORDER BY sequence",
        )?;
        let rows = statement
            .query_map(params![source_id, note_id.to_string()], |row| row.get::<_, String>(0))?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }

    pub(super) fn next_queued(
        &self,
        mut prepare: impl FnMut(&mut Operation, Option<&Operation>) -> Result<bool, Error>,
    ) -> Result<Option<Operation>, Error> {
        let mut statement = self.transaction.prepare(
            "SELECT candidate.record, previous.record FROM outbox_operations AS candidate
              LEFT JOIN outbox_operations AS previous ON previous.sequence = (
                  SELECT earlier.sequence FROM outbox_operations AS earlier
                  WHERE earlier.source_id = candidate.source_id AND earlier.note_id = candidate.note_id
                    AND earlier.sequence < candidate.sequence
                  ORDER BY earlier.sequence DESC LIMIT 1
              )
              WHERE candidate.source_id = ?1 AND candidate.state = 'queued'
                AND NOT EXISTS (
                    SELECT 1 FROM outbox_operations AS earlier
                      WHERE earlier.source_id = candidate.source_id AND earlier.note_id = candidate.note_id
                        AND earlier.sequence < candidate.sequence AND earlier.state <> 'confirmed'
                )
              ORDER BY candidate.sequence",
        )?;
        let mut rows = statement.query([&self.source_id])?;
        while let Some(row) = rows.next()? {
            let mut operation = serde_json::from_str(&row.get::<_, String>(0)?)?;
            let previous = decode(row.get(1)?)?;
            if prepare(&mut operation, previous.as_ref())? {
                return Ok(Some(operation));
            }
        }
        Ok(None)
    }

    pub(super) fn binding(
        &self,
        note_id: NoteId,
        revision: &RemoteRevision,
    ) -> Result<Option<Baseline>, Error> {
        let record = self
            .transaction
            .query_row(
                "SELECT baseline FROM bindings WHERE source_id = ?1 AND object_id = ?2 AND note_id = ?3",
                params![self.source_id, revision.object_id, note_id.to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        record.map(|record| Ok(serde_json::from_str(&record)?)).transpose()
    }

    pub(super) fn has_conflict(&self, object_id: &str) -> Result<bool, Error> {
        Ok(self.transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM conflicts WHERE source_id = ?1 AND object_id = ?2)",
            params![self.source_id, object_id],
            |row| row.get(0),
        )?)
    }

    pub(super) fn has_resolved_remote_change(
        &self,
        source: &Source,
        baseline: &Baseline,
    ) -> Result<bool, Error> {
        Ok(crate::conflict::has_resolved_remote_change(&self.transaction, source, baseline)?)
    }

    pub(super) fn archive_move_edits(
        &self,
        move_id: Uuid,
        note_id: NoteId,
        edits: &[Operation],
    ) -> Result<(), Error> {
        for edit in edits {
            let copied = self.transaction.execute(
                "INSERT INTO outbox_move_predecessors (source_id, move_operation_id, operation_id, record)
                 SELECT source_id, ?3, operation_id, record FROM outbox_operations
                 WHERE source_id = ?1 AND operation_id = ?2",
                params![self.source_id, edit.id.to_string(), move_id.to_string()],
            )?;
            if copied != 1 {
                return Err(Error::MissingOperation);
            }
            self.delete(edit.id)?;
        }
        self.transaction.execute(
            "INSERT OR IGNORE INTO outbox_move_review_holds (source_id, note_id) VALUES (?1, ?2)",
            params![self.source_id, note_id.to_string()],
        )?;
        Ok(())
    }

    pub(super) fn move_review_required(&self, note_id: NoteId) -> Result<bool, Error> {
        Ok(self.transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM outbox_move_review_holds
                           WHERE source_id = ?1 AND note_id = ?2)",
            params![self.source_id, note_id.to_string()],
            |row| row.get(0),
        )?)
    }

    pub(super) fn complete_move_review(&self, note_id: NoteId) -> Result<(), Error> {
        self.transaction.execute(
            "DELETE FROM outbox_move_review_holds WHERE source_id = ?1 AND note_id = ?2",
            params![self.source_id, note_id.to_string()],
        )?;
        Ok(())
    }

    pub(super) fn create_owner_conflicts(
        &self,
        note_id: NoteId,
        object_id: &str,
    ) -> Result<bool, Error> {
        let claimant = note_id.to_string();
        let bound_owner: Option<String> = self
            .transaction
            .query_row(
                "SELECT note_id FROM bindings WHERE source_id = ?1 AND object_id = ?2",
                params![self.source_id, object_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(owner) = bound_owner {
            return Ok(owner != claimant);
        }

        let mut claims = self.transaction.prepare(
            "SELECT operation.record FROM outbox_operations AS operation
             WHERE operation.source_id = ?1 AND operation.note_id <> ?2
               AND operation.state IN ('active', 'confirmed')
               AND NOT EXISTS (
                   SELECT 1 FROM bindings AS bound
                   WHERE bound.source_id = operation.source_id AND bound.note_id = operation.note_id
               )",
        )?;
        let mut rows = claims.query(params![self.source_id, claimant])?;
        while let Some(row) = rows.next()? {
            let operation: Operation = serde_json::from_str(&row.get::<_, String>(0)?)?;
            if claimed_create_object(&operation) == Some(object_id) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) fn next_after(&self, confirmed: &Operation) -> Result<Option<Operation>, Error> {
        let record = self.transaction.query_row(
            "SELECT successor.record FROM outbox_operations AS successor
             JOIN outbox_operations AS predecessor ON predecessor.operation_id = ?3
              WHERE successor.source_id = ?1 AND successor.note_id = ?2 AND successor.state = 'queued'
                AND successor.sequence > predecessor.sequence
              ORDER BY successor.sequence LIMIT 1",
            params![self.source_id, confirmed.note_id.to_string(), confirmed.id.to_string()],
            |row| row.get::<_, String>(0),
        ).optional()?;
        decode(record)
    }

    pub(super) fn load(&self, id: Uuid) -> Result<Operation, Error> {
        let record = self
            .transaction
            .query_row(
                "SELECT record FROM outbox_operations WHERE source_id = ?1 AND operation_id = ?2",
                params![self.source_id, id.to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        decode(record)?.ok_or(Error::MissingOperation)
    }

    pub(super) fn insert(&self, operation: &Operation) -> Result<(), Error> {
        Self::insert_in(&self.transaction, &self.source_id, operation)
    }

    pub(super) fn insert_in(
        transaction: &Transaction<'_>,
        source_id: &str,
        operation: &Operation,
    ) -> Result<(), Error> {
        transaction.execute(
            "INSERT INTO outbox_operations (operation_id, source_id, note_id, state, record)
             VALUES (?1, ?2, ?3, 'queued', ?4)",
            params![
                operation.id.to_string(),
                source_id,
                operation.note_id.to_string(),
                serde_json::to_string(operation)?
            ],
        )?;
        Ok(())
    }

    pub(super) fn update(&self, operation: &Operation) -> Result<(), Error> {
        Self::update_in(&self.transaction, &self.source_id, operation)
    }

    pub(super) fn update_in(
        transaction: &Transaction<'_>,
        source_id: &str,
        operation: &Operation,
    ) -> Result<(), Error> {
        let changed = transaction.execute(
            "UPDATE outbox_operations SET state = ?3, record = ?4
              WHERE source_id = ?1 AND operation_id = ?2",
            params![
                source_id,
                operation.id.to_string(),
                state(&operation.phase),
                serde_json::to_string(operation)?
            ],
        )?;
        if changed != 1 {
            return Err(Error::MissingOperation);
        }
        Ok(())
    }

    pub(super) fn withdraw_unsent(&self, operation: &Operation) -> Result<(), Error> {
        Self::withdraw_in(&self.transaction, &self.source_id, operation)
    }

    pub(super) fn archive_detached_write(
        transaction: &Transaction<'_>,
        source_id: &str,
        object_id: &str,
        operation: &Operation,
    ) -> Result<(), Error> {
        let copied = transaction.execute(
            "INSERT INTO outbox_detached_writes (operation_id, source_id, object_id, record)
             SELECT operation_id, source_id, ?3, record FROM outbox_operations
             WHERE source_id = ?1 AND operation_id = ?2",
            params![source_id, operation.id.to_string(), object_id],
        )?;
        if copied != 1 {
            return Err(Error::MissingOperation);
        }
        Self::withdraw_in(transaction, source_id, operation)
    }

    pub(super) fn withdraw_in(
        transaction: &Transaction<'_>,
        source_id: &str,
        operation: &Operation,
    ) -> Result<(), Error> {
        Self::delete_in(transaction, source_id, operation.id)?;
        crate::write_settings::forget_existing_writeback(
            transaction,
            source_id,
            &operation.change.notebook_id,
            operation.note_id,
        )?;
        Ok(())
    }

    pub(super) fn delete(&self, id: Uuid) -> Result<(), Error> {
        Self::delete_in(&self.transaction, &self.source_id, id)
    }

    fn delete_in(transaction: &Transaction<'_>, source_id: &str, id: Uuid) -> Result<(), Error> {
        let changed = transaction.execute(
            "DELETE FROM outbox_operations WHERE source_id = ?1 AND operation_id = ?2",
            params![source_id, id.to_string()],
        )?;
        if changed != 1 {
            return Err(Error::MissingOperation);
        }
        Ok(())
    }

    pub(super) fn commit(self) -> Result<(), Error> {
        self.transaction.commit()?;
        Ok(())
    }

    pub(super) fn update_and_commit(self, operation: Operation) -> Result<Operation, Error> {
        self.update(&operation)?;
        self.commit()?;
        Ok(operation)
    }
}

fn require_known(connection: &Connection, source: &Source) -> Result<(), Error> {
    let known = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sources WHERE id = ?1 AND server = ?2 AND account = ?3)",
        params![source.id.to_string(), source.server, source.account],
        |row| row.get::<_, bool>(0),
    )?;
    if !known {
        return Err(crate::store::Error::InvalidSource.into());
    }
    Ok(())
}

fn decode(record: Option<String>) -> Result<Option<Operation>, Error> {
    record.map(|record| serde_json::from_str(&record).map_err(Error::from)).transpose()
}

fn claimed_create_object(operation: &Operation) -> Option<&str> {
    if operation.change.kind != ChangeKind::Create {
        return None;
    }
    match &operation.phase {
        Phase::AwaitingReadBack { response, .. }
        | Phase::NeedsReconciliation {
            pending: Reconciliation::Submission { response: Some(response), .. },
            ..
        }
        | Phase::Confirmed { remote: response, .. } => Some(&response.object_id),
        _ => None,
    }
}

fn state(phase: &Phase) -> &'static str {
    match phase {
        Phase::Queued => "queued",
        Phase::Confirmed { .. } => "confirmed",
        _ => "active",
    }
}
