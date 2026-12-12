use std::fs;
use std::path::{Path, PathBuf};

use notora_core::{NoteId, Workspace, extract_markdown_path_references};

use super::*;
use crate::engine::{Baseline, Conflict, LocalAttachmentSnapshot, Resource};
use crate::store::{Source, Store};

const OBJECT_ID: &str = "note-12";

#[test]
fn conflict_snapshot_reads_all_sides_and_keeps_deleted_local_distinct() {
    let (_directory, workspace, source) = fixture();
    let store = Store::open(&workspace).expect("open sync store");
    let mut conflict = snapshot(&store);
    conflict.local = None;
    conflict.local_title = None;
    store.record_conflict(&source, &conflict).expect("record deletion versus edit");

    let snapshot = store
        .conflict_snapshot(&source, OBJECT_ID)
        .expect("read three-way snapshot")
        .expect("current conflict exists");
    let base = snapshot.base.expect("common baseline exists");
    assert_eq!(base.markdown, "共同段落\n");
    assert_eq!(base.original_html.as_deref(), Some("<div>共同段落</div>"));
    assert!(snapshot.local.is_none());
    assert_eq!(snapshot.remote.title.as_deref(), Some("远端标题"));
    assert_eq!(snapshot.remote.markdown, "远端修改\n");
    assert_eq!(snapshot.remote.resources, [fixture_resource()]);
    assert_eq!(snapshot.version.remote_version, "rev-2");
    assert_eq!(snapshot.remote_state, ConflictRemoteState::Active);
}

#[test]
fn archives_existing_conflict_before_a_recycle_update() {
    let (_directory, workspace, source) = fixture();
    let store = Store::open(&workspace).expect("open sync store");
    let mut conflict = snapshot(&store);
    let mut previous_record = serde_json::to_value(&conflict).expect("serialize fixture");
    previous_record.as_object_mut().expect("fixture is a JSON object").remove("remote_state");
    store
        .connection()
        .execute(
            "INSERT INTO conflicts VALUES (?1, ?2, ?3)",
            params![source.id.to_string(), OBJECT_ID, previous_record.to_string()],
        )
        .expect("seed a conflict from the existing store layout");
    let previous = store
        .conflict_snapshot(&source, OBJECT_ID)
        .expect("read legacy conflict")
        .expect("legacy conflict exists");
    assert_eq!(previous.remote_state, ConflictRemoteState::Active);

    conflict.remote_state = ConflictRemoteState::Recycled;
    store.record_conflict(&source, &conflict).expect("record recycle after local edit");
    let current = store
        .conflict_snapshot(&source, OBJECT_ID)
        .expect("read recycle conflict")
        .expect("recycle conflict exists");
    assert_eq!(current.remote_state, ConflictRemoteState::Recycled);
    assert_eq!(current.version.remote_version, previous.version.remote_version);
    assert_ne!(current.version.snapshot_digest, previous.version.snapshot_digest);
    assert_eq!(
        store.conflict_snapshot_at(&source, &previous.version).expect("read archive"),
        Some(previous)
    );
}

#[test]
fn later_remote_conflict_preserves_the_previous_snapshot_and_draft_after_reopening() {
    let (_directory, workspace, source) = fixture();
    let store = Store::open(&workspace).expect("open sync store");
    let mut conflict = snapshot(&store);
    store.record_conflict(&source, &conflict).expect("record initial conflict");
    let previous = store
        .conflict_snapshot(&source, OBJECT_ID)
        .expect("load snapshot")
        .expect("snapshot exists")
        .version;
    let draft =
        store.save_merge_draft(&source, &previous, None, "手工合并\n").expect("save initial draft");

    conflict.remote.version = "rev-3".into();
    conflict.remote.markdown =
        store.put_object("远端再更新\n".as_bytes()).expect("persist latest Markdown");
    conflict.remote.resources.clear();
    store.record_conflict(&source, &conflict).expect("record remote update");
    drop(store);

    let store = Store::open(&workspace).expect("reopen sync store");
    let current = store
        .conflict_snapshot(&source, OBJECT_ID)
        .expect("load latest snapshot")
        .expect("latest snapshot exists");
    assert_eq!(current.version.remote_version, "rev-3");
    assert_eq!(current.remote.markdown, "远端再更新\n");
    assert!(current.remote.resources.is_empty());
    assert_eq!(
        store.conflict_history(&source, OBJECT_ID).expect("list versions"),
        [current.version.clone(), previous.clone()]
    );
    let archived = store
        .conflict_snapshot_at(&source, &previous)
        .expect("read archived snapshot")
        .expect("old snapshot retained");
    assert_eq!(archived.remote.markdown, "远端修改\n");
    assert_eq!(archived.remote.resources, [fixture_resource()]);
    assert_eq!(store.merge_draft(&source, &previous).expect("read old draft"), Some(draft.clone()));
    assert_eq!(store.merge_draft(&source, &current.version).expect("query current draft"), None);
    assert!(matches!(
        store.save_merge_draft(&source, &previous, Some(draft.revision), "过时的编辑"),
        Err(ConflictError::StaleConflict)
    ));
}

#[test]
fn stale_draft_and_same_remote_version_with_new_local_content_are_rejected() {
    let (_directory, workspace, source) = fixture();
    let store = Store::open(&workspace).expect("open sync store");
    let mut conflict = snapshot(&store);
    store.record_conflict(&source, &conflict).expect("record initial conflict");
    let previous = store
        .conflict_snapshot(&source, OBJECT_ID)
        .expect("load snapshot")
        .expect("snapshot exists")
        .version;
    let draft = store.save_merge_draft(&source, &previous, None, "初稿").expect("create draft");
    let updated = store
        .save_merge_draft(&source, &previous, Some(draft.revision), "新稿")
        .expect("update draft");
    assert!(matches!(
        store.save_merge_draft(&source, &previous, Some(draft.revision), "旧编辑器提交"),
        Err(ConflictError::StaleDraft)
    ));
    assert_eq!(store.merge_draft(&source, &previous).expect("read draft"), Some(updated.clone()));

    conflict.local =
        Some(store.put_object("本地继续修改\n".as_bytes()).expect("persist new local Markdown"));
    store.record_conflict(&source, &conflict).expect("record local update");
    let current = store
        .conflict_snapshot(&source, OBJECT_ID)
        .expect("read changed snapshot")
        .expect("snapshot exists");
    assert_eq!(current.version.remote_version, previous.remote_version);
    assert_ne!(current.version.snapshot_digest, previous.snapshot_digest);
    assert!(matches!(
        store.save_merge_draft(&source, &previous, Some(updated.revision), "旧快照合并"),
        Err(ConflictError::StaleConflict)
    ));
    assert_eq!(store.merge_draft(&source, &previous).expect("read old draft"), Some(updated));
}

#[test]
fn exported_baseline_and_remote_images_resolve_against_their_own_archived_directories() {
    let (_directory, workspace, source) = fixture();
    let store = Store::open(&workspace).expect("打开同步存储");
    let mut conflict = snapshot(&store);
    let image_path = "素材/一 张图.png";
    let current_image = workspace.root().join(image_path);
    fs::create_dir_all(current_image.parent().expect("当前图片拥有父目录")).expect("创建原图目录");
    fs::write(&current_image, b"changed live image").expect("模拟用户后来覆盖原图");
    let base = conflict.base.as_mut().expect("存在共同基线");
    let baseline_markdown = "![基线截图][original]\n\n[original]: ../素材/一%20张图.png\n";
    base.relative_path = "历史/会议.md".into();
    base.markdown = store.put_object(baseline_markdown.as_bytes()).expect("保存基线正文");
    base.resources = vec![archived_resource(&store, image_path, b"original image")];
    let remote_markdown = "远端有新正文。\n\n![远端截图](../../素材/一%20张图.png)\n";
    conflict.remote.relative_path = "会议/十月/会议.md".into();
    conflict.remote.markdown = store.put_object(remote_markdown.as_bytes()).expect("保存远端正文");
    conflict.remote.resources = vec![archived_resource(&store, image_path, b"remote image")];
    let local_markdown = "![本地截图](../素材/一%20张图.png)\n";
    conflict.local = Some(store.put_object(local_markdown.as_bytes()).expect("保存本地正文"));
    conflict.local_attachments = Some(LocalAttachmentSnapshot {
        note_path: "新目录/会议.md".into(),
        resources: vec![archived_resource(&store, image_path, b"local image")],
    });
    store.record_conflict(&source, &conflict).expect("保存冲突");

    let exported = store.export_conflict(&source, OBJECT_ID).expect("断网导出快照");
    assert_bundled_image(&exported, "共同基线/历史/会议.md", baseline_markdown, b"original image");
    assert_bundled_image(&exported, "本地/新目录/会议.md", local_markdown, b"local image");
    assert_bundled_image(&exported, "远端/会议/十月/会议.md", remote_markdown, b"remote image");
    assert_eq!(fs::read(current_image).expect("保留正在编辑的图片"), b"changed live image");
}

#[test]
fn opening_an_older_local_snapshot_does_not_read_the_current_workspace_image() {
    let (_directory, workspace, source) = fixture();
    let store = Store::open(&workspace).expect("打开同步存储");
    let mut conflict = snapshot(&store);
    let markdown = "![本地截图](../素材/本地图.png)\n";
    conflict.local = Some(store.put_object(markdown.as_bytes()).expect("保存本地正文"));
    let image_path = "素材/本地图.png";
    conflict.local_attachments = Some(LocalAttachmentSnapshot {
        note_path: "移动后/当前笔记.md".into(),
        resources: vec![archived_resource(&store, image_path, b"historical local image")],
    });
    store.record_conflict(&source, &conflict).expect("记录第一张截图");
    let historical = store
        .conflict_snapshot(&source, OBJECT_ID)
        .expect("读取第一次冲突")
        .expect("记录存在")
        .version;
    conflict.local_attachments.as_mut().expect("本地有图片").resources =
        vec![archived_resource(&store, image_path, b"later local image")];
    store.record_conflict(&source, &conflict).expect("记录同一版本的新截图");
    let current = store
        .conflict_snapshot(&source, OBJECT_ID)
        .expect("读取当前冲突")
        .expect("记录存在")
        .version;
    assert_ne!(historical.snapshot_digest, current.snapshot_digest);
    assert!(!workspace.root().join(image_path).exists(), "夹具故意不保留活跃目录原件");

    for (version, expected) in
        [(historical, b"historical local image".as_slice()), (current, b"later local image")]
    {
        let path = store
            .materialize_conflict_document(&source, &version, ConflictSide::Local)
            .expect("从对象库打开指定本地版本");
        let scope = workspace.root().join(
            conflict_image_resource_directory(workspace.root(), &path)
                .expect("桌面只能查看该版本和该侧的镜像"),
        );
        assert_eq!(path, scope.join("移动后/当前笔记.md"));
        assert_bundled_image(&scope, "移动后/当前笔记.md", markdown, expected);
    }
}

#[test]
fn read_only_import_conflicts_keep_referenced_archived_images_in_the_local_side() {
    use notora_core::scan::NOTE_STATION_RESOURCES_DIRECTORY;

    let (_directory, workspace, source) = fixture();
    let store = Store::open(&workspace).expect("打开同步存储");
    let mut conflict = snapshot(&store);
    let original_image = b"read-only import image";
    let asset_digest = blake3::hash(original_image).to_hex();
    let asset_path = format!(
        "{NOTE_STATION_RESOURCES_DIRECTORY}/{}/{asset_digest}-截图.png",
        conflict.remote.note_id
    );
    let archived = archived_resource(&store, &asset_path, original_image);
    let unreferenced =
        archived_resource(&store, &asset_path.replace("截图", "备用图"), original_image);
    conflict.base.as_mut().expect("只读导入已经保存基线").resources =
        vec![archived.clone(), unreferenced];
    conflict.remote.resources = vec![archived.clone()];
    let target = crate::engine::relative_link(Path::new("导入"), Path::new(&asset_path))
        .expect("生成本地 Markdown 保存的 canonical 图链接");
    let markdown = format!("只编辑了正文。\n\n![保留截图]({target})\n");
    conflict.local = Some(store.put_object(markdown.as_bytes()).expect("保存本地正文"));
    assert!(conflict.local_attachments.is_none());
    store.record_conflict(&source, &conflict).expect("记录本地正文与远端修改");
    let historical =
        store.conflict_snapshot(&source, OBJECT_ID).expect("读取首个冲突").expect("存在冲突");
    assert_eq!(historical.local.expect("本地快照存在").resources, [archived]);
    assert!(!workspace.root().join(&asset_path).exists(), "只有对象库保留导入图片");

    conflict.remote.version = "rev-3".into();
    conflict.remote.resources.clear();
    let captured = archived_resource(&store, &asset_path, b"explicitly captured image");
    conflict.local_attachments = Some(LocalAttachmentSnapshot {
        note_path: conflict.remote.relative_path.clone(),
        resources: vec![captured.clone()],
    });
    store.record_conflict(&source, &conflict).expect("远端更新后移除图，保留历史快照");
    let current = store
        .conflict_snapshot(&source, OBJECT_ID)
        .expect("读取补充本地附件后的冲突")
        .expect("存在当前冲突");
    assert_eq!(current.local.expect("本地快照存在").resources, [captured]);
    let opened = store
        .materialize_conflict_document(&source, &historical.version, ConflictSide::Local)
        .expect("离线打开历史本地快照");
    let scope = workspace.root().join(
        conflict_image_resource_directory(workspace.root(), &opened).expect("使用该版本的图片镜像"),
    );
    assert_bundled_image(&scope, "导入/同步笔记.md", &markdown, original_image);
}

#[test]
fn snapshot_export_rejects_escaping_or_conflicting_attachment_paths() {
    let (_directory, workspace, source) = fixture();
    let store = Store::open(&workspace).expect("打开同步存储");
    let mut conflict = snapshot(&store);
    let sentinel = workspace.root().join("不可覆盖.png");
    fs::write(&sentinel, b"existing").expect("保留工作区完整性探针");
    for relative in ["../不可覆盖.png", "导入/同步笔记.md"] {
        conflict.remote.resources = vec![archived_resource(&store, relative, b"archived bytes")];
        store.record_conflict(&source, &conflict).expect("保存伪造的归档元数据");
        assert!(store.export_conflict(&source, OBJECT_ID).is_err(), "拒绝不安全的资产路径");
        assert_eq!(fs::read(&sentinel).expect("已有文件原样保留"), b"existing");
    }
}

#[cfg(unix)]
#[test]
fn snapshot_open_rejects_a_symlinked_mirror_ancestor_before_writing_files() {
    use notora_core::scan::NOTE_STATION_RESOURCES_DIRECTORY;

    let (_directory, workspace, source) = fixture();
    let store = Store::open(&workspace).expect("打开同步存储");
    let mut conflict = snapshot(&store);
    conflict.remote.resources.clear();
    store.record_conflict(&source, &conflict).expect("保存冲突");
    let version =
        store.conflict_snapshot(&source, OBJECT_ID).expect("读取冲突").expect("存在快照").version;
    let external = tempfile::tempdir().expect("创建工作区外目录");
    let resources = workspace.root().join(NOTE_STATION_RESOURCES_DIRECTORY);
    fs::create_dir(&resources).expect("创建工作区资源目录");
    std::os::unix::fs::symlink(external.path(), resources.join(CONFLICT_DIRECTORY))
        .expect("模拟工作区中被替换的归档祖先目录");

    assert!(store.materialize_conflict_document(&source, &version, ConflictSide::Remote).is_err());
    assert!(fs::read_dir(external.path()).expect("外部目录未用于写入").next().is_none());
}

fn archived_resource(store: &Store, relative_path: &str, bytes: &[u8]) -> Resource {
    let path = Path::new(relative_path);
    Resource {
        name: path.file_name().expect("归档图片需要文件名").to_string_lossy().into_owned(),
        relative_path: path.to_owned(),
        digest: store.put_object(bytes).expect("保存不可变图片字节"),
        size: bytes.len() as u64,
    }
}

fn assert_bundled_image(bundle: &Path, document: &str, markdown: &str, expected: &[u8]) {
    let contents = fs::read_to_string(bundle.join(document)).expect("打开导出的 Markdown");
    assert_eq!(contents, markdown);
    let links = extract_markdown_path_references(Path::new(document), &contents);
    let [image] = links.as_slice() else { panic!("读取到原样保留的唯一图像链接") };
    assert_eq!(
        fs::read(bundle.join(&image.target_relative_path)).expect("离线读取归档图片"),
        expected
    );
}

fn fixture() -> (tempfile::TempDir, Workspace, Source) {
    let directory = tempfile::tempdir().expect("isolated workspace fixture");
    let workspace = Workspace::open_or_initialize(directory.path()).expect("initialize workspace");
    let store = Store::open(&workspace).expect("initialize sync store");
    let source =
        store.select_source("https://nas.example", "同步用户").expect("select fixture source");
    (directory, workspace, source)
}

fn snapshot(store: &Store) -> Conflict {
    let body = |text: &str| store.put_object(text.as_bytes()).expect("persist fixture object");
    let remote = Baseline {
        object_id: OBJECT_ID.into(),
        notebook_id: "notebook-1".into(),
        version: "rev-2".into(),
        note_id: NoteId::generate(),
        relative_path: "导入/同步笔记.md".into(),
        title: "远端标题".into(),
        html: body("<div>远端修改</div>"),
        local_markdown: None,
        local_title: None,
        markdown: body("远端修改\n"),
        metadata: body("{}"),
        projection: body("[]"),
        converter_version: 1,
        format_limitations: 0,
        resources: vec![fixture_resource()],
        local_attachment_aliases: vec![],
    };
    let base = Baseline {
        version: "rev-1".into(),
        title: "共同标题".into(),
        html: body("<div>共同段落</div>"),
        local_markdown: None,
        local_title: None,
        markdown: body("共同段落\n"),
        ..remote.clone()
    };
    Conflict {
        base: Some(base),
        local: Some(body("本地修改\n")),
        local_title: Some("本地标题".into()),
        local_attachments: None,
        retained_merge_attachments: None,
        remote,
        remote_state: Default::default(),
    }
}

fn fixture_resource() -> Resource {
    Resource {
        name: "附件.pdf".into(),
        relative_path: PathBuf::from("Note Station 资源/附件.pdf"),
        digest: blake3::hash(b"fixture attachment").to_hex().to_string(),
        size: b"fixture attachment".len() as u64,
    }
}
