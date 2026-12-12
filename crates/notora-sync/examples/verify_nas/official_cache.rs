use std::fs::{self, File};
use std::io;
use std::path::{Component, Path, PathBuf};

use rusqlite::{Connection, OpenFlags};
use sha2::{Digest, Sha256};

use super::Failure;

pub(super) struct OfficialCache {
    index: Connection,
    attachments: PathBuf,
}

impl OfficialCache {
    pub(super) fn open(profile: &Path) -> Result<Self, Failure> {
        let unavailable = || "无法读取官方 Note Station 客户端本地缓存";
        let profile = profile.canonicalize().map_err(|_| unavailable())?;
        let attachments = profile.join("attachment").canonicalize().map_err(|_| unavailable())?;
        if attachments.parent() != Some(profile.as_path()) || !attachments.is_dir() {
            return Err(unavailable().into());
        }
        let indexes = fs::read_dir(&profile)
            .and_then(|entries| entries.collect::<Result<Vec<_>, _>>())
            .map_err(|_| unavailable())?;
        let mut indexes = indexes.iter().filter(|entry| {
            entry.path().extension().is_some_and(|extension| extension == "sqlite3")
                && entry.file_type().is_ok_and(|kind| kind.is_file())
        });
        let index = indexes.next().ok_or_else(unavailable)?;
        if indexes.next().is_some() {
            return Err("官方客户端缓存目录中有多个 SQLite 索引".into());
        }
        let index = Connection::open_with_flags(index.path(), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|_| unavailable())?;
        Ok(Self { index, attachments })
    }

    pub(super) fn digest(&self, note: &str, version: &str, file: &str) -> Result<String, Failure> {
        let local_id = self.file_id(note, version, file)?;
        let unavailable = || "官方客户端缓存中缺少有效的附件原件";
        let mut components = Path::new(&local_id).components();
        if !matches!((components.next(), components.next()), (Some(Component::Normal(_)), None)) {
            return Err(unavailable().into());
        }
        let path = self.attachments.join(local_id).canonicalize().map_err(|_| unavailable())?;
        if path.parent() != Some(self.attachments.as_path()) || !path.is_file() {
            return Err(unavailable().into());
        }
        let mut file = File::open(path).map_err(|_| unavailable())?;
        let mut digest = Sha256::new();
        io::copy(&mut file, &mut digest).map_err(|_| unavailable())?;
        Ok(format!("{:x}", digest.finalize()))
    }

    fn file_id(&self, note: &str, version: &str, file: &str) -> Result<String, Failure> {
        let unreadable = || "无法查询官方客户端缓存索引";
        let mut lookup = self
            .index
            .prepare(
                "SELECT file.file_id FROM file JOIN note ON file.parent_id = note.object_id
             WHERE note.remote_object_id = ?1 AND note.ver = ?2 AND file.remote_file_id = ?3",
            )
            .map_err(|_| unreadable())?;
        let mut results = lookup.query([note, version, file]).map_err(|_| unreadable())?;
        let matched = results
            .next()
            .map_err(|_| unreadable())?
            .ok_or("官方客户端缓存缺少此笔记版本对应的附件，请先在官方客户端同步")?
            .get(0)
            .map_err(|_| unreadable())?;
        if results.next().map_err(|_| unreadable())?.is_some() {
            return Err("官方客户端缓存索引返回多个匹配附件".into());
        }
        Ok(matched)
    }
}
