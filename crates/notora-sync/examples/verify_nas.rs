use std::env;
use std::error::Error;
use std::io::{self, Read};
use std::path::Path;
use std::process::ExitCode;

use notora_sync::synology::{
    Client, LoginOutcome, NoteDisposition, NoteSummary, NotebookAccess, Session,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use zeroize::Zeroize;

#[path = "verify_nas/official_cache.rs"]
mod official_cache;
use official_cache::OfficialCache;

#[cfg(test)]
#[path = "verify_nas/tests.rs"]
mod tests;

type Failure = Box<dyn Error>;

const SHA256_HEX_LENGTH: usize = 64;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    server: String,
    account: String,
    password: String,
    #[serde(default)]
    otp: String,
    notebook: String,
    #[serde(default)]
    note: String,
    #[serde(default)]
    expected_attachment_sha256: Vec<String>,
}

impl Drop for Settings {
    fn drop(&mut self) {
        self.password.zeroize();
        self.otp.zeroize();
    }
}

impl Settings {
    fn read(input: impl Read) -> Result<Self, Failure> {
        serde_json::from_reader(input).map_err(|_| "本机验收参数不是有效的 JSON 配置".into())
    }

    fn client(&self) -> Result<Client, Failure> {
        if [self.server.trim(), self.account.trim(), &self.password, self.notebook.trim()]
            .contains(&"")
        {
            return Err("请填写 server、account、password 和 notebook".into());
        }
        if !url::Url::parse(self.server.trim()).is_ok_and(|url| url.scheme() == "https") {
            return Err("验收地址必须使用 HTTPS".into());
        }
        if self.expected_attachment_sha256.iter().any(|digest| {
            digest.len() != SHA256_HEX_LENGTH
                || !digest.bytes().all(|byte| byte.is_ascii_hexdigit())
        }) {
            return Err("每条附件 SHA-256 应为 64 位十六进制字符".into());
        }
        Ok(Client::new(self.server.trim())?)
    }
}

struct Verification {
    access: NotebookAccess,
    active_notes: usize,
    attachments: Option<usize>,
}

enum Command<'a> {
    CheckSettings,
    Verify,
    VerifySoleNote,
    CompareOfficialCache(&'a Path),
}

enum NoteSelection<'a> {
    Skip,
    Named(&'a str),
    Sole,
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            eprintln!("验收未通过 · {failure}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Failure> {
    let arguments = env::args_os().skip(1).collect::<Vec<_>>();
    let command = match arguments.as_slice() {
        [] => Command::Verify,
        [option] if option == "--check" => Command::CheckSettings,
        [option] if option == "--sole-note" => Command::VerifySoleNote,
        [option, profile] if option == "--official-cache" => {
            Command::CompareOfficialCache(Path::new(profile))
        }
        _ => return Err("本机脚本支持 --check、--sole-note 或 --official-cache <目录>".into()),
    };
    let settings = Settings::read(io::stdin().lock())?;
    let client = settings.client()?;
    let selection = match command {
        Command::VerifySoleNote => NoteSelection::Sole,
        Command::CompareOfficialCache(_) if settings.note.trim().is_empty() => NoteSelection::Sole,
        _ if settings.note.trim().is_empty() => NoteSelection::Skip,
        _ => NoteSelection::Named(&settings.note),
    };
    if matches!(selection, NoteSelection::Skip) && !settings.expected_attachment_sha256.is_empty() {
        return Err("核对附件摘要前请填入 note 或使用 --sole-note".into());
    }
    if matches!(command, Command::CheckSettings) {
        println!("本机参数格式有效，尚未连接 NAS。");
        return Ok(());
    }
    let cache = match command {
        Command::CompareOfficialCache(profile) => Some(OfficialCache::open(profile)?),
        _ => None,
    };
    let verification = verify_on_nas(&client, &settings, selection, cache.as_ref())?;
    println!("DSM 登录、Note Station 访问及会话登出通过。");
    let access = match verification.access {
        NotebookAccess::ReadOnly => "只读",
        NotebookAccess::ReadWrite => "可读写",
        NotebookAccess::Unknown => "未报告",
    };
    println!(
        "指定笔记本可读取 · DSM 报告权限 {access} · 活动笔记 {} 篇",
        verification.active_notes
    );
    if let Some(attachments) = verification.attachments {
        println!("指定笔记正文已读取并复核版本 · 原始附件 {attachments} 份");
        if !settings.expected_attachment_sha256.is_empty() {
            println!("全部附件的 SHA-256 与官方客户端导出的原件一致。");
        }
        if cache.is_some() {
            println!("全部附件的 SHA-256 与官方客户端本地缓存中同一版本的原件一致。");
        }
    }
    Ok(())
}

fn verify_on_nas(
    client: &Client,
    settings: &Settings,
    selection: NoteSelection<'_>,
    cache: Option<&OfficialCache>,
) -> Result<Verification, Failure> {
    let otp = settings.otp.trim();
    let LoginOutcome::Authenticated(session) =
        client.login(&settings.account, &settings.password, (!otp.is_empty()).then_some(otp))?
    else {
        return Err("DSM 需要验证码，请在本机脚本填入最新 otp 后重试".into());
    };
    let verification = verify_notebook(&session, settings, selection, cache);
    let logout = session.logout();
    let verification = verification?;
    logout?;
    Ok(verification)
}

fn verify_notebook(
    session: &Session,
    settings: &Settings,
    selection: NoteSelection<'_>,
    cache: Option<&OfficialCache>,
) -> Result<Verification, Failure> {
    let diagnostics = session.diagnostics()?;
    diagnostics.application?;
    diagnostics.notebooks?;
    let notebooks = session.notebooks()?;
    let notebook = match_selection(
        &settings.notebook,
        notebooks.iter(),
        |item| &item.object_id,
        |item| &item.title,
    )
    .ok_or("找不到唯一匹配的笔记本，请核对笔记本对象 ID 或准确名称")?;
    let notes: Vec<_> = session
        .notes()?
        .into_iter()
        .filter(|note| {
            note.parent_id == notebook.object_id && note.disposition == NoteDisposition::Active
        })
        .collect();
    let mut verification =
        Verification { access: notebook.access, active_notes: notes.len(), attachments: None };
    if let Some(note) = select_note(selection, &notes)? {
        verification.attachments = Some(verify_attachments(
            session,
            &notebook.object_id,
            &note.object_id,
            &settings.expected_attachment_sha256,
            cache,
        )?);
    }
    Ok(verification)
}

fn select_note<'a>(
    selection: NoteSelection<'_>,
    notes: &'a [NoteSummary],
) -> Result<Option<&'a NoteSummary>, Failure> {
    match selection {
        NoteSelection::Skip => Ok(None),
        NoteSelection::Sole => match notes {
            [note] => Ok(Some(note)),
            _ => Err("指定笔记本没有恰好一篇活动笔记，请在本机脚本指定 note".into()),
        },
        NoteSelection::Named(name) => {
            match_selection(name, notes.iter(), |item| &item.object_id, |item| &item.title)
                .map(Some)
                .ok_or_else(|| {
                    "在指定笔记本找不到唯一匹配的活动笔记，请核对笔记对象 ID 或准确标题".into()
                })
        }
    }
}

fn match_selection<'a, Row: 'a>(
    selection: &str,
    mut rows: impl Iterator<Item = &'a Row> + Clone,
    object_id: impl Fn(&Row) -> &str,
    title: impl Fn(&Row) -> &str,
) -> Option<&'a Row> {
    if let Some(row) = rows.clone().find(|row| object_id(row) == selection) {
        return Some(row);
    }
    let matched = rows.find(|row| title(row) == selection)?;
    rows.all(|row| title(row) != selection).then_some(matched)
}

fn verify_attachments(
    session: &Session,
    notebook_id: &str,
    note_id: &str,
    expected: &[String],
    cache: Option<&OfficialCache>,
) -> Result<usize, Failure> {
    let detail = session.note(note_id, notebook_id)?;
    if cache.is_some() && detail.attachments.is_empty() {
        return Err("此笔记没有可与官方客户端缓存比对的原始附件".into());
    }
    let mut found = Vec::with_capacity(detail.attachments.len());
    for attachment in &detail.attachments {
        let mut digest = Sha256::new();
        session.download_attachment(&detail, attachment, &mut digest)?;
        let digest = format!("{:x}", digest.finalize());
        if let Some(cache) = cache
            && digest != cache.digest(note_id, &detail.summary.version, &attachment.file_id)?
        {
            return Err("NAS 原始附件与官方客户端本地缓存的 SHA-256 不一致".into());
        }
        found.push(digest);
    }
    session.confirm_detail(&detail)?;
    if !expected.is_empty() {
        let mut expected =
            expected.iter().map(|digest| digest.to_ascii_lowercase()).collect::<Vec<_>>();
        expected.sort_unstable();
        found.sort_unstable();
        if found != expected {
            return Err("附件数量或 SHA-256 与官方客户端原件不一致".into());
        }
    }
    Ok(found.len())
}
