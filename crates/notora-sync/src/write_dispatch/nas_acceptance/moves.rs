use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::attachments::{ACCEPTED_MANIFEST, ConfirmedManifest, download_originals};
use super::{
    Failure, NoteDetail, Notebook, Session, Source, Uuid, acceptance_grant, dedicated_notebook,
    official_return, restore_title, title_edit, with_nas,
};
use crate::synology::write_contract::{self, NoteEdit, NoteRevision};

const PLAN: &str = "move-acceptance-plan.json";
pub(super) const PROOF: &str = "moved-acceptance-note.json";
const INVENTORY_TIMEOUT: Duration = Duration::from_secs(12);
const INVENTORY_POLL_INTERVAL: Duration = Duration::from_millis(400);

#[derive(Serialize, Deserialize)]
struct NotebookPlan {
    destination: String,
    competing_destination: String,
}

#[derive(Serialize, Deserialize)]
pub(super) struct MoveProof {
    pub(super) object_id: String,
    origin: String,
    pub(super) destination: String,
    version: String,
}

#[test]
#[ignore = "returns the synthetic acceptance note from the third notebook to its verified destination"]
fn dedicated_nas_recover_after_stale_move() -> Result<(), Failure> {
    with_nas(|session, source, _, journal| {
        let proof: MoveProof = serde_json::from_slice(&fs::read(journal.join(PROOF))?)?;
        let plan: NotebookPlan = serde_json::from_slice(&fs::read(journal.join(PLAN))?)?;
        let competing = dedicated_notebook(session, &plan.competing_destination)?;
        let destination = dedicated_notebook(session, &proof.destination)?;
        if destination.title != plan.destination {
            return Err("目标笔记本与本机验收记录不一致".into());
        }
        let misplaced = where_is_note(session, &proof.object_id, &competing)?;
        if misplaced.summary.version != proof.version {
            return Err("合成笔记出现另一次同步修改，停止复位".into());
        }
        let mut previous: ConfirmedManifest =
            serde_json::from_slice(&fs::read(journal.join(ACCEPTED_MANIFEST))?)?;
        previous.assets.sort_unstable_by(|left, right| left.file_id.cmp(&right.file_id));
        if misplaced.summary.object_id != previous.note_id
            || download_originals(session, &misplaced)? != previous.assets
        {
            return Err("当前合成笔记的原件与验收记录不一致".into());
        }
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(journal.join("move-recovery-started"))
            .map_err(|_| "已发起移动复位，请先核对当前状态")?
            .sync_all()?;
        move_note(session, source, &competing, &destination, &misplaced)?;
        let restored = wait_for_parent(session, &proof.object_id, &destination)?;
        if restored.summary.title != misplaced.summary.title
            || restored.html != misplaced.html
            || download_originals(session, &restored)? != previous.assets
        {
            return Err("复位后未能确认正文、标题和原始附件完整".into());
        }
        println!("合成笔记已回到预定目标笔记本。只读复核确认对象 ID、正文和全部原件摘要一致。");
        Ok(())
    })
}

#[test]
#[ignore = "reads where the synthetic acceptance note is after a stale move"]
fn dedicated_nas_observe_after_stale_move() -> Result<(), Failure> {
    with_nas(|session, _, _, journal| {
        let proof: MoveProof = serde_json::from_slice(&fs::read(journal.join(PROOF))?)?;
        let plan: NotebookPlan = serde_json::from_slice(&fs::read(journal.join(PLAN))?)?;
        let competing = dedicated_notebook(session, &plan.competing_destination)?;
        let listing = locate_note(session, &proof.object_id)?;
        let location = if listing.parent_id == proof.destination {
            "原来确认的目标笔记本"
        } else if listing.parent_id == competing.object_id {
            "第三个测试笔记本"
        } else if listing.parent_id == proof.origin {
            "最初的来源笔记本"
        } else {
            "其他笔记本"
        };
        let detail = session.note(&proof.object_id, &listing.parent_id)?;
        let mut previous: ConfirmedManifest =
            serde_json::from_slice(&fs::read(journal.join(ACCEPTED_MANIFEST))?)?;
        previous.assets.sort_unstable_by(|left, right| left.file_id.cmp(&right.file_id));
        if previous.note_id != detail.summary.object_id
            || previous.assets != download_originals(session, &detail)?
        {
            return Err("观察到的远端原件与此前的已验证原件不符".into());
        }
        println!(
            "只读回查：笔记位于{location}，与首次移动后的版本一致：{}。原件摘要一致。",
            detail.summary.version == proof.version
        );
        Ok(())
    })
}

#[test]
#[ignore = "moves only the synthetic note between dedicated NAS acceptance notebooks"]
fn dedicated_nas_conditional_move_and_stale_origin() -> Result<(), Failure> {
    with_nas(|session, source, credentials, journal| {
        let origin = dedicated_notebook(session, &credentials.notebook)?;
        let (_, baseline) = official_return(session, &origin, journal)?;
        let mut previous: ConfirmedManifest =
            serde_json::from_slice(&fs::read(journal.join(ACCEPTED_MANIFEST))?)?;
        previous.assets.sort_unstable_by(|left, right| left.file_id.cmp(&right.file_id));
        if previous.note_id != baseline.summary.object_id
            || previous.assets != download_originals(session, &baseline)?
        {
            return Err("待移动验收笔记或其原件与此前验证记录不一致".into());
        }
        let (destination, competing) = prepare_destinations(session, source, journal)?;
        session.confirm_detail(&baseline)?;
        move_note(session, source, &origin, &destination, &baseline)?;
        let moved = wait_for_parent(session, &baseline.summary.object_id, &destination)?;
        if moved.summary.title != baseline.summary.title
            || moved.html != baseline.html
            || download_originals(session, &moved)? != previous.assets
        {
            return Err("移动后正文、标题或原始附件不一致".into());
        }
        fs::write(
            journal.join(PROOF),
            serde_json::to_vec(&MoveProof {
                object_id: moved.summary.object_id.clone(),
                origin: origin.object_id.clone(),
                destination: destination.object_id.clone(),
                version: moved.summary.version.clone(),
            })?,
        )?;
        println!("一次条件移动后，NAS 中只有原对象，位于目标笔记本，正文和原件摘要一致。");
        verify_stale_origin(session, source, &origin, &competing, &destination, &baseline, &moved)
    })
}

fn prepare_destinations(
    session: &Session,
    source: &Source,
    journal: &Path,
) -> Result<(Notebook, Notebook), Failure> {
    let marker = Uuid::new_v4().simple();
    let plan = NotebookPlan {
        destination: format!("Notora 移动验收 目标 {marker}"),
        competing_destination: format!("Notora 移动验收 并发对照 {marker}"),
    };
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(journal.join(PLAN))
        .map_err(|_| "此验收目录已安排测试笔记本，只能在核对当前结果后继续")?;
    file.write_all(&serde_json::to_vec(&plan)?)?;
    file.sync_all()?;
    let destination_id = session.create_acceptance_notebook(source, &plan.destination)?;
    let competing_id = session.create_acceptance_notebook(source, &plan.competing_destination)?;
    let destination = dedicated_notebook(session, &destination_id)?;
    let competing = dedicated_notebook(session, &competing_id)?;
    if destination.title != plan.destination
        || competing.title != plan.competing_destination
        || destination.object_id == competing.object_id
    {
        return Err("新建回读未能核对两本独立测试笔记本".into());
    }
    Ok((destination, competing))
}

fn move_note(
    session: &Session,
    source: &Source,
    origin: &Notebook,
    destination: &Notebook,
    baseline: &NoteDetail,
) -> Result<(), Failure> {
    let mut from = acceptance_grant(session, source, origin)?;
    from.conditional_move = true;
    let mut to = acceptance_grant(session, source, destination)?;
    to.conditional_move = true;
    let revision = NoteRevision::new(&baseline.summary.object_id, baseline.raw["ver"].clone())?;
    let candidate = write_contract::edit(
        &revision,
        NoteEdit { parent_id: Some(&destination.object_id), ..NoteEdit::default() },
        &[],
    )?;
    if !session.submit_conditional_move_with_gate(
        (&from, &origin.object_id),
        (&to, &destination.object_id),
        source,
        &candidate,
        || true,
    )? {
        return Err("移动在提交之前停止".into());
    }
    Ok(())
}

pub(super) fn where_is_note(
    session: &Session,
    id: &str,
    notebook: &Notebook,
) -> Result<NoteDetail, Failure> {
    let entry = locate_note(session, id)?;
    if entry.parent_id != notebook.object_id {
        return Err("远端笔记不在预期目标笔记本".into());
    }
    let detail = session.note(id, &notebook.object_id)?;
    if detail.summary != entry {
        return Err("枚举和详情的版本或归属不一致".into());
    }
    session.confirm_detail(&detail)?;
    Ok(detail)
}

fn locate_note(session: &Session, id: &str) -> Result<crate::synology::NoteSummary, Failure> {
    let entries =
        session.notes()?.into_iter().filter(|note| note.object_id == id).collect::<Vec<_>>();
    let [entry] = entries.as_slice() else {
        return Err("枚举未能确认唯一的远端对象".into());
    };
    Ok(entry.clone())
}

fn wait_for_parent(
    session: &Session,
    id: &str,
    notebook: &Notebook,
) -> Result<NoteDetail, Failure> {
    let deadline = Instant::now() + INVENTORY_TIMEOUT;
    while Instant::now() < deadline {
        if locate_note(session, id)?.parent_id == notebook.object_id {
            return where_is_note(session, id, notebook);
        }
        std::thread::sleep(INVENTORY_POLL_INTERVAL);
    }
    Err("等待 NAS 清单更新后仍无法确认预期归属".into())
}

#[test]
#[ignore = "moves only the synthetic product note, checks the stale edit, and returns it to its notebook"]
fn dedicated_nas_reject_edit_after_note_left_mapping() -> Result<(), Failure> {
    with_nas(|session, source, credentials, journal| {
        let origin = dedicated_notebook(session, &credentials.notebook)?;
        let proof: MoveProof = serde_json::from_slice(&fs::read(journal.join(PROOF))?)?;
        let destination = dedicated_notebook(session, &proof.destination)?;
        let root = journal.join(super::product_write::WORKSPACE);
        let title = format!("{} 产品写回", fs::read_to_string(root.join(super::STARTED))?);
        let matching = session
            .notes()?
            .into_iter()
            .filter(|entry| entry.title == title && entry.parent_id == origin.object_id)
            .collect::<Vec<_>>();
        let [summary] = matching.as_slice() else {
            return Err("没有找到唯一的产品写回合成笔记".into());
        };
        let baseline = where_is_note(session, &summary.object_id, &origin)?;
        let revision = NoteRevision::new(&summary.object_id, baseline.raw["ver"].clone())?;
        let stale_title = format!("{title} 移出映射后的旧编辑");
        let candidate = title_edit(&revision, &stale_title)?;
        let grant = acceptance_grant(session, source, &origin)?;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(journal.join("edit-after-move-started"))?
            .sync_all()?;
        move_note(session, source, &origin, &destination, &baseline)?;
        let moved = wait_for_parent(session, &summary.object_id, &destination)?;
        let result = session.submit_conditional_edit_with_gate(
            &grant,
            source,
            &origin.object_id,
            &candidate,
            vec![],
            || true,
        );
        let current = where_is_note(session, &summary.object_id, &destination)?;
        if current.html != moved.html || current.attachments != moved.attachments {
            return Err("合成笔记在试验中有并发的正文或原件修改，请核对验收版本历史".into());
        }
        let overwritten = current.summary.title == stale_title;
        if overwritten {
            let repair = acceptance_grant(session, source, &destination)?;
            restore_title(session, source, &repair, &current, &moved)?;
        } else if current.summary != moved.summary {
            return Err("合成笔记在试验中出现其他版本，请核对验收版本历史".into());
        }
        let current = where_is_note(session, &summary.object_id, &destination)?;
        move_note(session, source, &destination, &origin, &current)?;
        let restored = wait_for_parent(session, &summary.object_id, &origin)?;
        if restored.summary.title != title
            || restored.html != baseline.html
            || restored.attachments != baseline.attachments
        {
            return Err("未能确认合成笔记已恢复到原映射，且正文和附件完整".into());
        }
        if overwritten {
            return Err(
                "NAS 接受了原映射的旧编辑并修改已移出的合成笔记，现已恢复原标题及原归属".into()
            );
        }
        let code = result
            .err()
            .and_then(|error| error.code())
            .ok_or("未收到 NAS 拒绝旧编辑的明确错误码")?;
        println!("NAS 拒绝了移出映射后的旧编辑（错误码 {code}），合成笔记已恢复原归属。");
        Ok(())
    })
}

fn verify_stale_origin(
    session: &Session,
    source: &Source,
    origin: &Notebook,
    competing: &Notebook,
    destination: &Notebook,
    stale: &NoteDetail,
    moved: &NoteDetail,
) -> Result<(), Failure> {
    let result = move_note(session, source, origin, competing, stale);
    if result.is_ok() {
        let misplaced = wait_for_parent(session, &moved.summary.object_id, competing)?;
        move_note(session, source, competing, destination, &misplaced)?;
        wait_for_parent(session, &moved.summary.object_id, destination)?;
        return Err("NAS 接受了已离开来源的旧移动请求，已将合成笔记移回预定目标".into());
    }
    let expected = where_is_note(session, &moved.summary.object_id, destination)?;
    if expected.summary != moved.summary
        || expected.html != moved.html
        || expected.attachments != moved.attachments
    {
        return Err("旧移动请求后，目标笔记本中的版本或内容发生了变化".into());
    }
    let code = result
        .err()
        .and_then(|error| error.downcast::<crate::synology::Error>().ok())
        .and_then(|error| error.code())
        .ok_or("未收到服务端拒绝旧移动的明确错误码")?;
    println!("尝试用旧来源和版本移往第三个笔记本时，NAS 返回 {code}，原对象留在已确认目标。");
    Ok(())
}
