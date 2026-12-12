use std::io::{self, Read};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::outbox::{ChangeKind, Operation};
use crate::synology::WriteAttachment;

use super::{SharedWriteObserver, WriteProgress, WriteStage};

const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

pub(super) fn track(
    files: Vec<WriteAttachment>,
    operation: &Operation,
    observe: SharedWriteObserver,
) -> Vec<WriteAttachment> {
    let Some(size) = files.iter().try_fold(0_u64, |size, file| size.checked_add(file.length))
    else {
        return files;
    };
    if size == 0 {
        return files;
    }
    let progress = Arc::new(UploadProgress {
        observe,
        notebook_id: operation.change.notebook_id.clone(),
        title: operation.change.revision.title.clone(),
        kind: operation.change.kind,
        size,
        sent: AtomicU64::new(0),
    });
    files
        .into_iter()
        .map(|file| WriteAttachment {
            length: file.length,
            reader: Box::new(TrackedAttachment {
                reader: file.reader,
                progress: Arc::clone(&progress),
                last_event: None,
            }),
        })
        .collect()
}

struct UploadProgress {
    observe: SharedWriteObserver,
    notebook_id: String,
    title: String,
    kind: ChangeKind,
    size: u64,
    sent: AtomicU64,
}

impl UploadProgress {
    fn report(&self, sent: u64) {
        (self.observe)(WriteProgress {
            notebook_id: &self.notebook_id,
            title: &self.title,
            kind: self.kind,
            stage: WriteStage::UploadingAttachments { sent, size: self.size },
        });
    }
}

struct TrackedAttachment {
    reader: Box<dyn Read + Send>,
    progress: Arc<UploadProgress>,
    last_event: Option<Instant>,
}

impl Read for TrackedAttachment {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.reader.read(buffer)?;
        if count == 0 {
            return Ok(0);
        }
        let sent = self.progress.sent.fetch_add(count as u64, Ordering::Relaxed) + count as u64;
        let now = Instant::now();
        if sent == self.progress.size
            || self.last_event.is_none_or(|last| now - last >= PROGRESS_INTERVAL)
        {
            self.last_event = Some(now);
            self.progress.report(sent);
        }
        Ok(count)
    }
}
