use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;

use super::{CredentialVault, ForgetOutcome, SensitiveText, Source};

const PASSWORD: &str = "本机合成密码 🔒";

fn source() -> Source {
    Source {
        id: uuid::Uuid::new_v4(),
        server: "https://vault.example".into(),
        account: "fixture".into(),
    }
}

struct Fixture {
    root: tempfile::TempDir,
    profile: PathBuf,
    key: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("创建临时设备目录");
        let profile = root.path().join("profile");
        let key = root.path().join("keys/credentials.key");
        Self { root, profile, key }
    }

    fn open(&self) -> CredentialVault {
        CredentialVault {
            key_directory: Some(self.root.path().join("keys")),
            ..CredentialVault::new(self.profile.clone())
        }
    }

    fn record(&self, source: &Source) -> PathBuf {
        self.profile.join("credentials").join(format!("{}.enc", source.id))
    }
}

#[test]
fn restart_and_forget_are_isolated_by_connection() {
    let fixture = Fixture::new();
    let first = source();
    let second = source();
    let vault = fixture.open();
    assert!(vault.read(&first).is_none());
    assert!(!fixture.key.exists() && !fixture.profile.exists());
    let password = SensitiveText::new(PASSWORD.into());
    assert!(vault.write(&first, &password));
    let record = fixture.record(&first);
    let encrypted = fs::read(&record).expect("读取密文");
    assert!(!encrypted.windows(PASSWORD.len()).any(|part| part == PASSWORD.as_bytes()));
    for path in [&record, &fixture.key] {
        let mode = |path: &std::path::Path| {
            fs::metadata(path).expect("检查权限").permissions().mode() & 0o777
        };
        assert_eq!(mode(path), 0o600);
        assert_eq!(mode(path.parent().expect("文件目录")), 0o700);
    }
    assert!(vault.write(&first, &password));
    assert_ne!(encrypted, fs::read(&record).expect("重新保存后应更新随机数"));
    assert!(vault.write(&second, &password));
    let reopened = fixture.open();
    assert_eq!(reopened.read(&first).as_ref(), Some(&password));
    assert!(matches!(reopened.forget(&first), ForgetOutcome::Removed));
    assert!(!record.exists());
    assert!(fixture.open().read(&first).is_none());
    assert_eq!(fixture.open().read(&second).as_ref(), Some(&password));
    assert!(reopened.write(&first, &password));
    assert_eq!(fixture.open().read(&first).as_ref(), Some(&password));
}

#[test]
fn tampering_or_changing_the_destination_requires_manual_login() {
    let fixture = Fixture::new();
    let original = source();
    let vault = fixture.open();
    let password = SensitiveText::new(PASSWORD.into());
    assert!(vault.write(&original, &password));
    let mut changed = original.clone();
    changed.server = "https://different.example".into();
    assert!(vault.read(&changed).is_none());
    changed = original.clone();
    changed.account.push('2');
    assert!(vault.read(&changed).is_none());
    let other = source();
    let record = fixture.record(&original);
    fs::copy(&record, fixture.record(&other)).expect("模拟来源替换");
    assert!(vault.read(&other).is_none());
    let mut corrupted = fs::read(&record).expect("读取测试密文");
    *corrupted.last_mut().expect("密文有认证标签") ^= 1;
    fs::write(&record, corrupted).expect("模拟损坏");
    assert!(vault.read(&original).is_none());
    fs::write(&record, [0]).expect("模拟截断");
    assert!(vault.read(&original).is_none());
    assert!(vault.write(&original, &password));
    fs::remove_file(&fixture.key).expect("模拟丢失密钥");
    assert!(vault.read(&original).is_none());
    assert!(!fixture.key.exists());
    assert!(vault.write(&original, &password));
    assert_eq!(fixture.open().read(&original).as_ref(), Some(&password));
}

#[test]
fn unsafe_key_and_redirected_storage_are_rejected() {
    let fixture = Fixture::new();
    let connection = source();
    let vault = fixture.open();
    let password = SensitiveText::new(PASSWORD.into());
    assert!(vault.write(&connection, &password));
    fs::set_permissions(&fixture.key, fs::Permissions::from_mode(0o644)).expect("模拟权限放宽");
    assert!(vault.read(&connection).is_none());
    assert!(!vault.write(&connection, &password));
    let moved = fixture.root.path().join("original");
    fs::rename(&fixture.key, &moved).expect("移走密钥");
    fs::set_permissions(&moved, fs::Permissions::from_mode(0o600)).expect("恢复权限");
    symlink(&moved, &fixture.key).expect("模拟密钥路径重定向");
    assert!(vault.read(&connection).is_none());
    assert!(!vault.write(&connection, &password));
    let directory = fixture.profile.join("credentials");
    let redirected = fixture.root.path().join("redirected");
    fs::rename(&directory, &redirected).expect("移走凭据目录");
    symlink(&redirected, &directory).expect("重定向凭据目录");
    assert!(matches!(vault.forget(&connection), ForgetOutcome::SuppressedOnDevice));
    assert_eq!(fs::read_dir(redirected).expect("原目录").count(), 1);
}

#[test]
fn concurrent_first_logins_share_one_durable_device_key() {
    let fixture = Fixture::new();
    let first = source();
    let second = source();
    let password = SensitiveText::new(PASSWORD.into());
    let ready = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        for connection in [&first, &second] {
            let (ready, password, vault) = (&ready, &password, fixture.open());
            scope.spawn(move || {
                ready.wait();
                assert!(vault.write(connection, password));
            });
        }
    });
    for connection in [&first, &second] {
        assert_eq!(fixture.open().read(connection).as_ref(), Some(&password));
    }
}

#[test]
fn missing_device_key_directory_disables_remember_login() {
    let fixture = Fixture::new();
    let vault = CredentialVault { key_directory: None, ..fixture.open() };
    assert!(!vault.available());
    assert!(vault.read(&source()).is_none());
}
