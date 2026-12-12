use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use notora_sync::store::Source;
use ui::core::widget::SensitiveText;

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
use windows::{
    read as read_system_credential, remove as remove_system_credential,
    write as write_system_credential,
};

const FORGOTTEN_CREDENTIALS_DIRECTORY: &str = "note-station-forgotten-credentials";
#[cfg(any(target_os = "macos", target_os = "windows"))]
const CREDENTIAL_SERVICE: &str = "Notora/Synology Note Station";
#[cfg(target_os = "macos")]
const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;

pub(super) enum ForgetOutcome {
    Removed,
    SuppressedOnDevice,
    Failed,
}

pub(super) enum ForgetPreparation {
    Suppressed,
    Unsuppressed,
    Unsupported,
}

impl ForgetOutcome {
    pub(super) fn notice(&self) -> Option<&'static str> {
        match self {
            Self::Removed => None,
            Self::SuppressedOnDevice => Some("系统凭据库未能删除密码。本设备已停用自动登录。"),
            Self::Failed => Some("系统凭据库未能删除密码，也无法保存本设备的取消选择。"),
        }
    }
}

pub(super) struct CredentialVault {
    profile: PathBuf,
    #[cfg(test)]
    replay: Option<ReplayCredentialVault>,
}

impl CredentialVault {
    pub(super) fn new(profile: PathBuf) -> Self {
        Self {
            profile,
            #[cfg(test)]
            replay: None,
        }
    }

    #[cfg(test)]
    pub(super) fn with_replay(profile: PathBuf, replay: Option<ReplayCredentialVault>) -> Self {
        Self { replay, ..Self::new(profile) }
    }

    pub(super) fn available(&self) -> bool {
        #[cfg(test)]
        if self.replay.is_some() {
            return true;
        }
        #[cfg(target_os = "windows")]
        return windows::available();
        #[cfg(not(target_os = "windows"))]
        cfg!(target_os = "macos")
    }

    pub(super) fn read(&self, source: &Source) -> Option<SensitiveText> {
        if self.suppressed(source).ok()? {
            return None;
        }
        #[cfg(test)]
        if let Some(replay) = &self.replay {
            return replay.snapshot().passwords.get(&source.id).cloned();
        }
        read_system_credential(source)
    }

    pub(super) fn write(&self, source: &Source, password: &SensitiveText) -> bool {
        self.write_credential(source, password) && self.clear_suppression(source).is_ok()
    }

    pub(super) fn forget(&self, source: &Source) -> ForgetOutcome {
        self.finish_forget(source, self.prepare_forget(source))
    }

    pub(super) fn prepare_forget(&self, source: &Source) -> ForgetPreparation {
        // A temporarily unavailable system vault may still contain a credential from an earlier session.
        if !cfg!(any(target_os = "macos", target_os = "windows")) && !self.available() {
            return ForgetPreparation::Unsupported;
        }
        match self.suppress(source) {
            Ok(()) => ForgetPreparation::Suppressed,
            Err(_) => ForgetPreparation::Unsuppressed,
        }
    }

    pub(super) fn finish_forget(
        &self,
        source: &Source,
        preparation: ForgetPreparation,
    ) -> ForgetOutcome {
        match preparation {
            ForgetPreparation::Unsupported => ForgetOutcome::Removed,
            _ if self.remove_credential(source) => ForgetOutcome::Removed,
            ForgetPreparation::Suppressed => ForgetOutcome::SuppressedOnDevice,
            ForgetPreparation::Unsuppressed => ForgetOutcome::Failed,
        }
    }

    fn write_credential(&self, source: &Source, password: &SensitiveText) -> bool {
        #[cfg(test)]
        if let Some(replay) = &self.replay {
            replay.run_before_change();
            let mut snapshot = replay.snapshot();
            snapshot.write_attempts += 1;
            if std::mem::take(&mut snapshot.reject_next_write) {
                return false;
            }
            snapshot.passwords.insert(source.id, password.clone());
            return true;
        }
        write_system_credential(source, password)
    }

    fn remove_credential(&self, source: &Source) -> bool {
        #[cfg(test)]
        if let Some(replay) = &self.replay {
            replay.run_before_change();
            let mut snapshot = replay.snapshot();
            if std::mem::take(&mut snapshot.reject_next_forget) {
                return false;
            }
            snapshot.passwords.remove(&source.id);
            return true;
        }
        remove_system_credential(source)
    }

    fn suppression_directory(&self) -> PathBuf {
        self.profile.join(FORGOTTEN_CREDENTIALS_DIRECTORY)
    }

    fn suppressed(&self, source: &Source) -> io::Result<bool> {
        let directory = self.suppression_directory();
        if !suppression_directory_exists(&directory)? {
            return Ok(false);
        }
        match fs::symlink_metadata(directory.join(source.id.to_string())) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn suppress(&self, source: &Source) -> io::Result<()> {
        #[cfg(test)]
        if let Some(replay) = &self.replay {
            let callback = replay.snapshot().before_suppression.take();
            if let Some(callback) = callback {
                callback();
            }
        }
        let directory = self.suppression_directory();
        if !suppression_directory_exists(&directory)? {
            fs::create_dir_all(&self.profile)?;
            match fs::create_dir(&directory) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                    suppression_directory_exists(&directory)?;
                }
                Err(error) => return Err(error),
            }
        }
        let marker = directory.join(source.id.to_string());
        match OpenOptions::new().write(true).create_new(true).open(marker) {
            Ok(file) => file.sync_all()?,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        sync_directory(&directory)?;
        sync_directory(&self.profile)
    }

    fn clear_suppression(&self, source: &Source) -> io::Result<()> {
        let directory = self.suppression_directory();
        if !suppression_directory_exists(&directory)? {
            return Ok(());
        }
        match fs::remove_file(directory.join(source.id.to_string())) {
            Ok(()) => sync_directory(&directory),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

fn suppression_directory_exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(true),
        Ok(_) => {
            Err(io::Error::new(ErrorKind::InvalidData, "Invalid credential preference directory"))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> io::Result<()> {
    fs::File::open(path)?.sync_all()
}

#[cfg(not(unix))]
fn sync_directory(_: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(target_os = "macos")]
fn read_system_credential(source: &Source) -> Option<SensitiveText> {
    let bytes = security_framework::passwords::get_generic_password(
        CREDENTIAL_SERVICE,
        &source.id.to_string(),
    )
    .ok()?;
    String::from_utf8(bytes).ok().map(SensitiveText::new)
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn read_system_credential(_: &Source) -> Option<SensitiveText> {
    None
}

#[cfg(target_os = "macos")]
fn write_system_credential(source: &Source, password: &SensitiveText) -> bool {
    security_framework::passwords::set_generic_password(
        CREDENTIAL_SERVICE,
        &source.id.to_string(),
        password.expose().as_bytes(),
    )
    .is_ok()
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn write_system_credential(_: &Source, _: &SensitiveText) -> bool {
    false
}

#[cfg(target_os = "macos")]
fn remove_system_credential(source: &Source) -> bool {
    match security_framework::passwords::delete_generic_password(
        CREDENTIAL_SERVICE,
        &source.id.to_string(),
    ) {
        Ok(()) => true,
        Err(error) => error.code() == ERR_SEC_ITEM_NOT_FOUND,
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn remove_system_credential(_: &Source) -> bool {
    true
}

#[cfg(all(test, any(target_os = "macos", target_os = "windows")))]
pub(crate) fn remove_native_fixture_credential(source: &Source) -> bool {
    remove_system_credential(source)
}

#[cfg(all(test, any(target_os = "macos", target_os = "windows")))]
#[test]
#[ignore = "需要可写的本机系统凭据库"]
fn native_system_vault_recovers_and_forgets_only_the_selected_source() {
    const TEST_NAME: &str = "note_station::credential_vault::native_system_vault_recovers_and_forgets_only_the_selected_source";
    const REOPEN_SOURCE: &str = "NOTORA_NATIVE_VAULT_TEST_REOPEN_SOURCE";
    const REOPEN_PROFILE: &str = "NOTORA_NATIVE_VAULT_TEST_REOPEN_PROFILE";
    const FIRST_PASSWORD: &str = "测试密码　α🔒";

    struct Cleanup([Source; 2]);

    impl Drop for Cleanup {
        fn drop(&mut self) {
            for source in &self.0 {
                let _ = remove_system_credential(source);
            }
        }
    }

    let source = |id, account: &str| Source {
        server: "https://vault-fixture.example".into(),
        account: account.into(),
        id,
    };
    if let Ok(id) = std::env::var(REOPEN_SOURCE) {
        let id = uuid::Uuid::parse_str(&id).expect("子进程使用合成来源 ID");
        let profile = std::env::var_os(REOPEN_PROFILE).expect("子进程使用同一测试配置目录");
        let vault = CredentialVault::new(profile.into());
        assert!(
            vault
                .read(&source(id, "fixture-first"))
                .is_some_and(|saved| saved.expose() == FIRST_PASSWORD)
        );
        return;
    }

    let cleanup = Cleanup([
        source(uuid::Uuid::new_v4(), "fixture-first"),
        source(uuid::Uuid::new_v4(), "fixture-second"),
    ]);
    let [first, second] = &cleanup.0;
    let profile = tempfile::tempdir().expect("创建测试设备配置目录");
    let vault = CredentialVault::new(profile.path().into());
    assert!(vault.available());
    let first_password = SensitiveText::new(FIRST_PASSWORD.into());
    let second_password = SensitiveText::new("独立的合成凭据".into());
    assert!(vault.read(first).is_none());
    assert!(vault.write(first, &first_password));
    assert!(vault.read(second).is_none());
    assert!(vault.write(second, &second_password));
    drop(vault);

    let child = std::process::Command::new(std::env::current_exe().expect("定位本机回归程序"))
        .args(["--ignored", "--exact", TEST_NAME])
        .env(REOPEN_SOURCE, first.id.to_string())
        .env(REOPEN_PROFILE, profile.path())
        .status()
        .expect("重开回归进程核对系统凭据");
    assert!(child.success());

    let reopened = CredentialVault::new(profile.path().into());
    assert!(matches!(reopened.forget(first), ForgetOutcome::Removed));
    assert!(read_system_credential(first).is_none());
    assert!(reopened.read(second).is_some_and(|saved| saved.expose() == second_password.expose()));
    assert!(matches!(reopened.forget(second), ForgetOutcome::Removed));
    assert!(read_system_credential(second).is_none());
}

#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct ReplayCredentialVault(std::sync::Arc<std::sync::Mutex<ReplayCredentialState>>);

#[cfg(test)]
#[derive(Default)]
struct ReplayCredentialState {
    passwords: std::collections::HashMap<uuid::Uuid, SensitiveText>,
    write_attempts: usize,
    reject_next_write: bool,
    reject_next_forget: bool,
    before_change: Option<Box<dyn FnOnce() + Send>>,
    before_suppression: Option<Box<dyn FnOnce() + Send>>,
}

#[cfg(test)]
impl ReplayCredentialVault {
    fn snapshot(&self) -> std::sync::MutexGuard<'_, ReplayCredentialState> {
        self.0.lock().expect("测试凭据库可用")
    }

    pub(crate) fn contains(&self, source: &Source) -> bool {
        self.snapshot().passwords.contains_key(&source.id)
    }

    pub(crate) fn write_attempts(&self) -> usize {
        self.snapshot().write_attempts
    }

    pub(crate) fn reject_next_write(&self) {
        self.snapshot().reject_next_write = true;
    }

    pub(crate) fn reject_next_forget(&self) {
        self.snapshot().reject_next_forget = true;
    }

    pub(crate) fn before_next_change(&self, callback: impl FnOnce() + Send + 'static) {
        self.snapshot().before_change = Some(Box::new(callback));
    }

    pub(crate) fn before_next_suppression(&self, callback: impl FnOnce() + Send + 'static) {
        self.snapshot().before_suppression = Some(Box::new(callback));
    }

    fn run_before_change(&self) {
        let callback = self.snapshot().before_change.take();
        if let Some(callback) = callback {
            callback();
        }
    }
}
