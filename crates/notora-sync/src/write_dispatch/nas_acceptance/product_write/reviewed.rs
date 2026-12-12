use super::*;
use crate::engine::ConflictResolutionJob;
use crate::synology::write_contract::{self, NoteEdit, NoteRevision};
use crate::write_dispatch::verified_write_capabilities;
use crate::writeback_review::{ConflictWrite, enqueue_conflict_write};

const LOCAL: &str = "合成笔记的本地冲突版本";
const REMOTE: &str = "合成笔记的远端冲突版本";

pub(super) fn exercise(
    pull: &PullJob<'_, SessionReader<'_>>,
    session: &Session,
    device: &WriteDevice,
    mapping: &Mapping,
    baseline: &Baseline,
    original: &NoteDetail,
) -> Result<(), Failure> {
    let path = pull.workspace.root().join(&baseline.relative_path);
    fs::write(&path, format!("{LOCAL}\n"))?;
    approve_sample(pull, mapping, &baseline.relative_path)?;
    let notebook = dedicated_notebook(session, &mapping.notebook_id)?;
    let grant = acceptance_grant(session, pull.source, &notebook)?;
    let compete = |before: &NoteDetail, html: &str| -> Result<NoteDetail, Failure> {
        let revision = NoteRevision::new(&baseline.object_id, before.raw["ver"].clone())?;
        let edit = write_contract::edit(
            &revision,
            NoteEdit { html: Some(html), ..Default::default() },
            &[],
        )?;
        session.confirm_detail(before)?;
        if !session.submit_conditional_edit_with_gate(
            &grant,
            pull.source,
            &mapping.notebook_id,
            &edit,
            vec![],
            || true,
        )? {
            return Err("并发写入未执行".into());
        }
        Ok(session.note(&baseline.object_id, &mapping.notebook_id)?)
    };
    let winner = compete(original, &format!("<p>{REMOTE}</p>"))?;
    if !winner.html.contains(REMOTE) || winner.summary.version == baseline.version {
        return Err("远端修改未生效".into());
    }
    pull.run_reviewed(&PullScope::Notes([baseline.object_id.clone()].into()), |_| {})?;
    let snapshot =
        pull.store.conflict_snapshot(pull.source, &baseline.object_id)?.ok_or("未发现预期冲突")?;
    println!("已捕获两端冲突");
    let job = ConflictResolutionJob {
        store: pull.store,
        source: pull.source,
        catalog: pull.catalog,
        workspace: pull.workspace,
        reader: pull.reader,
        control: pull.control,
    };
    let policy = verified_write_capabilities(pull.source, session);
    for choice in [ConflictWrite::SaveCopy, ConflictWrite::Overwrite] {
        let operation = enqueue_conflict_write(&job, mapping, &snapshot.version, choice, &policy)?;
        println!("已加入队列 {choice:?}");
        let outcome =
            run_next_write(pull.store, pull.catalog, pull.source, session, pull.control, device)?;
        if outcome != WriteDispatchOutcome::Advanced(operation) {
            return Err(format!("队列未推进 {choice:?} {outcome:?}").into());
        }
        let current = session.note(&baseline.object_id, &mapping.notebook_id)?;
        if choice == ConflictWrite::SaveCopy {
            if current.summary != winner.summary || current.html != winner.html {
                return Err("副本操作后原件变化".into());
            }
            verify_copy(pull, session, mapping, baseline, operation)?;
            println!("副本回读通过且原件未变");
        } else if current.summary.version == winner.summary.version
            || !current.html.contains(LOCAL)
            || current.html.contains(REMOTE)
        {
            return Err("覆盖回读失败".into());
        }
    }
    println!("覆盖回读通过");
    let current = session.note(&baseline.object_id, &mapping.notebook_id)?;
    fs::write(&path, "确认后发生并发的本地正文\n")?;
    approve_sample(pull, mapping, &baseline.relative_path)?;
    let selected = compete(&current, "<p>第二次冲突</p>")?;
    let scope = PullScope::Notes([baseline.object_id.clone()].into());
    pull.run_reviewed(&scope, |_| {})?;
    let latest =
        pull.store.conflict_snapshot(pull.source, &baseline.object_id)?.ok_or("没有第二次冲突")?;
    let pending =
        enqueue_conflict_write(&job, mapping, &latest.version, ConflictWrite::Overwrite, &policy)?;
    let concurrent = compete(&selected, "<p>确认后的第三方修改</p>")?;
    let outcome =
        run_next_write(pull.store, pull.catalog, pull.source, session, pull.control, device)?;
    let after = session.note(&baseline.object_id, &mapping.notebook_id)?;
    if outcome != WriteDispatchOutcome::RemoteChanged(pending)
        || after.html != concurrent.html
        || after.summary != concurrent.summary
    {
        return Err("确认后的并发版本未获保护".into());
    }
    pull.run_reviewed(&scope, |_| {})?;
    let again =
        pull.store.conflict_snapshot(pull.source, &baseline.object_id)?.ok_or("未再次提示冲突")?;
    if again.version.remote_version != after.summary.version
        || enqueue_conflict_write(&job, mapping, &latest.version, ConflictWrite::Overwrite, &policy)
            .is_ok()
    {
        return Err("旧确认仍然有效".into());
    }
    println!("已捕获确认后的第三方修改并拒绝旧确认");
    Ok(())
}

fn verify_copy(
    pull: &PullJob<'_, SessionReader<'_>>,
    session: &Session,
    mapping: &Mapping,
    baseline: &Baseline,
    operation: Uuid,
) -> Result<(), Failure> {
    let queued = Outbox::open(pull.store)?.operations(pull.source)?;
    let note_id = queued.iter().find(|item| item.id == operation).ok_or("没有副本记录")?.note_id;
    let copy = pull
        .store
        .baselines(pull.source)?
        .into_iter()
        .find(|item| item.note_id == note_id)
        .ok_or("未绑定副本")?;
    if copy.object_id == baseline.object_id
        || !session.note(&copy.object_id, &mapping.notebook_id)?.html.contains(LOCAL)
    {
        return Err("副本独立回读失败".into());
    }
    Ok(())
}
