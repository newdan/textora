use std::fs::{self, OpenOptions};
use std::io::{self, Cursor, Read};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use scraper::Html;

use super::{
    ACCEPTED_MANIFEST, ConfirmedManifest, EditAttachmentPart, Failure, IMAGE_REFERENCES,
    NoteDetail, NoteEdit, NoteRevision, Notebook, Session, Source, WriteAttachment,
    attachment_grant, begin_run, confirm_no_created_sample, dedicated_notebook, download_originals,
    image_reference_count, official_return, with_nas, write_contract,
};

const FIRST_FILE_BYTES: u64 = 128 * 1024;
const ABORTED_FILE_BYTES: u64 = 64 * 1024;
const ABORTED_PREFIX: &[u8] = b"synthetic prefix before upload interruption\n";
const UNSAVED_HTML: &str = "<p>这段合成正文在附件上传中断后不得出现。</p>";
const INTERRUPTED_FILES: [EditAttachmentPart<'static, 'static>; 2] = [
    EditAttachmentPart { filename: "Notora failure fixture first.txt", reference: None },
    EditAttachmentPart { filename: "Notora failure fixture second.txt", reference: None },
];

struct InterruptAfterPrefix {
    prefix: Cursor<&'static [u8]>,
    reached: Arc<AtomicBool>,
}

impl InterruptAfterPrefix {
    fn new(prefix: &'static [u8], reached: Arc<AtomicBool>) -> Self {
        Self { prefix: Cursor::new(prefix), reached }
    }
}

impl Read for InterruptAfterPrefix {
    fn read(&mut self, target: &mut [u8]) -> io::Result<usize> {
        let count = self.prefix.read(target)?;
        if count != 0 || target.is_empty() {
            return Ok(count);
        }
        self.reached.store(true, Ordering::Release);
        Err(io::Error::other("synthetic attachment stream interruption"))
    }
}

#[test]
#[ignore = "interrupts a synthetic multipart creation in the dedicated NAS test notebook"]
fn dedicated_nas_interrupted_multipart_create_leaves_no_note() -> Result<(), Failure> {
    with_nas(|session, source, credentials, journal| {
        let notebook = dedicated_notebook(session, &credentials.notebook)?;
        let grant = attachment_grant(session, source, &notebook)?;
        let probe = journal.join("multipart-create-interrupted");
        fs::create_dir(&probe).map_err(|_| "中断新建验收已开始，请先核对该次提交")?;
        let title = format!("{} 新建中断", begin_run(&probe)?);
        let request = write_contract::create_with_attachments(
            &notebook.object_id,
            &title,
            UNSAVED_HTML,
            &INTERRUPTED_FILES,
        )?;
        let reached = Arc::new(AtomicBool::new(false));
        let outcome = session.probe_multipart_create_for_acceptance(
            &grant,
            source,
            &notebook.object_id,
            &request,
            interrupted_files(&reached),
        );
        if outcome.is_ok() || !reached.load(Ordering::Acquire) {
            return Err("未能复现新建时第二个附件流中断及发送失败".into());
        }
        confirm_no_created_sample(session, &notebook, &title)?;
        println!("multipart 新建的第二个附件流中断后，独立多次枚举确认未留下合成笔记。");
        Ok(())
    })
}

#[test]
#[ignore = "interrupts a synthetic multipart write on the dedicated real NAS test note"]
fn dedicated_nas_interrupted_upload_preserves_prior_version() -> Result<(), Failure> {
    with_nas(|session, source, credentials, journal| {
        let notebook = dedicated_notebook(session, &credentials.notebook)?;
        let (_, baseline) = official_return(session, &notebook, journal)?;
        let mut expected: ConfirmedManifest =
            serde_json::from_slice(&fs::read(journal.join(ACCEPTED_MANIFEST))?)?;
        if expected.note_id != baseline.summary.object_id {
            return Err("远端对象与本机验收记录不符".into());
        }
        let image = expected
            .assets
            .iter()
            .find(|asset| !asset.reference.is_empty())
            .ok_or("本机验收记录缺少行内图片")?;
        if image_reference_count(&Html::parse_fragment(&baseline.html), &image.reference)
            != IMAGE_REFERENCES
        {
            return Err("验收笔记的行内图片引用已变化".into());
        }
        expected.assets.sort_unstable_by(|first, second| first.file_id.cmp(&second.file_id));
        if download_originals(session, &baseline)? != expected.assets {
            return Err("远端原件与已确认的上次附件验收记录不符".into());
        }
        if baseline.summary.version != expected.version {
            println!(
                "同一笔记的版本已更新，已重新核对正文、图片引用和原件摘要，以当前版本开始中断验收。"
            );
        }
        interrupt_upload(session, source, &notebook, &baseline, journal)?;
        let recovered = session.note(&baseline.summary.object_id, &notebook.object_id)?;
        if recovered.summary != baseline.summary
            || recovered.html != baseline.html
            || recovered.attachments != baseline.attachments
            || download_originals(session, &recovered)? != expected.assets
        {
            return Err("附件上传中断后，远端版本、正文或原件发生了变化".into());
        }
        println!(
            "第二个文件的原件流中断后，重新读取确认同一版本的正文和附件清单一致，{} 份旧原件的 SHA-256 均一致。",
            expected.assets.len()
        );
        Ok(())
    })
}

fn interrupt_upload(
    session: &Session,
    source: &Source,
    notebook: &Notebook,
    baseline: &NoteDetail,
    journal: &Path,
) -> Result<(), Failure> {
    let grant = attachment_grant(session, source, notebook)?;
    let revision = NoteRevision::new(&baseline.summary.object_id, baseline.raw["ver"].clone())?;
    let html = format!("{}{UNSAVED_HTML}", baseline.html);
    let request = write_contract::edit_with_attachments(
        &revision,
        NoteEdit { html: Some(&html), ..NoteEdit::default() },
        &INTERRUPTED_FILES,
    )?;
    let reached = Arc::new(AtomicBool::new(false));
    let files = interrupted_files(&reached);
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(journal.join("interrupted-attachment-submission"))
        .map_err(|_| "中断验收已发起，请先核对现有结果")?
        .sync_all()?;
    let result = session.submit_conditional_edit_with_gate(
        &grant,
        source,
        &notebook.object_id,
        &request,
        files,
        || true,
    );
    if result.is_ok() || !reached.load(Ordering::Acquire) {
        return Err("未能复现第二个附件流中断及发送失败".into());
    }
    Ok(())
}

fn interrupted_files(reached: &Arc<AtomicBool>) -> Vec<WriteAttachment> {
    vec![
        WriteAttachment {
            reader: Box::new(io::repeat(b'k').take(FIRST_FILE_BYTES)),
            length: FIRST_FILE_BYTES,
        },
        WriteAttachment {
            reader: Box::new(InterruptAfterPrefix::new(ABORTED_PREFIX, Arc::clone(reached))),
            length: ABORTED_FILE_BYTES,
        },
    ]
}

#[test]
fn interruption_emits_a_partial_chunk_before_failing() {
    let started = Arc::new(AtomicBool::new(false));
    let mut reader = InterruptAfterPrefix::new(b"synthetic-prefix", Arc::clone(&started));
    let mut output = Vec::new();
    assert!(!started.load(Ordering::Acquire));
    assert!(reader.read_to_end(&mut output).is_err());
    assert_eq!(output, b"synthetic-prefix");
    assert!(started.load(Ordering::Acquire));
}
