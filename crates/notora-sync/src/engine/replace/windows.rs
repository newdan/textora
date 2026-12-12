use std::fs::{self, File, OpenOptions};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

use stdext::sys::{
    move_file_without_replacement as move_without_replacement, replace_file_with_backup,
};
use windows_sys::Win32::Foundation::ERROR_UNABLE_TO_MOVE_REPLACEMENT_2;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_SHARE_READ, FILE_SHARE_WRITE,
};

use super::*;

pub(super) struct Exchange<'a> {
    target: &'a Path,
    recovery: &'a Path,
    staged: PathBuf,
    _directory: File,
}

impl<'a> Exchange<'a> {
    pub(super) fn open(target: &'a Path, recovery: &'a Path) -> io::Result<Self> {
        let parent = target.parent().ok_or_else(invalid_path)?;
        if recovery.parent() != Some(parent) || target == recovery {
            return Err(invalid_path());
        }
        let directory = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(parent)?;
        let metadata = directory.metadata()?;
        if !metadata.is_dir() || is_reparse(&metadata) {
            return Err(invalid_path());
        }
        let staged = sibling(recovery, ".stage.0.0.tmp")?;
        if staged == target {
            return Err(invalid_path());
        }
        Ok(Self { target, recovery, staged, _directory: directory })
    }

    pub(super) fn replace(
        &self,
        pending: NamedTempFile,
        expected: &str,
        replacement: &str,
        original: Original,
    ) -> io::Result<ReplaceOutcome> {
        if pending.path().parent() != self.target.parent()
            || [self.target, self.recovery, &self.staged].contains(&pending.path())
        {
            return Err(invalid_path());
        }
        let active = inspect(self.target)?;
        let backup = inspect(self.recovery)?;
        match (active.as_deref(), backup.as_deref()) {
            (Some(active), None) if active == replacement => Ok(ReplaceOutcome::Published),
            (Some(active), None) if active == expected => {
                self.stage(pending, replacement)?;
                self.publish(expected, replacement, original)
            }
            (Some(active), Some(backup)) if active == expected && backup == replacement => {
                // A workspace moved from Unix can still have a pre-exchange checkpoint.
                move_without_replacement(self.recovery, &self.staged)?;
                self.publish(expected, replacement, original)
            }
            (Some(target), Some(backup))
                if target == replacement && (backup == expected || backup == replacement) =>
            {
                self.finish(replacement, original)
            }
            (None, Some(backup)) if backup == expected => {
                self.resume_partial_replace(pending, expected, replacement, original)
            }
            (None, Some(_)) => {
                move_without_replacement(self.recovery, self.target)?;
                Ok(conflict(self.target))
            }
            (_, Some(backup)) if backup != expected && backup != replacement => {
                Ok(conflict(self.recovery))
            }
            _ => Ok(conflict(self.target)),
        }
    }

    fn resume_partial_replace(
        &self,
        pending: NamedTempFile,
        expected: &str,
        replacement: &str,
        original: Original,
    ) -> io::Result<ReplaceOutcome> {
        if inspect(&self.staged)?.as_deref() == Some(replacement) {
            move_without_replacement(&self.staged, self.target)?;
            return self.finish(replacement, original);
        }
        move_without_replacement(self.recovery, self.target)?;
        self.stage(pending, replacement)?;
        self.publish(expected, replacement, original)
    }

    fn stage(&self, pending: NamedTempFile, replacement: &str) -> io::Result<()> {
        match inspect(&self.staged)? {
            Some(digest) if digest == replacement => Ok(()),
            Some(_) => Err(io::Error::new(io::ErrorKind::AlreadyExists, "暂存路径保存了其他正文")),
            None => {
                pending.as_file().sync_all()?;
                pending.persist_noclobber(&self.staged).map_err(|error| error.error)?;
                Ok(())
            }
        }
    }

    fn publish(
        &self,
        expected: &str,
        replacement: &str,
        original: Original,
    ) -> io::Result<ReplaceOutcome> {
        replace_with_backup(self.target, &self.staged, self.recovery)?;
        if inspect(self.recovery)?.as_deref() != Some(expected) {
            return Ok(conflict(self.recovery));
        }
        self.finish(replacement, original)
    }

    fn finish(&self, replacement: &str, original: Original) -> io::Result<ReplaceOutcome> {
        if inspect(self.target)?.as_deref() != Some(replacement) {
            return Ok(conflict(self.target));
        }
        if matches!(original, Original::Archive) {
            for sequence in 0..=u64::MAX {
                let archive = sibling(self.recovery, &format!(".archive.0.{sequence}.tmp"))?;
                match move_without_replacement(self.recovery, &archive) {
                    Ok(()) => return Ok(ReplaceOutcome::Published),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => return Err(error),
                }
            }
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "同步归档名称均已占用"));
        }
        Ok(ReplaceOutcome::Published)
    }

    pub(super) fn restore_uncommitted(&self, replacement: &str) -> io::Result<bool> {
        let Some(original) = inspect(self.recovery)? else { return Ok(false) };
        if original == replacement {
            return Ok(false);
        }
        match inspect(self.target)?.as_deref() {
            None => move_without_replacement(self.recovery, self.target)?,
            Some(body) if body == replacement => {
                replace_with_backup(self.target, self.recovery, &self.staged)?;
                if inspect(&self.staged)?.as_deref() != Some(replacement) {
                    // Keep any simultaneous save at the checkpoint used by conflict capture.
                    move_without_replacement(&self.staged, self.recovery)?;
                    return Ok(false);
                }
            }
            Some(_) => return Ok(false),
        }
        Ok(true)
    }
}

fn sibling(path: &Path, suffix: &str) -> io::Result<PathBuf> {
    let mut name = path.file_stem().ok_or_else(invalid_path)?.to_os_string();
    name.push(suffix);
    Ok(path.with_file_name(name))
}

fn inspect(path: &Path) -> io::Result<Option<String>> {
    let file =
        match OpenOptions::new().read(true).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
    let metadata = file.metadata()?;
    if !metadata.is_file() || is_reparse(&metadata) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "同步正文路径不是普通文件"));
    }
    let mut digest = blake3::Hasher::new();
    digest.update_reader(file)?;
    Ok(Some(digest.finalize().to_hex().to_string()))
}

fn is_reparse(metadata: &fs::Metadata) -> bool {
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

pub(super) fn replace_with_backup(target: &Path, staged: &Path, backup: &Path) -> io::Result<()> {
    let failure = match replace_file_with_backup(target, staged, backup) {
        Ok(()) => return Ok(()),
        Err(error) => error,
    };
    if failure.raw_os_error() == i32::try_from(ERROR_UNABLE_TO_MOVE_REPLACEMENT_2).ok()
        && let Err(recovery) = move_without_replacement(backup, target)
        && recovery.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(recovery);
    }
    Err(failure)
}

fn conflict(path: &Path) -> ReplaceOutcome {
    ReplaceOutcome::Conflict { local_path: path.to_path_buf() }
}

fn invalid_path() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "同步恢复文件必须与目标位于同一普通目录")
}
