//! 工作区同步配置和不可变内容对象。

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use notora_core::{
    NoteId, WORKSPACE_METADATA_DIRECTORY_NAME, Workspace, WorkspaceError, WorkspaceId,
};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const SYNC_DIRECTORY: &str = "sync";
const DATABASE_FILE: &str = "state.sqlite3";
const OBJECTS_DIRECTORY: &str = "objects";
const WRITER_LOCK: &str = "writer.lock";
const CONNECTION_LOCK: &str = "connection.lock";
const SCHEMA_VERSION: i64 = 2;
const DATABASE_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("同步存储读写失败：{0}")]
    Io(#[from] io::Error),
    #[error("同步数据库操作失败：{0}")]
    Database(#[from] rusqlite::Error),
    #[error("同步记录格式无效：{0}")]
    Record(#[from] serde_json::Error),
    #[error("同步路径无效：{0}")]
    Workspace(#[from] WorkspaceError),
    #[error("同步数据库属于其他工作区或需要更新的 Notora 版本")]
    ForeignStore,
    #[error("此工作区已有同步任务在运行")]
    WriterBusy,
    #[error("同步对象摘要无效或文件已损坏")]
    InvalidObject,
    #[error("同步目录不是工作区内独立的普通目录")]
    InvalidDirectory,
    #[error("同步目录与另一笔记本的目录交叠")]
    OverlappingMapping,
    #[error("连接已切换，请重新打开同步设置")]
    InactiveSource,
    #[error("连接配置无效")]
    InvalidSource,
    #[error("映射与预览时不同，请再次预览")]
    StaleMapping,
    #[error("写回批准代际或发送标记已变化")]
    StaleWritebackState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub id: Uuid,
    pub server: String,
    pub account: String,
}

/// Identifies one continuous activation of a source in this workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceActivation {
    pub source: Source,
    pub generation: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mapping {
    pub notebook_id: String,
    /// An empty relative path maps the notebook to the workspace root.
    pub directory: PathBuf,
}

impl Mapping {
    pub fn contains_note_path(&self, path: &Path) -> bool {
        !path.as_os_str().is_empty()
            && path.starts_with(&self.directory)
            && is_ordinary_workspace_path(path)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LegacyDecision {
    ImportSeparately,
    Ignore,
}

pub struct Store {
    connection: Connection,
    directory: PathBuf,
    workspace: Workspace,
}

pub struct WriterLease {
    _file: File,
    directory: PathBuf,
}

/// Serializes a connection change with its associated OS credential update.
pub struct ConnectionChange<'a> {
    store: &'a Store,
    _lock: File,
}

impl ConnectionChange<'_> {
    pub fn select_source_activation(
        &self,
        server: &str,
        account: &str,
    ) -> Result<SourceActivation, Error> {
        self.store.select_source_during_change(server, account)
    }

    pub fn disconnect_activation(&self, activation: &SourceActivation) -> Result<(), Error> {
        self.disconnect_activation_with_preparation(activation, |_| ())
    }

    /// Runs local preparation after acquiring the writer lease, before deactivation commits.
    pub fn disconnect_activation_with_preparation<T>(
        &self,
        activation: &SourceActivation,
        prepare: impl FnOnce(&Source) -> T,
    ) -> Result<T, Error> {
        let _lease = self.store.acquire_writer()?;
        self.store.require_activation(activation)?;
        let prepared = prepare(&activation.source);
        self.store.disconnect_source(&activation.source)?;
        Ok(prepared)
    }
}

impl Store {
    pub fn open(workspace: &Workspace) -> Result<Self, Error> {
        let metadata = workspace.metadata_directory();
        ensure_plain_path(metadata, PathKind::Directory)?;
        let directory = metadata.join(SYNC_DIRECTORY);
        ensure_directory(&directory)?;
        let database = directory.join(DATABASE_FILE);
        ensure_plain_path(&database, PathKind::File)?;
        let connection = Connection::open(database)?;
        connection.busy_timeout(DATABASE_BUSY_TIMEOUT)?;
        let transaction = connection.unchecked_transaction()?;
        initialize_schema(&transaction, workspace.manifest().workspace_id)?;
        transaction.commit()?;
        Ok(Self { connection, directory, workspace: workspace.clone() })
    }

    pub fn exists(workspace: &Workspace) -> bool {
        workspace.metadata_directory().join(SYNC_DIRECTORY).join(DATABASE_FILE).is_file()
    }

    pub fn acquire_writer(&self) -> Result<WriterLease, Error> {
        acquire_writer_at(&self.directory)
    }

    pub fn begin_connection_change(&self) -> Result<ConnectionChange<'_>, Error> {
        let lock = acquire_workspace_lock(&self.directory, CONNECTION_LOCK)?;
        Ok(ConnectionChange { store: self, _lock: lock })
    }

    pub(crate) fn require_writer_lease(&self, lease: &WriterLease) -> Result<(), Error> {
        if lease.directory != self.directory {
            return Err(Error::ForeignStore);
        }
        Ok(())
    }

    /// Suspend every source when the workspace catalog is being restored or rebuilt.
    pub fn hold_writeback_for_catalog_recovery(workspace: &Workspace) -> Result<(), Error> {
        let metadata = workspace.metadata_directory();
        let directory = metadata.join(SYNC_DIRECTORY);
        let database = directory.join(DATABASE_FILE);
        match fs::symlink_metadata(&database) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
            Ok(_) => {}
        }
        ensure_plain_path(metadata, PathKind::Directory)?;
        ensure_plain_path(&directory, PathKind::Directory)?;
        ensure_plain_path(&database, PathKind::File)?;
        let _lease = acquire_writer_at(&directory)?;
        let connection = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        connection.busy_timeout(DATABASE_BUSY_TIMEOUT)?;
        let transaction = Transaction::new_unchecked(&connection, TransactionBehavior::Immediate)?;
        initialize_schema(&transaction, workspace.manifest().workspace_id)?;
        crate::write_recovery::hold_all_for_catalog_recovery(&transaction)?;
        transaction.commit()?;
        Ok(())
    }

    pub fn active_source(&self) -> Result<Option<Source>, Error> {
        self.connection
            .query_row("SELECT id, server, account FROM sources WHERE active = 1", [], read_source)
            .optional()
            .map_err(Error::from)
    }

    pub fn active_source_activation(&self) -> Result<Option<SourceActivation>, Error> {
        read_active_source_activation(&self.connection)
    }

    /// Local identities reserved by active or archived bindings outside this source.
    pub fn notes_bound_to_other_sources(&self, source: &Source) -> Result<HashSet<NoteId>, Error> {
        let mut statement = self.connection.prepare(
            "SELECT note_id FROM bindings WHERE source_id <> ?1
             UNION
             SELECT detached.note_id FROM detached_bindings AS detached
             WHERE detached.source_id <> ?1 AND NOT EXISTS (
                 SELECT 1 FROM bindings AS current_binding
                 WHERE current_binding.source_id = ?1 AND current_binding.note_id = detached.note_id
             )",
        )?;
        let rows = statement.query_map([source.id.to_string()], |row| read_note_id(row, 0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn select_source(&self, server: &str, account: &str) -> Result<Source, Error> {
        self.select_source_activation(server, account).map(|activation| activation.source)
    }

    pub fn select_source_activation(
        &self,
        server: &str,
        account: &str,
    ) -> Result<SourceActivation, Error> {
        self.begin_connection_change()?.select_source_activation(server, account)
    }

    fn select_source_during_change(
        &self,
        server: &str,
        account: &str,
    ) -> Result<SourceActivation, Error> {
        let server = normalize_server(server)?;
        let account = account.trim();
        if account.is_empty() || account.chars().any(char::is_control) {
            return Err(Error::InvalidSource);
        }
        let _lease = self.acquire_writer()?;
        let transaction = self.connection.unchecked_transaction()?;
        let inactive = transaction
            .query_row(
                "SELECT id, server, account FROM sources
                 WHERE server = ?1 AND account = ?2 AND active = 0",
                params![server, account],
                read_source,
            )
            .optional()?;
        if let Some(inactive) = inactive {
            crate::write_recovery::hold_source_writeback(&transaction, &inactive)?;
        }
        transaction.execute(
            "UPDATE sources SET active = 0 WHERE active = 1 AND (server <> ?1 OR account <> ?2)",
            params![server, account],
        )?;
        transaction.execute(
            "INSERT INTO sources (id, server, account, active) VALUES (?1, ?2, ?3, 1)
             ON CONFLICT(server, account) DO UPDATE SET active = 1",
            params![Uuid::new_v4().to_string(), server, account],
        )?;
        let activation =
            read_active_source_activation(&transaction)?.ok_or(Error::InactiveSource)?;
        transaction.commit()?;
        Ok(activation)
    }

    pub fn disconnect(&self, source: &Source) -> Result<(), Error> {
        let _change = self.begin_connection_change()?;
        let _lease = self.acquire_writer()?;
        self.require_active(source)?;
        self.disconnect_source(source)
    }

    pub fn disconnect_activation(&self, activation: &SourceActivation) -> Result<(), Error> {
        self.begin_connection_change()?.disconnect_activation(activation)
    }

    fn disconnect_source(&self, source: &Source) -> Result<(), Error> {
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        crate::write_recovery::hold_source_writeback(&transaction, source)?;
        transaction
            .execute("UPDATE sources SET active = 0 WHERE id = ?1", [source.id.to_string()])?;
        transaction.commit()?;
        Ok(())
    }

    pub fn mappings(&self, source: &Source) -> Result<Vec<Mapping>, Error> {
        let mut statement = self.connection.prepare(
            "SELECT notebook_id, directory FROM mappings WHERE source_id = ?1 ORDER BY notebook_id",
        )?;
        let mappings = statement.query_map([source.id.to_string()], |row| {
            Ok(Mapping {
                notebook_id: row.get(0)?,
                directory: PathBuf::from(row.get::<_, String>(1)?),
            })
        })?;
        Ok(mappings.collect::<Result<_, _>>()?)
    }

    /// Returns whether the selected notebooks or destination directories changed.
    pub fn save_mapping(&self, source: &Source, mapping: &Mapping) -> Result<bool, Error> {
        let _lease = self.acquire_writer()?;
        self.require_active(source)?;
        let existing_mappings = self.mappings(source)?;
        self.save_mapping_with_lease(source, mapping, &existing_mappings)
    }

    /// Selects the sole notebook for a source without replacing a previously selected mapping.
    pub fn select_root_mapping(&self, source: &Source, notebook_id: &str) -> Result<bool, Error> {
        let _lease = self.acquire_writer()?;
        self.require_active(source)?;
        let mapping = Mapping { notebook_id: notebook_id.to_owned(), directory: PathBuf::new() };
        let existing = self.mappings(source)?;
        if !existing.is_empty() && existing.as_slice() != std::slice::from_ref(&mapping) {
            return Err(Error::OverlappingMapping);
        }
        self.save_mapping_with_lease(source, &mapping, &existing)
    }

    /// Replaces the expected sole root mapping without discarding local notes or bindings.
    pub fn switch_root_mapping(
        &self,
        source: &Source,
        expected_notebook_id: &str,
        notebook_id: &str,
    ) -> Result<bool, Error> {
        let lease = self.acquire_writer()?;
        self.switch_root_mapping_locked(source, expected_notebook_id, notebook_id, &lease)
    }

    /// Switches the mapping while keeping earlier checks under the same writer lease.
    pub fn switch_root_mapping_locked(
        &self,
        source: &Source,
        expected_notebook_id: &str,
        notebook_id: &str,
        lease: &WriterLease,
    ) -> Result<bool, Error> {
        self.require_writer_lease(lease)?;
        self.require_active(source)?;
        let existing = self.mappings(source)?;
        let [previous] = existing.as_slice() else {
            return Err(Error::OverlappingMapping);
        };
        if previous.notebook_id != expected_notebook_id
            || !previous.directory.as_os_str().is_empty()
        {
            return Err(Error::OverlappingMapping);
        }
        if previous.notebook_id == notebook_id {
            return Ok(false);
        }
        self.validate_mapping_path(&previous.directory)?;
        let transaction = self.connection.unchecked_transaction()?;
        let source_id = source.id.to_string();
        delete_mapping(&transaction, &source_id, expected_notebook_id)?;
        transaction.execute(
            "INSERT INTO mappings (source_id, notebook_id, directory) VALUES (?1, ?2, '')",
            params![source_id, notebook_id],
        )?;
        invalidate_mapping_review(&transaction, source)?;
        crate::write_recovery::hold_source_writeback(&transaction, source)?;
        transaction.commit()?;
        Ok(true)
    }

    fn save_mapping_with_lease(
        &self,
        source: &Source,
        mapping: &Mapping,
        existing_mappings: &[Mapping],
    ) -> Result<bool, Error> {
        let destination = self.validate_mapping_path(&mapping.directory)?;
        for existing in existing_mappings {
            if existing.notebook_id == mapping.notebook_id {
                continue;
            }
            let other = self.validate_mapping_path(&existing.directory)?;
            if paths_overlap(&destination, &other) {
                return Err(Error::OverlappingMapping);
            }
        }
        let directory = mapping.directory.to_str().ok_or(Error::InvalidDirectory)?;
        let transaction = self.connection.unchecked_transaction()?;
        let changed = transaction.execute(
            "INSERT INTO mappings (source_id, notebook_id, directory) VALUES (?1, ?2, ?3)
             ON CONFLICT(source_id, notebook_id) DO UPDATE SET directory = excluded.directory
             WHERE mappings.directory <> excluded.directory",
            params![source.id.to_string(), mapping.notebook_id, directory],
        )? > 0;
        if changed {
            invalidate_mapping_review(&transaction, source)?;
        }
        transaction.commit()?;
        Ok(changed)
    }

    /// Returns whether an existing mapping was removed.
    pub fn remove_mapping(&self, source: &Source, notebook_id: &str) -> Result<bool, Error> {
        let lease = self.acquire_writer()?;
        self.remove_mapping_locked(source, notebook_id, &lease)
    }

    /// Removes a mapping while keeping earlier checks under the same writer lease.
    pub fn remove_mapping_locked(
        &self,
        source: &Source,
        notebook_id: &str,
        lease: &WriterLease,
    ) -> Result<bool, Error> {
        self.require_writer_lease(lease)?;
        self.require_active(source)?;
        let transaction = self.connection.unchecked_transaction()?;
        let changed = delete_mapping(&transaction, &source.id.to_string(), notebook_id)?;
        if changed {
            invalidate_mapping_review(&transaction, source)?;
        }
        transaction.commit()?;
        Ok(changed)
    }

    pub fn automatic(&self, source: &Source) -> Result<bool, Error> {
        Ok(self.connection.query_row(
            "SELECT automatic FROM sources WHERE id = ?1",
            [source.id.to_string()],
            |row| row.get(0),
        )?)
    }

    pub fn set_automatic(&self, source: &Source, automatic: bool) -> Result<(), Error> {
        let _lease = self.acquire_writer()?;
        self.require_active(source)?;
        self.connection.execute(
            "UPDATE sources SET automatic = ?1 WHERE id = ?2",
            params![automatic, source.id.to_string()],
        )?;
        Ok(())
    }

    pub fn mappings_reviewed(&self, source: &Source) -> Result<bool, Error> {
        Ok(self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM mapping_review WHERE source_id = ?1)",
            [source.id.to_string()],
            |row| row.get(0),
        )?)
    }

    pub fn confirm_mappings(&self, source: &Source, expected: &[Mapping]) -> Result<(), Error> {
        let lease = self.acquire_writer()?;
        self.confirm_mappings_locked(source, expected, &lease)
    }

    pub fn confirm_mappings_locked(
        &self,
        source: &Source,
        expected: &[Mapping],
        lease: &WriterLease,
    ) -> Result<(), Error> {
        self.confirm_first_sync(source, expected, lease, None)
    }

    /// Upload-only confirmation must not schedule an immediate background download.
    pub fn confirm_upload_only_locked(
        &self,
        source: &Source,
        expected: &[Mapping],
        lease: &WriterLease,
    ) -> Result<(), Error> {
        self.confirm_first_sync(source, expected, lease, Some(false))
    }

    fn confirm_first_sync(
        &self,
        source: &Source,
        expected: &[Mapping],
        lease: &WriterLease,
        automatic: Option<bool>,
    ) -> Result<(), Error> {
        self.require_writer_lease(lease)?;
        self.require_active(source)?;
        if self.mappings(source)? != expected {
            return Err(Error::StaleMapping);
        }
        let transaction = self.connection.unchecked_transaction()?;
        let inserted = transaction
            .execute("INSERT OR IGNORE INTO mapping_review VALUES (?1)", [source.id.to_string()])?;
        if inserted > 0 {
            if let Some(automatic) = automatic {
                transaction.execute(
                    "UPDATE sources SET automatic = ?1 WHERE id = ?2",
                    params![automatic, source.id.to_string()],
                )?;
            }
            clear_last_success(&transaction, source)?;
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn last_success(&self, source: &Source) -> Result<Option<std::time::SystemTime>, Error> {
        let saved: Option<u64> = self
            .connection
            .query_row(
                "SELECT success_seconds FROM run_status JOIN mapping_review USING (source_id)
                 WHERE source_id = ?1",
                [source.id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        Ok(saved
            .and_then(|seconds| std::time::UNIX_EPOCH.checked_add(Duration::from_secs(seconds))))
    }

    pub fn record_success(
        &self,
        lease: &WriterLease,
        source: &Source,
        now: std::time::SystemTime,
    ) -> Result<(), Error> {
        self.require_writer_lease(lease)?;
        self.require_active(source)?;
        let seconds =
            now.duration_since(std::time::UNIX_EPOCH).map_err(io::Error::other)?.as_secs();
        self.connection.execute(
            "INSERT INTO run_status VALUES (?1, ?2)
             ON CONFLICT(source_id) DO UPDATE SET success_seconds = excluded.success_seconds",
            params![source.id.to_string(), seconds],
        )?;
        Ok(())
    }

    pub fn set_legacy_decision(
        &self,
        source: &Source,
        object_id: &str,
        decision: LegacyDecision,
    ) -> Result<(), Error> {
        let _lease = self.acquire_writer()?;
        self.require_active(source)?;
        let decision = match decision {
            LegacyDecision::ImportSeparately => "import",
            LegacyDecision::Ignore => "ignore",
        };
        self.connection.execute(
            "INSERT INTO legacy_decisions VALUES (?1, ?2, ?3)
             ON CONFLICT(source_id, object_id) DO UPDATE SET decision = excluded.decision",
            params![source.id.to_string(), object_id, decision],
        )?;
        Ok(())
    }

    pub fn legacy_decision(
        &self,
        source: &Source,
        object_id: &str,
    ) -> Result<Option<LegacyDecision>, Error> {
        let decision: Option<String> = self
            .connection
            .query_row(
                "SELECT decision FROM legacy_decisions WHERE source_id = ?1 AND object_id = ?2",
                params![source.id.to_string(), object_id],
                |row| row.get(0),
            )
            .optional()?;
        match decision.as_deref() {
            Some("import") => Ok(Some(LegacyDecision::ImportSeparately)),
            Some("ignore") => Ok(Some(LegacyDecision::Ignore)),
            Some(_) => Err(Error::InvalidSource),
            None => Ok(None),
        }
    }

    pub fn validate_mapping_path(&self, path: &Path) -> Result<PathBuf, Error> {
        if path.as_os_str().is_empty() {
            let root = self.workspace.root();
            if fs::canonicalize(root)? != root {
                return Err(Error::InvalidDirectory);
            }
            ensure_plain_path(root, PathKind::Directory)?;
            return Ok(root.to_path_buf());
        }
        if !is_ordinary_workspace_path(path) {
            return Err(Error::InvalidDirectory);
        }
        let absolute = self.workspace.resolve_relative_path(path)?;
        if absolute != self.workspace.root().join(path) {
            return Err(Error::InvalidDirectory);
        }
        ensure_plain_path(&absolute, PathKind::Directory)?;
        Ok(absolute)
    }

    pub fn put_object(&self, bytes: &[u8]) -> Result<String, Error> {
        let mut pending = self.stage_object()?;
        pending.write_all(bytes)?;
        self.commit_object(pending).map(|(digest, _)| digest)
    }

    pub(crate) fn text_object(&self, digest: &str) -> Result<String, Error> {
        String::from_utf8(self.object(digest)?).map_err(|_| Error::InvalidObject)
    }

    pub fn object(&self, digest: &str) -> Result<Vec<u8>, Error> {
        let mut bytes = Vec::new();
        self.copy_object(digest, &mut bytes)?;
        Ok(bytes)
    }

    /// Check whether an archive has a candidate to verify before materializing it.
    pub fn object_is_cached(&self, digest: &str, size: u64) -> bool {
        self.object_path(digest)
            .ok()
            .and_then(|path| fs::symlink_metadata(path).ok())
            .is_some_and(|metadata| metadata.is_file() && metadata.len() == size)
    }

    pub(crate) fn stage_object(&self) -> Result<tempfile::NamedTempFile, Error> {
        let directory = self.directory.join(OBJECTS_DIRECTORY);
        ensure_directory(&directory)?;
        Ok(tempfile::NamedTempFile::new_in(directory)?)
    }

    pub(crate) fn commit_object(
        &self,
        pending: tempfile::NamedTempFile,
    ) -> Result<(String, u64), Error> {
        pending.as_file().sync_all()?;
        let mut reader = pending.reopen()?;
        let (digest, size) = digest_reader(&mut reader, &mut io::sink())?;
        let directory = self.directory.join(OBJECTS_DIRECTORY);
        match pending.persist_noclobber(directory.join(&digest)) {
            Ok(_) => sync_directory(&directory)?,
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                self.copy_object(&digest, &mut io::sink())?;
            }
            Err(error) => return Err(Error::Io(error.error)),
        }
        Ok((digest, size))
    }

    pub(crate) fn copy_object(
        &self,
        digest: &str,
        destination: &mut dyn Write,
    ) -> Result<u64, Error> {
        let path = self.object_path(digest)?;
        let (actual, size) = digest_reader(&mut File::open(path)?, destination)?;
        if actual != digest {
            return Err(Error::InvalidObject);
        }
        Ok(size)
    }

    fn object_path(&self, digest: &str) -> Result<PathBuf, Error> {
        if !valid_digest(digest) {
            return Err(Error::InvalidObject);
        }
        let directory = self.directory.join(OBJECTS_DIRECTORY);
        ensure_plain_path(&directory, PathKind::Directory)?;
        let path = directory.join(digest);
        ensure_plain_path(&path, PathKind::File)?;
        Ok(path)
    }

    pub fn require_active(&self, source: &Source) -> Result<(), Error> {
        if self.active_source()?.as_ref() == Some(source) {
            Ok(())
        } else {
            Err(Error::InactiveSource)
        }
    }

    pub fn require_activation(&self, activation: &SourceActivation) -> Result<(), Error> {
        if self.active_source_activation()?.as_ref() != Some(activation) {
            return Err(Error::InactiveSource);
        }
        Ok(())
    }

    pub(crate) fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    pub(crate) fn connection(&self) -> &Connection {
        &self.connection
    }
}

fn delete_mapping(
    connection: &Connection,
    source_id: &str,
    notebook_id: &str,
) -> Result<bool, Error> {
    Ok(connection.execute(
        "DELETE FROM mappings WHERE source_id = ?1 AND notebook_id = ?2",
        params![source_id, notebook_id],
    )? > 0)
}

fn invalidate_mapping_review(connection: &Connection, source: &Source) -> Result<(), Error> {
    connection
        .execute("DELETE FROM mapping_review WHERE source_id = ?1", [source.id.to_string()])?;
    clear_last_success(connection, source)
}

fn clear_last_success(connection: &Connection, source: &Source) -> Result<(), Error> {
    connection.execute("DELETE FROM run_status WHERE source_id = ?1", [source.id.to_string()])?;
    Ok(())
}

fn acquire_writer_at(directory: &Path) -> Result<WriterLease, Error> {
    let file = acquire_workspace_lock(directory, WRITER_LOCK)?;
    Ok(WriterLease { _file: file, directory: directory.to_path_buf() })
}

fn acquire_workspace_lock(directory: &Path, filename: &str) -> Result<File, Error> {
    let path = directory.join(filename);
    ensure_plain_path(&path, PathKind::File)?;
    let file = OpenOptions::new().write(true).create(true).truncate(false).open(path)?;
    file.try_lock().map_err(|error| match error {
        TryLockError::WouldBlock => Error::WriterBusy,
        TryLockError::Error(error) => Error::Io(error),
    })?;
    Ok(file)
}

fn initialize_schema(transaction: &Transaction<'_>, workspace: WorkspaceId) -> Result<(), Error> {
    transaction.execute_batch(
        "CREATE TABLE IF NOT EXISTS sync_workspace (workspace_id TEXT PRIMARY KEY, schema_version INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS sources (
            id TEXT PRIMARY KEY, server TEXT NOT NULL, account TEXT NOT NULL,
            active INTEGER NOT NULL, automatic INTEGER NOT NULL DEFAULT 1, UNIQUE(server, account)
         );
         CREATE UNIQUE INDEX IF NOT EXISTS one_active_source ON sources(active) WHERE active = 1;
         CREATE TABLE IF NOT EXISTS mappings (
            source_id TEXT NOT NULL, notebook_id TEXT NOT NULL, directory TEXT NOT NULL,
            PRIMARY KEY(source_id, notebook_id)
         );
         CREATE TABLE IF NOT EXISTS mapping_review (source_id TEXT PRIMARY KEY);
         CREATE TABLE IF NOT EXISTS run_status (source_id TEXT PRIMARY KEY, success_seconds INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS legacy_decisions (
            source_id TEXT NOT NULL, object_id TEXT NOT NULL, decision TEXT NOT NULL,
            PRIMARY KEY(source_id, object_id)
         );
         CREATE TABLE IF NOT EXISTS bindings (
            source_id TEXT NOT NULL, object_id TEXT NOT NULL, note_id TEXT NOT NULL UNIQUE,
            baseline TEXT NOT NULL, PRIMARY KEY(source_id, object_id)
         );
         CREATE TABLE IF NOT EXISTS detached_bindings (
            source_id TEXT NOT NULL, object_id TEXT NOT NULL, note_id TEXT NOT NULL,
            version TEXT NOT NULL, local_path TEXT NOT NULL, baseline TEXT NOT NULL,
            PRIMARY KEY(source_id, object_id)
         );
         CREATE TABLE IF NOT EXISTS detached_publications (
            source_id TEXT NOT NULL, object_id TEXT NOT NULL, record TEXT NOT NULL,
            PRIMARY KEY(source_id, object_id)
         );
         CREATE TABLE IF NOT EXISTS detach_link_repairs (
            source_id TEXT NOT NULL, object_id TEXT NOT NULL, record TEXT NOT NULL,
            PRIMARY KEY(source_id, object_id)
         );
         CREATE TABLE IF NOT EXISTS intents (
            source_id TEXT NOT NULL, object_id TEXT NOT NULL, record TEXT NOT NULL,
            PRIMARY KEY(source_id, object_id)
         );
         CREATE TABLE IF NOT EXISTS restored_merge_resources (
            source_id TEXT NOT NULL, object_id TEXT NOT NULL, note_id TEXT NOT NULL,
            relative_path TEXT NOT NULL, record TEXT NOT NULL,
            PRIMARY KEY(source_id, object_id, note_id, relative_path)
         );
         CREATE TABLE IF NOT EXISTS conflicts (
            source_id TEXT NOT NULL, object_id TEXT NOT NULL, record TEXT NOT NULL,
            PRIMARY KEY(source_id, object_id)
         );",
    )?;
    let expected = (workspace.to_string(), SCHEMA_VERSION);
    let stored = transaction
        .query_row("SELECT workspace_id, schema_version FROM sync_workspace", [], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .optional()?;
    match stored {
        Some((owner, version))
            if owner != expected.0 || !(1..=SCHEMA_VERSION).contains(&version) =>
        {
            return Err(Error::ForeignStore);
        }
        Some((_, version)) if version < SCHEMA_VERSION => {
            transaction
                .execute("UPDATE sync_workspace SET schema_version = ?1", [SCHEMA_VERSION])?;
        }
        Some(_) => {}
        None => {
            transaction.execute(
                "INSERT INTO sync_workspace VALUES (?1, ?2)",
                params![expected.0, expected.1],
            )?;
        }
    }
    initialize_source_activations(transaction)?;
    crate::conflict::initialize_schema(transaction)?;
    crate::engine::initialize_conflict_copy_schema(transaction)?;
    crate::write_settings::initialize_schema(transaction)?;
    crate::write_recovery::initialize_schema(transaction)?;
    Ok(())
}

fn initialize_source_activations(transaction: &Transaction<'_>) -> Result<(), Error> {
    transaction.execute_batch(
        "CREATE TABLE IF NOT EXISTS source_activations (
            source_id TEXT PRIMARY KEY, generation TEXT NOT NULL
         );
         CREATE TRIGGER IF NOT EXISTS record_inserted_source_activation
         AFTER INSERT ON sources WHEN NEW.active = 1 BEGIN
            INSERT INTO source_activations VALUES (NEW.id, hex(randomblob(16)));
         END;
         CREATE TRIGGER IF NOT EXISTS record_updated_source_activation
         AFTER UPDATE OF active ON sources WHEN OLD.active = 0 AND NEW.active = 1 BEGIN
            INSERT INTO source_activations VALUES (NEW.id, hex(randomblob(16)))
            ON CONFLICT(source_id) DO UPDATE SET generation = excluded.generation;
         END;
         INSERT INTO source_activations
         SELECT sources.id, hex(randomblob(16)) FROM sources
         WHERE sources.active = 1 AND NOT EXISTS (
            SELECT 1 FROM source_activations WHERE source_id = sources.id
         );",
    )?;
    Ok(())
}

fn read_active_source_activation(
    connection: &Connection,
) -> Result<Option<SourceActivation>, Error> {
    Ok(connection
        .query_row(
            "SELECT sources.id, server, account, generation FROM sources
             LEFT JOIN source_activations ON source_activations.source_id = sources.id
             WHERE sources.active = 1",
            [],
            |row| {
                Ok(SourceActivation { source: read_source(row)?, generation: read_uuid(row, 3)? })
            },
        )
        .optional()?)
}

fn normalize_server(server: &str) -> Result<String, Error> {
    let url = url::Url::parse(server).map_err(|_| Error::InvalidSource)?;
    if url.scheme() != "https"
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(Error::InvalidSource);
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

pub(crate) fn read_source(row: &rusqlite::Row<'_>) -> rusqlite::Result<Source> {
    Ok(Source { id: read_uuid(row, 0)?, server: row.get(1)?, account: row.get(2)? })
}

pub(crate) fn read_note_id(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<NoteId> {
    read_uuid(row, index).map(NoteId::from)
}

fn read_uuid(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<Uuid> {
    let value: String = row.get(index)?;
    Uuid::parse_str(&value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

fn paths_overlap(first: &Path, second: &Path) -> bool {
    let first = first.to_string_lossy().to_lowercase();
    let second = second.to_string_lossy().to_lowercase();
    Path::new(&first).starts_with(&second) || Path::new(&second).starts_with(&first)
}

fn is_ordinary_workspace_path(path: &Path) -> bool {
    !notora_core::scan::is_workspace_resource_path(path)
        && path.components().all(|component| {
            matches!(component, Component::Normal(name) if !name.eq_ignore_ascii_case(WORKSPACE_METADATA_DIRECTORY_NAME))
        })
}

pub(crate) fn valid_digest(digest: &str) -> bool {
    blake3::Hash::from_hex(digest).is_ok() && digest.bytes().all(|byte| !byte.is_ascii_uppercase())
}

pub(crate) enum PathKind {
    File,
    Directory,
}

pub(crate) fn ensure_plain_path(path: &Path, expected: PathKind) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if match expected {
                PathKind::File => metadata.is_file(),
                PathKind::Directory => metadata.is_dir(),
            } =>
        {
            Ok(())
        }
        Ok(_) => {
            Err(io::Error::new(io::ErrorKind::InvalidInput, "同步路径不是预期的普通文件或目录"))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

pub(crate) fn ensure_directory(path: &Path) -> io::Result<()> {
    ensure_plain_path(path, PathKind::Directory)?;
    match fs::create_dir(path) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            ensure_plain_path(path, PathKind::Directory)
        }
        result => result,
    }
}

pub(crate) fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

pub(crate) fn digest_reader(
    reader: &mut dyn Read,
    destination: &mut dyn Write,
) -> io::Result<(String, u64)> {
    let mut hasher = blake3::Hasher::new();
    let mut size = 0;
    let mut buffer = [0; 16 * 1024];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        size += read as u64;
        hasher.update(&buffer[..read]);
        destination.write_all(&buffer[..read])?;
    }
    Ok((hasher.finalize().to_hex().to_string(), size))
}
