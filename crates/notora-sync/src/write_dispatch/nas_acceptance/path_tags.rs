use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use serde_json::Value;

use super::{
    Failure, NoteDetail, NoteDisposition, NoteEdit, NoteRevision, Session, Source, Submission,
    Uuid, WriteGrant, acceptance_grant, begin_run, dedicated_notebook, fixture_html,
    matches_fixture, with_nas, write_contract,
};
use crate::outbound_projection::matches_path_tags;
use crate::outbox::RemoteRevision;
use crate::synology::write_contract::TAG_FIELD;

mod replay;

const RUN_DIRECTORY: &str = "path-tags";
const BODY: &str = "这篇合成笔记只用于验证 Note Station 路径标签。";
const FIXTURE_PATH: &str = "项目/会议/验收.md";

#[test]
#[ignore = "creates and edits one synthetic note in an explicitly authorized, dedicated NAS notebook"]
fn dedicated_nas_verify_path_tags() -> Result<(), Failure> {
    with_nas(|session, source, credentials, journal| {
        verify_path_tags(session, source, &credentials.notebook, journal)
    })
}

fn verify_path_tags(
    session: &Session,
    source: &Source,
    target: &str,
    journal: &Path,
) -> Result<(), Failure> {
    let notebook = dedicated_notebook(session, target)?;
    let grant = acceptance_grant(session, source, &notebook)?;
    let run = journal.join(RUN_DIRECTORY);
    fs::create_dir(&run).map_err(|_| "路径标签验收记录已存在或无法建立，请先核对现有记录")?;
    let title = format!("{} 路径标签", begin_run(&run)?);
    let ordinary = format!("Notora acceptance {}", Uuid::new_v4().simple());
    let path = Path::new(FIXTURE_PATH);
    let path_tag = crate::path_tag::for_note(path).ok_or("无法生成验收路径标签")?;
    let note = create_fixture(session, source, &grant, &notebook.object_id, &title, &run)?;
    if !matches_path_tags(&note.raw, &[]) {
        return Err(format!(
            "新建详情未报告空标签数组，已停止标签写入。tag 字段类型为 {}",
            tag_field_type(&note.raw)
        )
        .into());
    }
    println!("新建合成笔记的 tag 字段为已确认的空数组。");
    let with_path = [ordinary.clone(), path_tag];
    let tagged = change_tags(session, source, &grant, &note, &[], &with_path)?;
    if crate::path_tag::directory(&tagged.raw).as_deref() != path.parent() {
        return Err("产品解析器无法从回读标签恢复合成目录".into());
    }
    save_revision(&run, "tagged.json", &revision(&tagged))?;
    let restored = change_tags(session, source, &grant, &tagged, &with_path, &[ordinary])?;
    save_revision(&run, "path-removed.json", &revision(&restored))?;
    println!("已确认路径标签可添加和移除，普通标签、标题、正文与所属笔记本均保留，版本已推进。");
    Ok(())
}

fn create_fixture(
    session: &Session,
    source: &Source,
    grant: &WriteGrant,
    notebook_id: &str,
    title: &str,
    run: &Path,
) -> Result<NoteDetail, Failure> {
    let create = write_contract::create(notebook_id, title, &fixture_html(BODY))?;
    let Submission::Revision(created) = session
        .submit_create_with_gate(grant, source, notebook_id, &create, vec![], || true)
        .map_err(|_| "新建请求结果未确认，停止以避免重复创建")?
    else {
        return Err("缺少可信新建回执，验收停止以避免重复创建".into());
    };
    if created.notebook_id != notebook_id {
        return Err("新建回执与专用笔记本不一致".into());
    }
    save_revision(run, "created.json", &created)?;
    let note = read_fixture(session, &created)?;
    if revision(&note) != created || !matches_fixture(&note, title, BODY) {
        return Err("新建独立回读无法确认合成笔记的身份、版本、标题或正文".into());
    }
    Ok(note)
}

fn change_tags(
    session: &Session,
    source: &Source,
    grant: &WriteGrant,
    original: &NoteDetail,
    expected_before: &[String],
    expected_after: &[String],
) -> Result<NoteDetail, Failure> {
    let base = revision(original);
    let current = read_fixture(session, &base)?;
    if !same_content(original, &current)
        || revision(&current) != base
        || current.raw.get("ver") != original.raw.get("ver")
        || !matches_path_tags(&current.raw, expected_before)
    {
        return Err("发送前无法复核合成笔记的版本、内容或完整标签集合，已停止".into());
    }
    let condition = NoteRevision::new(&base.object_id, current.raw["ver"].clone())?;
    let edit =
        write_contract::edit_with_tags(&condition, NoteEdit::default(), &[], Some(expected_after))?;
    if !session
        .submit_conditional_edit_with_gate(grant, source, &base.notebook_id, &edit, vec![], || true)
        .map_err(|_| "合成笔记的条件标签写入结果未确认，已停止")?
    {
        return Err("条件标签写入在发送前停止".into());
    }
    let changed = read_fixture(session, &base)?;
    if !same_content(original, &changed) || changed.summary.version == base.version {
        return Err("标签回读无法确认合成笔记内容完整且版本推进".into());
    }
    if !matches_path_tags(&changed.raw, expected_after) {
        return Err(format!(
            "标签回读与预期不一致。tag 字段类型为 {}",
            tag_field_type(&changed.raw)
        )
        .into());
    }
    Ok(changed)
}

fn read_fixture(session: &Session, target: &RemoteRevision) -> Result<NoteDetail, Failure> {
    let note = session
        .note(&target.object_id, &target.notebook_id)
        .map_err(|_| "无法独立回读新建回执所对应的合成笔记")?;
    if note.summary.object_id != target.object_id
        || note.summary.parent_id != target.notebook_id
        || note.summary.disposition != NoteDisposition::Active
        || !note.attachments.is_empty()
    {
        return Err("回读对象不是专用笔记本内无附件的活动合成笔记".into());
    }
    Ok(note)
}

fn same_content(original: &NoteDetail, current: &NoteDetail) -> bool {
    original.summary.title == current.summary.title && original.html == current.html
}

fn revision(note: &NoteDetail) -> RemoteRevision {
    RemoteRevision {
        object_id: note.summary.object_id.clone(),
        notebook_id: note.summary.parent_id.clone(),
        version: note.summary.version.clone(),
    }
}

fn save_revision(run: &Path, name: &str, receipt: &RemoteRevision) -> Result<(), Failure> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(run.join(name))?;
    serde_json::to_writer(&mut file, receipt)?;
    file.flush()?;
    file.sync_all()?;
    Ok(())
}

fn tag_field_type(raw: &Value) -> &'static str {
    match raw.get(TAG_FIELD) {
        None => "缺失",
        Some(Value::Null) => "null",
        Some(Value::Array(_)) => "数组",
        Some(Value::Object(_)) => "对象",
        Some(Value::String(_)) => "字符串",
        Some(Value::Number(_)) => "数字",
        Some(Value::Bool(_)) => "布尔值",
    }
}
