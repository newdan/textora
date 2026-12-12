use std::fs;

use notora_core::{Catalog, Workspace, scan::scan_workspace};
use serde::{Deserialize, Serialize};

use super::{
    Failure, Session, Source, Uuid, acceptance_grant, begin_run, dedicated_notebook, with_nas,
};
use crate::engine::PullControl;
use crate::outbox::{Outbox, Phase, Reconciliation, ReconciliationReason};
use crate::store::{Mapping, Store};
use crate::synology::{NoteDisposition, NoteSummary};
use crate::write_dispatch::{Error, WriteDispatchOutcome, run_granted_write};
use crate::writeback_review::{enqueue_selection, preview};

const WORKSPACE: &str = "lost-create-receipt-workspace";
const APPROVED_DIRECTORY: &str = "approved";
const PROOF: &str = "lost-receipt-probe.json";
const BODY: &str = "这是一篇专用于验证新建回执丢失的合成笔记。";

#[derive(Serialize, Deserialize)]
struct Probe {
    title: String,
    operation_id: Uuid,
}

#[test]
#[ignore = "creates one synthetic NAS note and discards its response before the queue sees it"]
fn dedicated_nas_create_with_lost_receipt() -> Result<(), Failure> {
    with_nas(|session, connection, credentials, journal| {
        let notebook = dedicated_notebook(session, &credentials.notebook)?;
        let root = journal.join(WORKSPACE);
        fs::create_dir(&root).map_err(|_| "回执丢失验收工作区已存在，请先重新打开队列核对")?;
        let title = format!("{} 回执丢失", begin_run(&root)?);
        if !matching_remote_notes(session, &notebook.object_id, &title)?.is_empty() {
            return Err("专用笔记本已有同名合成笔记，停止新建".into());
        }
        let workspace = Workspace::open_or_initialize(&root)?;
        let store = Store::open(&workspace)?;
        let catalog = open_catalog(&workspace)?;
        let source = store.select_source(&connection.server, &connection.account)?;
        let operation_id = enqueue_probe(&store, &catalog, &source, &notebook.object_id, &title)?;
        let grant = acceptance_grant(session, &source, &notebook)?;
        fs::write(
            root.join(PROOF),
            serde_json::to_vec(&Probe { title: title.clone(), operation_id })?,
        )?;
        session.discard_next_create_reply_for_acceptance();
        let result = run_granted_write(
            &store,
            &catalog,
            &source,
            session,
            &PullControl::default(),
            vec![grant],
        );
        if !matches!(result, Err(Error::Sending(crate::send_engine::Error::SubmissionUncertain(_))))
        {
            return Err("新建结果未进入无回执的待核对状态".into());
        }
        expect_pending(&store, &source, operation_id)?;
        let _ = verify_remote_sample(session, &notebook.object_id, &title)?;
        println!("NAS 已提交一篇合成笔记。发送队列没有收到回执，保留原操作待核对。");
        Ok(())
    })
}

#[test]
#[ignore = "reopens the real NAS acceptance queue under a new session without recreating its synthetic note"]
fn dedicated_nas_reopen_create_without_receipt() -> Result<(), Failure> {
    with_nas(|session, _, credentials, journal| {
        let notebook = dedicated_notebook(session, &credentials.notebook)?;
        let root = journal.join(WORKSPACE);
        let probe: Probe = serde_json::from_slice(&fs::read(root.join(PROOF))?)?;
        let workspace = Workspace::open_or_initialize(&root)?;
        let store = Store::open(&workspace)?;
        let catalog = open_catalog(&workspace)?;
        let source = store.active_source()?.ok_or("没有可恢复的同步来源")?;
        expect_pending(&store, &source, probe.operation_id)?;
        let before = verify_remote_sample(session, &notebook.object_id, &probe.title)?;
        let grant = acceptance_grant(session, &source, &notebook)?;
        let outcome = run_granted_write(
            &store,
            &catalog,
            &source,
            session,
            &PullControl::default(),
            vec![grant],
        )?;
        if outcome != WriteDispatchOutcome::AwaitingReadBack(probe.operation_id) {
            return Err("重新打开队列后未保留原操作的待核对状态".into());
        }
        expect_pending(&store, &source, probe.operation_id)?;
        let after = verify_remote_sample(session, &notebook.object_id, &probe.title)?;
        if before != after {
            return Err("队列恢复期间唯一的远端验收对象发生了变化".into());
        }
        println!("重新登录并打开持久化队列后，仍只有原 NAS 对象，未重复创建，未按标题猜测绑定。");
        Ok(())
    })
}

fn open_catalog(workspace: &Workspace) -> Result<Catalog, Failure> {
    Ok(Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))?)
}

fn enqueue_probe(
    store: &Store,
    catalog: &Catalog,
    source: &Source,
    notebook: &str,
    title: &str,
) -> Result<Uuid, Failure> {
    let mapping =
        Mapping { notebook_id: notebook.to_owned(), directory: APPROVED_DIRECTORY.into() };
    store.save_mapping(source, &mapping)?;
    store.set_writeback_enabled(source, &mapping, true)?;
    let directory = store.workspace().root().join(&mapping.directory);
    fs::create_dir(&directory)?;
    fs::write(directory.join(format!("{title}.md")), format!("{BODY}\n"))?;
    scan_workspace(store.workspace(), catalog)?;
    let notes = catalog.active_notes()?;
    let [note] = notes.as_slice() else {
        return Err("验收工作区必须只有一篇合成笔记".into());
    };
    let review = preview(store, catalog, source, notebook)?;
    let selection = enqueue_selection(store, catalog, source, &review, &[note.note_id])?;
    selection
        .first()
        .and_then(|selected| selected.operation.as_ref().ok())
        .copied()
        .ok_or_else(|| "验收笔记未能创建出站操作".into())
}

fn expect_pending(store: &Store, source: &Source, operation_id: Uuid) -> Result<(), Failure> {
    let operations = Outbox::open(store)?.operations(source)?;
    let [operation] = operations.as_slice() else {
        return Err("验收队列没有唯一待处理操作".into());
    };
    if operation.id != operation_id
        || !matches!(
            operation.phase,
            Phase::NeedsReconciliation {
                pending: Reconciliation::Submission { response: None, .. },
                reason: ReconciliationReason::UnverifiedCreate,
            }
        )
        || !store.baselines(source)?.is_empty()
    {
        return Err("缺少可信回执时，队列必须保留原操作且不建立本地绑定".into());
    }
    Ok(())
}

fn matching_remote_notes(
    session: &Session,
    notebook: &str,
    title: &str,
) -> Result<Vec<NoteSummary>, Failure> {
    Ok(session
        .notes()?
        .into_iter()
        .filter(|note| {
            note.parent_id == notebook
                && note.title == title
                && note.disposition == NoteDisposition::Active
        })
        .collect())
}

fn verify_remote_sample(
    session: &Session,
    notebook: &str,
    title: &str,
) -> Result<NoteSummary, Failure> {
    let notes = matching_remote_notes(session, notebook, title)?;
    let [note] = notes.as_slice() else {
        return Err("专用笔记本中没有唯一匹配的合成笔记".into());
    };
    let detail = session.note(&note.object_id, notebook)?;
    if detail.summary != *note || !detail.html.contains(BODY) || !detail.attachments.is_empty() {
        return Err("合成笔记的远端内容不符合新建试验的预期".into());
    }
    Ok(detail.summary)
}
