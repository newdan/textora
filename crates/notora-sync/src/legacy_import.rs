//! Read the prototype's import ledger and prove whether a local file can be adopted.

mod file_stamp;
mod replay;

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use notora_core::scan::{NOTE_STATION_RESOURCES_DIRECTORY, is_workspace_resource_path};
use notora_core::{
    Catalog, CatalogError, CatalogNote, DocumentKind, NoteEncryption, NoteId,
    WORKSPACE_METADATA_DIRECTORY_NAME, Workspace, WorkspaceDescriptor,
};
use rusqlite::{Connection, OpenFlags};
use same_file::Handle;
use sha2::{Digest, Sha256};
use unicode_categories::UnicodeCategories;
use url::Url;

use crate::engine::{Detail, Disposition, Listing};
use crate::store::Source;

use file_stamp::FileStamp;

const LEDGER_FILENAME: &str = "note-station.sqlite3";
const IMPORT_DIRECTORY: &str = "Note Station";
const RECOVERY_SUFFIX: &str = " [格式恢复]";
const DIGEST_HEX_LENGTH: usize = 16;
const MAX_TITLE_LENGTH: usize = 40;
const MAX_VERSION_LENGTH: usize = 20;
const MAX_LEGACY_NOTE_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum LegacyError {
    #[error("无法读取旧导入文件：{0}")]
    Io(#[from] io::Error),
    #[error("无法读取旧导入账本：{0}")]
    Database(#[from] rusqlite::Error),
    #[error("无法核对旧笔记索引：{0}")]
    Catalog(#[from] CatalogError),
    #[error("旧导入账本的来源格式无效")]
    InvalidSource,
    #[error("旧导入账本必须是工作区内的普通文件")]
    InvalidLedger,
    #[error("旧笔记身份、路径或内容已变化，请重新检查")]
    StalePreview,
    #[error("本地笔记正在编辑，或同步已暂停")]
    CandidateBusy,
    #[error("找不到与旧笔记一致的普通 Markdown 索引记录")]
    UnindexedCandidate,
    #[error("笔记本映射已变化，或候选目录属于其它映射")]
    MappingChanged,
    #[error("此远端对象或本地笔记已绑定，或存在待处理的同步结果")]
    AlreadyBound,
    #[error("此笔记是明确保留在工作区的本地冲突副本")]
    LocalConflictCopy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LegacyPreview {
    NoLedgerMatch,
    Exact { path: PathBuf, digest: String, identity: ExactLegacyIdentity },
    Review { reason: ReviewReason, paths: Vec<PathBuf> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExactLegacyIdentity {
    workspace: WorkspaceDescriptor,
    file: FileStamp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManualLegacyCandidate {
    pub path: PathBuf,
    pub digest: String,
    workspace: WorkspaceDescriptor,
    note_id: NoteId,
    file: Arc<Handle>,
}

/// Capture the local file identity before the user confirms a manual association.
pub fn inspect_manual_candidate(
    workspace: &Workspace,
    catalog: &Catalog,
    path: &Path,
) -> Result<ManualLegacyCandidate, LegacyError> {
    if is_workspace_resource_path(path)
        || DocumentKind::from_path(path) != Some(DocumentKind::Markdown)
    {
        return Err(LegacyError::UnindexedCandidate);
    }
    let (file, contents) =
        read_plain_note(workspace, path)?.ok_or(LegacyError::UnindexedCandidate)?;
    let content_digest = digest(&contents);
    let note = indexed_note(catalog, path, &content_digest)?;
    Ok(ManualLegacyCandidate {
        path: path.to_owned(),
        digest: content_digest,
        workspace: workspace.descriptor(),
        note_id: note.note_id,
        file: Arc::new(Handle::from_file(file)?),
    })
}

impl ManualLegacyCandidate {
    pub(crate) fn recheck(
        &self,
        workspace: &Workspace,
        note_id: NoteId,
    ) -> Result<(), LegacyError> {
        if self.workspace != workspace.descriptor() || self.note_id != note_id {
            return Err(LegacyError::StalePreview);
        }
        let (file, contents) =
            read_plain_note(workspace, &self.path)?.ok_or(LegacyError::StalePreview)?;
        if digest(&contents) != self.digest || Handle::from_file(file)? != *self.file {
            return Err(LegacyError::StalePreview);
        }
        Ok(())
    }
}

pub(crate) fn indexed_note(
    catalog: &Catalog,
    path: &Path,
    digest: &str,
) -> Result<CatalogNote, LegacyError> {
    let expected_hash = blake3::Hash::from_hex(digest).map_err(|_| LegacyError::StalePreview)?;
    let note = catalog
        .active_notes()?
        .into_iter()
        .find(|note| note.relative_path == path)
        .ok_or(LegacyError::UnindexedCandidate)?;
    if note.kind != DocumentKind::Markdown
        || note.content_hash.as_slice() != expected_hash.as_bytes()
        || !catalog
            .note_editor_metadata(note.note_id)?
            .is_some_and(|metadata| metadata.encryption == NoteEncryption::Unencrypted)
    {
        return Err(LegacyError::UnindexedCandidate);
    }
    Ok(note)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewReason {
    MultipleCandidates,
    EditedOrUnrecognized,
    HistoricalVersion,
    Moved,
    Missing,
    UnsupportedFormat,
    UnverifiedFileIdentity,
}

/// Index the ledger and candidate names once for a preview of more than one remote note.
pub struct LegacyIndex {
    workspace: Workspace,
    revisions: HashMap<(String, String), Vec<Revision>>,
    candidates: HashMap<String, Vec<PathBuf>>,
}

impl LegacyIndex {
    pub fn open(workspace: &Workspace, source: &Source) -> Result<Self, LegacyError> {
        let revisions = read_ledger(workspace, source)?;
        let candidates =
            if revisions.is_empty() { HashMap::new() } else { scan_candidates(workspace)? };
        Ok(Self { workspace: workspace.clone(), revisions, candidates })
    }

    pub fn has_revision(&self, listing: &Listing) -> bool {
        listing.disposition == Disposition::Active
            && self
                .revisions
                .contains_key(&(listing.notebook_id.clone(), listing.object_id.clone()))
    }

    pub fn preview(&self, detail: &Detail) -> Result<LegacyPreview, LegacyError> {
        let listing = &detail.listing;
        if listing.disposition != Disposition::Active {
            return Ok(LegacyPreview::NoLedgerMatch);
        }
        let Some(revisions) =
            self.revisions.get(&(listing.notebook_id.clone(), listing.object_id.clone()))
        else {
            return Ok(LegacyPreview::NoLedgerMatch);
        };
        let current: Vec<_> =
            revisions.iter().filter(|revision| revision.version == listing.version).collect();
        let [revision] = current.as_slice() else {
            let reason = if current.is_empty() {
                ReviewReason::HistoricalVersion
            } else {
                ReviewReason::MultipleCandidates
            };
            let paths = self.paths(revisions.iter());
            return Ok(LegacyPreview::Review { reason, paths });
        };
        self.preview_current(detail, revision, revisions)
    }

    fn preview_current(
        &self,
        detail: &Detail,
        current: &Revision,
        revisions: &[Revision],
    ) -> Result<LegacyPreview, LegacyError> {
        let paths = self.paths(std::iter::once(current));
        let [path] = paths.as_slice() else {
            if paths.is_empty() {
                let history = self
                    .paths(revisions.iter().filter(|revision| revision.version != current.version));
                let reason = if history.is_empty() {
                    ReviewReason::Missing
                } else {
                    ReviewReason::HistoricalVersion
                };
                return Ok(LegacyPreview::Review { reason, paths: history });
            }
            return Ok(LegacyPreview::Review { reason: ReviewReason::MultipleCandidates, paths });
        };
        let title = replay::title(&detail.listing.title);
        if !current.expected_path(path, &title) {
            return Ok(LegacyPreview::Review { reason: ReviewReason::Moved, paths });
        }
        let Some(expected) = replay::legacy_markdown(current.render_version, &title, &detail.html)
        else {
            return Ok(LegacyPreview::Review { reason: ReviewReason::UnsupportedFormat, paths });
        };
        let Some((file, contents)) = read_plain_note(&self.workspace, path)? else {
            return Ok(LegacyPreview::Review { reason: ReviewReason::EditedOrUnrecognized, paths });
        };
        if contents != expected.as_bytes() {
            return Ok(LegacyPreview::Review { reason: ReviewReason::EditedOrUnrecognized, paths });
        }
        let Some(file) = FileStamp::capture(&file)? else {
            return Ok(LegacyPreview::Review {
                reason: ReviewReason::UnverifiedFileIdentity,
                paths,
            });
        };
        Ok(LegacyPreview::Exact {
            path: path.clone(),
            digest: digest(&contents),
            identity: ExactLegacyIdentity { workspace: self.workspace.descriptor(), file },
        })
    }

    fn paths<'a>(&self, revisions: impl Iterator<Item = &'a Revision>) -> Vec<PathBuf> {
        let mut paths: Vec<_> = revisions
            .filter_map(|revision| self.candidates.get(&revision.hash))
            .flatten()
            .cloned()
            .collect();
        paths.sort_unstable();
        paths.dedup();
        paths
    }
}

pub fn preview(
    workspace: &Workspace,
    source: &Source,
    detail: &Detail,
) -> Result<LegacyPreview, LegacyError> {
    LegacyIndex::open(workspace, source)?.preview(detail)
}

/// Recheck the candidate just before taking over the local file.
pub fn recheck(workspace: &Workspace, preview: &LegacyPreview) -> Result<(), LegacyError> {
    confirmed_contents(workspace, preview).map(drop)
}

pub(crate) fn confirmed_contents(
    workspace: &Workspace,
    preview: &LegacyPreview,
) -> Result<Vec<u8>, LegacyError> {
    let LegacyPreview::Exact { path, digest: expected_digest, identity } = preview else {
        return Err(LegacyError::StalePreview);
    };
    if path.parent() != Some(Path::new(IMPORT_DIRECTORY))
        || workspace.descriptor() != identity.workspace
    {
        return Err(LegacyError::StalePreview);
    }
    let (file, contents) = read_plain_note(workspace, path)?.ok_or(LegacyError::StalePreview)?;
    if FileStamp::capture(&file)?.as_ref() != Some(&identity.file)
        || digest(&contents) != *expected_digest
    {
        return Err(LegacyError::StalePreview);
    }
    Ok(contents)
}

struct Revision {
    version: String,
    hash: String,
    render_version: i64,
}

impl Revision {
    fn new(source_key: &str, object_id: &str, version: String, render_version: i64) -> Self {
        let fields = [source_key, object_id, version.as_str()].map(|field| {
            serde_json::to_string(field)
                .expect("JSON encoding a string to an owned buffer cannot fail")
        });
        // The prototype uses the default Python JSON item separator, including its space.
        let identity = format!("[{}]", fields.join(", "));
        let digest = format!("{:x}", Sha256::digest(identity));
        Self { version, hash: digest[..DIGEST_HEX_LENGTH].into(), render_version }
    }

    fn expected_path(&self, path: &Path, title: &str) -> bool {
        if path.parent() != Some(Path::new(IMPORT_DIRECTORY)) {
            return false;
        }
        let title = safe_component(title, MAX_TITLE_LENGTH, "Note");
        let version = safe_component(&self.version, MAX_VERSION_LENGTH, "revision");
        let stem = format!("{title} [v{version}-{}]", self.hash);
        let Some(filename) = path.file_name().and_then(|name| name.to_str()) else { return false };
        filename == format!("{stem}.md")
            || self.render_version == replay::RICH_RENDER_VERSION
                && filename == format!("{stem}{RECOVERY_SUFFIX}.md")
    }
}

fn read_ledger(
    workspace: &Workspace,
    source: &Source,
) -> Result<HashMap<(String, String), Vec<Revision>>, LegacyError> {
    let Some(connection) = open_ledger(workspace)? else { return Ok(HashMap::new()) };
    let version_column = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('imported_revision') WHERE name = 'render_version')",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    let columns = if version_column {
        "SELECT source, object_id, version, render_version FROM imported_revision"
    } else {
        "SELECT source, object_id, version, 1 FROM imported_revision"
    };
    let mut statement = connection.prepare(columns)?;
    let mut rows = statement.query([])?;
    let server = normalized_server(&source.server).ok_or(LegacyError::InvalidSource)?;
    let mut revisions: HashMap<_, Vec<Revision>> = HashMap::new();
    while let Some(row) = rows.next()? {
        let source_key: String = row.get(0)?;
        let Ok([row_server, account, notebook]) = serde_json::from_str::<[String; 3]>(&source_key)
        else {
            continue;
        };
        if account != source.account || normalized_server(&row_server).as_ref() != Some(&server) {
            continue;
        }
        let object_id: String = row.get(1)?;
        let version = row.get(2)?;
        let render_version = row.get(3)?;
        let revision = Revision::new(&source_key, &object_id, version, render_version);
        revisions.entry((notebook, object_id)).or_default().push(revision);
    }
    Ok(revisions)
}

fn open_ledger(workspace: &Workspace) -> Result<Option<Connection>, LegacyError> {
    let metadata = workspace.metadata_directory();
    let ledger = metadata.join(LEDGER_FILENAME);
    let metadata_kind = fs::symlink_metadata(metadata)?.file_type();
    if !metadata_kind.is_dir() {
        return Err(LegacyError::InvalidLedger);
    }
    match fs::symlink_metadata(&ledger) {
        Ok(entry) if entry.is_file() => {}
        Ok(_) => return Err(LegacyError::InvalidLedger),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let connection = Connection::open_with_flags(
        ledger,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.pragma_update(None, "trusted_schema", false)?;
    let is_table: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'imported_revision' AND type = 'table')",
        [],
        |row| row.get(0),
    )?;
    Ok(is_table.then_some(connection))
}

fn normalized_server(server: &str) -> Option<Url> {
    let url = Url::parse(server).ok()?;
    let allowed = matches!(url.scheme(), "https" | "http")
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none();
    allowed.then_some(url)
}

fn safe_component(value: &str, maximum: usize, fallback: &str) -> String {
    let mut component = String::new();
    let mut separating = false;
    for character in value.chars() {
        if character.is_letter() || character.is_number() || matches!(character, '-' | '_') {
            component.push(character);
            separating = false;
        } else if !separating {
            component.push('-');
            separating = true;
        }
    }
    let component: String = component.trim_matches(['-', '_']).chars().take(maximum).collect();
    if component.is_empty() { fallback.into() } else { component }
}

fn scan_candidates(workspace: &Workspace) -> Result<HashMap<String, Vec<PathBuf>>, LegacyError> {
    let mut candidates: HashMap<_, Vec<PathBuf>> = HashMap::new();
    let mut directories = vec![PathBuf::new()];
    while let Some(relative) = directories.pop() {
        for entry in fs::read_dir(workspace.root().join(&relative))? {
            let entry = entry?;
            let name = entry.file_name();
            let kind = entry.file_type()?;
            let path = relative.join(&name);
            if kind.is_dir() && !reserved_directory(&name.to_string_lossy()) {
                directories.push(path);
            } else if kind.is_file()
                && let Some(hash) = revision_hash(&name.to_string_lossy())
            {
                candidates.entry(hash.into()).or_default().push(path);
            }
        }
    }
    Ok(candidates)
}

fn reserved_directory(name: &str) -> bool {
    name.eq_ignore_ascii_case(WORKSPACE_METADATA_DIRECTORY_NAME)
        || name.eq_ignore_ascii_case(NOTE_STATION_RESOURCES_DIRECTORY)
}

fn revision_hash(filename: &str) -> Option<&str> {
    let stem = filename.strip_suffix(".md")?;
    let stem = stem.strip_suffix(RECOVERY_SUFFIX).unwrap_or(stem);
    let (_, identity) = stem.rsplit_once(" [v")?;
    let (_, hash) = identity.strip_suffix(']')?.rsplit_once('-')?;
    (hash.len() == DIGEST_HEX_LENGTH && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then_some(hash)
}

fn read_plain_note(
    workspace: &Workspace,
    path: &Path,
) -> Result<Option<(File, Vec<u8>)>, LegacyError> {
    let lexical = workspace.root().join(path);
    let Ok(resolved) = workspace.resolve_relative_path(path) else { return Ok(None) };
    if resolved != lexical {
        return Ok(None);
    }
    match fs::symlink_metadata(&lexical) {
        Ok(metadata) if metadata.is_file() && metadata.len() <= MAX_LEGACY_NOTE_BYTES => {}
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let mut file = File::open(lexical)?;
    let mut contents = Vec::new();
    (&mut file).take(MAX_LEGACY_NOTE_BYTES + 1).read_to_end(&mut contents)?;
    Ok(((contents.len() as u64) <= MAX_LEGACY_NOTE_BYTES).then_some((file, contents)))
}

fn digest(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}
