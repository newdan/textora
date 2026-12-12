//! The portable half of writeback recovery authorization.

use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::store::{Error, Source, Store, WriterLease};

const CREATE_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS writeback_recovery_state (
        source_id TEXT NOT NULL PRIMARY KEY,
        approval_epoch TEXT NOT NULL,
        submission_marker TEXT
    );
";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WritebackState {
    pub approval_epoch: Uuid,
    pub submission_marker: Option<Uuid>,
}

impl Store {
    /// Read the state of a known source, including one that is currently inactive.
    pub fn writeback_state(&self, source: &Source) -> Result<Option<WritebackState>, Error> {
        self.connection().query_row(
            "SELECT recovery.approval_epoch, recovery.submission_marker
             FROM sources LEFT JOIN writeback_recovery_state AS recovery ON recovery.source_id = sources.id
             WHERE sources.id = ?1 AND sources.server = ?2 AND sources.account = ?3",
            params![source.id.to_string(), source.server, source.account],
            |row| {
                let Some(approval_epoch) = read_uuid(row, 0)? else { return Ok(None) };
                Ok(Some(WritebackState { approval_epoch, submission_marker: read_uuid(row, 1)? }))
            },
        ).optional()?.ok_or(Error::InvalidSource)
    }

    /// Invalidate earlier approvals and pause this source without changing existing work.
    pub fn hold_writeback_locked(
        &self,
        source: &Source,
        lease: &WriterLease,
    ) -> Result<WritebackState, Error> {
        self.require_writer_lease(lease)?;
        let transaction =
            Transaction::new_unchecked(self.connection(), TransactionBehavior::Immediate)?;
        let state = hold_source_writeback(&transaction, source)?;
        transaction.commit()?;
        Ok(state)
    }

    /// Compare the entire portable state before recording the next submission marker.
    pub fn record_write_marker_locked(
        &self,
        source: &Source,
        expected: &WritebackState,
        marker: Uuid,
        lease: &WriterLease,
    ) -> Result<WritebackState, Error> {
        self.require_writer_lease(lease)?;
        let transaction =
            Transaction::new_unchecked(self.connection(), TransactionBehavior::Immediate)?;
        self.require_active(source)?;
        let changed = transaction.execute(
            "UPDATE writeback_recovery_state SET submission_marker = ?1
             WHERE source_id = ?2 AND approval_epoch = ?3 AND submission_marker IS ?4",
            params![
                marker.to_string(),
                source.id.to_string(),
                expected.approval_epoch.to_string(),
                expected.submission_marker.map(|marker| marker.to_string()),
            ],
        )?;
        if changed != 1 {
            return Err(Error::StaleWritebackState);
        }
        transaction.commit()?;
        Ok(WritebackState {
            approval_epoch: expected.approval_epoch,
            submission_marker: Some(marker),
        })
    }
}

pub(crate) fn initialize_schema(connection: &Connection) -> Result<(), Error> {
    connection.execute_batch(CREATE_SCHEMA)?;
    Ok(())
}

pub(crate) fn hold_source_writeback(
    transaction: &Transaction<'_>,
    source: &Source,
) -> Result<WritebackState, Error> {
    let source_id = source.id.to_string();
    require_known_source(transaction, source, &source_id)?;
    let state = rotate_state(transaction, &source_id)?;
    transaction.execute(
        "UPDATE mapping_write_settings SET enabled = 0 WHERE source_id = ?1 AND enabled = 1",
        [&source_id],
    )?;
    Ok(state)
}

pub(crate) fn hold_all_for_catalog_recovery(transaction: &Transaction<'_>) -> Result<(), Error> {
    let source_ids = {
        let mut statement = transaction.prepare("SELECT id FROM sources")?;
        statement.query_map([], |row| row.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?
    };
    for source_id in source_ids {
        rotate_state(transaction, &source_id)?;
    }
    transaction.execute("UPDATE mapping_write_settings SET enabled = 0 WHERE enabled = 1", [])?;
    transaction.execute("DELETE FROM mapping_review", [])?;
    Ok(())
}

fn rotate_state(connection: &Connection, source_id: &str) -> Result<WritebackState, Error> {
    let approval_epoch = Uuid::new_v4();
    connection.execute(
        "INSERT INTO writeback_recovery_state (source_id, approval_epoch, submission_marker)
         VALUES (?1, ?2, NULL) ON CONFLICT(source_id) DO UPDATE SET
            approval_epoch = excluded.approval_epoch, submission_marker = NULL",
        params![source_id, approval_epoch.to_string()],
    )?;
    Ok(WritebackState { approval_epoch, submission_marker: None })
}

fn require_known_source(connection: &Connection, source: &Source, id: &str) -> Result<(), Error> {
    let known: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sources WHERE id = ?1 AND server = ?2 AND account = ?3)",
        params![id, source.server, source.account],
        |row| row.get(0),
    )?;
    if !known {
        return Err(Error::InvalidSource);
    }
    Ok(())
}

fn read_uuid(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<Uuid>> {
    row.get::<_, Option<String>>(index)?
        .map(|uuid| {
            Uuid::parse_str(&uuid).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(index, Type::Text, Box::new(error))
            })
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use notora_core::{NoteId, Workspace};

    use super::*;
    use crate::outbox::{Change, ChangeKind, Operation, Outbox, SavedRevision};
    use crate::store::Mapping;
    use crate::write_device::{WriteDevice, WriteReview};
    use crate::write_settings::WritebackPreference;

    const SERVER: &str = "https://nas.example";
    const BOOK: &str = "a-confirmed-notebook";

    struct Fixture {
        _directory: tempfile::TempDir,
        workspace: Workspace,
        store: Store,
        mapping: Mapping,
    }

    impl Fixture {
        fn new() -> Self {
            let directory = tempfile::tempdir().expect("创建工作区");
            let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
            let store = Store::open(&workspace).expect("打开同步存储");
            let mapping = Mapping { notebook_id: BOOK.into(), directory: "笔记".into() };
            Self { _directory: directory, workspace, store, mapping }
        }

        fn configure(&self, account: &str) -> Source {
            let source = self.store.select_source(SERVER, account).expect("选择账号");
            self.store.save_mapping(&source, &self.mapping).expect("保存映射");
            self.store
                .confirm_mappings(&source, std::slice::from_ref(&self.mapping))
                .expect("确认映射");
            self.store.set_writeback_enabled(&source, &self.mapping, true).expect("显式启用写回");
            source
        }

        fn queue(&self, source: &Source) -> Operation {
            let text = b"local draft";
            Outbox::open(&self.store)
                .expect("打开队列")
                .enqueue(
                    source,
                    NoteId::generate(),
                    Change {
                        kind: ChangeKind::Create,
                        notebook_id: self.mapping.notebook_id.clone(),
                        base: None,
                        revision: SavedRevision {
                            title: "已批准草稿".into(),
                            markdown_digest: self.store.put_object(text).expect("保存正文对象"),
                            attachments: vec![],
                        },
                    },
                )
                .expect("批准草稿")
        }

        fn with_marker(&self, source: &Source) -> WritebackState {
            let lease = self.store.acquire_writer().expect("取得写入租约");
            let held = self.store.hold_writeback_locked(source, &lease).expect("初始化批准代际");
            self.store
                .record_write_marker_locked(source, &held, Uuid::new_v4(), &lease)
                .expect("记录发送标记")
        }
    }

    #[test]
    fn hold_rotates_a_legacy_source_without_discarding_review_or_approved_work() {
        let fixture = Fixture::new();
        let source = fixture.configure("legacy");
        let queued = fixture.queue(&source);
        assert_eq!(fixture.store.writeback_state(&source).expect("未初始化的旧来源"), None);
        let lease = fixture.store.acquire_writer().expect("取得写入租约");
        let state = fixture.store.hold_writeback_locked(&source, &lease).expect("暂停来源写回");
        assert!(state.submission_marker.is_none());
        assert!(fixture.store.mappings_reviewed(&source).expect("旧映射审核仍有效"));
        assert_eq!(
            fixture.store.writeback_preference(&source, &fixture.mapping).expect("查询写回偏好"),
            WritebackPreference::Paused
        );
        let next = fixture.store.hold_writeback_locked(&source, &lease).expect("再次轮换代际");
        assert_ne!(next.approval_epoch, state.approval_epoch);
        assert_eq!(
            Outbox::open(&fixture.store)
                .expect("打开队列")
                .operations(&source)
                .expect("读取未变队列"),
            [queued]
        );
    }

    #[test]
    fn reconnecting_the_same_source_requires_review_of_its_preserved_queue() {
        let fixture = Fixture::new();
        let source = fixture.configure("disconnect-review");
        let original = fixture.with_marker(&source);
        fixture
            .store
            .set_writeback_enabled(&source, &fixture.mapping, true)
            .expect("映射在断开前允许写回");
        let draft = fixture.queue(&source);
        let queued = Outbox::open(&fixture.store)
            .expect("打开来源队列")
            .enqueue_for_mapping(&source, draft.note_id, draft.change, &fixture.mapping)
            .expect("按当前映射批准草稿");
        assert!(queued.can_submit_in_epoch(original.approval_epoch));

        fixture.store.disconnect(&source).expect("断开当前 NAS 连接");
        assert_eq!(fixture.store.active_source().expect("读取活动连接"), None);
        let reopened = Store::open(&fixture.workspace).expect("重开同步库");
        let reconnected =
            reopened.select_source(SERVER, &source.account).expect("重新连接同一来源");
        assert_eq!(reconnected, source);
        let after = reopened
            .writeback_state(&reconnected)
            .expect("读取写回核对记录")
            .expect("断开时已轮换写回状态");
        assert_ne!(after.approval_epoch, original.approval_epoch);
        assert!(after.submission_marker.is_none());
        assert_eq!(
            reopened
                .writeback_preference(&reconnected, &fixture.mapping)
                .expect("读取映射写回偏好"),
            WritebackPreference::Paused
        );
        assert_eq!(
            Outbox::open(&reopened)
                .expect("读取原队列")
                .operations(&reconnected)
                .expect("原批准的队列仍保留"),
            [queued]
        );
    }

    #[test]
    fn returning_to_a_source_requires_fresh_review_after_an_account_or_server_change() {
        for (server, account) in [(SERVER, "other"), ("https://other-nas.example", "writer")] {
            let fixture = Fixture::new();
            let source = fixture.configure("writer");
            let profile = tempfile::tempdir().expect("创建同机配置目录");
            let device = WriteDevice::new(profile.path().into());
            let WriteReview::Required(held) =
                device.prepare_review(&fixture.store, &source).expect("核对来源的初始写入资格")
            else {
                panic!("新设备需只读核对")
            };
            assert!(device.complete_review(&fixture.store, &source, held).expect("标记核对完成"));
            fixture
                .store
                .set_writeback_enabled(&source, &fixture.mapping, true)
                .expect("用户确认启用映射");
            let draft = fixture.queue(&source);
            let queued = Outbox::open(&fixture.store)
                .expect("打开来源队列")
                .enqueue_for_mapping(&source, draft.note_id, draft.change, &fixture.mapping)
                .expect("按当前映射批准草稿");
            assert!(queued.can_submit_in_epoch(held.approval_epoch));

            assert_eq!(
                fixture
                    .store
                    .select_source("https://NAS.EXAMPLE:443", &source.account)
                    .expect("同一连接重新认证"),
                source
            );
            assert_eq!(
                device.prepare_review(&fixture.store, &source).expect("同源验证"),
                WriteReview::Verified
            );
            let other = fixture.store.select_source(server, account).expect("切换账号或服务");
            assert_ne!(other.id, source.id);
            assert!(
                Outbox::open(&fixture.store)
                    .expect("打开新来源的队列")
                    .operations(&other)
                    .expect("查询新来源记录")
                    .is_empty()
            );

            let reopened = Store::open(&fixture.workspace).expect("重开同步库");
            let reconnected = reopened.select_source(SERVER, &source.account).expect("切回原来源");
            assert_eq!(reconnected, source);
            assert!(reopened.mappings_reviewed(&source).expect("原映射确认仍有效"));
            assert_eq!(
                reopened.writeback_preference(&source, &fixture.mapping).expect("查询原映射偏好"),
                WritebackPreference::Paused
            );
            let WriteReview::Required(review) =
                device.prepare_review(&reopened, &source).expect("切回原来源时核对同机记录")
            else {
                panic!("旧设备记录不能跳过只读核对")
            };
            assert_ne!(review.approval_epoch, held.approval_epoch);
            assert!(review.submission_marker.is_none());
            assert!(device.complete_review(&reopened, &source, review).expect("完成重新核对"));
            assert!(!queued.can_submit_in_epoch(review.approval_epoch));
            assert_eq!(
                Outbox::open(&reopened)
                    .expect("重新打开原来源队列")
                    .operations(&source)
                    .expect("原来源仅保留原操作"),
                [queued]
            );
        }
    }

    #[test]
    fn write_marker_compares_both_the_approval_epoch_and_the_last_marker() {
        let fixture = Fixture::new();
        let source = fixture.configure("current");
        let lease = fixture.store.acquire_writer().expect("取得写入租约");
        let initial = fixture.store.hold_writeback_locked(&source, &lease).expect("创建代际");
        let marker = Uuid::new_v4();
        let marked = fixture
            .store
            .record_write_marker_locked(&source, &initial, marker, &lease)
            .expect("同一代际首次登记");
        assert_eq!(
            marked,
            WritebackState {
                approval_epoch: initial.approval_epoch,
                submission_marker: Some(marker)
            }
        );
        assert!(matches!(
            fixture.store.record_write_marker_locked(&source, &initial, Uuid::new_v4(), &lease),
            Err(Error::StaleWritebackState)
        ));
        let next_marker = Uuid::new_v4();
        let following = fixture
            .store
            .record_write_marker_locked(&source, &marked, next_marker, &lease)
            .expect("持有上一个正确标记可以推进");
        assert_eq!(following.approval_epoch, marked.approval_epoch);
        assert_eq!(following.submission_marker, Some(next_marker));
        let fresh = fixture.store.hold_writeback_locked(&source, &lease).expect("作废原批准代际");
        assert!(matches!(
            fixture.store.record_write_marker_locked(&source, &following, Uuid::new_v4(), &lease),
            Err(Error::StaleWritebackState)
        ));
        assert_eq!(
            fixture.store.writeback_state(&source).expect("读取未覆盖的新状态"),
            Some(fresh)
        );
    }

    #[test]
    fn catalog_recovery_resets_all_sources_and_preserves_their_mappings_and_queue() {
        let fixture = Fixture::new();
        let first = fixture.configure("first");
        let queued = fixture.queue(&first);
        let first_state = fixture.with_marker(&first);
        let legacy = fixture.configure("older-uninitialized");
        let current = fixture.configure("current");
        let current_state = fixture.with_marker(&current);
        fixture
            .store
            .set_writeback_enabled(&current, &fixture.mapping, true)
            .expect("当前来源原本启用");

        Store::hold_writeback_for_catalog_recovery(&fixture.workspace)
            .expect("停止所有关联来源的发送");
        let reopened = Store::open(&fixture.workspace).expect("重新打开同步存储");
        assert_eq!(reopened.active_source().expect("当前来源不变"), Some(current.clone()));
        assert_eq!(
            reopened.writeback_preference(&current, &fixture.mapping).expect("当前来源恢复时暂停"),
            WritebackPreference::Paused
        );
        let mut epochs = std::collections::HashSet::new();
        for source in [&first, &current, &legacy] {
            let current = reopened
                .writeback_state(source)
                .expect("读取已知来源")
                .expect("每个来源已有新代际");
            assert!(current.submission_marker.is_none());
            assert!(epochs.insert(current.approval_epoch));
            assert_ne!(current.approval_epoch, first_state.approval_epoch);
            assert_ne!(current.approval_epoch, current_state.approval_epoch);
            assert!(!reopened.mappings_reviewed(source).expect("全部来源重做映射审核"));
            assert_eq!(
                reopened.mappings(source).expect("保留映射目录").as_slice(),
                std::slice::from_ref(&fixture.mapping)
            );
        }
        assert_eq!(
            Outbox::open(&reopened).expect("打开队列").operations(&first).expect("旧来源队列可读"),
            [queued]
        );
    }

    #[test]
    fn catalog_recovery_is_a_noop_without_a_sync_store_and_does_not_migrate_a_busy_store() {
        let directory = tempfile::tempdir().expect("创建工作区");
        let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
        let sync_directory = workspace.metadata_directory().join("sync");
        Store::hold_writeback_for_catalog_recovery(&workspace).expect("无同步记录时不创建存储");
        assert!(!sync_directory.exists());

        let fixture = Fixture::new();
        let source = fixture.configure("busy");
        fixture
            .store
            .connection()
            .execute_batch(
                "DROP TABLE writeback_recovery_state;
             UPDATE sync_workspace SET schema_version = 1;",
            )
            .expect("模拟未迁移的旧库");
        let lease = fixture.store.acquire_writer().expect("模拟另一进程持有写入租约");
        assert!(matches!(
            Store::hold_writeback_for_catalog_recovery(&fixture.workspace),
            Err(Error::WriterBusy)
        ));
        assert!(
            fixture.store.writeback_enabled(&source, &fixture.mapping).expect("未暂停部分数据")
        );
        assert!(fixture.store.mappings_reviewed(&source).expect("未清除映射审核"));
        let (version, migrated): (i64, bool) = fixture.store.connection().query_row(
            "SELECT schema_version, EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'writeback_recovery_state')
             FROM sync_workspace", [], |row| Ok((row.get(0)?, row.get(1)?)),
        ).expect("锁失败不会写入 schema");
        assert_eq!((version, migrated), (1, false));
        drop(lease);
        let reopened = Store::open(&fixture.workspace).expect("显式打开后可增量迁移");
        assert_eq!(reopened.writeback_state(&source).expect("迁移不会替旧来源批准发送"), None);
    }

    #[test]
    fn authorization_changes_cannot_use_another_workspaces_lease() {
        let fixture = Fixture::new();
        let source = fixture.configure("first");
        let state = fixture.with_marker(&source);
        let other = Fixture::new();
        let foreign = other.store.acquire_writer().expect("另一个工作区的租约");
        assert!(matches!(
            fixture.store.hold_writeback_locked(&source, &foreign),
            Err(Error::ForeignStore)
        ));
        assert!(matches!(
            fixture.store.record_write_marker_locked(&source, &state, Uuid::new_v4(), &foreign),
            Err(Error::ForeignStore)
        ));
        assert_eq!(fixture.store.writeback_state(&source).expect("保留已有代际"), Some(state));
    }

    #[test]
    fn last_sql_failure_rolls_back_the_catalog_recovery_transaction() {
        let fixture = Fixture::new();
        let source = fixture.configure("rollback");
        let state = fixture.with_marker(&source);
        fixture.store.set_writeback_enabled(&source, &fixture.mapping, true).expect("模拟已启用");
        fixture
            .store
            .connection()
            .execute_batch(
                "UPDATE sync_workspace SET schema_version = 1;
                 CREATE TRIGGER fail_review_reset BEFORE DELETE ON mapping_review
                 BEGIN SELECT RAISE(ABORT, 'fixture abort'); END;",
            )
            .expect("注入最后一步失败");

        assert!(Store::hold_writeback_for_catalog_recovery(&fixture.workspace).is_err());
        assert_eq!(fixture.store.writeback_state(&source).expect("回滚批准状态"), Some(state));
        assert!(fixture.store.writeback_enabled(&source, &fixture.mapping).expect("回滚暂停设置"));
        assert!(fixture.store.mappings_reviewed(&source).expect("保留旧映射审核"));
        let version: i64 = fixture
            .store
            .connection()
            .query_row("SELECT schema_version FROM sync_workspace", [], |row| row.get(0))
            .expect("迁移与恢复共享回滚");
        assert_eq!(version, 1);
    }
}
