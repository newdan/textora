//! Device-local evidence that a portable workspace's outbound queue has not rolled back.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use uuid::Uuid;

use crate::store::{
    Error, PathKind, Source, Store, WriterLease, ensure_directory, ensure_plain_path,
    sync_directory,
};
use crate::write_recovery::WritebackState;

pub struct WriteDevice {
    profile: PathBuf,
}

const WITNESS_DIRECTORY: &str = "note-station-writeback";
const MAX_WITNESS_BYTES: u64 = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteReview {
    Required(WritebackState),
    Verified,
}

impl WriteDevice {
    pub fn new(profile: PathBuf) -> Self {
        Self { profile }
    }

    pub fn prepare_review(&self, store: &Store, source: &Source) -> Result<WriteReview, Error> {
        let lease = store.acquire_writer()?;
        self.prepare_review_locked(store, source, &lease)
    }

    pub fn prepare_review_locked(
        &self,
        store: &Store,
        source: &Source,
        lease: &WriterLease,
    ) -> Result<WriteReview, Error> {
        store.require_writer_lease(lease)?;
        store.require_active(source)?;
        let path = self.witness_path(store, source)?;
        if let Some(state) = matching_state(store, source, &path)? {
            return Ok(if state.submission_marker.is_some() {
                WriteReview::Verified
            } else {
                WriteReview::Required(state)
            });
        }

        let state = store.hold_writeback_locked(source, lease)?;
        write_witness(&path, state)?;
        Ok(WriteReview::Required(state))
    }

    pub fn complete_review(
        &self,
        store: &Store,
        source: &Source,
        expected: WritebackState,
    ) -> Result<bool, Error> {
        let lease = store.acquire_writer()?;
        self.complete_review_locked(store, source, expected, &lease)
    }

    pub fn complete_review_locked(
        &self,
        store: &Store,
        source: &Source,
        expected: WritebackState,
        lease: &WriterLease,
    ) -> Result<bool, Error> {
        store.require_writer_lease(lease)?;
        store.require_active(source)?;
        let path = self.witness_path(store, source)?;
        if expected.submission_marker.is_some()
            || matching_state(store, source, &path)? != Some(expected)
        {
            return Ok(false);
        }
        self.advance_marker(store, source, &path, expected, lease)?;
        Ok(true)
    }

    pub(crate) fn authorized_epoch(
        &self,
        store: &Store,
        source: &Source,
        _lease: &WriterLease,
    ) -> Result<Option<Uuid>, Error> {
        store.require_active(source)?;
        let path = self.witness_path(store, source)?;
        Ok(matching_state(store, source, &path)?
            .and_then(|state| state.submission_marker.map(|_| state.approval_epoch)))
    }

    pub(crate) fn authorize_submission(
        &self,
        store: &Store,
        source: &Source,
        epoch: Uuid,
        lease: &WriterLease,
    ) -> Result<bool, Error> {
        store.require_active(source)?;
        let path = self.witness_path(store, source)?;
        let Some(state) = matching_state(store, source, &path)? else { return Ok(false) };
        if state.approval_epoch != epoch || state.submission_marker.is_none() {
            return Ok(false);
        }
        self.advance_marker(store, source, &path, state, lease)?;
        Ok(true)
    }

    fn advance_marker(
        &self,
        store: &Store,
        source: &Source,
        path: &Path,
        state: WritebackState,
        lease: &WriterLease,
    ) -> Result<(), Error> {
        let marker = Uuid::new_v4();
        // Commit the device witness first. A crash between the two commits fails closed.
        write_witness(path, WritebackState { submission_marker: Some(marker), ..state })?;
        store.record_write_marker_locked(source, &state, marker, lease)?;
        Ok(())
    }

    fn witness_path(&self, store: &Store, source: &Source) -> Result<PathBuf, Error> {
        let profile = self.profile.canonicalize()?;
        let workspace = store.workspace();
        if profile.starts_with(workspace.root()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "本机写入检查点必须存放在工作区之外",
            )
            .into());
        }
        let directory = profile.join(WITNESS_DIRECTORY);
        ensure_plain_path(&directory, PathKind::Directory)?;
        let mut key = blake3::Hasher::new();
        key.update(workspace.root().as_os_str().as_encoded_bytes());
        key.update(workspace.manifest().workspace_id.to_string().as_bytes());
        key.update(source.id.as_bytes());
        Ok(directory.join(key.finalize().to_hex().as_str()).with_extension("json"))
    }
}

fn matching_state(
    store: &Store,
    source: &Source,
    path: &Path,
) -> Result<Option<WritebackState>, Error> {
    let portable = store.writeback_state(source)?;
    let device = read_witness(path)?;
    Ok(portable.filter(|state| Some(*state) == device))
}

fn read_witness(path: &Path) -> Result<Option<WritebackState>, Error> {
    ensure_plain_path(path, PathKind::File)?;
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut bytes = Vec::new();
    file.take(MAX_WITNESS_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_WITNESS_BYTES {
        return Ok(None);
    }
    Ok(serde_json::from_slice(&bytes).ok())
}

fn write_witness(path: &Path, state: WritebackState) -> Result<(), Error> {
    let directory = path.parent().ok_or(Error::InvalidDirectory)?;
    ensure_directory(directory)?;
    ensure_plain_path(path, PathKind::File)?;
    let mut staged = tempfile::NamedTempFile::new_in(directory)?;
    staged.write_all(&serde_json::to_vec(&state)?)?;
    staged.as_file().sync_all()?;
    staged.persist(path).map_err(|error| error.error)?;
    sync_directory(directory)?;
    sync_directory(directory.parent().ok_or(Error::InvalidDirectory)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use notora_core::Workspace;

    use super::*;

    struct Fixture {
        _workspace_directory: tempfile::TempDir,
        profile_directory: tempfile::TempDir,
        workspace: Workspace,
        store: Store,
        source: Source,
        device: WriteDevice,
    }

    impl Fixture {
        fn new() -> Self {
            let workspace_directory = tempfile::tempdir().expect("创建测试工作区");
            let profile_directory = tempfile::tempdir().expect("创建独立设备配置目录");
            let workspace =
                Workspace::open_or_initialize(workspace_directory.path()).expect("打开工作区");
            let store = Store::open(&workspace).expect("打开同步库");
            let source = store.select_source("https://nas.example", "fixture").expect("保存来源");
            let device = WriteDevice::new(profile_directory.path().into());
            Self {
                _workspace_directory: workspace_directory,
                profile_directory,
                workspace,
                store,
                source,
                device,
            }
        }

        fn verify(&self) -> WritebackState {
            let WriteReview::Required(expected) =
                self.device.prepare_review(&self.store, &self.source).expect("核对新设备状态")
            else {
                panic!("新设备先只读核对")
            };
            assert!(
                self.device
                    .complete_review(&self.store, &self.source, expected)
                    .expect("登记只读复核")
            );
            self.store
                .writeback_state(&self.source)
                .expect("读取写入检查点")
                .expect("已记录写入检查点")
        }
    }

    #[test]
    fn a_new_device_requires_read_only_review_and_rotates_approval() {
        let fixture = Fixture::new();
        let initial = fixture.verify();
        let other_profile = tempfile::tempdir().expect("创建备用设备配置");
        let other = WriteDevice::new(other_profile.path().into());
        let WriteReview::Required(required) =
            other.prepare_review(&fixture.store, &fixture.source).expect("检查另一设备")
        else {
            panic!("新设备须再次只读复核")
        };
        assert_ne!(required.approval_epoch, initial.approval_epoch);
        assert_eq!(required.submission_marker, None);
        assert!(
            !fixture
                .device
                .complete_review(&fixture.store, &fixture.source, initial)
                .expect("旧设备不能替当前核对确认")
        );
        let lease = fixture.store.acquire_writer().expect("持有发送租约");
        assert_eq!(
            other.authorized_epoch(&fixture.store, &fixture.source, &lease).expect("检查发送资格"),
            None
        );
    }

    #[test]
    fn an_ordinary_reopen_reuses_the_device_witness_and_rotates_before_submit() {
        let fixture = Fixture::new();
        let verified = fixture.verify();
        let lease = fixture.store.acquire_writer().expect("持有发送租约");
        assert!(
            fixture
                .device
                .authorize_submission(
                    &fixture.store,
                    &fixture.source,
                    verified.approval_epoch,
                    &lease
                )
                .expect("持久记录发送检查点")
        );
        let submitted = fixture
            .store
            .writeback_state(&fixture.source)
            .expect("读取轮转检查点")
            .expect("检查点存在");
        assert_ne!(submitted.submission_marker, verified.submission_marker);
        assert_eq!(submitted.approval_epoch, verified.approval_epoch);
        drop(lease);

        let store = Store::open(&fixture.workspace).expect("重新打开同步库");
        let device = WriteDevice::new(fixture.profile_directory.path().into());
        assert_eq!(
            device.prepare_review(&store, &fixture.source).expect("核对同设备恢复"),
            WriteReview::Verified
        );
    }

    #[test]
    fn a_restored_portable_database_cannot_reuse_a_newer_device_witness() {
        let fixture = Fixture::new();
        let verified = fixture.verify();
        let backup = fixture.profile_directory.path().join("test-portable-backup.sqlite3");
        fixture
            .store
            .connection()
            .execute("VACUUM INTO ?1", [backup.to_str().expect("测试路径可用")])
            .expect("备份发送前的同步库");
        let lease = fixture.store.acquire_writer().expect("持有发送租约");
        assert!(
            fixture
                .device
                .authorize_submission(
                    &fixture.store,
                    &fixture.source,
                    verified.approval_epoch,
                    &lease
                )
                .expect("持久记录发送检查点")
        );
        drop(lease);
        drop(fixture.store);
        fs::copy(&backup, fixture.workspace.metadata_directory().join("sync/state.sqlite3"))
            .expect("模拟恢复测试工作区的旧同步库");
        let restored = Store::open(&fixture.workspace).expect("打开恢复的同步库");
        let lease = restored.acquire_writer().expect("持有发送租约");
        assert!(
            !fixture
                .device
                .authorize_submission(&restored, &fixture.source, verified.approval_epoch, &lease)
                .expect("拒绝旧工作区写入")
        );
        drop(lease);
        assert!(
            matches!(fixture.device.prepare_review(&restored, &fixture.source).expect("只读打开恢复数据"), WriteReview::Required(state) if state.approval_epoch != verified.approval_epoch)
        );
    }
}
