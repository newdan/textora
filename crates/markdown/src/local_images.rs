use std::collections::VecDeque;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak, mpsc};

use ui::core::paint::RasterImage;

const MAX_DESTINATION_BYTES: usize = 4096;
const MAX_ENCODED_BYTES: u64 = 32 * 1024 * 1024;
const MAX_SOURCE_DIMENSION: u32 = 8192;
const MAX_SOURCE_PIXELS: u64 = 24_000_000;
const MAX_DECODER_BYTES: u64 = 192 * 1024 * 1024;
const MAX_PREVIEW_DIMENSION: u32 = 1600;
const MAX_CACHE_ENTRIES: usize = 64;
const MAX_CACHE_BYTES: usize = 64 * 1024 * 1024;
const MAX_PENDING_IMAGES: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LocalImageScope {
    document_directory: PathBuf,
    workspace_root: PathBuf,
    resource_directory: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ImageFailure {
    OutsideResourceDirectory,
    Missing,
    UnsupportedFormat,
    TooLarge,
    Unreadable,
    WorkerBusy,
}

impl ImageFailure {
    pub(crate) fn placeholder(self) -> &'static str {
        match self {
            Self::OutsideResourceDirectory => "[图片位于资源目录之外]",
            Self::Missing => "[图片文件缺失]",
            Self::UnsupportedFormat => "[无法预览此图片格式]",
            Self::TooLarge => "[图片超出预览大小]",
            Self::Unreadable => "[无法读取图片]",
            Self::WorkerBusy => "[图片加载繁忙]",
        }
    }
}

pub(crate) type WakeImageView = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone, Debug)]
pub(crate) enum ImageLoad {
    Pending,
    Ready(Arc<RasterImage>),
    Failed(ImageFailure),
}

#[derive(Clone)]
pub(crate) struct LocalImages(Arc<LocalImageCache>);

struct LocalImageCache {
    scope: LocalImageScope,
    wake: Option<WakeImageView>,
    revision: AtomicU64,
    entries: Mutex<VecDeque<(PathBuf, ImageLoad)>>,
}

struct ImageJob {
    cache: Weak<LocalImageCache>,
    relative_path: PathBuf,
}

static IMAGE_WORKER: OnceLock<Option<mpsc::SyncSender<ImageJob>>> = OnceLock::new();

impl std::fmt::Debug for LocalImages {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("LocalImages").field("revision", &self.revision()).finish()
    }
}

impl LocalImages {
    pub(crate) fn new(scope: LocalImageScope, wake: Option<WakeImageView>) -> Self {
        Self(Arc::new(LocalImageCache {
            scope,
            wake,
            revision: AtomicU64::new(0),
            entries: Mutex::default(),
        }))
    }

    pub(crate) fn scope(&self) -> &LocalImageScope {
        &self.0.scope
    }

    pub(crate) fn revision(&self) -> u64 {
        self.0.revision.load(Ordering::Acquire)
    }

    pub(crate) fn lookup(&self, destination: &str) -> ImageLoad {
        let relative_path = match self.0.scope.resolve(destination) {
            Ok(relative_path) => relative_path,
            Err(failure) => return ImageLoad::Failed(failure),
        };
        let mut entries = self.0.entries.lock().expect("local image cache cannot be poisoned");
        if let Some(index) = entries.iter().position(|(path, _)| path == &relative_path) {
            let entry = entries.remove(index).expect("matching image cache entry exists");
            let state = entry.1.clone();
            entries.push_back(entry);
            return state;
        }

        let job = ImageJob { cache: Arc::downgrade(&self.0), relative_path: relative_path.clone() };
        let state = if image_worker().is_some_and(|worker| worker.try_send(job).is_ok()) {
            ImageLoad::Pending
        } else {
            ImageLoad::Failed(ImageFailure::WorkerBusy)
        };
        entries.push_back((relative_path, state.clone()));
        trim_cache(&mut entries);
        state
    }
}

fn image_worker() -> Option<&'static mpsc::SyncSender<ImageJob>> {
    IMAGE_WORKER
        .get_or_init(|| {
            let (sender, receiver) = mpsc::sync_channel(MAX_PENDING_IMAGES);
            std::thread::Builder::new()
                .name("markdown-images".to_owned())
                .spawn(move || {
                    for job in receiver {
                        complete_image_job(job);
                    }
                })
                .ok()
                .map(|_| sender)
        })
        .as_ref()
}

fn complete_image_job(job: ImageJob) {
    let Some(cache) = job.cache.upgrade() else {
        return;
    };
    let result = read_resource(&cache.scope.workspace_root, &job.relative_path)
        .and_then(|encoded| decode_image(&encoded))
        .map_or_else(ImageLoad::Failed, ImageLoad::Ready);
    {
        let mut entries = cache.entries.lock().expect("local image cache cannot be poisoned");
        let Some(index) = entries.iter().position(|(path, _)| path == &job.relative_path) else {
            return;
        };
        entries.remove(index);
        entries.push_back((job.relative_path, result));
        trim_cache(&mut entries);
    }
    cache.revision.fetch_add(1, Ordering::Release);
    if let Some(wake) = &cache.wake {
        wake();
    }
}

fn trim_cache(entries: &mut VecDeque<(PathBuf, ImageLoad)>) {
    let mut cached_bytes =
        entries.iter().map(|(_, state)| cached_pixel_bytes(state)).sum::<usize>();
    while entries.len() > MAX_CACHE_ENTRIES || cached_bytes > MAX_CACHE_BYTES {
        let Some(index) =
            entries.iter().position(|(_, state)| !matches!(state, ImageLoad::Pending))
        else {
            break;
        };
        let (_, removed) = entries.remove(index).expect("evictable image cache entry exists");
        cached_bytes -= cached_pixel_bytes(&removed);
    }
}

fn cached_pixel_bytes(state: &ImageLoad) -> usize {
    match state {
        ImageLoad::Ready(image) => image.pixels().len(),
        ImageLoad::Pending | ImageLoad::Failed(_) => 0,
    }
}

impl LocalImageScope {
    pub(crate) fn new(
        document_path: PathBuf,
        workspace_root: PathBuf,
        resource_directory: PathBuf,
    ) -> Option<Self> {
        let document_directory = document_path.strip_prefix(&workspace_root).ok()?.parent()?;
        if !workspace_root.is_absolute()
            || resource_directory.as_os_str().is_empty()
            || !is_relative_normal_path(&resource_directory)
            || !is_relative_normal_path(document_directory)
        {
            return None;
        }
        Some(Self {
            document_directory: document_directory.to_path_buf(),
            workspace_root,
            resource_directory,
        })
    }

    fn resolve(&self, destination: &str) -> Result<PathBuf, ImageFailure> {
        let invalid = ImageFailure::OutsideResourceDirectory;
        if destination.is_empty()
            || destination.len() > MAX_DESTINATION_BYTES
            || destination.contains([':', '\\', '#', '?'])
        {
            return Err(invalid);
        }
        let mut relative_path = self.document_directory.clone();
        for segment in destination.split('/') {
            match segment {
                "." => continue,
                ".." if relative_path.pop() => continue,
                _ => {}
            }
            let filename =
                percent_encoding::percent_decode_str(segment).decode_utf8().map_err(|_| invalid)?;
            if filename.is_empty()
                || filename == "."
                || filename == ".."
                || filename.contains(['/', '\\', ':', '\0'])
                || filename.chars().any(char::is_control)
            {
                return Err(invalid);
            }
            relative_path.push(filename.as_ref());
        }
        if relative_path == self.resource_directory
            || !relative_path.starts_with(&self.resource_directory)
        {
            return Err(invalid);
        }
        Ok(relative_path)
    }
}

fn is_relative_normal_path(path: &Path) -> bool {
    path.components().all(|component| matches!(component, Component::Normal(_)))
}

fn read_resource(root: &Path, relative_path: &Path) -> Result<Vec<u8>, ImageFailure> {
    let file = open_resource(root, relative_path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            ImageFailure::Missing
        } else {
            ImageFailure::Unreadable
        }
    })?;
    let metadata = file.metadata().map_err(|_| ImageFailure::Unreadable)?;
    if !metadata.is_file() {
        return Err(ImageFailure::Unreadable);
    }
    if metadata.len() > MAX_ENCODED_BYTES {
        return Err(ImageFailure::TooLarge);
    }
    let mut encoded = Vec::new();
    file.take(MAX_ENCODED_BYTES + 1)
        .read_to_end(&mut encoded)
        .map_err(|_| ImageFailure::Unreadable)?;
    if encoded.len() as u64 > MAX_ENCODED_BYTES {
        return Err(ImageFailure::TooLarge);
    }
    Ok(encoded)
}

#[cfg(unix)]
fn open_resource(root: &Path, relative_path: &Path) -> std::io::Result<std::fs::File> {
    use rustix::fs::{Mode, OFlags, open, openat};

    // Keep every lookup relative to the already opened directory. Checking a
    // path before opening it would allow a concurrent symlink replacement.
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let mut directory = open(root, flags | OFlags::DIRECTORY, Mode::empty())?;
    let mut components = relative_path.components().peekable();
    while let Some(Component::Normal(component)) = components.next() {
        if components.peek().is_none() {
            return openat(directory, component, flags | OFlags::NONBLOCK, Mode::empty())
                .map(std::fs::File::from)
                .map_err(Into::into);
        }
        directory = openat(directory, component, flags | OFlags::DIRECTORY, Mode::empty())?;
    }
    Err(std::io::Error::from(std::io::ErrorKind::InvalidInput))
}

#[cfg(not(unix))]
fn open_resource(root: &Path, relative_path: &Path) -> std::io::Result<std::fs::File> {
    let mut path = root.canonicalize()?;
    let mut permitted = path.clone();
    for component in relative_path.components() {
        path.push(component.as_os_str());
        permitted.push(component.as_os_str());
        if path.canonicalize()? != permitted || path.symlink_metadata()?.file_type().is_symlink() {
            return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        }
    }
    std::fs::File::open(path)
}

fn decode_image(encoded: &[u8]) -> Result<Arc<RasterImage>, ImageFailure> {
    use image::{ImageFormat, ImageReader, imageops::FilterType};
    use std::io::Cursor;

    let format = image::guess_format(encoded).map_err(|_| ImageFailure::UnsupportedFormat)?;
    if !matches!(format, ImageFormat::Jpeg | ImageFormat::Png) {
        return Err(ImageFailure::UnsupportedFormat);
    }
    let (width, height) = ImageReader::with_format(Cursor::new(encoded), format)
        .into_dimensions()
        .map_err(|_| ImageFailure::Unreadable)?;
    if width > MAX_SOURCE_DIMENSION
        || height > MAX_SOURCE_DIMENSION
        || u64::from(width) * u64::from(height) > MAX_SOURCE_PIXELS
    {
        return Err(ImageFailure::TooLarge);
    }

    let mut reader = ImageReader::with_format(Cursor::new(encoded), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_DIMENSION);
    limits.max_image_height = Some(MAX_SOURCE_DIMENSION);
    limits.max_alloc = Some(MAX_DECODER_BYTES);
    reader.limits(limits);
    let mut decoded = reader.decode().map_err(|_| ImageFailure::Unreadable)?;
    if width > MAX_PREVIEW_DIMENSION || height > MAX_PREVIEW_DIMENSION {
        decoded =
            decoded.resize(MAX_PREVIEW_DIMENSION, MAX_PREVIEW_DIMENSION, FilterType::Triangle);
    }
    let mut rgba = decoded.into_rgba8();
    for pixel in rgba.pixels_mut() {
        let alpha = u16::from(pixel[3]);
        for channel in &mut pixel.0[..3] {
            *channel = ((u16::from(*channel) * alpha + 127) / 255) as u8;
        }
    }
    RasterImage::new(rgba.width(), rgba.height(), rgba.into_raw())
        .map(Arc::new)
        .map_err(|_| ImageFailure::Unreadable)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_lookup_is_completed_by_the_worker_and_cached() {
        use image::ImageEncoder;

        let workspace = tempfile::tempdir().expect("fixture workspace");
        let directory = workspace.path().join("resources");
        std::fs::create_dir(&directory).expect("fixture resource directory");
        let file = std::fs::File::create(directory.join("image.png")).expect("fixture PNG file");
        image::codecs::png::PngEncoder::new(file)
            .write_image(&[22, 44, 66], 1, 1, image::ExtendedColorType::Rgb8)
            .expect("fixture PNG encodes");
        let scope = LocalImageScope::new(
            workspace.path().join("note.md"),
            workspace.path().to_path_buf(),
            PathBuf::from("resources"),
        )
        .expect("valid scope");
        let (ready, completed) = std::sync::mpsc::channel();
        let images = LocalImages::new(
            scope,
            Some(Arc::new(move || {
                let _ = ready.send(());
            })),
        );
        assert!(matches!(images.lookup("resources/image.png"), ImageLoad::Pending));
        completed
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("worker signals readiness");
        let ImageLoad::Ready(first) = images.lookup("resources/image.png") else {
            panic!("decoded PNG is in cache");
        };
        let ImageLoad::Ready(second) = images.lookup("resources/%69mage.png") else {
            panic!("equivalent path hits the same cache entry");
        };
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(first.pixels(), &[22, 44, 66, 255]);
        assert_eq!(images.revision(), 1);
    }

    #[test]
    fn resource_scope_resolves_encoded_relative_paths() {
        let workspace = tempfile::tempdir().expect("fixture workspace");
        let scope = LocalImageScope::new(
            workspace.path().join("笔记/会议.md"),
            workspace.path().to_path_buf(),
            PathBuf::from("资源"),
        )
        .expect("the document is inside the workspace");
        assert_eq!(
            scope.resolve("../%E8%B5%84%E6%BA%90/note/会%20议.png"),
            Ok(PathBuf::from("资源/note/会 议.png")),
        );
        for destination in [
            "https://nas.example/会议.png",
            "//nas.example/会议.png",
            "file:///资源/会议.png",
            "../other/会议.png",
            "../../资源/note/会议.png",
            "../资源/note/a%2Fb.png",
            "../资源/note/a%5Cb.png",
            "../资源/note/a%00b.png",
            "../资源/note/../../../other.png",
        ] {
            assert_eq!(scope.resolve(destination), Err(ImageFailure::OutsideResourceDirectory));
        }
    }

    #[cfg(unix)]
    #[test]
    fn resource_reader_does_not_follow_symlinks() {
        let workspace = tempfile::tempdir().expect("fixture workspace");
        let unrelated = tempfile::tempdir().expect("fixture external directory");
        std::fs::write(unrelated.path().join("file.png"), [0xff, 0x12])
            .expect("external fixture written");
        std::os::unix::fs::symlink(unrelated.path(), workspace.path().join("resources"))
            .expect("fixture resource directory symlink created");
        assert!(read_resource(workspace.path(), Path::new("resources/file.png")).is_err());
    }

    #[test]
    fn png_pixels_are_premultiplied_for_the_atlas() {
        use image::ImageEncoder;
        let mut encoded = Vec::new();
        image::codecs::png::PngEncoder::new(&mut encoded)
            .write_image(&[255, 127, 1, 128], 1, 1, image::ExtendedColorType::Rgba8)
            .expect("fixture PNG encodes");
        let image = decode_image(&encoded).expect("PNG decodes");
        assert_eq!(image.pixels(), &[128, 64, 1, 128]);
        assert_eq!(decode_image(b"<html>login</html>"), Err(ImageFailure::UnsupportedFormat));
    }

    #[test]
    fn jpeg_decoding_does_not_depend_on_the_file_name() {
        let mut encoded = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut encoded)
            .encode(&[18, 92, 166], 1, 1, image::ExtendedColorType::Rgb8)
            .expect("fixture JPEG encodes");
        let image = decode_image(&encoded).expect("JPEG decodes");
        assert_eq!((image.width(), image.height()), (1, 1));
        assert_eq!(image.pixels()[3], 255);
    }
}
