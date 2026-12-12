use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};

use notora_core::scan::NOTE_STATION_RESOURCES_DIRECTORY;
use notora_core::{DocumentKind, WORKSPACE_METADATA_DIRECTORY_NAME};
use uuid::Uuid;

use super::{ConflictDocument, ConflictError, ConflictSnapshot, ConflictVersion, conflict_version};
use crate::engine::{Conflict, Resource};
use crate::store::{
    Error as StoreError, Source, Store, digest_reader, ensure_directory, sync_directory,
    valid_digest,
};

pub const CONFLICT_DIRECTORY: &str = "同步冲突";
const MIRROR_PREFIX: &str = "快照-";
const MIRROR_SUFFIX_LENGTH: usize = 12;
const DRAFT_DIRECTORY: &str = "合并稿";
const DRAFT_FILE: &str = "合并稿.md";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConflictSide {
    Base,
    Local,
    Remote,
}

impl ConflictSide {
    fn document(self, snapshot: &ConflictSnapshot) -> Option<&ConflictDocument> {
        match self {
            Self::Base => snapshot.base.as_ref(),
            Self::Local => snapshot.local.as_ref(),
            Self::Remote => Some(&snapshot.remote),
        }
    }

    fn directory(self) -> &'static str {
        match self {
            Self::Base => "共同基线",
            Self::Local => "本地",
            Self::Remote => "远端",
        }
    }

    fn legacy_file_name(self) -> &'static str {
        match self {
            Self::Base => "共同基线.md",
            Self::Local => "本地.md",
            Self::Remote => "远端.md",
        }
    }
}

impl Store {
    /// Open a version in a private, single-side mirror of the captured workspace paths.
    pub fn materialize_conflict_document(
        &self,
        source: &Source,
        version: &ConflictVersion,
        side: ConflictSide,
    ) -> Result<PathBuf, ConflictError> {
        let snapshot =
            self.conflict_snapshot_at(source, version)?.ok_or(ConflictError::MissingDocument)?;
        let document = side.document(&snapshot).ok_or(ConflictError::MissingDocument)?;
        let directory = conflict_version_directory(source, version)?;
        let parent = create_directories(self.workspace().root(), &directory)?;
        let bundle = tempfile::Builder::new()
            .prefix(MIRROR_PREFIX)
            .rand_bytes(MIRROR_SUFFIX_LENGTH)
            .tempdir_in(&parent)
            .map_err(StoreError::from)?;
        let mirror = create_directories(bundle.path(), Path::new(side.directory()))?;
        let path = write_document(self, &mirror, document, side)?;
        sync_directory(bundle.path()).map_err(StoreError::from)?;
        sync_directory(&parent).map_err(StoreError::from)?;
        let _ = bundle.keep();
        Ok(path)
    }

    pub fn conflict_draft_path(
        &self,
        source: &Source,
        snapshot: &ConflictSnapshot,
    ) -> Result<PathBuf, StoreError> {
        self.conflict_draft_location(source, snapshot).map(|(path, _)| path)
    }

    pub fn prepare_conflict_draft(
        &self,
        source: &Source,
        snapshot: &ConflictSnapshot,
    ) -> Result<PathBuf, StoreError> {
        let (path, mirror) = self.conflict_draft_location(source, snapshot)?;
        let Some(mirror) = mirror else { return Ok(path) };
        let mirror = create_directories(self.workspace().root(), &mirror)?;
        let relative = path.strip_prefix(&mirror).map_err(|_| StoreError::InvalidDirectory)?;
        let mut resources = BTreeMap::new();
        // Links in the initial draft prefer the local snapshot if both sides used the same path.
        for document in [snapshot.base.as_ref(), Some(&snapshot.remote), snapshot.local.as_ref()]
            .into_iter()
            .flatten()
        {
            resources.extend(unique_resources(relative, &document.resources)?);
        }
        for (relative_path, resource) in resources {
            publish_draft_resource(self, &mirror, relative_path, resource)?;
        }
        create_directories(&mirror, relative.parent().ok_or(StoreError::InvalidDirectory)?)?;
        Ok(path)
    }

    fn conflict_draft_location(
        &self,
        source: &Source,
        snapshot: &ConflictSnapshot,
    ) -> Result<(PathBuf, Option<PathBuf>), StoreError> {
        self.require_active(source)?;
        let directory = conflict_version_directory(source, &snapshot.version)?;
        let legacy = checked_draft_path(self, &directory.join(DRAFT_FILE))?;
        if legacy.is_file() {
            return Ok((legacy, None));
        }
        let original = snapshot
            .remote
            .relative_path
            .as_deref()
            .filter(|path| valid_relative_path(path))
            .ok_or(StoreError::InvalidDirectory)?;
        let parent = original.parent().ok_or(StoreError::InvalidDirectory)?;
        let mirror = directory.join(DRAFT_DIRECTORY);
        let path = checked_draft_path(self, &mirror.join(parent).join(DRAFT_FILE))?;
        Ok((path, Some(mirror)))
    }

    pub(crate) fn write_conflict_markdown_export(
        &self,
        destination: &Path,
        conflict: Conflict,
    ) -> Result<(), StoreError> {
        let snapshot = self
            .read_conflict_documents(conflict_version(&conflict)?, conflict)
            .map_err(|error| match error {
                ConflictError::Store(error) => error,
                other => io::Error::other(other).into(),
            })?;
        for side in [ConflictSide::Base, ConflictSide::Local, ConflictSide::Remote] {
            let Some(document) = side.document(&snapshot) else { continue };
            let mirror = if document.resources.is_empty() {
                destination.to_owned()
            } else {
                create_directories(destination, Path::new(side.directory()))?
            };
            write_document(self, &mirror, document, side)?;
        }
        Ok(())
    }
}

fn conflict_version_directory(
    source: &Source,
    version: &ConflictVersion,
) -> Result<PathBuf, StoreError> {
    if !valid_digest(&version.snapshot_digest) {
        return Err(StoreError::InvalidObject);
    }
    Ok(Path::new(NOTE_STATION_RESOURCES_DIRECTORY)
        .join(CONFLICT_DIRECTORY)
        .join(source.id.to_string())
        .join(&version.snapshot_digest))
}

fn checked_draft_path(store: &Store, relative: &Path) -> Result<PathBuf, StoreError> {
    let path = store.workspace().resolve_relative_path(relative)?;
    if path != store.workspace().root().join(relative) {
        return Err(StoreError::InvalidDirectory);
    }
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_file() => Ok(path),
        Ok(_) => Err(StoreError::InvalidDirectory),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(path),
        Err(error) => Err(error.into()),
    }
}

fn publish_draft_resource(
    store: &Store,
    mirror: &Path,
    relative: &Path,
    resource: &Resource,
) -> Result<(), StoreError> {
    let parent =
        create_directories(mirror, relative.parent().ok_or(StoreError::InvalidDirectory)?)?;
    let path = mirror.join(relative);
    if draft_resource_matches(&path, resource)? {
        return Ok(());
    }
    let mut pending = tempfile::NamedTempFile::new_in(&parent)?;
    copy_resource(store, resource, pending.as_file_mut())?;
    match pending.persist_noclobber(&path) {
        Ok(_) => Ok(sync_directory(&parent)?),
        Err(error)
            if error.error.kind() == io::ErrorKind::AlreadyExists
                && draft_resource_matches(&path, resource)? =>
        {
            Ok(())
        }
        Err(error) => Err(error.error.into()),
    }
}

fn draft_resource_matches(path: &Path, resource: &Resource) -> Result<bool, StoreError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && metadata.len() == resource.size => {
            let (digest, size) = digest_reader(&mut File::open(path)?, &mut io::sink())?;
            if digest == resource.digest && size == resource.size {
                return Ok(true);
            }
            Err(StoreError::InvalidObject)
        }
        Ok(_) => Err(StoreError::InvalidObject),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Return only the isolated resource root for an actual mirrored conflict document.
pub fn conflict_image_resource_directory(
    workspace_root: &Path,
    document_path: &Path,
) -> Option<PathBuf> {
    let prefix = Path::new(NOTE_STATION_RESOURCES_DIRECTORY).join(CONFLICT_DIRECTORY);
    let mirrored = document_path.strip_prefix(workspace_root).ok()?.strip_prefix(&prefix).ok()?;
    let mut components = mirrored.components();
    let source = components.next()?.as_os_str().to_str()?;
    let digest = components.next()?.as_os_str().to_str()?;
    let bundle = components.next()?.as_os_str().to_str()?;
    if !Uuid::parse_str(source).is_ok_and(|id| id.to_string() == source) || !valid_digest(digest) {
        return None;
    }
    let mirror = prefix.join(source).join(digest).join(bundle);
    if bundle == DRAFT_DIRECTORY {
        let document = components.as_path();
        return (valid_relative_path(document) && document.file_name()? == DRAFT_FILE)
            .then_some(mirror);
    }
    let suffix = bundle.strip_prefix(MIRROR_PREFIX)?;
    let side = components.next()?.as_os_str().to_str()?;
    let document = components.as_path();
    if suffix.len() != MIRROR_SUFFIX_LENGTH
        || !suffix.bytes().all(|character| character.is_ascii_alphanumeric())
        || ![ConflictSide::Base, ConflictSide::Local, ConflictSide::Remote]
            .iter()
            .any(|candidate| side == candidate.directory())
        || !valid_relative_path(document)
        || DocumentKind::from_path(document) != Some(DocumentKind::Markdown)
    {
        return None;
    }
    Some(mirror.join(side))
}

fn write_document(
    store: &Store,
    mirror: &Path,
    document: &ConflictDocument,
    side: ConflictSide,
) -> Result<PathBuf, StoreError> {
    let relative = if document.resources.is_empty() {
        Path::new(side.legacy_file_name())
    } else {
        document.relative_path.as_deref().ok_or(StoreError::InvalidDirectory)?
    };
    if !valid_relative_path(relative)
        || DocumentKind::from_path(relative) != Some(DocumentKind::Markdown)
    {
        return Err(StoreError::InvalidDirectory);
    }
    for (path, resource) in unique_resources(relative, &document.resources)? {
        let parent =
            create_directories(mirror, path.parent().ok_or(StoreError::InvalidDirectory)?)?;
        let destination = mirror.join(path);
        let mut file = File::create_new(&destination)?;
        copy_resource(store, resource, &mut file)?;
        sync_directory(&parent)?;
    }
    let parent =
        create_directories(mirror, relative.parent().ok_or(StoreError::InvalidDirectory)?)?;
    let path = mirror.join(relative);
    let mut file = File::create_new(&path)?;
    file.write_all(document.markdown.as_bytes())?;
    file.sync_all()?;
    sync_directory(&parent)?;
    Ok(path)
}

fn copy_resource(store: &Store, resource: &Resource, file: &mut File) -> Result<(), StoreError> {
    store.copy_object(&resource.digest, file)?;
    if file.metadata()?.len() != resource.size {
        return Err(StoreError::InvalidObject);
    }
    Ok(file.sync_all()?)
}

fn unique_resources<'a>(
    note_path: &Path,
    resources: &'a [Resource],
) -> Result<BTreeMap<&'a Path, &'a Resource>, StoreError> {
    let mut unique: BTreeMap<&Path, &Resource> = BTreeMap::new();
    for resource in resources {
        let path = resource.relative_path.as_path();
        if path == note_path || !valid_relative_path(path) {
            return Err(StoreError::InvalidDirectory);
        }
        if let Some(prior) = unique.insert(path, resource)
            && (prior.digest != resource.digest || prior.size != resource.size)
        {
            return Err(StoreError::InvalidObject);
        }
    }
    Ok(unique)
}

fn valid_relative_path(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path.components().all(|component| {
            matches!(component, Component::Normal(name) if name.to_str().is_some_and(|name| {
                name != WORKSPACE_METADATA_DIRECTORY_NAME
                    && !name.contains(['\\', ':'])
                    && !name.chars().any(char::is_control)
            }))
        })
}

fn create_directories(root: &Path, relative: &Path) -> Result<PathBuf, StoreError> {
    let mut directory = root.to_owned();
    for component in relative.components() {
        let Component::Normal(name) = component else { return Err(StoreError::InvalidDirectory) };
        directory.push(name);
        ensure_directory(&directory)?;
    }
    Ok(directory)
}
