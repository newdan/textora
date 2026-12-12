use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use notora_core::NoteId;
use scraper::Html;
use serde::{Deserialize, Serialize};

use super::super::attachments::{
    ACCEPTED_MANIFEST, ConfirmedManifest, FixtureAsset, IMAGE_NAME, IMAGE_REFERENCES,
    download_originals, fixture_assets, image_reference_count, matches_manifest,
};
use super::{
    Catalog, Failure, Mapping, Outbox, Phase, PullControl, PullJob, Session, SessionReader, Store,
    Uuid, Workspace, WriteDevice, WriteDispatchOutcome, approve_sample, begin_run,
    dedicated_notebook, run_next_write, verified_move_notebooks, with_nas, with_product_mapping,
};
use crate::outbox::{Reconciliation, ReconciliationReason, RemoteRevision};
use crate::store::Source;
use crate::synology::{NoteDetail, NoteDisposition};
use crate::write_dispatch::{Error, verified_multipart_create_notebooks};

mod acknowledged_recovery;
mod readonly_pull;

const COMPLETE_WORKSPACE: &str = "product-multipart-workspace";
const COMPLETE_PROFILE: &str = "product-multipart-profile";
const LOST_WORKSPACE: &str = "product-multipart-lost-workspace";
const LOST_PROFILE: &str = "product-multipart-lost-profile";
const LOST_SAMPLE: &str = "product-multipart-lost.json";
const OFFICIAL_RETURN: &str = "product-multipart-official-return.json";
const BODY: &str = "这是产品带附件新建的合成验收笔记。";
const FIRST_DIRECTORY: &str = "附件甲";
const SECOND_DIRECTORY: &str = "附件乙";
const DOCUMENT_NAME: &str = "Notora 同名验收附件.bin";

#[derive(Serialize, Deserialize)]
struct Sample {
    title: String,
    note_id: NoteId,
    operation_id: Uuid,
}

#[derive(Serialize, Deserialize)]
struct LostReceipt {
    sample: Sample,
    remote: RemoteRevision,
}

fn with_queued_sample(
    paths: (&str, &str),
    verify: impl FnOnce(
        &PullJob<'_, SessionReader<'_>>,
        &WriteDevice,
        &Mapping,
        &Session,
        &Path,
        Sample,
    ) -> Result<(), Failure>,
) -> Result<(), Failure> {
    with_nas(|session, connection, credentials, journal| {
        let notebook = dedicated_notebook(session, &credentials.notebook)?;
        verify_grant(session, connection, &notebook.object_id)?;
        with_product_mapping(
            session,
            connection,
            &notebook.object_id,
            journal,
            paths,
            |pull, device, mapping| {
                let sample = queue_sample(pull, mapping)?;
                verify(pull, device, mapping, session, journal, sample)
            },
        )
    })
}

#[test]
#[ignore = "creates one synthetic note with attachments using the product release grant"]
fn dedicated_nas_verify_product_multipart_create() -> Result<(), Failure> {
    with_queued_sample(
        (COMPLETE_WORKSPACE, COMPLETE_PROFILE),
        |pull, device, mapping, session, journal, sample| {
            let outcome = run_next_write(
                pull.store,
                pull.catalog,
                pull.source,
                session,
                pull.control,
                device,
            )?;
            if outcome != WriteDispatchOutcome::Advanced(sample.operation_id) {
                return Err(format!("产品队列未完成附件新建和绑定（{outcome:?}）").into());
            }
            verify_binding(pull, session, mapping, &sample, journal)
        },
    )
}

#[test]
#[ignore = "discards the response to one synthetic multipart creation using the product release grant"]
fn dedicated_nas_lose_product_multipart_receipt() -> Result<(), Failure> {
    with_queued_sample(
        (LOST_WORKSPACE, LOST_PROFILE),
        |pull, device, mapping, session, journal, sample| {
            session.discard_next_create_reply_for_acceptance();
            let outcome = run_next_write(
                pull.store,
                pull.catalog,
                pull.source,
                session,
                pull.control,
                device,
            );
            if !matches!(
                outcome,
                Err(Error::Sending(crate::send_engine::Error::SubmissionUncertain(_)))
            ) {
                return Err("丢失附件新建回执后未进入待核对状态".into());
            }
            verify_pending(pull.store, pull.source, &sample)?;
            let remote = remote_sample(session, &mapping.notebook_id, &sample.title)?;
            check_originals(session, &remote, &sample.title)?;
            let evidence = LostReceipt { sample, remote: revision(&remote) };
            write_evidence(&journal.join(LOST_SAMPLE), &evidence)?;
            println!("NAS 已创建一篇带三份原件的合成笔记。产品未收到回执，保留原操作待核对。");
            Ok(())
        },
    )
}

#[test]
#[ignore = "reopens the real multipart queue under a new NAS session without resending"]
fn dedicated_nas_reopen_lost_product_multipart_receipt() -> Result<(), Failure> {
    with_nas(|session, connection, credentials, journal| {
        let notebook = dedicated_notebook(session, &credentials.notebook)?;
        verify_grant(session, connection, &notebook.object_id)?;
        let evidence: LostReceipt = serde_json::from_slice(&fs::read(journal.join(LOST_SAMPLE))?)?;
        let workspace = Workspace::open_or_initialize(&journal.join(LOST_WORKSPACE))?;
        let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))?;
        let store = Store::open(&workspace)?;
        let source = store.active_source()?.ok_or("缺少原验收来源")?;
        let device = WriteDevice::new(journal.join(LOST_PROFILE));
        verify_pending(&store, &source, &evidence.sample)?;
        let outcome =
            run_next_write(&store, &catalog, &source, session, &PullControl::default(), &device)?;
        if outcome != WriteDispatchOutcome::AwaitingReadBack(evidence.sample.operation_id) {
            return Err("重新登录后原附件新建操作未保持待核对".into());
        }
        verify_pending(&store, &source, &evidence.sample)?;
        let remote = remote_sample(session, &notebook.object_id, &evidence.sample.title)?;
        if revision(&remote) != evidence.remote {
            return Err("重开队列后 NAS 合成笔记的身份或版本变化".into());
        }
        check_originals(session, &remote, &evidence.sample.title)?;
        println!("重新登录及重开队列后，原操作仍待核对，NAS 中只有同一个完整的合成对象。");
        Ok(())
    })
}

#[test]
#[ignore = "reads the synthetic multipart note after opening it in the official desktop client"]
fn dedicated_nas_read_product_multipart_official_return() -> Result<(), Failure> {
    with_nas(|session, _, credentials, journal| {
        let notebook = dedicated_notebook(session, &credentials.notebook)?;
        let sent: ConfirmedManifest =
            serde_json::from_slice(&fs::read(journal.join(ACCEPTED_MANIFEST))?)?;
        let workspace = Workspace::open_or_initialize(&journal.join(COMPLETE_WORKSPACE))?;
        let store = Store::open(&workspace)?;
        let source = store.active_source()?.ok_or("缺少原验收来源")?;
        let baseline = store
            .baselines(&source)?
            .into_iter()
            .find(|entry| {
                entry.object_id == sent.note_id
                    && entry.notebook_id == notebook.object_id
                    && entry.version == sent.version
            })
            .ok_or("缺少与原验收回执匹配的本机绑定")?;
        let remote = session.note(&sent.note_id, &notebook.object_id)?;
        let current = check_originals(session, &remote, &baseline.title)?;
        if current.assets != sent.assets {
            return Err("官方客户端打开后，同一对象的附件身份或原件发生变化".into());
        }
        let body_matches = store.object(&baseline.html)? == remote.html.as_bytes();
        write_evidence(&journal.join(OFFICIAL_RETURN), &current)?;
        println!(
            "官方客户端打开后的 NAS 回读核对了同一对象、原标题和全部原件。回执版本是否相同：{}。原始 HTML 是否逐字节相同：{}。",
            current.version == sent.version,
            body_matches
        );
        Ok(())
    })
}

fn verify_grant(session: &Session, source: &Source, notebook_id: &str) -> Result<(), Failure> {
    if verified_multipart_create_notebooks(source, session) != [notebook_id]
        || !verified_move_notebooks(source, session).is_empty()
    {
        return Err("产品构建尚未登记该专用笔记本的附件新建资格".into());
    }
    Ok(())
}

fn queue_sample(
    pull: &PullJob<'_, SessionReader<'_>>,
    mapping: &Mapping,
) -> Result<Sample, Failure> {
    let title = format!("{} 产品附件新建", begin_run(pull.workspace.root())?);
    let directory = pull.workspace.root().join(&mapping.directory);
    for subdirectory in [FIRST_DIRECTORY, SECOND_DIRECTORY] {
        fs::create_dir_all(directory.join(subdirectory))?;
    }
    let [image, first, second] = originals("unused-for-local-files");
    for (path, bytes) in [
        (directory.join(IMAGE_NAME), image.contents),
        (directory.join(FIRST_DIRECTORY).join(DOCUMENT_NAME), first.contents),
        (directory.join(SECOND_DIRECTORY).join(DOCUMENT_NAME), second.contents),
    ] {
        write_original(&path, bytes)?;
    }
    let relative = mapping.directory.join(format!("{title}.md"));
    let body = format!(
        "{BODY}\n\n![插图](<{IMAGE_NAME}>)\n\n![同图](<./{IMAGE_NAME}>)\n\n[**文件一**](<{FIRST_DIRECTORY}/{DOCUMENT_NAME}>)\n\n[文件二](<{SECOND_DIRECTORY}/{DOCUMENT_NAME}>)\n"
    );
    write_original(&pull.workspace.root().join(&relative), body.as_bytes())?;
    let (note_id, operation_id) = approve_sample(pull, mapping, &relative)?;
    let operations = Outbox::open(pull.store)?.operations(pull.source)?;
    let operation =
        operations.iter().find(|entry| entry.id == operation_id).ok_or("找不到已审批的新建操作")?;
    let approved =
        crate::outbound_projection::prepare_multipart_create(pull.store, operation, &relative)?;
    if approved.file_digests.len() != originals("unused-for-local-files").len() {
        return Err("验收文件未全部被识别为已审批附件".into());
    }
    Ok(Sample { title, note_id, operation_id })
}

fn originals(reference: &str) -> [FixtureAsset<'_>; 3] {
    let [image, mut first, mut second] = fixture_assets(reference);
    first.name = DOCUMENT_NAME;
    second.name = DOCUMENT_NAME;
    [image, first, second]
}

fn verify_binding(
    pull: &PullJob<'_, SessionReader<'_>>,
    session: &Session,
    mapping: &Mapping,
    sample: &Sample,
    journal: &Path,
) -> Result<(), Failure> {
    let baseline = pull
        .store
        .baselines(pull.source)?
        .into_iter()
        .find(|entry| entry.note_id == sample.note_id)
        .ok_or("附件新建回读后未绑定原本机笔记")?;
    let remote = session.note(&baseline.object_id, &mapping.notebook_id)?;
    if remote.summary.version != baseline.version || baseline.local_attachment_aliases.len() != 3 {
        return Err("绑定版本或本地附件关联与独立回读不符".into());
    }
    if remote.raw.pointer("/commit_msg/first_version").and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        return Err("NAS 仍将已定稿笔记标记为首次编辑草稿".into());
    }
    let manifest = check_originals(session, &remote, &sample.title)?;
    let mut expected = originals("unused-for-local-files")
        .map(|asset| blake3::hash(asset.contents).to_hex().to_string());
    expected.sort();
    let mut actual = baseline
        .resources
        .iter()
        .map(|resource| {
            let contents = fs::read(pull.workspace.root().join(&resource.relative_path))?;
            Ok(blake3::hash(&contents).to_hex().to_string())
        })
        .collect::<Result<Vec<_>, std::io::Error>>()?;
    actual.sort();
    if actual != expected {
        return Err("发布的三份离线原件与审批内容不符".into());
    }
    write_evidence(&journal.join(ACCEPTED_MANIFEST), &manifest)?;
    println!(
        "产品正常队列通过设备核对、映射授权和审批，一次提交三份原件并绑定原本机 NoteId。双图片引用、同名文件、NAS 回读和离线原件校验通过。"
    );
    Ok(())
}

fn check_originals(
    session: &Session,
    remote: &NoteDetail,
    title: &str,
) -> Result<ConfirmedManifest, Failure> {
    let mut inline = remote.attachments.iter().filter(|file| !file.reference.is_empty());
    let image = inline.next().ok_or("产品回读没有图片原件")?;
    if inline.next().is_some()
        || remote.summary.title != title
        || !remote.html.contains(BODY)
        || image_reference_count(&Html::parse_fragment(&remote.html), &image.reference)
            != IMAGE_REFERENCES
    {
        return Err("回读标题、正文或同图引用不符".into());
    }
    let assets = download_originals(session, remote)?;
    if !matches_manifest(&originals(&image.reference), &assets) {
        return Err("原件名称、标识或字节不符".into());
    }
    Ok(ConfirmedManifest {
        note_id: remote.summary.object_id.clone(),
        version: remote.summary.version.clone(),
        assets,
    })
}

fn verify_pending(store: &Store, source: &Source, sample: &Sample) -> Result<(), Failure> {
    let operations = Outbox::open(store)?.operations(source)?;
    if !operations.iter().any(|entry| {
        entry.id == sample.operation_id
            && entry.note_id == sample.note_id
            && matches!(
                entry.phase,
                Phase::NeedsReconciliation {
                    pending: Reconciliation::Submission { response: None, .. },
                    reason: ReconciliationReason::UnverifiedCreate,
                }
            )
    }) || store.baselines(source)?.iter().any(|entry| entry.note_id == sample.note_id)
    {
        return Err("无回执操作没有保留原 NoteId 和待核对记录".into());
    }
    Ok(())
}

fn remote_sample(session: &Session, notebook_id: &str, title: &str) -> Result<NoteDetail, Failure> {
    let matches = session
        .notes()?
        .into_iter()
        .filter(|note| {
            note.parent_id == notebook_id
                && note.title == title
                && note.disposition == NoteDisposition::Active
        })
        .collect::<Vec<_>>();
    let [note] = matches.as_slice() else {
        return Err("专用笔记本中没有唯一的合成笔记".into());
    };
    Ok(session.note(&note.object_id, notebook_id)?)
}

fn revision(remote: &NoteDetail) -> RemoteRevision {
    RemoteRevision {
        notebook_id: remote.summary.parent_id.clone(),
        object_id: remote.summary.object_id.clone(),
        version: remote.summary.version.clone(),
    }
}

fn write_evidence(path: &Path, evidence: &impl Serialize) -> Result<(), Failure> {
    write_original(path, &serde_json::to_vec(evidence)?)
}

fn write_original(path: &Path, bytes: &[u8]) -> Result<(), Failure> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}
