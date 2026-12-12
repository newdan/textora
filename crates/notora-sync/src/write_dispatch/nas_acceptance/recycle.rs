use std::fs::{self, OpenOptions};
use std::io::Write;
use std::time::{Duration, Instant};

use notora_core::{Catalog, Workspace};
use serde::{Deserialize, Serialize};

use super::attachments::{ACCEPTED_MANIFEST, ConfirmedManifest, download_originals};
use super::moves::{MoveProof, PROOF, where_is_note};
use super::{
    Failure, NoteDetail, NoteDisposition, Session, Source, acceptance_grant, dedicated_notebook,
    with_nas,
};
use crate::engine::{
    ConflictRemoteState, Disposition, ItemState, PullControl, PullJob, Report, SessionReader,
};
use crate::store::{Mapping, Store};
use crate::synology::write_contract;

const CHECKPOINT: &str = "recycle-acceptance.json";
const PULL_CHECKPOINT: &str = "recycle-pull-acceptance.json";
const LOCAL_EDIT: &str = "这段本地修改必须在只读回收识别后保留。";

#[derive(Serialize, Deserialize)]
struct RecycleBaseline {
    object_id: String,
    notebook_id: String,
    title: String,
    version: String,
    html: String,
}

impl From<&NoteDetail> for RecycleBaseline {
    fn from(detail: &NoteDetail) -> Self {
        Self {
            object_id: detail.summary.object_id.clone(),
            notebook_id: detail.summary.parent_id.clone(),
            title: detail.summary.title.clone(),
            version: detail.summary.version.clone(),
            html: detail.html.clone(),
        }
    }
}

#[test]
#[ignore = "recycles and immediately restores one synthetic note in the dedicated live NAS notebook"]
fn dedicated_nas_recycle_and_restore_synthetic_note() -> Result<(), Failure> {
    with_nas(|session, source, _, journal| {
        let proof: MoveProof = serde_json::from_slice(&fs::read(journal.join(PROOF))?)?;
        let notebook = dedicated_notebook(session, &proof.destination)?;
        let mut previous: ConfirmedManifest =
            serde_json::from_slice(&fs::read(journal.join(ACCEPTED_MANIFEST))?)?;
        previous.assets.sort_unstable_by(|left, right| left.file_id.cmp(&right.file_id));
        let active = where_is_note(session, &proof.object_id, &notebook)?;
        if active.summary.disposition != NoteDisposition::Active
            || active.summary.object_id != previous.note_id
            || download_originals(session, &active)? != previous.assets
        {
            return Err("回收前未能确认同一篇合成验收笔记及全部原件".into());
        }
        let grant = acceptance_grant(session, source, &notebook)?;
        let recycle = write_contract::recycle(&proof.object_id)?;
        let mut checkpoint = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(journal.join(CHECKPOINT))
            .map_err(|_| "回收验收已发起，先核对回收站及原笔记本")?;
        let baseline = RecycleBaseline::from(&active);
        checkpoint.write_all(&serde_json::to_vec(&baseline)?)?;
        checkpoint.sync_all()?;
        session.submit_acceptance_trash_change(
            &grant,
            source,
            &notebook.object_id,
            &active,
            &recycle,
        )?;
        restore_recycled(session, source, &baseline, previous)
    })
}

#[test]
#[ignore = "runs the normal reader against one known recycled synthetic NAS note, then restores it"]
fn dedicated_nas_pull_detects_recycle_under_the_original_mapping() -> Result<(), Failure> {
    with_nas(|session, connection, _, journal| {
        let proof: MoveProof = serde_json::from_slice(&fs::read(journal.join(PROOF))?)?;
        let notebook = dedicated_notebook(session, &proof.destination)?;
        let active = where_is_note(session, &proof.object_id, &notebook)?;
        let mut previous: ConfirmedManifest =
            serde_json::from_slice(&fs::read(journal.join(ACCEPTED_MANIFEST))?)?;
        previous.assets.sort_unstable_by(|first, second| first.file_id.cmp(&second.file_id));
        if previous.note_id != active.summary.object_id
            || download_originals(session, &active)? != previous.assets
        {
            return Err("真机拉取验收只能使用已有的合成笔记及其原件".into());
        }
        let directory = tempfile::tempdir_in(journal)?;
        let workspace = Workspace::open_or_initialize(directory.path())?;
        let store = Store::open(&workspace)?;
        let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))?;
        let source = store.select_source(&connection.server, &connection.account)?;
        store.save_mapping(
            &source,
            &Mapping { notebook_id: notebook.object_id.clone(), directory: "验收".into() },
        )?;
        let reader = SessionReader::new(session);
        let control = PullControl::default();
        let pull = PullJob {
            workspace: &workspace,
            catalog: &catalog,
            store: &store,
            source: &source,
            reader: &reader,
            control: &control,
        };
        assert_pull_state(&pull.run(|_| {})?, &proof, &ItemState::Applied)?;
        let baselines = store.baselines(&source)?;
        let [binding] = baselines.as_slice() else {
            return Err("隔离工作区须仅绑定验收笔记".into());
        };
        let grant = acceptance_grant(session, connection, &notebook)?;
        let snapshot = RecycleBaseline::from(&active);
        let mut checkpoint = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(journal.join(PULL_CHECKPOINT))
            .map_err(|_| "回收拉取验收已发起，请先核对现有状态")?;
        checkpoint.write_all(&serde_json::to_vec(&snapshot)?)?;
        checkpoint.sync_all()?;
        session.confirm_detail(&active)?;
        let recycle = write_contract::recycle(&active.summary.object_id)?;
        session.submit_acceptance_trash_change(
            &grant,
            connection,
            &notebook.object_id,
            &active,
            &recycle,
        )?;
        let observed = verify_recycled_pull(&pull, &proof, binding);
        let recovery = restore_recycled(session, connection, &snapshot, previous);
        recovery?;
        observed?;
        println!("真实同步引擎已将 NAS 回收状态归入原映射，并保留本地正文、附件与回收冲突。");
        Ok(())
    })
}

fn assert_pull_state(report: &Report, proof: &MoveProof, state: &ItemState) -> Result<(), Failure> {
    let [item] = report.items.as_slice() else {
        return Err("只读拉取没有返回唯一的合成笔记结果".into());
    };
    if item.object_id != proof.object_id
        || item.notebook_id != proof.destination
        || item.state != *state
    {
        return Err(format!("只读拉取返回的状态与预期不一致：{:?}", item.state).into());
    }
    Ok(())
}

fn verify_recycled_pull(
    pull: &PullJob<'_, SessionReader<'_>>,
    proof: &MoveProof,
    binding: &crate::engine::Baseline,
) -> Result<(), Failure> {
    assert_pull_state(&pull.run(|_| {})?, proof, &ItemState::Skipped(Disposition::Recycled))?;
    let path = pull.workspace.root().join(&binding.relative_path);
    let edited = format!("{}\n\n{LOCAL_EDIT}\n", fs::read_to_string(&path)?);
    fs::write(&path, &edited)?;
    assert_pull_state(&pull.retry(&proof.object_id, |_| {})?, proof, &ItemState::Conflict)?;
    let conflicts = pull.store.conflicts(pull.source)?;
    let [conflict] = conflicts.as_slice() else {
        return Err("未得到唯一的回收编辑冲突".into());
    };
    if conflict.remote_state != ConflictRemoteState::Recycled
        || conflict.base.as_ref() != Some(binding)
        || fs::read_to_string(&path)? != edited
    {
        return Err("回收编辑冲突未保留原基线和本地改动".into());
    }
    for asset in &binding.resources {
        let cached = fs::read(pull.workspace.root().join(&asset.relative_path))?;
        if blake3::hash(&cached).to_hex().as_str() != asset.digest {
            return Err("已同步的本地附件字节发生变化".into());
        }
    }
    Ok(())
}

#[test]
#[ignore = "restores only the synthetic NAS note recorded by the recycle acceptance journal"]
fn dedicated_nas_finish_recycle_restore() -> Result<(), Failure> {
    with_nas(|session, source, _, journal| {
        let baseline: RecycleBaseline =
            serde_json::from_slice(&fs::read(journal.join(CHECKPOINT))?)?;
        let previous: ConfirmedManifest =
            serde_json::from_slice(&fs::read(journal.join(ACCEPTED_MANIFEST))?)?;
        restore_recycled(session, source, &baseline, previous)
    })
}

fn restore_recycled(
    session: &Session,
    source: &Source,
    baseline: &RecycleBaseline,
    mut previous: ConfirmedManifest,
) -> Result<(), Failure> {
    if previous.note_id != baseline.object_id {
        return Err("回收记录与已确认的附件对象不一致".into());
    }
    let notebook = dedicated_notebook(session, &baseline.notebook_id)?;
    let grant = acceptance_grant(session, source, &notebook)?;
    let trashed = session.read_acceptance_recycled_note(&baseline.object_id, &baseline.title)?;
    println!("NAS 回读确认同一合成笔记进入回收站。");
    let restore = write_contract::restore(&baseline.object_id)?;
    session.submit_acceptance_trash_change(
        &grant,
        source,
        &baseline.notebook_id,
        &trashed,
        &restore,
    )?;
    let recovered = wait_for_active(session, baseline)?;
    previous.assets.sort_unstable_by(|left, right| left.file_id.cmp(&right.file_id));
    if recovered.summary.title != baseline.title
        || recovered.html != baseline.html
        || download_originals(session, &recovered)? != previous.assets
    {
        return Err("恢复后未能确认原正文、标题和附件摘要完全一致".into());
    }
    println!("NAS 已恢复同一对象到回收前的笔记本，标题、正文和全部原件 SHA-256 一致。");
    Ok(())
}

fn wait_for_active(session: &Session, baseline: &RecycleBaseline) -> Result<NoteDetail, Failure> {
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        match session.note(&baseline.object_id, &baseline.notebook_id) {
            Ok(current) if current.summary.disposition == NoteDisposition::Active => {
                return Ok(current);
            }
            Ok(_) => {}
            Err(error) if error.kind() == crate::synology::ErrorKind::RemoteChanged => {}
            Err(error) => return Err(error.into()),
        }
        std::thread::sleep(Duration::from_millis(400));
    }
    Err("在原笔记本中未观察到恢复后的对象".into())
}
