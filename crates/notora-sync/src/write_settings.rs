//! Explicit per-mapping preferences. A preference is independent of server write eligibility.

use notora_core::NoteId;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::store::{Error, Mapping, Source, Store, WriterLease};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WritebackPreference {
    #[default]
    ReadOnly,
    Enabled,
    Paused,
}

impl Store {
    pub fn writeback_preference(
        &self,
        source: &Source,
        mapping: &Mapping,
    ) -> Result<WritebackPreference, Error> {
        self.require_active(source)?;
        let directory = mapping.directory.to_str().ok_or(Error::InvalidDirectory)?;
        let enabled: Option<bool> = self.connection().query_row(
            "SELECT settings.enabled FROM mappings AS mapped
             JOIN sources ON sources.id = mapped.source_id AND sources.active = 1
             LEFT JOIN mapping_write_settings AS settings
                ON settings.source_id = mapped.source_id AND settings.notebook_id = mapped.notebook_id
                AND settings.directory = mapped.directory
             WHERE mapped.source_id = ?1 AND mapped.notebook_id = ?2 AND mapped.directory = ?3",
            params![source.id.to_string(), mapping.notebook_id, directory],
            |row| row.get(0),
        ).optional()?.ok_or(Error::StaleMapping)?;
        Ok(match enabled {
            Some(true) => WritebackPreference::Enabled,
            Some(false) => WritebackPreference::Paused,
            None => WritebackPreference::ReadOnly,
        })
    }

    pub fn writeback_enabled(&self, source: &Source, mapping: &Mapping) -> Result<bool, Error> {
        self.writeback_preference(source, mapping)
            .map(|state| state == WritebackPreference::Enabled)
    }

    /// Enable the mapping and record the local differences that still require explicit approval.
    pub fn enable_writeback_with_existing(
        &self,
        source: &Source,
        mapping: &Mapping,
        existing: &[(NoteId, String)],
    ) -> Result<(), Error> {
        let lease = self.acquire_writer()?;
        self.enable_writeback_with_existing_locked(source, mapping, existing, &lease)
    }

    /// The caller holds the same workspace's writer lease while observing existing differences.
    pub(crate) fn enable_writeback_with_existing_locked(
        &self,
        source: &Source,
        mapping: &Mapping,
        existing: &[(NoteId, String)],
        _lease: &WriterLease,
    ) -> Result<(), Error> {
        let transaction =
            Transaction::new_unchecked(self.connection(), TransactionBehavior::Immediate)?;
        if self.writeback_enabled(source, mapping)? {
            return Ok(());
        }
        set_preference(&transaction, source, mapping, true)?;
        let source_id = source.id.to_string();
        let directory = mapping.directory.to_str().ok_or(Error::InvalidDirectory)?;
        transaction.execute(
            "DELETE FROM mapping_existing_writeback WHERE source_id = ?1 AND notebook_id = ?2",
            params![source_id, mapping.notebook_id],
        )?;
        {
            let mut insert = transaction.prepare(
                "INSERT INTO mapping_existing_writeback (source_id, notebook_id, directory, note_id, fingerprint)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for (note_id, fingerprint) in existing {
                insert.execute(params![
                    source_id,
                    mapping.notebook_id,
                    directory,
                    note_id.to_string(),
                    fingerprint
                ])?;
            }
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn matches_existing_writeback(
        &self,
        source: &Source,
        mapping: &Mapping,
        note_id: NoteId,
        fingerprint: &str,
    ) -> Result<bool, Error> {
        self.writeback_preference(source, mapping)?;
        let directory = mapping.directory.to_str().ok_or(Error::InvalidDirectory)?;
        Ok(self.connection().query_row(
            "SELECT EXISTS(SELECT 1 FROM mapping_existing_writeback AS existing
             JOIN sources ON sources.id = existing.source_id AND sources.active = 1
             WHERE existing.source_id = ?1 AND existing.notebook_id = ?2 AND existing.directory = ?3
                 AND existing.note_id = ?4 AND existing.fingerprint = ?5)",
            params![
                source.id.to_string(),
                mapping.notebook_id,
                directory,
                note_id.to_string(),
                fingerprint
            ],
            |row| row.get(0),
        )?)
    }

    /// Record an explicit choice. Pausing leaves existing bindings, objects, and outbox entries.
    pub fn set_writeback_enabled(
        &self,
        source: &Source,
        mapping: &Mapping,
        enabled: bool,
    ) -> Result<(), Error> {
        let _lease = self.acquire_writer()?;
        let preference = self.writeback_preference(source, mapping)?;
        if !enabled && preference != WritebackPreference::Enabled {
            return Ok(());
        }
        set_preference(self.connection(), source, mapping, enabled)
    }
}

fn set_preference(
    connection: &Connection,
    source: &Source,
    mapping: &Mapping,
    enabled: bool,
) -> Result<(), Error> {
    let directory = mapping.directory.to_str().ok_or(Error::InvalidDirectory)?;
    connection.execute(
        "INSERT INTO mapping_write_settings (source_id, notebook_id, directory, enabled)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (source_id, notebook_id) DO UPDATE SET
            directory = excluded.directory, enabled = excluded.enabled",
        params![source.id.to_string(), mapping.notebook_id, directory, enabled],
    )?;
    Ok(())
}

pub(crate) fn forget_existing_writeback(
    connection: &Connection,
    source_id: &str,
    notebook_id: &str,
    note_id: NoteId,
) -> Result<(), Error> {
    connection.execute(
        "DELETE FROM mapping_existing_writeback
         WHERE source_id = ?1 AND notebook_id = ?2 AND note_id = ?3",
        params![source_id, notebook_id, note_id.to_string()],
    )?;
    Ok(())
}

pub(crate) fn initialize_schema(connection: &Connection) -> Result<(), Error> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS mapping_write_settings (
            source_id TEXT NOT NULL, notebook_id TEXT NOT NULL, directory TEXT NOT NULL,
            enabled INTEGER NOT NULL CHECK (enabled IN (0, 1)),
            PRIMARY KEY (source_id, notebook_id)
         );
         CREATE TABLE IF NOT EXISTS mapping_existing_writeback (
            source_id TEXT NOT NULL,
            notebook_id TEXT NOT NULL,
            directory TEXT NOT NULL,
            note_id TEXT NOT NULL,
            fingerprint TEXT NOT NULL,
            PRIMARY KEY (source_id, notebook_id, directory, note_id)
         );
         CREATE TRIGGER IF NOT EXISTS clear_writeback_after_mapping_removal AFTER DELETE ON mappings
         BEGIN
            DELETE FROM mapping_write_settings
            WHERE source_id = OLD.source_id AND notebook_id = OLD.notebook_id;
         END;
         CREATE TRIGGER IF NOT EXISTS clear_writeback_after_mapping_relocation
         AFTER UPDATE OF directory ON mappings WHEN OLD.directory <> NEW.directory
         BEGIN
            DELETE FROM mapping_write_settings
            WHERE source_id = OLD.source_id AND notebook_id = OLD.notebook_id;
         END;
         CREATE TRIGGER IF NOT EXISTS clear_existing_writeback_after_mapping_removal AFTER DELETE ON mappings
         BEGIN
            DELETE FROM mapping_existing_writeback
            WHERE source_id = OLD.source_id AND notebook_id = OLD.notebook_id;
         END;
         CREATE TRIGGER IF NOT EXISTS clear_existing_writeback_after_mapping_relocation
         AFTER UPDATE OF directory ON mappings WHEN OLD.directory <> NEW.directory
         BEGIN
            DELETE FROM mapping_existing_writeback
            WHERE source_id = OLD.source_id AND notebook_id = OLD.notebook_id;
         END;
         CREATE TRIGGER IF NOT EXISTS pause_writeback_after_source_deactivation
         AFTER UPDATE OF active ON sources WHEN OLD.active = 1 AND NEW.active = 0
         BEGIN
            UPDATE mapping_write_settings SET enabled = 0 WHERE source_id = OLD.id AND enabled = 1;
         END;",
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use notora_core::{NoteId, Workspace};

    use super::*;
    use crate::outbox::{Change, ChangeKind, Outbox, SavedRevision};

    const SERVER: &str = "https://nas.example";
    const ACCOUNT: &str = "account";
    const NOTEBOOK: &str = "shared-notebook-id";
    const FIRST: &str = "fingerprint-before-enabling";
    const LATER: &str = "fingerprint-after-pausing";

    struct Fixture {
        _directory: tempfile::TempDir,
        workspace: Workspace,
        store: Store,
        source: Source,
        mapping: Mapping,
    }

    impl Fixture {
        fn new() -> Self {
            let directory = tempfile::tempdir().expect("创建临时工作区");
            let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
            let store = Store::open(&workspace).expect("打开同步存储");
            let source = store.select_source(SERVER, ACCOUNT).expect("选择同步来源");
            let mapping = Mapping { notebook_id: NOTEBOOK.into(), directory: "会议".into() };
            store.save_mapping(&source, &mapping).expect("保存笔记本映射");
            Self { _directory: directory, workspace, store, source, mapping }
        }

        fn enable(&self, note_id: NoteId, fingerprint: &str) {
            self.store
                .enable_writeback_with_existing(
                    &self.source,
                    &self.mapping,
                    &[(note_id, fingerprint.into())],
                )
                .expect("同时启用写回并记录指纹");
        }

        fn matches(&self, note_id: NoteId, fingerprint: &str) -> bool {
            self.store
                .matches_existing_writeback(&self.source, &self.mapping, note_id, fingerprint)
                .expect("读取已登记指纹")
        }
    }

    #[test]
    fn existing_fingerprints_survive_reopen_and_a_redundant_enable() {
        let fixture = Fixture::new();
        let note_id = NoteId::generate();
        fixture.enable(note_id, FIRST);
        fixture.enable(note_id, LATER);

        let reopened = Store::open(&fixture.workspace).expect("重开同步存储");
        assert!(reopened.writeback_enabled(&fixture.source, &fixture.mapping).expect("读取设置"));
        assert!(
            reopened
                .matches_existing_writeback(&fixture.source, &fixture.mapping, note_id, FIRST)
                .expect("前次启用的指纹仍在")
        );
        assert!(
            !reopened
                .matches_existing_writeback(&fixture.source, &fixture.mapping, note_id, LATER)
                .expect("重复启用没有重新登记")
        );
        assert!(
            !reopened
                .matches_existing_writeback(
                    &fixture.source,
                    &fixture.mapping,
                    NoteId::generate(),
                    FIRST
                )
                .expect("指纹只适用于原笔记")
        );
    }

    #[test]
    fn reopening_a_store_without_fingerprints_preserves_its_existing_preference() {
        let fixture = Fixture::new();
        fixture
            .store
            .set_writeback_enabled(&fixture.source, &fixture.mapping, true)
            .expect("旧版配置存在已启用映射");
        fixture
            .store
            .connection()
            .execute_batch(
                "DROP TRIGGER clear_existing_writeback_after_mapping_removal;
             DROP TRIGGER clear_existing_writeback_after_mapping_relocation;
             DROP TABLE mapping_existing_writeback;",
            )
            .expect("模拟添加指纹表之前的旧同步库");

        let reopened = Store::open(&fixture.workspace).expect("增量迁移同步库");
        let note_id = NoteId::generate();
        assert!(reopened.writeback_enabled(&fixture.source, &fixture.mapping).expect("保留旧偏好"));
        assert!(
            !reopened
                .matches_existing_writeback(&fixture.source, &fixture.mapping, note_id, FIRST)
                .expect("旧库的指纹表已准备好")
        );
        reopened
            .set_writeback_enabled(&fixture.source, &fixture.mapping, false)
            .expect("主动暂停迁移后的映射");
        reopened
            .enable_writeback_with_existing(
                &fixture.source,
                &fixture.mapping,
                &[(note_id, FIRST.into())],
            )
            .expect("重新启用时补录指纹");
        assert!(
            reopened
                .matches_existing_writeback(&fixture.source, &fixture.mapping, note_id, FIRST)
                .expect("新指纹已保存")
        );
    }

    #[test]
    fn reenable_after_pause_replaces_fingerprints_without_discarding_approved_work() {
        let fixture = Fixture::new();
        let note_id = NoteId::generate();
        fixture.enable(note_id, FIRST);
        let queue = Outbox::open(&fixture.store).expect("打开本地队列");
        let approved = queue
            .enqueue(
                &fixture.source,
                note_id,
                Change {
                    kind: ChangeKind::Create,
                    notebook_id: NOTEBOOK.into(),
                    base: None,
                    revision: SavedRevision {
                        title: "已批准笔记".into(),
                        markdown_digest: blake3::hash(b"approved").to_hex().to_string(),
                        attachments: vec![],
                    },
                },
            )
            .expect("持久化已经人工批准的笔记");
        fixture
            .store
            .set_writeback_enabled(&fixture.source, &fixture.mapping, false)
            .expect("主动暂停");
        assert!(fixture.matches(note_id, FIRST));

        fixture.enable(note_id, LATER);
        assert!(!fixture.matches(note_id, FIRST));
        assert!(fixture.matches(note_id, LATER));
        assert_eq!(queue.operations(&fixture.source).expect("读取队列"), [approved]);
    }

    #[test]
    fn fingerprints_are_cleared_when_a_mapping_moves_or_is_deleted() {
        let fixture = Fixture::new();
        let note_id = NoteId::generate();
        fixture.enable(note_id, FIRST);
        assert!(fixture.matches(note_id, FIRST));
        let moved = Mapping { directory: "另一个目录".into(), ..fixture.mapping.clone() };
        fixture.store.save_mapping(&fixture.source, &moved).expect("迁移映射");
        assert!(matches!(
            fixture.store.matches_existing_writeback(
                &fixture.source,
                &fixture.mapping,
                note_id,
                FIRST
            ),
            Err(Error::StaleMapping)
        ));
        fixture.store.save_mapping(&fixture.source, &fixture.mapping).expect("回到原目录");
        assert!(!fixture.matches(note_id, FIRST));

        fixture.enable(note_id, LATER);
        assert!(fixture.matches(note_id, LATER));
        fixture.store.remove_mapping(&fixture.source, NOTEBOOK).expect("删除映射");
        fixture.store.save_mapping(&fixture.source, &fixture.mapping).expect("重建同一映射");
        assert!(!fixture.matches(note_id, LATER));
    }

    #[test]
    fn changing_account_pauses_and_isolates_but_keeps_the_previous_fingerprints() {
        let fixture = Fixture::new();
        let note_id = NoteId::generate();
        fixture.enable(note_id, FIRST);
        let other = fixture.store.select_source(SERVER, "other").expect("切换账号");
        fixture.store.save_mapping(&other, &fixture.mapping).expect("同名远端笔记本映射");
        assert!(
            !fixture
                .store
                .matches_existing_writeback(&other, &fixture.mapping, note_id, FIRST)
                .expect("两种来源互不共享指纹")
        );
        assert!(matches!(
            fixture.store.matches_existing_writeback(
                &fixture.source,
                &fixture.mapping,
                note_id,
                FIRST
            ),
            Err(Error::InactiveSource)
        ));
        fixture
            .store
            .enable_writeback_with_existing(&other, &fixture.mapping, &[(note_id, LATER.into())])
            .expect("另一个账号独立启用");

        assert_eq!(
            fixture.store.select_source(SERVER, ACCOUNT).expect("恢复旧账号"),
            fixture.source
        );
        assert_eq!(
            fixture
                .store
                .writeback_preference(&fixture.source, &fixture.mapping)
                .expect("读取旧账号偏好"),
            WritebackPreference::Paused
        );
        assert!(fixture.matches(note_id, FIRST));
        assert!(!fixture.matches(note_id, LATER));
    }

    #[test]
    fn invalid_fingerprint_rows_leave_both_settings_and_the_existing_rows_unchanged() {
        let fixture = Fixture::new();
        let note_id = NoteId::generate();
        fixture.enable(note_id, FIRST);
        fixture
            .store
            .set_writeback_enabled(&fixture.source, &fixture.mapping, false)
            .expect("主动暂停");

        let duplicate = [(note_id, LATER.into()), (note_id, FIRST.into())];
        assert!(
            fixture
                .store
                .enable_writeback_with_existing(&fixture.source, &fixture.mapping, &duplicate)
                .is_err()
        );
        assert_eq!(
            fixture
                .store
                .writeback_preference(&fixture.source, &fixture.mapping)
                .expect("读取设置"),
            WritebackPreference::Paused
        );
        assert!(fixture.matches(note_id, FIRST));
        assert!(!fixture.matches(note_id, LATER));
    }
}
