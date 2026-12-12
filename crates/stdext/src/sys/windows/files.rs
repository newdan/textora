use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::null;

use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW, ReplaceFileW};

/// Replace a file and keep the displaced file at the backup path.
///
/// All three paths must be distinct siblings. The caller owns the backup name
/// and is responsible for recovering any partial replacement reported by Windows.
pub fn replace_file_with_backup(target: &Path, staged: &Path, backup: &Path) -> io::Result<()> {
    if target == staged || target == backup || staged == backup {
        return Err(invalid_file_paths());
    }
    let parent = same_parent(target, staged)?;
    if backup.parent() != target.parent() {
        return Err(invalid_file_paths());
    }
    match std::fs::symlink_metadata(backup) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
        Ok(_) => {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "Backup path is occupied"));
        }
    }
    let target = wide_sibling(&parent, target)?;
    let staged = wide_sibling(&parent, staged)?;
    let backup = wide_sibling(&parent, backup)?;
    // All buffers are null-terminated UTF-16 and stay alive for the call. Zero
    // flags request the default attribute and ACL preservation.
    let result = unsafe {
        ReplaceFileW(target.as_ptr(), staged.as_ptr(), backup.as_ptr(), 0, null(), null())
    };
    if result == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// Move a file to an unoccupied name in the same directory.
pub fn move_file_without_replacement(from: &Path, to: &Path) -> io::Result<()> {
    if from == to {
        return Err(invalid_file_paths());
    }
    let parent = same_parent(from, to)?;
    let from = wide_sibling(&parent, from)?;
    let to = wide_sibling(&parent, to)?;
    // The UTF-16 buffers remain live for the call. Neither overwrite nor
    // cross-volume copying is requested.
    let result = unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) };
    if result == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

fn same_parent(first: &Path, second: &Path) -> io::Result<PathBuf> {
    let parent = first.parent().ok_or_else(invalid_file_paths)?;
    if second.parent() != Some(parent) {
        return Err(invalid_file_paths());
    }
    std::fs::canonicalize(parent)
}

fn wide_sibling(parent: &Path, path: &Path) -> io::Result<Vec<u16>> {
    let name = path.file_name().ok_or_else(invalid_file_paths)?;
    let mut path = parent.join(name).as_os_str().encode_wide().collect::<Vec<_>>();
    if path.contains(&0) {
        return Err(invalid_file_paths());
    }
    path.push(0);
    Ok(path)
}

fn invalid_file_paths() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "Windows file paths must be distinct sibling files")
}
