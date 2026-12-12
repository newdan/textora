//! Shared validation for independently read back Note Station writes.

use crate::engine::{Disposition, Listing};
use crate::outbox::{ExpectedReadBack, Operation, Outbox, RemoteDisposition, RemoteRevision};
use crate::store::{Error, Source, Store};
use rusqlite::{OptionalExtension, params};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::io;
use uuid::Uuid;

pub(super) fn listing(remote: &RemoteRevision, content: &ExpectedReadBack) -> Listing {
    Listing {
        object_id: remote.object_id.clone(),
        notebook_id: remote.notebook_id.clone(),
        version: remote.version.clone(),
        title: content.title.clone(),
        disposition: Disposition::Active,
    }
}

pub(super) fn checked_html<'a>(
    remote: &RemoteRevision,
    content: &ExpectedReadBack,
    metadata: &'a Value,
) -> Option<&'a str> {
    let field = |name| metadata.get(name).and_then(Value::as_str);
    let html = field("content")?;
    if remote.notebook_id != content.notebook_id
        || content.disposition != RemoteDisposition::Active
        || field("object_id") != Some(&remote.object_id)
        || field("parent_id") != Some(&remote.notebook_id)
        || field("title") != Some(&content.title)
        || !version_matches(metadata.get("ver")?, &remote.version)
        || !inactive(metadata.get("encrypt"))
        || !inactive(metadata.get("recycle"))
        || blake3::hash(html.as_bytes()).to_hex().as_str() != content.body_digest
    {
        return None;
    }
    Some(html)
}

fn version_matches(value: &Value, expected: &str) -> bool {
    match value {
        Value::String(version) => version == expected,
        Value::Number(version) if version.is_u64() || version.is_i64() => {
            version.to_string() == expected
        }
        _ => false,
    }
}

fn inactive(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null | Value::Bool(false)) => true,
        Some(Value::Number(value)) => value.as_u64() == Some(0),
        Some(Value::String(value)) => matches!(value.as_str(), "false" | "0"),
        _ => false,
    }
}

pub(super) fn current_operation(
    store: &Store,
    source: &Source,
    operation_id: Uuid,
) -> Result<Option<Operation>, Error> {
    let operations = Outbox::open(store)
        .and_then(|outbox| outbox.operations(source))
        .map_err(io::Error::other)?;
    Ok(operations.into_iter().find(|operation| operation.id == operation_id))
}

/// Keep the on-disk names and collision rules of both historical checkpoint formats.
#[derive(Clone, Copy)]
pub(super) enum Archive {
    PlainCreate,
    VerifiedWrite,
}

impl Archive {
    fn columns(self) -> (&'static str, &'static str) {
        match self {
            Self::PlainCreate => ("create_readback_snapshots", "metadata_digest"),
            Self::VerifiedWrite => ("move_readback_snapshots", "snapshot_digest"),
        }
    }

    pub(super) fn save(
        self,
        store: &Store,
        source: &Source,
        id: Uuid,
        record: &impl Serialize,
    ) -> Result<(), Error> {
        let digest = store.put_object(&serde_json::to_vec(record)?)?;
        let (table, column) = self.columns();
        let connection = store.connection();
        connection.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS {table} (
                source_id TEXT NOT NULL, operation_id TEXT NOT NULL, {column} TEXT NOT NULL,
                PRIMARY KEY (source_id, operation_id)
            );"
        ))?;
        let inserted = connection.execute(
            &format!(
                "INSERT INTO {table} (source_id, operation_id, {column})
                VALUES (?1, ?2, ?3) ON CONFLICT(source_id, operation_id) DO NOTHING"
            ),
            params![source.id.to_string(), id.to_string(), digest],
        )?;
        if inserted == 0
            && matches!(self, Self::VerifiedWrite)
            && self.digest(store, source, id)?.as_ref() != Some(&digest)
        {
            return Err(Error::InvalidObject);
        }
        Ok(())
    }

    fn digest(self, store: &Store, source: &Source, id: Uuid) -> Result<Option<String>, Error> {
        let (table, column) = self.columns();
        let connection = store.connection();
        let initialized: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1)",
            [table],
            |row| row.get(0),
        )?;
        if !initialized {
            return Ok(None);
        }
        Ok(connection
            .query_row(
                &format!("SELECT {column} FROM {table} WHERE source_id = ?1 AND operation_id = ?2"),
                params![source.id.to_string(), id.to_string()],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub(super) fn read<T: DeserializeOwned>(
        self,
        store: &Store,
        source: &Source,
        id: Uuid,
    ) -> Result<Option<T>, Error> {
        let Some(digest) = self.digest(store, source, id)? else { return Ok(None) };
        Ok(Some(serde_json::from_slice(&store.object(&digest)?)?))
    }
}
