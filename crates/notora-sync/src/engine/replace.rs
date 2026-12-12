use std::io;
use std::path::{Path, PathBuf};

use tempfile::NamedTempFile;

#[cfg(windows)]
#[path = "replace/windows.rs"]
mod windows;

#[cfg_attr(
    not(any(windows, target_vendor = "apple", target_os = "linux", target_os = "android")),
    allow(dead_code)
)]
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ReplaceOutcome {
    Published,
    Conflict { local_path: PathBuf },
}

pub(super) enum Original {
    Archive,
    KeepAtCheckpoint,
}

/// Exchanges an existing note with its prepared revision, retaining a concurrent edit at
/// the stable recovery path. The caller gives the same path to every attempt of the intent.
pub(super) fn replace_existing(
    target: &Path,
    recovery: &Path,
    pending: NamedTempFile,
    expected_digest: &str,
    replacement_digest: &str,
    original: Original,
) -> io::Result<ReplaceOutcome> {
    #[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android"))]
    {
        let exchange = platform::Exchange::open(target, recovery, pending.path(), original)?;
        exchange.replace(pending, expected_digest, replacement_digest)
    }
    #[cfg(windows)]
    {
        windows::Exchange::open(target, recovery)?.replace(
            pending,
            expected_digest,
            replacement_digest,
            original,
        )
    }
    #[cfg(not(any(windows, target_vendor = "apple", target_os = "linux", target_os = "android")))]
    {
        let _ = (target, recovery, pending, expected_digest, replacement_digest, original);
        Err(io::Error::new(io::ErrorKind::Unsupported, "当前平台无法安全替换已有同步笔记"))
    }
}

/// Restores an uncommitted original only while the active path still has the staged body.
/// An edit arriving after the check remains reachable at one of the two paths after the exchange.
pub(super) fn restore_uncommitted(
    target: &Path,
    recovery: &Path,
    replacement_digest: &str,
) -> io::Result<bool> {
    #[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android"))]
    {
        let exchange = platform::Exchange::open_pair(target, recovery, Original::KeepAtCheckpoint)?;
        exchange.restore_uncommitted(replacement_digest)
    }
    #[cfg(windows)]
    {
        windows::Exchange::open(target, recovery)?.restore_uncommitted(replacement_digest)
    }
    #[cfg(not(any(windows, target_vendor = "apple", target_os = "linux", target_os = "android")))]
    {
        let _ = (target, recovery, replacement_digest);
        Ok(false)
    }
}

#[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android"))]
mod platform {
    use std::ffi::OsStr;
    use std::fs::{File, Permissions};

    use rustix::fs::{self, CWD, Mode, OFlags, RenameFlags};
    use rustix::io::Errno;

    use super::*;

    pub(super) struct Exchange<'a> {
        directory: File,
        target: &'a Path,
        recovery: &'a Path,
        target_name: &'a OsStr,
        recovery_name: &'a OsStr,
        original: Original,
    }

    enum Contents {
        Missing,
        File { digest: String, permissions: Permissions },
        Other,
    }

    impl Contents {
        fn matches(&self, expected: &str) -> bool {
            matches!(self, Self::File { digest, .. } if digest == expected)
        }
    }

    impl<'a> Exchange<'a> {
        pub(super) fn open(
            target: &'a Path,
            recovery: &'a Path,
            staged: &Path,
            original: Original,
        ) -> io::Result<Self> {
            if staged.parent() != target.parent() || target == staged || recovery == staged {
                return Err(invalid_path());
            }
            Self::open_pair(target, recovery, original)
        }

        pub(super) fn open_pair(
            target: &'a Path,
            recovery: &'a Path,
            original: Original,
        ) -> io::Result<Self> {
            let parent = target.parent().ok_or_else(invalid_path)?;
            let target_name = target.file_name().ok_or_else(invalid_path)?;
            let recovery_name = recovery.file_name().ok_or_else(invalid_path)?;
            if recovery.parent() != Some(parent) || target == recovery {
                return Err(invalid_path());
            }
            let directory = File::from(fs::openat(
                CWD,
                parent,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?);
            Ok(Self { directory, target, recovery, target_name, recovery_name, original })
        }

        pub(super) fn replace(
            &self,
            pending: NamedTempFile,
            expected: &str,
            replacement: &str,
        ) -> io::Result<ReplaceOutcome> {
            let recovery = self.inspect(self.recovery_name)?;
            let active = self.inspect(self.target_name)?;
            if matches!(recovery, Contents::Missing) {
                return self.publish(pending, active, expected, replacement);
            }
            if recovery.matches(replacement) {
                if active.matches(replacement) {
                    return self.finish(replacement);
                }
                if active.matches(expected) {
                    return self.exchange(expected, replacement);
                }
                return Ok(conflict(self.target));
            }
            if recovery.matches(expected) {
                return self.finish(replacement);
            }
            Ok(conflict(self.recovery))
        }

        fn publish(
            &self,
            pending: NamedTempFile,
            active: Contents,
            expected: &str,
            replacement: &str,
        ) -> io::Result<ReplaceOutcome> {
            if active.matches(replacement) {
                return Ok(ReplaceOutcome::Published);
            }
            let Contents::File { digest, permissions } = active else {
                return Ok(conflict(self.target));
            };
            if digest != expected {
                return Ok(conflict(self.target));
            }
            pending.as_file().set_permissions(permissions)?;
            pending.as_file().sync_all()?;
            pending.persist_noclobber(self.recovery).map_err(|failure| failure.error)?;
            self.directory.sync_all()?;
            self.exchange(expected, replacement)
        }

        pub(super) fn exchange(
            &self,
            expected: &str,
            replacement: &str,
        ) -> io::Result<ReplaceOutcome> {
            self.exchange_paths()?;
            if !self.inspect(self.recovery_name)?.matches(expected) {
                return Ok(conflict(self.recovery));
            }
            self.finish(replacement)
        }

        pub(super) fn restore_uncommitted(&self, replacement: &str) -> io::Result<bool> {
            let displaced = self.inspect(self.recovery_name)?;
            if !matches!(displaced, Contents::File { .. })
                || displaced.matches(replacement)
                || !self.inspect(self.target_name)?.matches(replacement)
            {
                return Ok(false);
            }
            self.exchange_paths()?;
            Ok(true)
        }

        fn exchange_paths(&self) -> io::Result<()> {
            fs::renameat_with(
                &self.directory,
                self.recovery_name,
                &self.directory,
                self.target_name,
                RenameFlags::EXCHANGE,
            )
            .map_err(io::Error::from)?;
            self.directory.sync_all()
        }

        fn finish(&self, replacement: &str) -> io::Result<ReplaceOutcome> {
            if !self.inspect(self.target_name)?.matches(replacement) {
                return Ok(conflict(self.target));
            }
            if matches!(self.original, Original::Archive) {
                self.archive_displaced_file()?;
            }
            Ok(ReplaceOutcome::Published)
        }

        fn archive_displaced_file(&self) -> io::Result<()> {
            let stem = self.recovery.file_stem().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "同步恢复文件缺少文件名")
            })?;
            // An editor may still write through a handle to this inode after the exchange.
            // Keep the inode reachable under a hidden name recognized by the file monitor.
            for sequence in 0..=u64::MAX {
                let mut archive = stem.to_os_string();
                archive.push(format!(".archive.0.{sequence}.tmp"));
                match fs::renameat_with(
                    &self.directory,
                    self.recovery_name,
                    &self.directory,
                    &archive,
                    RenameFlags::NOREPLACE,
                ) {
                    Ok(()) => return self.directory.sync_all(),
                    Err(Errno::EXIST) => continue,
                    Err(error) => return Err(error.into()),
                }
            }
            Err(io::Error::new(io::ErrorKind::AlreadyExists, "已有同步归档占用所有可用名称"))
        }

        fn inspect(&self, name: &OsStr) -> io::Result<Contents> {
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
            let file = match fs::openat(&self.directory, name, flags, Mode::empty()) {
                Ok(descriptor) => File::from(descriptor),
                Err(Errno::NOENT) => return Ok(Contents::Missing),
                Err(Errno::LOOP) => return Ok(Contents::Other),
                Err(error) => return Err(error.into()),
            };
            let metadata = file.metadata()?;
            if !metadata.is_file() {
                return Ok(Contents::Other);
            }
            let mut digest = blake3::Hasher::new();
            digest.update_reader(file)?;
            Ok(Contents::File {
                digest: digest.finalize().to_hex().to_string(),
                permissions: metadata.permissions(),
            })
        }
    }

    fn conflict(path: &Path) -> ReplaceOutcome {
        ReplaceOutcome::Conflict { local_path: path.to_path_buf() }
    }

    fn invalid_path() -> io::Error {
        io::Error::new(io::ErrorKind::InvalidInput, "同步恢复文件必须与目标位于同一目录")
    }
}

#[cfg(test)]
#[path = "replace/tests.rs"]
mod tests;
