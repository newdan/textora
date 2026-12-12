use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use notora_core::{Catalog, Workspace};
use notora_sync::conflict::{ConflictSide, ConflictVersion, MergeDraft};
use notora_sync::engine::ConflictRemoteState;
use notora_sync::store::{Source, Store};

use super::{ConflictDocumentKind, ConflictReview, ConflictReviewState};

pub(crate) use notora_sync::conflict::conflict_image_resource_directory as image_resource_directory;

const MAX_DRAFT_BYTES: u64 = 32 * 1024 * 1024;

type Failure = Box<dyn std::error::Error>;

pub(super) struct ConflictEditor<'a> {
    pub workspace: &'a Workspace,
    pub store: &'a Store,
    pub source: &'a Source,
}

impl ConflictEditor<'_> {
    pub fn review(&self, object_id: &str) -> Result<Option<ConflictReview>, Failure> {
        let history = self.store.conflict_history(self.source, object_id)?;
        let current = self.store.conflict_snapshot(self.source, object_id)?;
        let active = current.is_some();
        let snapshot = match current {
            Some(snapshot) => snapshot,
            None => {
                let Some(latest) = history.first() else { return Ok(None) };
                self.store.conflict_snapshot_at(self.source, latest)?.ok_or("找不到历史冲突快照")?
            }
        };
        let local_resolution_block =
            if active && snapshot.remote_state == ConflictRemoteState::Active {
                let catalog =
                    Catalog::open(&self.workspace.metadata_directory().join("catalog.sqlite3"))?;
                snapshot.local_resolution_block(&catalog)?
            } else {
                None
            };
        let path = self.store.conflict_draft_path(self.source, &snapshot)?;
        let latest = snapshot.version;
        let draft = self.store.merge_draft(self.source, &latest)?;
        Ok(Some(ConflictReview {
            title: snapshot.remote.title.unwrap_or_else(|| "未命名笔记".to_owned()),
            history,
            state: if active {
                ConflictReviewState::Current(snapshot.remote_state)
            } else {
                ConflictReviewState::Historical(snapshot.remote_state)
            },
            local_title: snapshot
                .local
                .map(|local| local.title.unwrap_or_else(|| "本地快照".to_owned())),
            local_resolution_block,
            draft_revision: draft.map(|draft| draft.revision),
            working_file: path.is_file().then_some(path),
            latest,
        }))
    }

    pub fn open(
        &self,
        version: &ConflictVersion,
        document: ConflictDocumentKind,
    ) -> Result<PathBuf, Failure> {
        let side = match document {
            ConflictDocumentKind::Local => ConflictSide::Local,
            ConflictDocumentKind::Remote => ConflictSide::Remote,
            ConflictDocumentKind::Draft => return self.open_draft(version),
        };
        Ok(self.store.materialize_conflict_document(self.source, version, side)?)
    }

    fn open_draft(&self, version: &ConflictVersion) -> Result<PathBuf, Failure> {
        let snapshot =
            self.store.conflict_snapshot_at(self.source, version)?.ok_or("该冲突快照已不可用")?;
        let path = self.store.prepare_conflict_draft(self.source, &snapshot)?;
        let prior = self.store.merge_draft(self.source, version)?;
        let contents = prior
            .as_ref()
            .map(|draft| draft.markdown.as_str())
            .or_else(|| snapshot.local.as_ref().map(|local| local.markdown.as_str()))
            .unwrap_or(&snapshot.remote.markdown);
        Ok(materialize_draft(&path, contents)?)
    }

    pub fn save(
        &self,
        version: &ConflictVersion,
        expected: Option<uuid::Uuid>,
    ) -> Result<MergeDraft, Failure> {
        let snapshot =
            self.store.conflict_snapshot_at(self.source, version)?.ok_or("该冲突快照已不可用")?;
        let path = self.store.conflict_draft_path(self.source, &snapshot)?;
        let mut contents = String::new();
        File::open(path)?.take(MAX_DRAFT_BYTES + 1).read_to_string(&mut contents)?;
        if contents.len() as u64 > MAX_DRAFT_BYTES {
            return Err("合并稿超过同步正文的大小上限".into());
        }
        Ok(self.store.save_merge_draft(self.source, version, expected, &contents)?)
    }
}

fn materialize_draft(path: &Path, contents: &str) -> io::Result<PathBuf> {
    if check_regular_or_absent(path)? {
        return Ok(path.to_owned());
    }
    let parent = path.parent().ok_or_else(|| io::Error::other("缺少合并稿目录"))?;
    let mut pending = tempfile::NamedTempFile::new_in(parent)?;
    pending.write_all(contents.as_bytes())?;
    pending.as_file().sync_all()?;
    match pending.persist_noclobber(path) {
        Ok(_) => Ok(path.to_owned()),
        Err(error)
            if error.error.kind() == io::ErrorKind::AlreadyExists
                && check_regular_or_absent(path)? =>
        {
            Ok(path.to_owned())
        }
        Err(error) => Err(error.error),
    }
}

fn check_regular_or_absent(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => Err(io::Error::other("冲突文件必须是普通文件")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reopening_merge_draft_preserves_edits_on_disk() {
        let directory = tempfile::tempdir().expect("冲突测试目录可用");
        let path = directory.path().join("合并稿.md");
        let local = "从本地版本开始\n\n![原图](../素材/一%20张图.png)";
        assert_eq!(materialize_draft(&path, local).expect("可创建合并稿"), path);
        assert_eq!(fs::read_to_string(&path).expect("按原样保存相对链接"), local);
        let edited = format!("{local}\n\n已人工合并");
        fs::write(&path, &edited).expect("可写入合并内容");
        assert_eq!(materialize_draft(&path, "重新打开时的基线").expect("可重开合并稿"), path);
        assert_eq!(fs::read_to_string(path).expect("可读取用户修改和相对链接"), edited);
    }
}
