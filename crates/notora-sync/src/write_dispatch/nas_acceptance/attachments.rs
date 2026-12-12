use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Cursor;
use std::path::Path;

use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{
    EDITED_TEXT, Failure, OFFICIAL_TEXT, ORIGINAL_TEXT, Source, Uuid, acceptance_grant, begin_run,
    dedicated_notebook, fixture_html, has_element_text, matches_fixture, official_return, with_nas,
};
use crate::outbox::inline_attachment_reference;
use crate::synology::write_contract::{self, EditAttachmentPart, NoteEdit, NoteRevision};
use crate::synology::{NoteDetail, Notebook, Session, WriteAttachment};

mod interrupted;

#[path = "../../../examples/verify_nas/official_cache.rs"]
mod official_cache;

pub(super) const IMAGE_NAME: &str = "Notora 验收图片.png";
const DOCUMENT_NAME: &str = "Notora 同名验收附件.txt";
pub(super) const IMAGE_REFERENCES: usize = 2;
pub(super) const ACCEPTED_MANIFEST: &str = "uploaded-attachments.json";
const PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 48, 0, 0, 0, 24, 8, 2,
    0, 0, 0, 51, 159, 233, 139, 0, 0, 0, 52, 73, 68, 65, 84, 120, 156, 99, 208, 204, 123, 78, 21,
    244, 105, 181, 9, 85, 16, 195, 168, 131, 70, 29, 52, 234, 160, 81, 7, 141, 58, 104, 212, 65,
    163, 14, 26, 117, 208, 168, 131, 70, 29, 52, 234, 160, 81, 7, 141, 44, 7, 1, 0, 229, 39, 114,
    42, 62, 82, 229, 166, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

#[derive(Clone, Copy)]
pub(super) struct FixtureAsset<'a> {
    pub(super) name: &'static str,
    pub(super) reference: Option<&'a str>,
    pub(super) contents: &'static [u8],
}

pub(super) fn fixture_assets(reference: &str) -> [FixtureAsset<'_>; 3] {
    [
        FixtureAsset { name: IMAGE_NAME, reference: Some(reference), contents: PNG },
        FixtureAsset {
            name: DOCUMENT_NAME,
            reference: None,
            contents: b"Notora attachment fixture 1\n",
        },
        FixtureAsset {
            name: DOCUMENT_NAME,
            reference: None,
            contents: b"Notora attachment fixture 2\n",
        },
    ]
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ReceivedAsset {
    pub(super) file_id: String,
    name: String,
    reference: String,
    bytes: u64,
    sha256: String,
}

#[derive(Serialize, Deserialize)]
pub(super) struct ConfirmedManifest {
    pub(super) note_id: String,
    pub(super) version: String,
    pub(super) assets: Vec<ReceivedAsset>,
}

#[test]
#[ignore = "sends one experimental multipart creation to the dedicated NAS acceptance notebook"]
fn dedicated_nas_probe_create_with_attachment() -> Result<(), Failure> {
    with_nas(|session, source, credentials, journal| {
        let notebook = dedicated_notebook(session, &credentials.notebook)?;
        let grant = attachment_grant(session, source, &notebook)?;
        let probe = journal.join("multipart-create");
        fs::create_dir(&probe).map_err(|_| "附件新建验收已开始，请先核对该次提交")?;
        let title = format!("{} 附件新建", begin_run(&probe)?);
        let reference = inline_attachment_reference(Uuid::new_v4(), 0);
        let fixtures = fixture_assets(&reference);
        let html = with_fixture_images(&fixture_html(ORIGINAL_TEXT), &reference);
        let parts = fixtures
            .iter()
            .map(|asset| EditAttachmentPart { filename: asset.name, reference: asset.reference })
            .collect::<Vec<_>>();
        let request =
            write_contract::create_with_attachments(&notebook.object_id, &title, &html, &parts)?;
        let originals = fixtures
            .iter()
            .map(|asset| WriteAttachment {
                reader: Box::new(Cursor::new(asset.contents)),
                length: asset.contents.len() as u64,
            })
            .collect();
        let outcome = session.probe_multipart_create_for_acceptance(
            &grant,
            source,
            &notebook.object_id,
            &request,
            originals,
        );
        verify_multipart_creation(session, &notebook, &title, &fixtures, &reference, outcome)
    })
}

fn verify_multipart_creation(
    session: &Session,
    notebook: &Notebook,
    title: &str,
    fixtures: &[FixtureAsset<'_>],
    reference: &str,
    outcome: Result<Option<crate::outbox::RemoteRevision>, crate::synology::Error>,
) -> Result<(), Failure> {
    let revision = match outcome {
        Ok(Some(revision)) => revision,
        Ok(None) => return Err("multipart 新建缺少可信对象 ID 或版本，停止且不重试".into()),
        Err(error) => {
            confirm_no_created_sample(session, notebook, title)?;
            let code = error.code().ok_or(error)?;
            println!(
                "NAS 拒绝了 multipart 新建（错误码 {code}），专用笔记本的连续只读枚举未找到合成对象。"
            );
            return Ok(());
        }
    };
    let detail = session.note(&revision.object_id, &notebook.object_id)?;
    if detail.summary.version != revision.version || !matches_fixture(&detail, title, ORIGINAL_TEXT)
    {
        return Err("multipart 新建返回对象，但回读版本或正文与所提交的内容不符".into());
    }
    if !matches_manifest(fixtures, &download_originals(session, &detail)?) {
        return Err("multipart 新建提交了合成笔记正文，但原件未随笔记完整提交".into());
    }
    if image_reference_count(&Html::parse_fragment(&detail.html), reference) != IMAGE_REFERENCES {
        return Err("multipart 新建后的图片出现位置或引用不符".into());
    }
    println!("一次 multipart 新建成功。独立回读确认对象、版本、正文、两处图片引用及原件 SHA-256。");
    Ok(())
}

fn confirm_no_created_sample(
    session: &Session,
    notebook: &Notebook,
    title: &str,
) -> Result<(), Failure> {
    for _ in 0..3 {
        if session.notes()?.iter().any(|note| note.title == title) {
            return Err("multipart 新建失败后远端留下了合成对象，无法保证原子提交".into());
        }
        if !session.notebooks()?.iter().any(|visible| visible.object_id == notebook.object_id) {
            return Err("测试笔记本已不可见，不能确认新建结果".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(400));
    }
    Ok(())
}

#[test]
#[ignore = "uploads synthetic originals only to the dedicated real NAS acceptance note"]
fn dedicated_nas_upload_attachments() -> Result<(), Failure> {
    with_nas(|session, source, credentials, journal| {
        let notebook = dedicated_notebook(session, &credentials.notebook)?;
        let (_, baseline) = official_return(session, &notebook, journal)?;
        if !baseline.attachments.is_empty() {
            return Err("验收笔记已有附件，请先通过回读核对现有结果".into());
        }
        let reference = inline_attachment_reference(Uuid::new_v4(), 0);
        let fixtures = fixture_assets(&reference);
        submit_attachments(session, source, &notebook, &baseline, &fixtures, &reference, journal)?;
        let confirmed = session.note(&baseline.summary.object_id, &notebook.object_id)?;
        confirm_upload(session, &baseline, &confirmed, &fixtures, &reference, journal)
    })
}

fn submit_attachments(
    session: &Session,
    source: &Source,
    notebook: &Notebook,
    baseline: &NoteDetail,
    fixtures: &[FixtureAsset<'_>],
    reference: &str,
    journal: &Path,
) -> Result<(), Failure> {
    let grant = attachment_grant(session, source, notebook)?;
    let html = with_fixture_images(&baseline.html, reference);
    let parts = fixtures
        .iter()
        .map(|asset| EditAttachmentPart { filename: asset.name, reference: asset.reference })
        .collect::<Vec<_>>();
    let revision = NoteRevision::new(&baseline.summary.object_id, baseline.raw["ver"].clone())?;
    let candidate = write_contract::edit_with_attachments(
        &revision,
        NoteEdit { html: Some(&html), ..NoteEdit::default() },
        &parts,
    )?;
    let files = fixtures
        .iter()
        .map(|asset| WriteAttachment {
            reader: Box::new(Cursor::new(asset.contents)),
            length: asset.contents.len() as u64,
        })
        .collect();
    session.confirm_detail(baseline)?;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(journal.join("routed-attachment-submission"))
        .map_err(|_| "附件上传已发起，请先核对此前提交的结果")?
        .sync_all()?;
    let submitted = session.submit_conditional_edit_with_gate(
        &grant,
        source,
        &notebook.object_id,
        &candidate,
        files,
        || true,
    );
    match submitted {
        Ok(true) => Ok(()),
        Ok(false) => Err("附件上传在发送前停止".into()),
        Err(failure) => {
            session.confirm_detail(baseline)?;
            println!("附件提交被拒绝后，独立回读确认原有版本、正文和清单一致。");
            Err(failure.into())
        }
    }
}

fn attachment_grant(
    session: &Session,
    source: &Source,
    notebook: &Notebook,
) -> Result<super::WriteGrant, Failure> {
    let mut grant = acceptance_grant(session, source, notebook)?;
    grant.conditional_edit = Some(super::AttachmentCapability::Atomic);
    grant.acknowledged_create = Some(super::AttachmentCapability::Atomic);
    grant.standalone_attachments = true;
    Ok(grant)
}

fn with_fixture_images(html: &str, reference: &str) -> String {
    let image = format!(
        r#"<p><img class="syno-notestation-image-object" ref="{reference}" src="webman/3rdparty/NoteStation/images/transparent.gif" alt="Notora 验收图片"></p>"#,
    );
    format!("{html}{}", image.repeat(IMAGE_REFERENCES))
}

fn confirm_upload(
    session: &Session,
    baseline: &NoteDetail,
    confirmed: &NoteDetail,
    fixtures: &[FixtureAsset<'_>],
    reference: &str,
    journal: &Path,
) -> Result<(), Failure> {
    let html = Html::parse_fragment(&confirmed.html);
    if confirmed.summary.version == baseline.summary.version
        || image_reference_count(&html, reference) != IMAGE_REFERENCES
        || !matches_fixture(confirmed, &baseline.summary.title, EDITED_TEXT)
        || !has_element_text(&html, "p, div", OFFICIAL_TEXT)
    {
        return Err("附件提交后未能同时确认版本推进、正文保留和两处图片引用".into());
    }
    let assets = download_originals(session, confirmed)?;
    fs::write(journal.join("observed-attachments.json"), serde_json::to_vec(&assets)?)?;
    if !matches_manifest(fixtures, &assets) {
        return Err("回读附件的独立 ID、原名、引用或原件字节与上传不一致".into());
    }
    fs::write(
        journal.join(ACCEPTED_MANIFEST),
        serde_json::to_vec(&ConfirmedManifest {
            note_id: confirmed.summary.object_id.clone(),
            version: confirmed.summary.version.clone(),
            assets,
        })?,
    )?;
    println!(
        "一次条件 multipart 写入后读回 3 份原件。两处行内图片引用指向同一原件，同名普通附件具有不同 ID，全部原件 SHA-256 与上传内容一致。"
    );
    Ok(())
}

pub(super) fn image_reference_count(html: &Html, reference: &str) -> usize {
    let images = Selector::parse("img[ref]").expect("固定的正文图像选择器");
    html.select(&images).filter(|element| element.attr("ref") == Some(reference)).count()
}

pub(super) fn download_originals(
    session: &Session,
    confirmed: &NoteDetail,
) -> Result<Vec<ReceivedAsset>, Failure> {
    let mut assets = confirmed
        .attachments
        .iter()
        .map(|asset| {
            let mut digest = Sha256::new();
            let reply = session.download_attachment(confirmed, asset, &mut digest)?;
            Ok(ReceivedAsset {
                file_id: asset.file_id.clone(),
                name: asset.name.clone(),
                reference: asset.reference.clone(),
                bytes: reply.bytes,
                sha256: format!("{:x}", digest.finalize()),
            })
        })
        .collect::<Result<Vec<_>, Failure>>()?;
    session.confirm_detail(confirmed)?;
    assets.sort_unstable_by(|first, second| first.file_id.cmp(&second.file_id));
    Ok(assets)
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(super) fn matches_manifest(fixtures: &[FixtureAsset<'_>], received: &[ReceivedAsset]) -> bool {
    let ids = received.iter().map(|asset| asset.file_id.as_str()).collect::<HashSet<_>>();
    if ids.len() != received.len() || ids.contains("") {
        return false;
    }
    let mut expected = fixtures
        .iter()
        .map(|asset| {
            (
                asset.name,
                asset.reference.unwrap_or_default(),
                asset.contents.len() as u64,
                hash(asset.contents),
            )
        })
        .collect::<Vec<_>>();
    let mut observed = received
        .iter()
        .map(|asset| {
            (asset.name.as_str(), asset.reference.as_str(), asset.bytes, asset.sha256.clone())
        })
        .collect::<Vec<_>>();
    observed.sort_unstable();
    expected.sort_unstable();
    observed == expected
}

#[test]
#[ignore = "compares confirmed synthetic attachments with the official desktop client's local cache"]
fn official_cache_matches_uploaded_attachments() -> Result<(), Failure> {
    let profile = std::env::var_os("NOTORA_OFFICIAL_CACHE_DIRECTORY")
        .ok_or("请指定官方客户端的本机缓存目录")?;
    let cache = official_cache::OfficialCache::open(Path::new(&profile))?;
    let verified: ConfirmedManifest = serde_json::from_slice(&fs::read(ACCEPTED_MANIFEST)?)?;
    for asset in &verified.assets {
        if cache.digest(&verified.note_id, &verified.version, &asset.file_id)? != asset.sha256 {
            return Err("官方客户端缓存原件与 NAS 回读摘要不一致".into());
        }
    }
    println!(
        "官方客户端本地缓存中，同一对象及版本的 {} 份原始附件 SHA-256 均一致。",
        verified.assets.len()
    );
    Ok(())
}

#[test]
fn matches_same_named_attachments_by_digest_without_reusing_file_ids() {
    let fixture = fixture_assets("fixture-reference");
    let mut observed: Vec<_> = fixture
        .iter()
        .enumerate()
        .rev()
        .map(|(index, source)| ReceivedAsset {
            file_id: format!("test-file-{index}"),
            name: source.name.into(),
            reference: source.reference.unwrap_or_default().into(),
            bytes: source.contents.len() as u64,
            sha256: hash(source.contents),
        })
        .collect();
    assert!(matches_manifest(&fixture, &observed));
    observed[1].file_id = observed[0].file_id.clone();
    assert!(!matches_manifest(&fixture, &observed));
    observed[1].file_id = "distinct-id".into();
    observed[1].sha256 = observed[0].sha256.clone();
    assert!(!matches_manifest(&fixture, &observed));
}
