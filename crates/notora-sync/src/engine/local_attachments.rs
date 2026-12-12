//! Stable observations and immutable snapshots of the local files bound to a note's attachments.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use notora_core::{
    MarkdownPathReference, Workspace, WorkspaceDescriptor, extract_markdown_path_references,
};

use crate::store::{self, Store, valid_digest};
use crate::writeback_review::{SkipReason, files};

use super::{AttachmentGuard, LocalAttachmentAlias, LocalAttachmentSnapshot, Resource};

#[derive(Debug)]
pub(super) struct LocalAttachmentObservations {
    pub guards: Vec<AttachmentGuard>,
    pub has_changes: bool,
    workspace: WorkspaceDescriptor,
    note_path: PathBuf,
    markdown_digest: String,
    confirmed: BTreeMap<PathBuf, String>,
}

impl LocalAttachmentObservations {
    pub(super) fn matches_snapshot(&self, snapshot: Option<&LocalAttachmentSnapshot>) -> bool {
        let mut effective = self.guards.iter().filter_map(|guard| {
            self.effective_digest(guard).map(|digest| (guard.relative_path.as_path(), digest))
        });
        let Some(snapshot) = snapshot else { return effective.next().is_none() };
        if self.note_path != snapshot.note_path {
            return false;
        }
        let mut captured: BTreeMap<_, _> = snapshot
            .resources
            .iter()
            .map(|resource| (resource.relative_path.as_path(), resource.digest.as_str()))
            .collect();
        captured.len() == snapshot.resources.len()
            && effective.all(|(path, digest)| captured.remove(path) == Some(digest))
            && captured.is_empty()
    }

    fn effective_digest<'a>(&'a self, guard: &'a AttachmentGuard) -> Option<&'a str> {
        guard
            .digest
            .as_deref()
            .or_else(|| self.confirmed.get(&guard.relative_path).map(String::as_str))
    }
}

pub(super) fn observe<'a>(
    workspace: &Workspace,
    note_path: &Path,
    markdown_digest: &str,
    aliases: impl IntoIterator<Item = &'a LocalAttachmentAlias>,
    include_new: bool,
) -> io::Result<LocalAttachmentObservations> {
    let markdown = verified_markdown(workspace, note_path, markdown_digest)?;
    let references = extract_markdown_path_references(note_path, &markdown);
    let confirmed = referenced_aliases(note_path, &references, aliases)?;
    let mut guards = Vec::with_capacity(confirmed.len());
    let mut has_changes = false;
    for (relative_path, confirmed_digest) in &confirmed {
        let digest = current_attachment_digest(workspace, relative_path).map_err(read_error)?;
        // An absent original still refers to the bytes confirmed for that alias.
        has_changes |= digest.as_ref().is_some_and(|current| current != confirmed_digest);
        guards.push(AttachmentGuard { relative_path: relative_path.clone(), digest });
    }
    if include_new {
        guards.extend(observe_new_attachments(workspace, note_path, &references, &confirmed)?);
    }
    if !guards.is_empty() {
        verified_markdown(workspace, note_path, markdown_digest)?;
    }
    Ok(LocalAttachmentObservations {
        guards,
        has_changes,
        workspace: workspace.descriptor(),
        note_path: note_path.to_owned(),
        markdown_digest: markdown_digest.into(),
        confirmed,
    })
}

fn observe_new_attachments(
    workspace: &Workspace,
    note_path: &Path,
    references: &[MarkdownPathReference],
    confirmed: &BTreeMap<PathBuf, String>,
) -> io::Result<Vec<AttachmentGuard>> {
    let paths: BTreeSet<_> = references
        .iter()
        .filter_map(|reference| {
            let path = &reference.target_relative_path;
            (!confirmed.contains_key(path)
                && !files::is_note_link(path, reference.kind)
                && files::allowed_attachment_path(Path::new(""), note_path, path))
            .then_some(path)
        })
        .collect();
    let mut observed = Vec::with_capacity(paths.len());
    for path in paths {
        match current_attachment_digest(workspace, path) {
            Ok(digest) => observed.push(AttachmentGuard { relative_path: path.clone(), digest }),
            Err(SkipReason::UnsafePath | SkipReason::Encrypted) => continue,
            Err(reason) => return Err(read_error(reason)),
        }
    }
    Ok(observed)
}

pub(super) fn capture(
    store: &Store,
    observations: &LocalAttachmentObservations,
) -> Result<LocalAttachmentSnapshot, store::Error> {
    let workspace = store.workspace();
    if workspace.descriptor() != observations.workspace {
        return Err(store::Error::ForeignStore);
    }
    verified_markdown(workspace, &observations.note_path, &observations.markdown_digest)?;
    let resources = observations
        .guards
        .iter()
        .filter(|guard| observations.effective_digest(guard).is_some())
        .map(|guard| capture_resource(store, observations, guard))
        .collect::<Result<Vec<_>, _>>()?;
    if !verify(workspace, &observations.guards)? {
        return Err(stale_snapshot().into());
    }
    verified_markdown(workspace, &observations.note_path, &observations.markdown_digest)?;
    Ok(LocalAttachmentSnapshot { note_path: observations.note_path.clone(), resources })
}

pub(super) fn verify(workspace: &Workspace, guards: &[AttachmentGuard]) -> io::Result<bool> {
    for guard in guards {
        validate_attachment_path(&guard.relative_path)?;
        if guard.digest.as_deref().is_some_and(|digest| !valid_digest(digest)) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "本地附件摘要无效"));
        }
        match current_attachment_digest(workspace, &guard.relative_path) {
            Ok(current) if current == guard.digest => {}
            Ok(_) | Err(SkipReason::UnsafePath | SkipReason::LocalTransition) => return Ok(false),
            Err(reason) => return Err(read_error(reason)),
        }
    }
    Ok(true)
}

pub(super) fn capture_present_guards(
    workspace: &Workspace,
    guards: &[AttachmentGuard],
) -> io::Result<Option<Vec<AttachmentGuard>>> {
    let mut observed = Vec::with_capacity(guards.len());
    for guard in guards {
        let relative_path = &guard.relative_path;
        validate_attachment_path(relative_path)?;
        let digest = match current_attachment_digest(workspace, relative_path) {
            Ok(Some(digest)) => digest,
            Ok(None)
            | Err(SkipReason::UnsafePath | SkipReason::LocalTransition | SkipReason::Encrypted) => {
                return Ok(None);
            }
            Err(reason) => return Err(read_error(reason)),
        };
        observed
            .push(AttachmentGuard { relative_path: relative_path.clone(), digest: Some(digest) });
    }
    Ok(Some(observed))
}

fn referenced_aliases<'a>(
    note_path: &Path,
    references: &[MarkdownPathReference],
    aliases: impl IntoIterator<Item = &'a LocalAttachmentAlias>,
) -> io::Result<BTreeMap<PathBuf, String>> {
    let referenced: HashSet<_> =
        references.iter().map(|reference| reference.target_relative_path.as_path()).collect();
    let mut confirmed = BTreeMap::new();
    for alias in aliases.into_iter().filter(|alias| referenced.contains(alias.local_path.as_path()))
    {
        validate_attachment_path(&alias.local_path)?;
        if alias.local_path == note_path || !valid_digest(&alias.digest) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "已确认的附件关联无效"));
        }
        if confirmed
            .insert(alias.local_path.clone(), alias.digest.clone())
            .is_some_and(|prior| prior != alias.digest)
        {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "同一路径关联到不同的附件版本"));
        }
    }
    Ok(confirmed)
}

fn current_attachment_digest(
    workspace: &Workspace,
    path: &Path,
) -> Result<Option<String>, SkipReason> {
    match files::capture_attachment(workspace, path, &mut io::sink()) {
        Ok((digest, _)) => Ok(Some(digest)),
        Err(SkipReason::MissingFile) => Ok(None),
        Err(reason) => Err(reason),
    }
}

fn capture_resource(
    store: &Store,
    observations: &LocalAttachmentObservations,
    guard: &AttachmentGuard,
) -> Result<Resource, store::Error> {
    let relative = &guard.relative_path;
    validate_attachment_path(relative)?;
    let name = relative
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "本地附件缺少文件名"))?;
    let expected = observations.effective_digest(guard).ok_or(store::Error::InvalidObject)?;
    let size = match &guard.digest {
        Some(_) => store_attachment(store, relative, expected)?,
        None => confirmed_object_size(store, expected)?,
    };
    Ok(Resource {
        name: name.into(),
        relative_path: relative.clone(),
        digest: expected.into(),
        size,
    })
}

fn store_attachment(store: &Store, relative: &Path, expected: &str) -> Result<u64, store::Error> {
    let mut pending = store.stage_object()?;
    let (digest, size) = files::capture_attachment(store.workspace(), relative, &mut pending)
        .map_err(|reason| match reason {
            SkipReason::MissingFile | SkipReason::UnsafePath | SkipReason::LocalTransition => {
                stale_snapshot()
            }
            _ => read_error(reason),
        })?;
    if digest != expected {
        return Err(stale_snapshot().into());
    }
    let (stored_digest, stored_size) = store.commit_object(pending)?;
    if stored_digest != digest || stored_size != size {
        return Err(store::Error::InvalidObject);
    }
    Ok(size)
}

fn confirmed_object_size(store: &Store, digest: &str) -> Result<u64, store::Error> {
    #[derive(Default)]
    struct ByteCount(u64);

    impl Write for ByteCount {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 += bytes.len() as u64;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut count = ByteCount::default();
    store.copy_object(digest, &mut count)?;
    Ok(count.0)
}

pub(super) fn verified_markdown(
    workspace: &Workspace,
    relative: &Path,
    expected: &str,
) -> io::Result<String> {
    let markdown = files::read_markdown(workspace, relative).map_err(read_error)?;
    if digest(markdown.as_bytes()) != expected {
        return Err(stale_snapshot());
    }
    Ok(markdown)
}

fn validate_attachment_path(relative: &Path) -> io::Result<()> {
    // The mapping was checked when the attachment alias was confirmed. Check the workspace
    // boundary and reserved directories again before using that alias as a path.
    let root = Path::new("");
    if !files::allowed_attachment_path(root, root, relative) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "本地附件路径不在工作区资源范围内",
        ));
    }
    Ok(())
}

fn read_error(reason: SkipReason) -> io::Error {
    let kind = match reason {
        SkipReason::MissingFile => io::ErrorKind::NotFound,
        SkipReason::UnsafePath => io::ErrorKind::InvalidInput,
        SkipReason::LocalTransition => io::ErrorKind::Interrupted,
        SkipReason::UnreadableFile => io::ErrorKind::Other,
        _ => io::ErrorKind::InvalidData,
    };
    io::Error::new(kind, reason)
}

fn stale_snapshot() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "本地正文或附件在核对期间发生变化")
}

fn digest(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::*;

    const NOTE_PATH: &str = "会议/正文.md";
    const ATTACHMENT_PATH: &str = "会议/原 图.png";
    const MARKDOWN: &str = "![截图](./原%20图.png) 与 [下载](<原 图.png>)\n";
    const ORIGINAL: &[u8] = b"old!";
    const EDITED: &[u8] = b"new!";

    struct Fixture {
        _directory: tempfile::TempDir,
        workspace: Workspace,
        store: Store,
        aliases: Vec<LocalAttachmentAlias>,
    }

    impl Fixture {
        fn new() -> Self {
            let directory = tempfile::tempdir().expect("创建测试工作区");
            let workspace = Workspace::open_or_initialize(directory.path()).expect("初始化工作区");
            let store = Store::open(&workspace).expect("打开对象库");
            let original = store.put_object(ORIGINAL).expect("保存确认过的附件对象");
            fs::create_dir_all(workspace.root().join("会议")).expect("创建笔记目录");
            fs::write(workspace.root().join(NOTE_PATH), MARKDOWN).expect("保存笔记");
            fs::write(workspace.root().join(ATTACHMENT_PATH), ORIGINAL).expect("保存原件");
            let aliases = vec![LocalAttachmentAlias {
                local_path: PathBuf::from(ATTACHMENT_PATH),
                digest: original,
                remote_reference: "image-ref".into(),
                remote_file_id: "file-id".into(),
            }];
            Self { _directory: directory, workspace, store, aliases }
        }

        fn observe(&self, markdown: &str) -> io::Result<LocalAttachmentObservations> {
            observe(
                &self.workspace,
                Path::new(NOTE_PATH),
                &digest(markdown.as_bytes()),
                &self.aliases,
                false,
            )
        }
    }

    #[test]
    fn equal_length_replacement_is_staged_once_and_compares_to_the_captured_snapshot() {
        let fixture = Fixture::new();
        let unchanged = fixture.observe(MARKDOWN).expect("观察确认过的附件");
        assert!(!unchanged.has_changes);
        assert!(verify(&fixture.workspace, &unchanged.guards).expect("原件尚未变化"));
        fs::write(fixture.workspace.root().join(ATTACHMENT_PATH), EDITED).expect("模拟同长度替换");
        assert!(!verify(&fixture.workspace, &unchanged.guards).expect("识别同长度内容变化"));

        let modified = fixture.observe(MARKDOWN).expect("观察已修改的附件");
        assert!(modified.has_changes);
        assert_eq!(modified.guards.len(), 1, "多个写法应对应同一个工作区文件");
        let snapshot = capture(&fixture.store, &modified).expect("保存变更附件快照");
        assert_eq!(snapshot.note_path, Path::new(NOTE_PATH));
        let [resource] = snapshot.resources.as_slice() else {
            panic!("只保存一份附件对象")
        };
        assert_eq!(resource.relative_path, Path::new(ATTACHMENT_PATH));
        assert_eq!(resource.digest, digest(EDITED));
        assert_eq!(resource.size, EDITED.len() as u64);
        assert_eq!(fixture.store.object(&resource.digest).expect("读取不可变内容"), EDITED);
        assert!(modified.matches_snapshot(Some(&snapshot)));
        assert!(!unchanged.matches_snapshot(Some(&snapshot)));
    }

    #[test]
    fn confirmed_missing_file_reuses_its_verified_object() {
        let fixture = Fixture::new();
        fs::remove_file(fixture.workspace.root().join(ATTACHMENT_PATH)).expect("移除原文件");
        let observation = fixture.observe(MARKDOWN).expect("确认原文件确实缺失");
        assert!(!observation.has_changes);
        assert_eq!(observation.guards[0].digest, None);
        assert!(verify(&fixture.workspace, &observation.guards).expect("原路径仍然缺失"));

        let snapshot = capture(&fixture.store, &observation).expect("使用此前的已确认对象");
        let [asset] = snapshot.resources.as_slice() else { panic!("保留已引用的原附件") };
        assert_eq!(asset.digest, digest(ORIGINAL));
        assert_eq!(asset.size, ORIGINAL.len() as u64);
        assert!(observation.matches_snapshot(Some(&snapshot)));
        fs::write(fixture.workspace.root().join(ATTACHMENT_PATH), ORIGINAL)
            .expect("恢复同字节文件");
        assert!(!verify(&fixture.workspace, &observation.guards).expect("缺失也需要保持稳定"));
    }

    #[test]
    fn ignores_unreferenced_aliases_without_reading_them() {
        let mut fixture = Fixture::new();
        fixture.aliases[0].local_path = ".notora/不可读取.png".into();
        let observation = fixture.observe(MARKDOWN).expect("只扫描仍出现的已确认引用");
        assert!(observation.guards.is_empty());
        assert!(!observation.has_changes);
        assert!(observation.matches_snapshot(None));
    }

    #[test]
    fn body_or_attachment_written_after_observation_aborts_the_capture() {
        let fixture = Fixture::new();
        let observation = fixture.observe(MARKDOWN).expect("记录确认前的快照");
        fs::write(fixture.workspace.root().join(ATTACHMENT_PATH), EDITED).expect("观察后替换附件");
        assert!(
            matches!(capture(&fixture.store, &observation), Err(store::Error::Io(error)) if error.kind() == io::ErrorKind::Interrupted)
        );

        let newer = fixture.observe(MARKDOWN).expect("新一轮观察");
        fs::write(fixture.workspace.root().join(NOTE_PATH), "正文已改变\n")
            .expect("观察后修改正文");
        assert!(
            matches!(capture(&fixture.store, &newer), Err(store::Error::Io(error)) if error.kind() == io::ErrorKind::Interrupted)
        );
        assert_eq!(
            fixture.observe(MARKDOWN).expect_err("拒绝过期正文").kind(),
            io::ErrorKind::Interrupted
        );
    }

    #[cfg(unix)]
    #[test]
    fn never_confuses_a_dangling_symlink_with_a_missing_plain_file() {
        let fixture = Fixture::new();
        let original = fixture.observe(MARKDOWN).expect("记录确认前的普通文件");
        let local_path = fixture.workspace.root().join(ATTACHMENT_PATH);
        fs::remove_file(&local_path).expect("移除原文件");
        std::os::unix::fs::symlink(fixture.workspace.root().join("missing.png"), &local_path)
            .expect("模拟失效的符号链接");

        assert_eq!(
            fixture.observe(MARKDOWN).expect_err("拒绝符号链接").kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(!verify(&fixture.workspace, &original.guards).expect("已观察文件不再有效"));
    }

    #[test]
    fn snapshots_only_safe_new_attachments_and_detects_a_file_that_appears_later() {
        let fixture = Fixture::new();
        let workspace = &fixture.workspace;
        let markdown = "![新图](新图.png) ![同一原件](./新图.png)\n\
            [附录](附录.pdf) [其他笔记](其他.md) ![缺失](缺失.png)\n\
            ![内部](../.notora/内部.png) ![站外](https://example.invalid/外部.png)";
        fs::write(workspace.root().join(NOTE_PATH), markdown).expect("保存带新文件的正文");
        for (path, bytes) in [
            ("会议/新图.png", EDITED),
            ("会议/附录.pdf", ORIGINAL),
            ("会议/其他.md", ORIGINAL),
            (".notora/内部.png", ORIGINAL),
        ] {
            fs::write(workspace.root().join(path), bytes).expect("保存测试原件");
        }
        let observed =
            observe(workspace, Path::new(NOTE_PATH), &digest(markdown.as_bytes()), &[], true)
                .expect("观察本机引用");
        let snapshot = capture(&fixture.store, &observed).expect("归档安全路径下存在的原件");
        let paths: Vec<_> =
            snapshot.resources.iter().map(|asset| asset.relative_path.as_path()).collect();
        assert_eq!(paths, [Path::new("会议/新图.png"), Path::new("会议/附录.pdf")]);
        assert!(observed.matches_snapshot(Some(&snapshot)));

        fs::write(workspace.root().join("会议/缺失.png"), EDITED).expect("补回原先缺失的文件");
        assert!(!verify(workspace, &observed.guards).expect("受到保护的缺失状态已变"));
        assert!(
            matches!(capture(&fixture.store, &observed), Err(store::Error::Io(error)) if error.kind() == io::ErrorKind::Interrupted)
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_new_link_to_an_external_file_is_never_copied_into_the_snapshot() {
        let fixture = Fixture::new();
        let outside = tempfile::NamedTempFile::new().expect("创建工作区外的合成原件");
        fs::write(outside.path(), ORIGINAL).expect("写入工作区外原件");
        let workspace = &fixture.workspace;
        std::os::unix::fs::symlink(outside.path(), workspace.root().join("会议/跨界.png"))
            .expect("测试引用经过符号链接");
        let markdown = "![跨界符号链接](跨界.png)";
        fs::write(workspace.root().join(NOTE_PATH), markdown).expect("保存含符号链接的正文");
        let observed =
            observe(workspace, Path::new(NOTE_PATH), &digest(markdown.as_bytes()), &[], true)
                .expect("忽略不适合归档的引用");
        assert!(observed.guards.is_empty());
        assert!(capture(&fixture.store, &observed).expect("不读取链接目标").resources.is_empty());
    }

    #[test]
    fn guard_rejects_reserved_and_out_of_workspace_paths() {
        let fixture = Fixture::new();
        for path in
            ["../外部.png", "/tmp/外部.png", ".notora/同步.png", "Note Station 资源/归档.png"]
        {
            let provided = AttachmentGuard { relative_path: path.into(), digest: None };
            assert_eq!(
                verify(&fixture.workspace, &[provided]).expect_err("拒绝无效路径").kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }
}
