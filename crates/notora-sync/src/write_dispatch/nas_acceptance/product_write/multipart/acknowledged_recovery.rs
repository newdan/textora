use std::fs;

use serde::{Deserialize, Serialize};

use super::{
    Catalog, Failure, Outbox, Phase, PullControl, Reconciliation, RemoteRevision, Sample, Store,
    Workspace, WriteDispatchOutcome, dedicated_notebook, remote_sample, revision,
    verified_multipart_create_notebooks, verify_binding, with_nas, with_queued_sample,
    write_evidence,
};
use crate::write_dispatch::{
    WriteObserver, WriteStage, recover_next_create_with_progress, run_next_write_with_progress,
};

const WORKSPACE: &str = "acknowledged-create-workspace";
const PROFILE: &str = "acknowledged-create-profile";
const RECEIPT: &str = "acknowledged-create.json";

#[derive(Serialize, Deserialize)]
struct AcknowledgedSample {
    sample: Sample,
    receipt: RemoteRevision,
}

#[test]
#[ignore = "creates one synthetic note on the dedicated NAS and pauses after recording its receipt"]
fn dedicated_nas_pause_after_acknowledged_multipart_create() -> Result<(), Failure> {
    with_queued_sample((WORKSPACE, PROFILE), |pull, device, _mapping, session, journal, sample| {
        let pause_after_receipt = |progress: crate::write_dispatch::WriteProgress<'_>| {
            if progress.stage == WriteStage::ReadingBack {
                pull.control.pause();
            }
        };
        let outcome = run_next_write_with_progress(
            pull.store,
            pull.catalog,
            pull.source,
            session,
            pull.control,
            device,
            WriteObserver::Stages(&pause_after_receipt),
        )?;
        if outcome != WriteDispatchOutcome::AwaitingReadBack(sample.operation_id) {
            return Err("收到回执后未停在待回读步骤".into());
        }
        let receipt = Outbox::open(pull.store)?
            .operations(pull.source)?
            .into_iter()
            .find(|operation| operation.id == sample.operation_id)
            .and_then(|operation| match operation.phase {
                Phase::NeedsReconciliation {
                    pending: Reconciliation::Submission { response: Some(receipt), .. },
                    ..
                } => Some(receipt),
                _ => None,
            })
            .ok_or("待回读的实际 NAS 回执没有持久化")?;
        if pull.store.baselines(pull.source)?.iter().any(|base| base.note_id == sample.note_id) {
            return Err("暂停后不应提前绑定未回读验证的新建笔记".into());
        }
        write_evidence(&journal.join(RECEIPT), &AcknowledgedSample { sample, receipt })?;
        println!("NAS 已返回新建回执。产品在读取详情前暂停，并保留原操作和已确认的对象标识。");
        Ok(())
    })
}

#[test]
#[ignore = "reopens the dedicated acceptance workspace using the ordinary build without a write grant"]
fn dedicated_nas_recover_acknowledged_create_with_readonly_build() -> Result<(), Failure> {
    with_nas(|session, connection, credentials, journal| {
        let notebook = dedicated_notebook(session, &credentials.notebook)?;
        if !verified_multipart_create_notebooks(connection, session).is_empty() {
            return Err("回读恢复须使用没有写入资格清单的常规构建".into());
        }
        let evidence: AcknowledgedSample =
            serde_json::from_slice(&fs::read(journal.join(RECEIPT))?)?;
        if evidence.receipt.notebook_id != notebook.object_id {
            return Err("待回读记录不属于当前专用笔记本".into());
        }
        let workspace = Workspace::open_or_initialize(&journal.join(WORKSPACE))?;
        let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))?;
        let store = Store::open(&workspace)?;
        let source = store.active_source()?.ok_or("找不到原验收来源")?;
        let mapping = store
            .mappings(&source)?
            .into_iter()
            .find(|mapping| mapping.notebook_id == notebook.object_id)
            .ok_or("专用笔记本的原映射缺失")?;
        store.set_writeback_enabled(&source, &mapping, false)?;
        let control = PullControl::default();
        let outcome = recover_next_create_with_progress(
            &store,
            &catalog,
            &source,
            session,
            &control,
            WriteObserver::Silent,
        )?;
        if outcome != WriteDispatchOutcome::Advanced(evidence.sample.operation_id) {
            return Err("没有写入资格的构建未能回读原操作".into());
        }
        let remote = remote_sample(session, &notebook.object_id, &evidence.sample.title)?;
        if revision(&remote) != evidence.receipt {
            return Err("恢复后远端对象或其版本与可信回执不符".into());
        }
        let reader = super::SessionReader::new(session);
        let pull = super::PullJob {
            workspace: &workspace,
            catalog: &catalog,
            store: &store,
            source: &source,
            reader: &reader,
            control: &control,
        };
        verify_binding(&pull, session, &mapping, &evidence.sample, journal)?;
        println!(
            "常规构建在暂停映射写入的情况下回读同一 NAS 对象，只绑定原 NoteId，离线原件校验通过。"
        );
        Ok(())
    })
}
