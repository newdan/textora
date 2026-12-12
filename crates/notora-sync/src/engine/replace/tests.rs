use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;

use tempfile::{NamedTempFile, TempDir};

use super::{Original, ReplaceOutcome, replace_existing};

const BASE: &[u8] = b"expected previous notebook contents";
const REMOTE: &[u8] = b"new remote contents";
#[cfg(any(windows, target_vendor = "apple", target_os = "linux", target_os = "android"))]
const EXTERNAL: &[u8] = b"local edit saved during exchange";
#[cfg(any(windows, target_vendor = "apple", target_os = "linux", target_os = "android"))]
const LATER: &[u8] = b"another local edit after exchange";

struct Fixture {
    directory: TempDir,
    target: PathBuf,
    recovery: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().expect("replace fixture directory exists");
        let target = directory.path().join("notebook.md");
        let recovery = directory.path().join(".notora-sync-intent.tmp");
        Self { directory, target, recovery }
    }

    fn replace(&self) -> io::Result<ReplaceOutcome> {
        let mut pending = NamedTempFile::new_in(self.directory.path()).expect("stage Markdown");
        pending.write_all(REMOTE).expect("write staged Markdown");
        pending.as_file().sync_all().expect("flush staged Markdown");
        replace_existing(
            &self.target,
            &self.recovery,
            pending,
            &digest(BASE),
            &digest(REMOTE),
            Original::Archive,
        )
    }

    #[cfg(any(windows, target_vendor = "apple", target_os = "linux", target_os = "android"))]
    fn archived(&self, sequence: u64) -> PathBuf {
        self.directory.path().join(format!(".notora-sync-intent.archive.0.{sequence}.tmp"))
    }
}

fn digest(contents: &[u8]) -> String {
    blake3::hash(contents).to_hex().to_string()
}

#[cfg(any(windows, target_vendor = "apple", target_os = "linux", target_os = "android"))]
#[test]
fn publishes_when_displaced_file_matches_the_expected_body() {
    let fixture = Fixture::new();
    fs::write(&fixture.target, BASE).expect("old Markdown exists");

    assert_eq!(fixture.replace().expect("replacement succeeds"), ReplaceOutcome::Published);
    assert_eq!(fs::read(&fixture.target).expect("published Markdown"), REMOTE);
    assert!(!fixture.recovery.exists());
}

#[cfg(any(windows, target_vendor = "apple", target_os = "linux", target_os = "android"))]
#[test]
fn keeps_late_writes_through_a_handle_opened_before_the_exchange() {
    let fixture = Fixture::new();
    fs::write(&fixture.target, BASE).expect("old Markdown exists");
    let mut editor = fs::OpenOptions::new()
        .write(true)
        .open(&fixture.target)
        .expect("external editor opens the prior note for writing");

    assert_eq!(fixture.replace().expect("replacement succeeds"), ReplaceOutcome::Published);
    editor.set_len(0).expect("external editor truncates the old open file");
    editor.write_all(LATER).expect("external editor saves through its existing handle");
    editor.sync_all().expect("external editor flushes the save");
    drop(editor);

    assert_eq!(fs::read(fixture.archived(0)).expect("late local save remains reachable"), LATER);
    assert_eq!(fs::read(&fixture.target).expect("published Markdown remains"), REMOTE);
}

#[cfg(any(windows, target_vendor = "apple", target_os = "linux", target_os = "android"))]
#[test]
fn keeps_prior_archives_on_a_repeated_replacement() {
    let fixture = Fixture::new();
    fs::write(&fixture.target, BASE).expect("old Markdown exists");
    fs::write(fixture.archived(0), EXTERNAL).expect("earlier archive exists");

    assert_eq!(fixture.replace().expect("replacement succeeds"), ReplaceOutcome::Published);
    assert_eq!(fs::read(fixture.archived(0)).expect("earlier archive remains"), EXTERNAL);
    assert_eq!(fs::read(fixture.archived(1)).expect("another archive was created"), BASE);
}

#[cfg(any(windows, target_vendor = "apple", target_os = "linux", target_os = "android"))]
#[test]
fn resumes_an_interrupted_operation_before_the_exchange() {
    let fixture = Fixture::new();
    fs::write(&fixture.target, BASE).expect("old Markdown exists");
    fs::write(&fixture.recovery, REMOTE).expect("recovery path holds staged Markdown");

    assert_eq!(fixture.replace().expect("replacement resumes"), ReplaceOutcome::Published);
    assert_eq!(fs::read(&fixture.target).expect("published Markdown"), REMOTE);
    assert!(!fixture.recovery.exists());
}

#[cfg(any(windows, target_vendor = "apple", target_os = "linux", target_os = "android"))]
#[test]
fn finishes_an_interrupted_exchange_of_the_expected_body() {
    let fixture = Fixture::new();
    fs::write(&fixture.target, REMOTE).expect("new Markdown was already published");
    fs::write(&fixture.recovery, BASE).expect("recovery path holds old Markdown");

    assert_eq!(fixture.replace().expect("replacement resumes"), ReplaceOutcome::Published);
    assert_eq!(fs::read(&fixture.target).expect("published Markdown"), REMOTE);
    assert_eq!(fs::read(fixture.archived(0)).expect("old Markdown preserved after restart"), BASE);
    assert!(!fixture.recovery.exists());
}

#[cfg(any(windows, target_vendor = "apple", target_os = "linux", target_os = "android"))]
#[test]
fn finishes_when_the_staging_checkpoint_and_active_body_both_match_the_revision() {
    let fixture = Fixture::new();
    fs::write(&fixture.target, REMOTE).expect("已有相同的新正文");
    fs::write(&fixture.recovery, REMOTE).expect("旧暂存检查点仍存在");

    assert_eq!(fixture.replace().expect("继续提交一致的版本"), ReplaceOutcome::Published);
    assert_eq!(fs::read(&fixture.target).expect("新版原样保留"), REMOTE);
    assert!(!fixture.recovery.exists());
}

#[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android"))]
#[test]
fn atomic_exchange_captures_the_edit_that_landed_after_the_expected_body_check() {
    let fixture = Fixture::new();
    fs::write(&fixture.target, BASE).expect("old Markdown exists before the expected-body check");
    fs::write(&fixture.recovery, REMOTE).expect("recovery path holds staged Markdown");
    let pending = NamedTempFile::new_in(fixture.directory.path()).expect("staging file exists");
    let manifest_early_digest = digest(&fs::read(&fixture.target).expect("original body"));
    fs::write(&fixture.target, EXTERNAL).expect("another writer wins immediately before exchange");
    let exchange = super::platform::Exchange::open(
        &fixture.target,
        &fixture.recovery,
        pending.path(),
        Original::Archive,
    )
    .expect("exchange directory opens");

    assert_eq!(
        exchange.exchange(&manifest_early_digest, &digest(REMOTE)).expect("exchange succeeds"),
        ReplaceOutcome::Conflict { local_path: fixture.recovery.clone() },
    );
    assert_eq!(fs::read(&fixture.recovery).expect("exact displaced contents remain"), EXTERNAL);
    assert_eq!(fs::read(&fixture.target).expect("new revision remains at target"), REMOTE);
}

#[cfg(any(windows, target_vendor = "apple", target_os = "linux", target_os = "android"))]
#[test]
fn preserves_displaced_edit_on_restart_even_if_target_already_matches_remote() {
    let fixture = Fixture::new();
    fs::write(&fixture.target, REMOTE).expect("new Markdown was already published");
    fs::write(&fixture.recovery, EXTERNAL).expect("recovery path holds the exact intervening edit");

    assert_eq!(
        fixture.replace().expect("displaced edit can be inspected"),
        ReplaceOutcome::Conflict { local_path: fixture.recovery.clone() },
    );
    assert_eq!(fs::read(&fixture.recovery).expect("preserved edit"), EXTERNAL);
    assert_eq!(fs::read(&fixture.target).expect("published Markdown"), REMOTE);
}

#[cfg(any(windows, target_vendor = "apple", target_os = "linux", target_os = "android"))]
#[test]
fn detects_conflict_without_rolling_back_over_a_second_local_edit() {
    let fixture = Fixture::new();
    fs::write(&fixture.target, LATER).expect("local edit replaced published Markdown");
    fs::write(&fixture.recovery, EXTERNAL).expect("recovery path holds the intervening edit");

    assert_eq!(
        fixture.replace().expect("both edits can be retained"),
        ReplaceOutcome::Conflict { local_path: fixture.recovery.clone() },
    );
    assert_eq!(fs::read(&fixture.recovery).expect("first local edit remains"), EXTERNAL);
    assert_eq!(fs::read(&fixture.target).expect("second local edit remains"), LATER);
}

#[cfg(any(windows, target_vendor = "apple", target_os = "linux", target_os = "android"))]
#[test]
fn preserves_edit_detected_before_exchange_at_the_active_path() {
    let fixture = Fixture::new();
    fs::write(&fixture.target, EXTERNAL).expect("external edit exists");

    assert_eq!(
        fixture.replace().expect("detects a local edit at the active path"),
        ReplaceOutcome::Conflict { local_path: fixture.target.clone() },
    );
    assert_eq!(fs::read(&fixture.target).expect("local edit remains"), EXTERNAL);
    assert!(!fixture.recovery.exists());
}

#[cfg(windows)]
#[test]
fn windows_resumes_after_the_original_was_moved_before_the_new_name_was_installed() {
    let fixture = Fixture::new();
    let staging = fixture.directory.path().join(".notora-sync-intent.stage.0.0.tmp");
    fs::write(&fixture.recovery, BASE).expect("中断前系统已保存原正文");
    fs::write(&staging, REMOTE).expect("中断时新版仍处于暂存名称");

    assert_eq!(fixture.replace().expect("恢复未完成替换"), ReplaceOutcome::Published);
    assert_eq!(fs::read(&fixture.target).expect("新版已发布"), REMOTE);
    assert_eq!(fs::read(fixture.archived(0)).expect("原正文已归档"), BASE);
    assert!(!staging.exists());
}

#[cfg(windows)]
#[test]
fn windows_reconstructs_a_missing_stage_after_restoring_the_original() {
    let fixture = Fixture::new();
    fs::write(&fixture.recovery, BASE).expect("中断前系统已保存原正文");

    assert_eq!(fixture.replace().expect("恢复旧文件后重新生成暂存"), ReplaceOutcome::Published);
    assert_eq!(fs::read(&fixture.target).expect("新版已发布"), REMOTE);
    assert_eq!(fs::read(fixture.archived(0)).expect("原正文已归档"), BASE);
}

#[cfg(windows)]
#[test]
fn windows_restores_the_original_when_an_attachment_guard_rejects_publication() {
    let fixture = Fixture::new();
    fs::write(&fixture.target, REMOTE).expect("新版正文已暂时发布");
    fs::write(&fixture.recovery, BASE).expect("可恢复旧正文");

    assert!(
        super::restore_uncommitted(&fixture.target, &fixture.recovery, &digest(REMOTE))
            .expect("回滚附件失效的发布")
    );
    assert_eq!(fs::read(&fixture.target).expect("旧正文已恢复"), BASE);
    assert_eq!(
        fs::read(fixture.directory.path().join(".notora-sync-intent.stage.0.0.tmp"))
            .expect("替换后的正文仍然可读"),
        REMOTE
    );
}

#[cfg(windows)]
#[test]
fn windows_a_sharing_violation_leaves_the_original_intact_and_allows_retry() {
    use std::os::windows::fs::OpenOptionsExt;

    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

    let fixture = Fixture::new();
    fs::write(&fixture.target, BASE).expect("写入原正文");
    let reader = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(&fixture.target)
        .expect("模拟不共享删除权限的编辑器");

    assert!(fixture.replace().is_err());
    assert_eq!(fs::read(&fixture.target).expect("原正文仍可读取"), BASE);
    assert!(!fixture.recovery.exists());
    drop(reader);
    assert_eq!(fixture.replace().expect("解除占用后重试"), ReplaceOutcome::Published);
    assert_eq!(fs::read(&fixture.target).expect("新版已发布"), REMOTE);
}

#[cfg(windows)]
#[test]
fn windows_the_native_backup_captures_an_edit_after_the_expected_body_check() {
    let fixture = Fixture::new();
    let staging = fixture.directory.path().join(".notora-sync-intent.stage.0.0.tmp");
    fs::write(&fixture.target, BASE).expect("原正文存在");
    fs::write(&staging, REMOTE).expect("新版已暂存");
    assert_eq!(digest(&fs::read(&fixture.target).expect("校验原正文")), digest(BASE));
    fs::write(&fixture.target, EXTERNAL).expect("校验后另一个编辑器保存正文");

    super::windows::replace_with_backup(&fixture.target, &staging, &fixture.recovery)
        .expect("替换时保留实际被移走的文件");
    assert_eq!(
        fixture.replace().expect("从备份中检测并发编辑"),
        ReplaceOutcome::Conflict { local_path: fixture.recovery.clone() }
    );
    assert_eq!(fs::read(&fixture.recovery).expect("原样保留并发编辑"), EXTERNAL);
    assert_eq!(fs::read(&fixture.target).expect("新版原样保留"), REMOTE);
}

#[cfg(not(any(windows, target_vendor = "apple", target_os = "linux", target_os = "android")))]
#[test]
fn unsupported_platform_refuses_to_overwrite_local_file() {
    let fixture = Fixture::new();
    fs::write(&fixture.target, BASE).expect("old Markdown exists");

    let error = fixture.replace().expect_err("unsafe replacement is rejected");
    assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    assert_eq!(fs::read(&fixture.target).expect("old Markdown remains"), BASE);
    assert!(!fixture.recovery.exists());
}
