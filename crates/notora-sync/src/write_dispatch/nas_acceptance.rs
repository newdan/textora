use std::error::Error;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use super::{AttachmentCapability, Source, Uuid, WriteGrant};
use crate::send_engine::Submission;
use crate::synology::write_contract::{self, NoteEdit, NoteRevision};
use crate::synology::{
    Client, LoginOutcome, NoteDetail, NoteDisposition, Notebook, NotebookAccess, NotebookKind,
    Session,
};

mod attachments;
mod lost_create_receipt;
mod modification_time;
mod moves;
mod path_tags;
mod product_write;
mod recycle;

const ORIGINAL_TEXT: &str = "这是初始正文。";
const EDITED_TEXT: &str = "这是写入往返验收后的正文。";
const OFFICIAL_TEXT: &str = "这是官方客户端保存的回程正文。";
const BOLD_TEXT: &str = "保留粗体";
const ITALIC_TEXT: &str = "保留斜体";
const STARTED: &str = "started";
const VERIFIED_RELEASE: &str = "verified-release.json";

type Failure = Box<dyn Error>;

#[derive(Deserialize)]
struct Credentials {
    server: String,
    account: String,
    password: String,
    #[serde(default)]
    otp: String,
    notebook: String,
}

impl Drop for Credentials {
    fn drop(&mut self) {
        self.password.zeroize();
        self.otp.zeroize();
    }
}

#[test]
#[ignore = "requires an explicitly authorized, dedicated NAS test notebook and local credentials"]
fn dedicated_nas_write_acceptance() -> Result<(), Failure> {
    with_nas(|session, source, credentials, journal| {
        verify_writes(session, source, &credentials.notebook, journal)
    })
}

#[test]
#[ignore = "reads release versions from the dedicated NAS without content writes"]
fn dedicated_nas_read_server_releases() -> Result<(), Failure> {
    with_nas(|session, _, credentials, _| {
        dedicated_notebook(session, &credentials.notebook)?;
        let releases = session.write_release_evidence(true)?;
        println!(
            "DSM {}。Note Station 套件构建号 {}。",
            releases.dsm_version, releases.note_station_build
        );
        Ok(())
    })
}

#[test]
#[ignore = "reads the explicitly authorized dedicated NAS note after a desktop edit"]
fn dedicated_nas_read_official_return() -> Result<(), Failure> {
    with_nas(|session, _, credentials, journal| {
        let notebook = dedicated_notebook(session, &credentials.notebook)?;
        let (_, returned) = official_return(session, &notebook, journal)?;
        session.confirm_detail(&returned)?;
        println!("已从 NAS 回读官方客户端保存的追加段落，笔记身份、标题、原正文及行内格式保留。");
        Ok(())
    })
}

#[test]
#[ignore = "submits an obsolete title only to the synthetic, dedicated NAS acceptance note"]
fn dedicated_nas_check_stale_write() -> Result<(), Failure> {
    with_nas(|session, source, credentials, journal| {
        let notebook = dedicated_notebook(session, &credentials.notebook)?;
        let grant = acceptance_grant(session, source, &notebook)?;
        let (updated, winner) = official_return(session, &notebook, journal)?;
        let stale_title = format!("{} 过期版本测试", updated.title);
        let old_version = updated.raw_version()?;
        session.confirm_detail(&winner)?;
        let revision = NoteRevision::new(&updated.object_id, old_version)?;
        let stale = title_edit(&revision, &stale_title)?;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(journal.join("stale-submission"))
            .map_err(|_| "过期版本检查已发起，请先核对现有结果")?
            .sync_all()?;
        let result = session.submit_conditional_edit_with_gate(
            &grant,
            source,
            &notebook.object_id,
            &stale,
            vec![],
            || true,
        );
        let current = session.note(&updated.object_id, &notebook.object_id)?;
        if current.summary == winner.summary
            && current.html == winner.html
            && current.attachments == winner.attachments
        {
            let code = result
                .err()
                .and_then(|failure| failure.code())
                .ok_or("旧写入未覆盖新版，但响应未证明服务端明确拒绝")?;
            println!("DSM 拒绝了旧版本提交（错误码 {code}），官方客户端保存的新版本与正文仍完整。");
            return Ok(());
        }
        if current.summary.title == stale_title
            && current.html == winner.html
            && current.attachments == winner.attachments
        {
            restore_title(session, source, &grant, &current, &winner)?;
            return Err("DSM 接受了过期标题更新，已恢复这篇验收笔记的原标题".into());
        }
        Err("提交旧版本后检测到其他改动，需要核对验收笔记版本历史".into())
    })
}

fn title_edit(
    revision: &NoteRevision<'_>,
    title: &str,
) -> Result<write_contract::CandidateRequest<'static>, Failure> {
    Ok(write_contract::edit(revision, NoteEdit { title: Some(title), ..NoteEdit::default() }, &[])?)
}

fn restore_title(
    session: &Session,
    source: &Source,
    grant: &WriteGrant,
    current: &NoteDetail,
    winner: &NoteDetail,
) -> Result<(), Failure> {
    let id = &current.summary.object_id;
    let notebook_id = &current.summary.parent_id;
    let repair =
        title_edit(&NoteRevision::new(id, current.raw["ver"].clone())?, &winner.summary.title)?;
    session.confirm_detail(current)?;
    let posted = session.submit_conditional_edit_with_gate(
        grant,
        source,
        notebook_id,
        &repair,
        vec![],
        || true,
    )?;
    let restored = session.note(id, notebook_id)?;
    if !posted
        || restored.summary.title != winner.summary.title
        || restored.html != winner.html
        || restored.attachments != winner.attachments
    {
        return Err("过期写入后无法确认原标题已恢复，请核对验收笔记版本历史".into());
    }
    Ok(())
}

fn official_return(
    session: &Session,
    notebook: &Notebook,
    journal: &Path,
) -> Result<(UpdatedNote, NoteDetail), Failure> {
    let updated: UpdatedNote = serde_json::from_slice(&fs::read(journal.join("updated.json"))?)?;
    if updated.notebook_id != notebook.object_id {
        return Err("本机验收记录不属于当前专用笔记本".into());
    }
    let returned = session.note(&updated.object_id, &updated.notebook_id)?;
    if returned.summary.version == updated.version
        || !matches_fixture(&returned, &updated.title, EDITED_TEXT)
        || !has_element_text(&Html::parse_fragment(&returned.html), "p, div", OFFICIAL_TEXT)
    {
        return Err("尚未回读到官方客户端保存的新版本和追加正文".into());
    }
    Ok((updated, returned))
}

fn with_nas(
    operation: impl FnOnce(&Session, &Source, &Credentials, &Path) -> Result<(), Failure>,
) -> Result<(), Failure> {
    let credentials: Credentials =
        serde_json::from_reader(io::stdin().lock()).map_err(|_| "无法读取本机验收参数")?;
    if credentials.notebook.trim().is_empty() || credentials.password.is_empty() {
        return Err("缺少专用测试笔记本或登录参数".into());
    }
    let client = Client::new(&credentials.server)?;
    let source = Source {
        id: Uuid::new_v4(),
        server: client.server().into(),
        account: credentials.account.clone(),
    };
    let otp = credentials.otp.trim();
    let LoginOutcome::Authenticated(session) = client.login(
        &credentials.account,
        &credentials.password,
        (!otp.is_empty()).then_some(otp),
    )?
    else {
        return Err("DSM 要求本机脚本提供有效验证码".into());
    };
    let outcome = operation(&session, &source, &credentials, &std::env::current_dir()?);
    let logout = session.logout();
    outcome?;
    logout?;
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct UpdatedNote {
    object_id: String,
    notebook_id: String,
    version: String,
    title: String,
    #[serde(default)]
    raw_version: Option<serde_json::Value>,
}

impl UpdatedNote {
    fn raw_version(&self) -> Result<serde_json::Value, Failure> {
        if let Some(version) = &self.raw_version {
            return Ok(version.clone());
        }
        if self.version.parse::<serde_json::Number>().is_ok() {
            return Err("旧本机记录没有保留该版本的原始类型".into());
        }
        Ok(serde_json::Value::String(self.version.clone()))
    }
}

fn begin_run(directory: &Path) -> Result<String, Failure> {
    let mut journal = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(directory.join(STARTED))
        .map_err(|_| "无法建立本机运行记录，或此目录已提交过测试新建，请先核对现有结果")?;
    let marker = format!("Notora 写入往返验收 {}", Uuid::new_v4().simple());
    journal.write_all(marker.as_bytes())?;
    journal.sync_all()?;
    Ok(marker)
}

fn dedicated_notebook(session: &Session, target: &str) -> Result<Notebook, Failure> {
    let notebooks = session.notebooks()?;
    let exact_id = notebooks.iter().find(|notebook| notebook.object_id == target);
    let mut matching_title = notebooks.iter().filter(|notebook| notebook.title == target);
    let selected = exact_id.or_else(|| {
        let first = matching_title.next()?;
        matching_title.next().is_none().then_some(first)
    });
    if let Some(notebook) = selected
        && notebook.kind == NotebookKind::Standard
        && notebook.access == NotebookAccess::ReadWrite
    {
        return Ok(notebook.clone());
    }
    Err("找不到唯一匹配且可写的普通测试笔记本".into())
}

fn verify_writes(
    session: &Session,
    source: &Source,
    target: &str,
    journal: &Path,
) -> Result<(), Failure> {
    let access = session.diagnostics()?;
    access.application?;
    access.notebooks?;
    let notebook = dedicated_notebook(session, target)?;
    let grant = acceptance_grant(session, source, &notebook)?;
    let release = session.write_release_evidence(true)?;
    let title = begin_run(journal)?;
    let initial_html = fixture_html(ORIGINAL_TEXT);
    let create = write_contract::create(&notebook.object_id, &title, &initial_html)?;
    let result = session.submit_create_with_gate(
        &grant,
        source,
        &notebook.object_id,
        &create,
        vec![],
        || true,
    )?;
    let Submission::Revision(created) = result else {
        return Err("新建响应没有可核实的对象 ID 和版本，验收停止以避免重复创建".into());
    };
    fs::write(journal.join("created.json"), serde_json::to_vec(&created)?)?;
    let original = session.note(&created.object_id, &notebook.object_id)?;
    if original.summary.version != created.version
        || !matches_fixture(&original, &title, ORIGINAL_TEXT)
    {
        return Err("新建回读未能确认初始版本和样本正文".into());
    }
    println!("新建返回对象 ID 与版本，独立回读通过。");
    verify_conditional_edit(session, source, &grant, &original, &title, journal)?;
    if session.write_release_evidence(true)? != release {
        return Err("验收前后安装版本不同，无法为本次验收登记发布资格".into());
    }
    fs::write(journal.join(VERIFIED_RELEASE), serde_json::to_vec(&release)?)?;
    Ok(())
}

fn acceptance_grant(
    session: &Session,
    source: &Source,
    notebook: &Notebook,
) -> Result<WriteGrant, Failure> {
    let capability = &session.capabilities().note;
    if !session.matches_write_source(source)
        || !capability.advertised
        || !(capability.minimum_version..=capability.maximum_version)
            .contains(&super::WRITE_API_VERSION)
    {
        return Err("当前 HTTPS 会话没有声明验收所需的写入版本".into());
    }
    Ok(WriteGrant {
        source: source.clone(),
        session: session.write_session_identity().clone(),
        notebook_id: notebook.object_id.clone(),
        api_path: session.note_write_path(),
        conditional_edit: Some(AttachmentCapability::Unavailable),
        standalone_attachments: false,
        acknowledged_create: Some(AttachmentCapability::Unavailable),
        conditional_move: false,
    })
}

fn verify_conditional_edit(
    session: &Session,
    source: &Source,
    grant: &WriteGrant,
    original: &NoteDetail,
    title: &str,
    journal: &Path,
) -> Result<(), Failure> {
    let id = &original.summary.object_id;
    let notebook_id = &original.summary.parent_id;
    let revision = NoteRevision::new(id, original.raw["ver"].clone())?;
    let edited_title = format!("{title} 已更新");
    let edited_html = fixture_html(EDITED_TEXT);
    let edit = write_contract::edit(
        &revision,
        NoteEdit { title: Some(&edited_title), html: Some(&edited_html), parent_id: None },
        &[],
    )?;
    session.confirm_detail(original)?;
    if !session.submit_conditional_edit_with_gate(
        grant,
        source,
        notebook_id,
        &edit,
        vec![],
        || true,
    )? {
        return Err("条件写入在发送前停止".into());
    }
    let final_note = session.note(id, notebook_id)?;
    if final_note.summary.version == original.summary.version
        || !matches_fixture(&final_note, &edited_title, EDITED_TEXT)
    {
        return Err("更新回读未能确认新版本、标题、正文和行内格式".into());
    }
    session.confirm_detail(&final_note)?;
    fs::write(
        journal.join("updated.json"),
        serde_json::to_vec(&UpdatedNote {
            object_id: id.clone(),
            notebook_id: notebook_id.clone(),
            version: final_note.summary.version,
            title: edited_title,
            raw_version: Some(final_note.raw["ver"].clone()),
        })?,
    )?;
    println!("携带原版本修改标题和正文成功，回读确认版本推进、粗体和斜体保留。");
    Ok(())
}

fn fixture_html(text: &str) -> String {
    format!("<p><strong>{BOLD_TEXT}</strong>，<em>{ITALIC_TEXT}</em></p><p>{text}</p>")
}

fn matches_fixture(note: &NoteDetail, title: &str, text: &str) -> bool {
    if note.summary.disposition != NoteDisposition::Active || note.summary.title != title {
        return false;
    }
    let html = Html::parse_fragment(&note.html);
    [("strong, b", BOLD_TEXT), ("em, i", ITALIC_TEXT), ("p, div", text)]
        .into_iter()
        .all(|(pattern, value)| has_element_text(&html, pattern, value))
}

fn has_element_text(html: &Html, pattern: &str, text: &str) -> bool {
    let selector = Selector::parse(pattern).expect("验收使用固定 CSS 选择器");
    html.select(&selector).any(|element| element.text().collect::<String>().trim() == text)
}

#[test]
fn a_live_run_cannot_submit_creation_twice() {
    let directory = tempfile::tempdir().expect("验收日志测试工作区");
    let marker = begin_run(directory.path()).expect("首次运行");
    assert_eq!(fs::read_to_string(directory.path().join(STARTED)).expect("持久化本次标记"), marker,);
    assert!(begin_run(directory.path()).is_err());
}
