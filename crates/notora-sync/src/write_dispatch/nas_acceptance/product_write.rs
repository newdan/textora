use std::fs::{self, OpenOptions};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use notora_core::{Catalog, NoteId, Workspace, scan::scan_workspace};
use uuid::Uuid;

use super::{
    Failure, Session, UpdatedNote, VERIFIED_RELEASE, acceptance_grant, begin_run,
    dedicated_notebook, with_nas,
};
use crate::engine::{Baseline, ItemState, PullControl, PullJob, PullScope, SessionReader};
use crate::outbox::{Outbox, Phase, RemoteRevision};
use crate::store::{Mapping, Source, Store};
use crate::synology::{NoteDetail, ReleaseEvidence};
use crate::write_device::{WriteDevice, WriteReview};
use crate::write_dispatch::{
    LocalPendingReason, WriteDispatchOutcome,
    deployments::{FORMAT, deployment_fingerprint},
    run_next_write, verified_move_notebooks, verified_write_notebooks,
};
use crate::writeback_review::{
    SavedObservation, capture_observed_in_mapping, enqueue_selection, preview,
};

const MANIFEST: &str = "local-verified-write-deployments.json";
pub(super) const WORKSPACE: &str = "product-write-workspace";
const MAPPING_DIRECTORY: &str = "approved";
const BODY: &str = "这是一篇专用于产品写回验收的合成笔记。";
const LOCAL_EDIT: &str = "这段修改应留在本机。";

mod multipart;
mod reviewed;

#[test]
#[ignore = "exports a private build manifest after the dedicated NAS acceptance has passed"]
fn dedicated_nas_export_verified_deployment() -> Result<(), Failure> {
    with_nas(|session, source, credentials, journal| {
        let notebook = dedicated_notebook(session, &credentials.notebook)?;
        acceptance_grant(session, source, &notebook)?;
        let created: RemoteRevision =
            serde_json::from_slice(&fs::read(journal.join("created.json"))?)?;
        let updated: UpdatedNote =
            serde_json::from_slice(&fs::read(journal.join("updated.json"))?)?;
        if created.notebook_id != notebook.object_id
            || updated.notebook_id != notebook.object_id
            || created.object_id != updated.object_id
            || created.version == updated.version
        {
            return Err("本机验收记录未能确认专用笔记本中的新建及独立回读".into());
        }

        let fingerprint = deployment_fingerprint(source, session, &notebook.object_id);
        let release: ReleaseEvidence =
            serde_json::from_slice(&fs::read(journal.join(VERIFIED_RELEASE))?)?;
        if session.write_release_evidence(true)? != release {
            return Err("当前安装版本与真机写入验收记录不符，需重新验收".into());
        }
        let manifest = serde_json::json!({
            "format": FORMAT,
            "deployments": [{
                "notebook_id": notebook.object_id,
                "fingerprint": fingerprint.to_hex().as_str(),
                "release": release,
                "scope": "acknowledged_plain_create",
            }],
        });
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(journal.join(MANIFEST))?;
        serde_json::to_writer(&mut file, &manifest)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        println!("已在本机写入专用笔记本的发布资格清单。");
        Ok(())
    })
}

#[test]
#[ignore = "creates one synthetic note through the production path using the private build manifest"]
fn dedicated_nas_verify_product_write_grant() -> Result<(), Failure> {
    with_nas(|session, connection, credentials, journal| {
        let notebook = dedicated_notebook(session, &credentials.notebook)?;
        if verified_write_notebooks(connection, session) != [notebook.object_id.as_str()]
            || !verified_move_notebooks(connection, session).is_empty()
        {
            return Err("发布构建的写入资格与专用笔记本的验收范围不符".into());
        }
        with_product_mapping(
            session,
            connection,
            &notebook.object_id,
            journal,
            (WORKSPACE, "product-write-profile"),
            |pull, device, mapping| {
                let title = format!("{} 产品写回", begin_run(pull.workspace.root())?);
                submit_sample(pull, session, device, mapping, &title)
            },
        )
    })
}

fn with_product_mapping(
    session: &Session,
    connection: &Source,
    notebook_id: &str,
    journal: &Path,
    (workspace_dir, profile_dir): (&str, &str),
    verify: impl FnOnce(&PullJob<'_, SessionReader<'_>>, &WriteDevice, &Mapping) -> Result<(), Failure>,
) -> Result<(), Failure> {
    let root = journal.join(workspace_dir);
    fs::create_dir(&root).map_err(|_| "产品写回验收工作区已存在，请先核对现有队列和对象")?;
    let profile = journal.join(profile_dir);
    fs::create_dir(&profile)?;
    let workspace = Workspace::open_or_initialize(&root)?;
    let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))?;
    let store = Store::open(&workspace)?;
    let source = store.select_source(&connection.server, &connection.account)?;
    let mapping = Mapping { notebook_id: notebook_id.into(), directory: MAPPING_DIRECTORY.into() };
    let device = WriteDevice::new(profile);
    let control = PullControl::default();
    store.save_mapping(&source, &mapping)?;
    store.confirm_mappings(&source, std::slice::from_ref(&mapping))?;
    let pull = PullJob {
        workspace: &workspace,
        catalog: &catalog,
        store: &store,
        source: &source,
        reader: &SessionReader::new(session),
        control: &control,
    };
    review_device(&device, &pull)?;
    store.set_writeback_enabled(&source, &mapping, true)?;
    verify(&pull, &device, &mapping)
}

fn review_device(
    device: &WriteDevice,
    pull: &PullJob<'_, SessionReader<'_>>,
) -> Result<(), Failure> {
    let WriteReview::Required(state) = device.prepare_review(pull.store, pull.source)? else {
        return Err("新设备缺少只读核对要求".into());
    };
    let report = pull.run_reviewed(&PullScope::Full, |_| {})?;
    if report.paused
        || report.unavailable_mappings != 0
        || report.items.iter().any(|item| matches!(item.state, ItemState::Failed(_)))
        || !device.complete_review(pull.store, pull.source, state)?
    {
        return Err("产品写回的首次完整只读核对未通过".into());
    }
    Ok(())
}

fn submit_sample(
    pull: &PullJob<'_, SessionReader<'_>>,
    session: &Session,
    device: &WriteDevice,
    mapping: &Mapping,
    title: &str,
) -> Result<(), Failure> {
    let relative_path = mapping.directory.join(format!("{title}.md"));
    let path = pull.workspace.root().join(&relative_path);
    fs::create_dir_all(pull.workspace.root().join(&mapping.directory))?;
    let mut file = OpenOptions::new().write(true).create_new(true).open(&path)?;
    writeln!(file, "{BODY}")?;
    file.sync_all()?;
    let (note_id, operation_id) = approve_sample(pull, mapping, &relative_path)?;
    let outcome =
        run_next_write(pull.store, pull.catalog, pull.source, session, pull.control, device)?;
    if outcome != WriteDispatchOutcome::Advanced(operation_id) {
        return Err("产品写回队列未完成新建和绑定，请核对本机持久化记录后再试".into());
    }
    let baseline = pull
        .store
        .baselines(pull.source)?
        .into_iter()
        .find(|baseline| baseline.note_id == note_id)
        .ok_or("发送确认后未绑定原本机笔记")?;
    let remote = session.note(&baseline.object_id, &mapping.notebook_id)?;
    if remote.summary.title != title
        || remote.summary.parent_id != mapping.notebook_id
        || remote.summary.version != baseline.version
        || !remote.html.contains(BODY)
        || !remote.attachments.is_empty()
    {
        return Err("产品创建的笔记独立回读未通过".into());
    }
    println!("产品写回通过设备核对、映射授权和指定笔记审批，新建后独立回读并绑定原本机笔记。");
    if crate::write_dispatch::verified_write_capabilities(pull.source, session)
        .allows_edit(&mapping.notebook_id)
    {
        return reviewed::exercise(pull, session, device, mapping, &baseline, &remote);
    }
    verify_local_edit(pull, session, device, mapping, &baseline, &remote)
}

fn approve_sample(
    pull: &PullJob<'_, SessionReader<'_>>,
    mapping: &Mapping,
    relative_path: &Path,
) -> Result<(NoteId, Uuid), Failure> {
    scan_workspace(pull.workspace, pull.catalog)?;
    let note = pull
        .catalog
        .active_notes()?
        .into_iter()
        .find(|note| note.relative_path == relative_path)
        .ok_or("找不到本机合成笔记的索引记录")?;
    let review = preview(pull.store, pull.catalog, pull.source, &mapping.notebook_id)?;
    let approved =
        enqueue_selection(pull.store, pull.catalog, pull.source, &review, &[note.note_id])?;
    let operation_id = approved
        .first()
        .and_then(|entry| entry.operation.as_ref().ok())
        .copied()
        .ok_or("合成笔记未能加入产品写回队列")?;
    Ok((note.note_id, operation_id))
}

fn verify_local_edit(
    pull: &PullJob<'_, SessionReader<'_>>,
    session: &Session,
    device: &WriteDevice,
    mapping: &Mapping,
    baseline: &Baseline,
    remote: &NoteDetail,
) -> Result<(), Failure> {
    let path = pull.workspace.root().join(&baseline.relative_path);
    let mut body = fs::read_to_string(&path)?;
    body.push_str(&format!("\n\n{LOCAL_EDIT}\n"));
    fs::write(&path, &body)?;
    scan_workspace(pull.workspace, pull.catalog)?;
    let observation = SavedObservation::Watcher(baseline.relative_path.clone());
    let queued = capture_observed_in_mapping(
        pull.store,
        pull.catalog,
        pull.source,
        mapping,
        &[observation],
    )?;
    let operation_id = queued
        .first()
        .and_then(|entry| entry.operation.as_ref().ok())
        .ok_or("合成笔记的本地修改未保存到队列")?;
    let outcome =
        run_next_write(pull.store, pull.catalog, pull.source, session, pull.control, device)?;
    let current = session.note(&baseline.object_id, &mapping.notebook_id)?;
    let operations = Outbox::open(pull.store)?.operations(pull.source)?;
    if outcome
        != (WriteDispatchOutcome::LocalPending {
            operation_id: *operation_id,
            reason: LocalPendingReason::EditCapability,
        })
        || !operations
            .iter()
            .any(|operation| operation.id == *operation_id && operation.phase == Phase::Queued)
        || fs::read_to_string(path)? != body
        || current.summary != remote.summary
        || current.html != remote.html
        || current.attachments != remote.attachments
    {
        return Err("仅新建资格未能同时保留 NAS 已有版本和本地修改，请核对队列".into());
    }
    println!("编辑合成笔记后，正常队列保留本地修改和待处理记录，独立回读确认 NAS 版本未变。");
    Ok(())
}
