#[cfg(unix)]
use std::fs::File;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let permissions = fs::metadata(path).ok().map(|metadata| metadata.permissions());
    write_and_replace(path, &temporary_path(path), bytes, permissions).map_err(|error| error.source)
}

/// 产品层按失败路径或写入阶段构造自己的错误，避免丢失 I/O 来源。
#[derive(Debug)]
pub struct MetadataWriteError {
    pub operation: &'static str,
    pub path: PathBuf,
    pub source: io::Error,
}

/// 元数据文件沿用新建文件的默认权限，不复制旧文件权限。
pub fn atomic_write_metadata(path: &Path, bytes: &[u8]) -> Result<(), MetadataWriteError> {
    write_and_replace(path, &temporary_path(path), bytes, None)
}

fn temporary_path(path: &Path) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    path.parent()
        .unwrap_or(Path::new(""))
        .join(format!(".{name}.{}.{sequence}.tmp", std::process::id()))
}

struct PendingFile<'a> {
    pending_path: Option<&'a Path>,
}

impl Drop for PendingFile<'_> {
    fn drop(&mut self) {
        if let Some(path) = self.pending_path {
            let _ = fs::remove_file(path);
        }
    }
}

fn write_and_replace(
    path: &Path,
    temporary: &Path,
    bytes: &[u8],
    permissions: Option<fs::Permissions>,
) -> Result<(), MetadataWriteError> {
    let failure = |operation, path: &Path, source| MetadataWriteError {
        operation,
        path: path.to_owned(),
        source,
    };
    let parent = path.parent().unwrap_or(Path::new(""));
    fs::create_dir_all(parent)
        .map_err(|error| failure("create metadata directory", parent, error))?;
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temporary)
        .map_err(|error| failure("create temporary metadata", temporary, error))?;
    // 只有独占创建成功的临时文件才归本次写入清理。
    let mut guard = PendingFile { pending_path: Some(temporary) };
    let mut file = file;
    if let Some(permissions) = permissions {
        let _ = file.set_permissions(permissions);
    }
    file.write_all(bytes)
        .and_then(|()| file.flush())
        .map_err(|error| failure("write temporary metadata", temporary, error))?;
    file.sync_all().map_err(|error| failure("sync temporary metadata", temporary, error))?;
    drop(file);
    fs::rename(temporary, path).map_err(|error| failure("replace metadata", path, error))?;
    guard.pending_path = None;

    #[cfg(unix)]
    if let Ok(dir) = File::open(if parent.as_os_str().is_empty() { Path::new(".") } else { parent })
    {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_files(dir: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file()
                    && let Some(name) = path.file_name().and_then(|n| n.to_str())
                    && name.ends_with(".tmp")
                {
                    files.push(path);
                }
            }
        }
        files
    }

    #[test]
    fn a_temporary_name_collision_never_removes_an_unowned_file() {
        let directory = tempfile::tempdir().expect("独立的配置目录");
        let target = directory.path().join("settings.toml");
        let occupied = temporary_path(&target);
        fs::write(&target, b"previous").expect("旧配置");
        fs::write(&occupied, b"other writer").expect("模拟另一个写入者");
        let error =
            write_and_replace(&target, &occupied, b"next", None).expect_err("重名时禁止覆盖");
        assert_eq!(error.source.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(error.path, occupied);
        assert_eq!(fs::read(&target).expect("旧配置必须保留"), b"previous");
        assert_eq!(fs::read(&occupied).expect("其他写入者的文件必须保留"), b"other writer");
    }

    #[test]
    fn metadata_errors_identify_the_failed_stage_and_leave_no_partial_file() {
        let directory = tempfile::tempdir().expect("独立的配置目录");
        let target = directory.path().join("metadata.toml");
        fs::create_dir(&target).expect("模拟目标被目录占用");
        let error = atomic_write_metadata(&target, b"replacement").expect_err("禁止覆盖目录");
        assert_eq!(error.operation, "replace metadata");
        assert_eq!(error.path, target);
        assert!(target.is_dir());
        assert!(temp_files(directory.path()).is_empty());

        let parent = directory.path().join("blocked");
        fs::write(&parent, b"occupied").expect("模拟父路径被文件占用");
        let error = atomic_write_metadata(&parent.join("metadata.toml"), b"replacement")
            .expect_err("父目录不可用");
        assert_eq!(error.operation, "create metadata directory");
        assert_eq!(error.path, parent);
        assert_eq!(fs::read(parent).expect("父路径内容必须保留"), b"occupied");
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_preserves_existing_permissions() {
        use std::os::unix::fs::PermissionsExt;
        const OWNER_READ_WRITE: u32 = 0o600;
        let directory = tempfile::tempdir().expect("独立的配置目录");
        let path = directory.path().join("session.toml");
        fs::write(&path, b"old").expect("原始配置");
        fs::set_permissions(&path, fs::Permissions::from_mode(OWNER_READ_WRITE))
            .expect("限制访问权限");
        atomic_write(&path, b"new").expect("替换配置");
        let mode = fs::metadata(path).expect("读取新配置权限").permissions().mode();
        assert_eq!(mode & 0o777, OWNER_READ_WRITE);
    }

    #[test]
    fn atomic_write_replaces_existing_contents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.toml");
        std::fs::write(&path, b"old").unwrap();
        atomic_write(&path, b"new").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert_eq!(temp_files(dir.path()), Vec::<PathBuf>::new());
    }

    #[test]
    fn atomic_write_creates_missing_parent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/state.toml");
        atomic_write(&path, b"state").unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"state");
    }

    #[test]
    fn failed_rename_does_not_leave_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let target_directory = dir.path().join("target");
        std::fs::create_dir(&target_directory).unwrap();
        assert!(atomic_write(&target_directory, b"state").is_err());
        assert_eq!(temp_files(dir.path()), Vec::<PathBuf>::new());
    }
}
