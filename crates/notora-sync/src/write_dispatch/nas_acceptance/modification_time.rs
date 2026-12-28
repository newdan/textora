use super::{
    Failure, NoteRevision, ORIGINAL_TEXT, Submission, acceptance_grant, begin_run,
    dedicated_notebook, fixture_html, matches_fixture, with_nas, write_contract,
};
use std::fs;

const ORIGINAL_SECONDS: u64 = 1_600_123_456;
const EDITED_SECONDS: u64 = 1_650_123_456;
const NOTE_CONFLICT: i64 = 1064;

#[test]
#[ignore = "creates and edits one synthetic note in an authorized dedicated NAS notebook"]
fn dedicated_nas_verify_modification_time() -> Result<(), Failure> {
    with_nas(|session, source, credentials, journal| {
        let book = dedicated_notebook(session, &credentials.notebook)?;
        let grant = acceptance_grant(session, source, &book)?;
        let run = journal.join("modification-time");
        fs::create_dir(&run)?;
        let title = format!("{} 修改时间", begin_run(&run)?);
        let request =
            write_contract::create(&book.object_id, &title, &fixture_html(ORIGINAL_TEXT))?
                .with_modification_time(Some(ORIGINAL_SECONDS));
        let Submission::Revision(created) = session.submit_create_with_gate(
            &grant,
            source,
            &book.object_id,
            &request,
            vec![],
            || true,
        )?
        else {
            return Err("无法确认新建回执，停止以避免重复创建".into());
        };
        fs::write(run.join("created.json"), serde_json::to_vec(&created)?)?;
        if created.notebook_id != book.object_id {
            return Err("合成笔记回执与专用笔记本不符".into());
        }
        check_edit(session, source, &grant, &created, &title)
    })
}

fn check_edit(
    session: &super::Session,
    source: &super::Source,
    grant: &super::WriteGrant,
    created: &crate::outbox::RemoteRevision,
    title: &str,
) -> Result<(), Failure> {
    let read = || session.note(&created.object_id, &created.notebook_id);
    let original = read()?;
    if original.summary.parent_id != created.notebook_id
        || original.summary.object_id != created.object_id
        || original.summary.version != created.version
        || !original.attachments.is_empty()
        || !matches_fixture(&original, title, ORIGINAL_TEXT)
    {
        return Err("新建回读与合成笔记不一致".into());
    }
    println!("新建回读 mtime = {}", original.raw["mtime"]);
    if original.raw["mtime"] != ORIGINAL_SECONDS {
        return Err("群晖未保留原修改时间".into());
    }
    if original.raw["tag"] != serde_json::json!([]) {
        return Err("测试笔记已有标签".into());
    }
    verify_tag_edit(session, source, grant, &original)
}

fn verify_tag_edit(
    session: &super::Session,
    source: &super::Source,
    grant: &super::WriteGrant,
    original: &super::NoteDetail,
) -> Result<(), Failure> {
    let summary = &original.summary;
    let read = || session.note(&summary.object_id, &summary.parent_id);
    let revision = NoteRevision::new(&summary.object_id, original.raw["ver"].clone())?;
    let edit = |seconds| -> Result<_, Failure> {
        Ok(write_contract::edit_with_tags(&revision, super::NoteEdit::default(), &[], Some(&[]))?
            .with_modification_time(Some(seconds)))
    };
    let submit = |request: &write_contract::CandidateRequest<'_>| {
        session.submit_conditional_edit_with_gate(
            grant,
            source,
            &summary.parent_id,
            request,
            vec![],
            || true,
        )
    };
    if !submit(&edit(EDITED_SECONDS)?)? {
        return Err("未提交修改时间".into());
    }
    let updated = read()?;
    println!(
        "条件修改后回读 mtime = {}，版本变化 {}，创建时间 {}",
        updated.raw["mtime"],
        updated.summary.version != original.summary.version,
        updated.raw["ctime"]
    );
    if updated.raw["mtime"] != EDITED_SECONDS
        || updated.summary.version == original.summary.version
        || !matches_fixture(&updated, &summary.title, ORIGINAL_TEXT)
        || updated.html != original.html
        || updated.attachments != original.attachments
        || updated.raw["ctime"] != original.raw["ctime"]
        || updated.raw["tag"] != original.raw["tag"]
        || updated.summary.parent_id != summary.parent_id
    {
        return Err("修改时间后的回读未能确认版本、时间或内容".into());
    }
    let rejection = submit(&edit(ORIGINAL_SECONDS)?).err().and_then(|failure| failure.code());
    let current = read()?;
    if rejection != Some(NOTE_CONFLICT)
        || current.summary != updated.summary
        || current.html != updated.html
        || current.raw["mtime"] != EDITED_SECONDS
    {
        return Err("未证实群晖能拒绝过期时间更新".into());
    }
    println!("已确认标签更新保留指定时间、原文与创建时间，旧版本提交被拒绝。");
    Ok(())
}
