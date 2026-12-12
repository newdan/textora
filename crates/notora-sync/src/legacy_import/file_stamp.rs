use std::fs::File;
use std::io;

/// The file identity and generation recorded in memory for a single preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FileStamp {
    volume: u64,
    index: u64,
    #[cfg(unix)]
    status_change: (i64, i64),
    #[cfg(windows)]
    created: Option<u64>,
    #[cfg(windows)]
    last_write: Option<u64>,
}

impl FileStamp {
    #[cfg(unix)]
    pub(super) fn capture(file: &File) -> io::Result<Option<Self>> {
        use std::os::unix::fs::MetadataExt;

        let metadata = file.metadata()?;
        Ok((metadata.ino() != 0).then(|| Self {
            volume: metadata.dev(),
            index: metadata.ino(),
            status_change: (metadata.ctime(), metadata.ctime_nsec()),
        }))
    }

    #[cfg(windows)]
    pub(super) fn capture(file: &File) -> io::Result<Option<Self>> {
        let metadata = winapi_util::file::information(file)?;
        Ok((metadata.file_index() != 0).then(|| Self {
            volume: metadata.volume_serial_number(),
            index: metadata.file_index(),
            created: metadata.creation_time(),
            last_write: metadata.last_write_time(),
        }))
    }

    #[cfg(not(any(unix, windows)))]
    pub(super) fn capture(_: &File) -> io::Result<Option<Self>> {
        Ok(None)
    }
}
