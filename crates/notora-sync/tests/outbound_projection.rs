use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use notora_core::{Catalog, NoteId, Workspace};
use notora_sync::engine::{
    Attachment, Baseline, Detail, Disposition, Listing, LocalAttachmentAlias, PullControl, Reader,
    pull,
};
use notora_sync::outbound_projection::{
    Error, PreparedSubmission, prepare_bound_edit, prepare_move, prepare_multipart_create,
};
use notora_sync::outbox::{
    AttachmentIntent, Change, ChangeKind, Operation, Outbox, RemoteDisposition, RemoteRevision,
    SavedRevision, UploadedAttachment,
};
use notora_sync::store::{Mapping, Source, Store};
use serde_json::{Value, json};

struct Remote {
    detail: Detail,
    files: BTreeMap<String, Vec<u8>>,
}

impl Reader for Remote {
    fn list(&self) -> io::Result<Vec<Listing>> {
        Ok(vec![self.detail.listing.clone()])
    }

    fn detail(&self, _: &Listing) -> io::Result<Detail> {
        Ok(self.detail.clone())
    }

    fn download(
        &self,
        _: &Detail,
        attachment: &Attachment,
        destination: &mut dyn Write,
    ) -> io::Result<()> {
        destination.write_all(&self.files[&attachment.file_id])
    }
}

struct Fixture {
    _directory: tempfile::TempDir,
    store: Store,
    source: Source,
    baseline: Baseline,
    original: String,
}

#[test]
fn staged_inline_image_uses_one_multipart_part_for_all_reviewed_aliases() {
    let original = "<p>会议纪要</p><p style=\"font-size:30px\">保留颜色与样式</p>";
    let fixture = Fixture::new(json!(7), "原标题", original, false);
    let mut operation = fixture.operation(
        ChangeKind::Edit,
        "原标题",
        "会议纪要 ![图](材料.png) 和 ![图](./材料.png)\n\n保留颜色与样式\n",
    );
    let digest = fixture.store.put_object(b"fixture image bytes").expect("保存附件原件");
    operation.change.revision.attachments.push(AttachmentIntent {
        name: "材料.png".into(),
        digest: digest.clone(),
        markdown_targets: vec!["材料.png".into(), "./材料.png".into()],
        local_path: Some("周会/材料.png".into()),
    });
    let submission = prepare_bound_edit(&fixture.store, &fixture.baseline, &operation)
        .expect("生成图片提交形状")
        .expect("正文有改动");
    let fields = submission.request.parameters();
    let reference = fields["attachment"][0]["ref"].as_str().expect("图片有引用标识");
    let html = fields["content"].as_str().expect("提交包括正文");
    assert_eq!(html.matches(&format!(r#"ref="{reference}""#)).count(), 2);
    assert!(html.contains(r#"<p style="font-size:30px">保留颜色与样式</p>"#));
    assert_eq!(submission.request.files().len(), 1);
    assert_eq!(submission.request.files()[0].filename, "材料.png");
    assert_eq!(submission.file_digests, [digest.as_str()]);
    assert_eq!(blake3::hash(html.as_bytes()).to_hex().as_str(), submission.expected.body_digest);
}

#[test]
fn ordinary_file_uses_an_unreferenced_part_and_preserves_the_markdown_link_label() {
    let original = "<p>会议纪要</p><p style='color:purple'>原始样式和引号</p>";
    let fixture = Fixture::new(json!(7), "原标题", original, false);
    let markdown = "会议纪要 [**资料** 和 `名称`](附件.pdf) 再次 [下载](./附件.pdf)，示例 `[示例](附件.pdf)`，插图 ![图](图.png) [图片文件](./图.png)\n\n原始样式和引号\n";
    let mut operation = fixture.operation(ChangeKind::Edit, "原标题", markdown);
    let pdf = fixture.store.put_object(b"document bytes").expect("保存原始文档");
    let image = fixture.store.put_object(b"image bytes").expect("保存原始图片");
    operation.change.revision.attachments = vec![
        AttachmentIntent {
            name: "附件.pdf".into(),
            digest: pdf.clone(),
            markdown_targets: vec![],
            local_path: Some("周会/附件.pdf".into()),
        },
        AttachmentIntent {
            name: "图.png".into(),
            digest: image.clone(),
            markdown_targets: vec!["图.png".into()],
            local_path: Some("周会/图.png".into()),
        },
    ];
    let prepared = fixture.prepared(&operation);
    let fields = prepared.request.parameters();
    let html = fields["content"].as_str().expect("混合附件同时提交正文");
    assert!(html.contains("<strong>资料</strong> 和 <code>名称</code> 再次 下载"));
    assert!(html.contains("<code>[示例](附件.pdf)</code>"));
    assert!(html.contains("> 图片文件</p>"));
    assert!(html.contains("<p style='color:purple'>原始样式和引号</p>"));
    assert!(!html.contains("href="));
    assert!(fields["attachment"][0].get("ref").is_none());
    let reference = fields["attachment"][1]["ref"].as_str().expect("内嵌图片依旧带引用");
    assert!(html.contains(&format!("ref=\"{reference}\"")));
    assert_eq!(prepared.file_digests, [pdf.as_str(), image.as_str()]);
    assert_eq!(
        fixture.store.object(&operation.change.revision.markdown_digest).expect("读取保存快照"),
        markdown.as_bytes()
    );
}

#[test]
fn confirmed_ordinary_file_alias_reuses_content_for_edits_renames_and_replacements() {
    let original = "<p style='color:purple'>原始 <strong>资料</strong></p><p>正文</p>";
    let saved = "原始 [**资料**](./附件%20A.pdf)\n\n正文\n";
    let mut fixture = Fixture::with_files(
        json!(8),
        "原标题",
        original,
        BTreeMap::from([("plain".into(), vec![b'P'])]),
    );
    fixture.alias("附件 A.pdf", "plain", "", b'P');
    let operation = fixture.operation(ChangeKind::Edit, "原标题", saved);
    fixture.baseline.local_markdown = Some(operation.change.revision.markdown_digest.clone());

    let mut edit = operation.clone();
    edit.change.revision.markdown_digest = fixture
        .store
        .put_object("原始 [**资料**](./附件%20A.pdf)\n\n正文改了\n".as_bytes())
        .expect("保存正文修改");
    let edited = fixture.prepared(&edit);
    assert_eq!(
        edited.request.parameters()["content"],
        "<p style='color:purple'>原始 <strong>资料</strong></p><p>正文改了</p>"
    );
    assert!(edited.request.files().is_empty());
    assert_eq!(edited.expected.attachments[0].file_id, "plain");
    assert!(edited.expected.attachments[0].reference.is_empty());

    let mut rename = operation.clone();
    rename.change.kind = ChangeKind::Rename;
    rename.change.revision.title = "更新标题".into();
    let renamed = fixture.prepared(&rename);
    assert!(renamed.request.parameters().get("content").is_none());
    assert!(renamed.request.files().is_empty());
    assert_eq!(renamed.expected.body_digest, fixture.baseline.html);

    let mut replace = operation;
    let digest = fixture.store.put_object(b"new verified bytes").expect("保存修改过的附件");
    replace.change.revision.attachments.push(AttachmentIntent {
        name: "附件 A.pdf".into(),
        digest: digest.clone(),
        markdown_targets: vec![],
        local_path: Some("周会/附件 A.pdf".into()),
    });
    let replaced = fixture.prepared(&replace);
    assert_eq!(replaced.request.parameters()["content"], original);
    assert!(replaced.request.parameters()["attachment"][0].get("ref").is_none());
    assert_eq!(replaced.expected.body_digest, fixture.baseline.html);
    assert_eq!(replaced.expected.attachments, edited.expected.attachments);
    assert_eq!(replaced.file_digests, [digest.as_str()]);
}

#[test]
fn converting_a_confirmed_inline_image_to_a_file_link_reuses_the_original_asset() {
    let fixture_html = "<p>资料 <img ref='first' src='data:image/gif;base64,Wg==' alt='截图'></p>";
    let mut fixture = Fixture::new(json!(8), "原标题", fixture_html, true);
    fixture.alias("截图.png", "z", "first", b'Z');
    let operation = fixture.operation(ChangeKind::Edit, "原标题", "资料 [截图](截图.png)\n");
    let prepared = fixture.prepared(&operation);
    assert_eq!(prepared.request.parameters()["content"], "<p>资料 截图</p>");
    assert!(prepared.request.files().is_empty());
    assert!(
        prepared
            .expected
            .attachments
            .iter()
            .any(|asset| asset.file_id == "z" && asset.reference == "first")
    );
}

#[test]
fn plain_upload_is_refused_if_the_approved_path_appears_only_in_code() {
    let fixture = Fixture::new(json!(7), "原标题", "<p>原正文</p>", false);
    let mut operation = fixture.operation(ChangeKind::Edit, "原标题", "代码 `[附件](附件.pdf)`\n");
    operation.change.revision.attachments.push(AttachmentIntent {
        name: "附件.pdf".into(),
        digest: fixture.store.put_object(b"local file").expect("保存待上传的文件样本"),
        markdown_targets: vec![],
        local_path: Some("周会/附件.pdf".into()),
    });
    assert!(matches!(
        prepare_bound_edit(&fixture.store, &fixture.baseline, &operation),
        Err(Error::UnverifiedAttachment)
    ));
}

impl Fixture {
    fn new(version: Value, title: &str, html: &str, with_attachments: bool) -> Self {
        let files = if with_attachments {
            BTreeMap::from([("z".into(), vec![b'Z']), ("a".into(), vec![b'A'])])
        } else {
            BTreeMap::new()
        };
        Self::with_files(version, title, html, files)
    }

    fn with_files(
        version: Value,
        title: &str,
        html: &str,
        files: BTreeMap<String, Vec<u8>>,
    ) -> Self {
        let directory = tempfile::tempdir().expect("创建测试工作区");
        let workspace = Workspace::open_or_initialize(directory.path()).expect("初始化工作区");
        let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
            .expect("打开测试索引");
        let store = Store::open(&workspace).expect("打开测试同步存储");
        let source = store.select_source("https://nas.example", "reader").expect("设置测试连接");
        store
            .save_mapping(
                &source,
                &Mapping { notebook_id: "book".into(), directory: PathBuf::from("周会") },
            )
            .expect("保存测试映射");
        let attachments: Vec<_> = [
            ("z", "first", "同名.png", "image/png"),
            ("a", "second", "同名.png", "image/png"),
            ("plain", "", "附件 A.pdf", "application/pdf"),
        ]
        .into_iter()
        .filter_map(|(id, reference, name, content_type)| {
            Some(Attachment {
                file_id: id.into(),
                reference: reference.into(),
                name: name.into(),
                size: Some(files.get(id)?.len() as u64),
                content_type: Some(content_type.into()),
                sha256: None,
                md5: None,
            })
        })
        .collect();
        let remote = Remote {
            detail: Detail {
                listing: Listing {
                    object_id: "note".into(),
                    notebook_id: "book".into(),
                    version: version
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| version.to_string()),
                    title: title.into(),
                    disposition: Disposition::Active,
                },
                html: html.into(),
                metadata: json!({
                    "object_id": "note", "parent_id": "book", "ver": version,
                    "title": title, "content": html, "encrypt": false, "recycle": false,
                    "attachment": attachments.iter().map(|item| json!({
                        "file_id": item.file_id, "ref": item.reference, "name": item.name,
                        "size": item.size, "content_type": item.content_type,
                    })).collect::<Vec<_>>(),
                }),
                attachments,
            },
            files,
        };
        pull(&workspace, &catalog, &store, &source, &remote, &PullControl::default(), |_| {})
            .expect("保存真实拉取基线");
        let baseline = store.baselines(&source).expect("读取基线").remove(0);
        Self { _directory: directory, store, source, baseline, original: html.into() }
    }

    fn markdown(&self) -> String {
        String::from_utf8(self.store.object(&self.baseline.markdown).expect("读取已保存快照"))
            .expect("Markdown 是 UTF-8")
    }

    fn alias(&mut self, path: &str, file_id: &str, reference: &str, byte: u8) {
        self.baseline.local_attachment_aliases.push(LocalAttachmentAlias {
            local_path: PathBuf::from("周会").join(path),
            digest: blake3::hash(&[byte]).to_hex().to_string(),
            remote_reference: reference.into(),
            remote_file_id: file_id.into(),
        });
    }

    fn operation(&self, kind: ChangeKind, title: &str, markdown: &str) -> Operation {
        let revision = SavedRevision {
            title: title.into(),
            markdown_digest: self.store.put_object(markdown.as_bytes()).expect("保存修订快照"),
            attachments: Vec::new(),
        };
        let outbox = Outbox::open(&self.store).expect("打开发送队列");
        let queued = outbox
            .enqueue(
                &self.source,
                self.baseline.note_id,
                Change {
                    kind,
                    notebook_id: self.baseline.notebook_id.clone(),
                    base: Some(RemoteRevision {
                        notebook_id: self.baseline.notebook_id.clone(),
                        object_id: self.baseline.object_id.clone(),
                        version: self.baseline.version.clone(),
                    }),
                    revision,
                },
            )
            .expect("排队已保存修订");
        let claimed = outbox.claim(&self.source).expect("读取操作").expect("已有排队操作");
        assert_eq!(claimed.id, queued.id);
        claimed
    }

    fn prepared<'a>(&self, operation: &'a Operation) -> PreparedSubmission<'a> {
        prepare_bound_edit(&self.store, &self.baseline, operation)
            .expect("准备安全的正文或标题请求")
            .expect("存在要提交的改动")
    }

    fn move_operation(&self) -> Operation {
        let mut operation =
            self.operation(ChangeKind::Edit, &self.baseline.title, &self.markdown());
        operation.change.kind = ChangeKind::Move;
        operation.change.notebook_id = "destination".into();
        operation
    }
}

#[test]
fn editing_an_adopted_note_preserves_the_confirmed_remote_title() {
    let mut fixture = Fixture::new(json!("007"), "会议纪要", "<p>原正文</p>", false);
    let legacy_title = "会议纪要 [v007-abcdef]";
    fixture.baseline.local_title = Some(legacy_title.to_owned());
    let operation = fixture.operation(ChangeKind::Edit, legacy_title, "修改后的正文\n");
    let prepared = fixture.prepared(&operation);
    assert!(prepared.request.parameters().contains_key("content"));
    assert!(!prepared.request.parameters().contains_key("title"));
    assert_eq!(prepared.expected.title, "会议纪要");
}

#[test]
fn move_changes_only_the_parent_and_checks_exact_remote_title_body_and_originals() {
    let original = "<p class='persistent'>正文 <img ref='first' src='remote'></p>";
    let raw_title = "会议   纪要";
    let fixture = Fixture::new(json!("007"), raw_title, original, true);
    assert_ne!(fixture.baseline.title, raw_title, "投影标题经过本地规范化");
    let operation = fixture.move_operation();
    let moved = prepare_move(&fixture.store, &fixture.baseline, &operation).expect("准备条件移动");

    let parameters = moved.request.parameters();
    assert_eq!(moved.request.method(), "set");
    assert_eq!(moved.request.version(), 3);
    assert_eq!(parameters.len(), 5);
    assert_eq!(parameters["object_id"], "note");
    assert_eq!(parameters["parent_id"], "destination");
    assert_eq!(parameters["ver"], "007");
    assert_eq!(parameters["check_conflict"], true);
    assert_eq!(parameters["commit_msg"], json!({"device":"desktop"}));
    assert!(moved.request.files().is_empty());
    assert!(moved.file_digests.is_empty());
    assert_eq!(moved.expected.notebook_id, "destination");
    assert_eq!(moved.expected.title, raw_title);
    assert_eq!(moved.expected.body_digest, blake3::hash(original.as_bytes()).to_hex().as_str());
    assert_eq!(moved.expected.disposition, RemoteDisposition::Active);
    assert_eq!(
        moved.expected.attachments,
        [
            UploadedAttachment {
                file_id: "a".into(),
                reference: "second".into(),
                digest: blake3::hash(b"A").to_hex().to_string()
            },
            UploadedAttachment {
                file_id: "z".into(),
                reference: "first".into(),
                digest: blake3::hash(b"Z").to_hex().to_string()
            },
        ]
    );
}

#[test]
fn move_refuses_to_use_live_content_changes_or_a_mismatched_binding() {
    let fixture = Fixture::new(json!(4), "原标题", "<p>原先</p>", false);
    let operation = fixture.move_operation();
    let mut same_parent = operation.clone();
    same_parent.change.notebook_id.clone_from(&fixture.baseline.notebook_id);
    let mut wrong_version = operation.clone();
    wrong_version.change.base.as_mut().expect("已绑定笔记").version = "5".into();
    let mut local_edit = operation.clone();
    local_edit.change.revision.markdown_digest =
        fixture.store.put_object(b"new local edit").expect("持久化本地编辑");
    let mut new_title = operation.clone();
    new_title.change.revision.title = "本地改名".into();
    for invalid in [&same_parent, &wrong_version, &local_edit, &new_title] {
        assert!(matches!(
            prepare_move(&fixture.store, &fixture.baseline, invalid),
            Err(Error::BaseMismatch)
        ));
    }

    let mut with_upload = operation;
    with_upload.change.revision.attachments.push(AttachmentIntent {
        name: "文件.png".into(),
        digest: blake3::hash(b"new upload").to_hex().to_string(),
        markdown_targets: vec![],
        local_path: None,
    });
    assert!(matches!(
        prepare_move(&fixture.store, &fixture.baseline, &with_upload),
        Err(Error::UnverifiedAttachment)
    ));
}

#[test]
fn edit_uses_saved_snapshot_and_preserves_original_html_image_and_metadata() {
    let image = "<img ref='first' src='data:image/gif;base64,YQ==' alt='现有图'>";
    let original =
        format!("<p>请审核 <b>重点</b> {image}</p><!--留存--><p style='color:red'>格式</p>");
    let fixture = Fixture::new(json!("007"), "周会   记录", &original, true);
    let edited = fixture.markdown().replace("审核", "确认");
    let operation = fixture.operation(ChangeKind::Edit, "周会 记录", &edited);
    let prepared = fixture.prepared(&operation);
    let candidate = prepared.request.parameters();
    let outgoing = candidate["content"].as_str().expect("出站正文");
    assert_eq!(prepared.request.method(), "set");
    assert_eq!(candidate["object_id"], "note");
    assert_eq!(candidate["ver"], "007");
    assert_eq!(candidate["check_conflict"], true);
    assert!(!candidate.contains_key("title"));
    assert_eq!(
        outgoing,
        format!(
            "<p>请确认 <strong>重点</strong> {image}</p><!--留存--><p style='color:red'>格式</p>"
        )
    );
    assert_eq!(prepared.expected.title, "周会   记录");
    assert_eq!(
        prepared.expected.body_digest,
        blake3::hash(outgoing.as_bytes()).to_hex().to_string()
    );
    assert_eq!(prepared.expected.attachments.len(), 2);
    for (file_id, byte) in [("z", b'Z'), ("a", b'A')] {
        let attachment = prepared
            .expected
            .attachments
            .iter()
            .find(|item| item.file_id == file_id)
            .expect("保留文件身份");
        assert_eq!(attachment.digest, blake3::hash(&[byte]).to_hex().to_string());
    }
}

#[test]
fn rename_keeps_original_body_and_uses_original_numeric_version() {
    let fixture = Fixture::new(json!(7), "原标题", "<p>原格式 <B>保留</B></p>", false);
    let text_snapshot = fixture.markdown().replace("原格式", "尚未进入本次改名");
    let operation = fixture.operation(ChangeKind::Rename, "已改名", &text_snapshot);
    let prepared = fixture.prepared(&operation);
    let candidate = prepared.request.parameters();

    assert_eq!(candidate["ver"], 7);
    assert_eq!(candidate["title"], "已改名");
    assert!(!candidate.contains_key("content"));
    assert_eq!(
        prepared.expected.body_digest,
        blake3::hash(fixture.original.as_bytes()).to_hex().to_string()
    );
}

#[test]
fn equal_semantics_skip_the_request() {
    let fixture = Fixture::new(json!(7), "原标题", "<p>一 <b>二</b></p>", false);
    let operation = fixture.operation(ChangeKind::Edit, "原标题", "一 __二__\n");

    assert!(
        prepare_bound_edit(&fixture.store, &fixture.baseline, &operation)
            .expect("读取无变更修订")
            .is_none()
    );
}

#[test]
fn rejects_an_operation_for_a_different_identity_or_revision() {
    let fixture = Fixture::new(json!(7), "原标题", "<p>原先</p>", false);
    let operation = fixture.operation(ChangeKind::Edit, "原标题", "编辑\n");
    let mut wrong_note = operation.clone();
    wrong_note.note_id = NoteId::generate();
    let mut wrong_version = operation;
    wrong_version.change.base.as_mut().expect("操作有基线").version = "8".into();

    for incorrect in [&wrong_note, &wrong_version] {
        assert!(matches!(
            prepare_bound_edit(&fixture.store, &fixture.baseline, incorrect),
            Err(Error::BaseMismatch)
        ));
    }
}

#[test]
fn fails_when_the_saved_object_is_missing_or_attachment_write_is_unverified() {
    let fixture = Fixture::new(json!(7), "原标题", "<p>原先</p>", false);
    let mut operation = fixture.operation(ChangeKind::Edit, "原标题", "编辑\n");
    operation.change.revision.markdown_digest = blake3::hash(b"not stored").to_hex().to_string();
    assert!(matches!(
        prepare_bound_edit(&fixture.store, &fixture.baseline, &operation),
        Err(Error::Storage(_))
    ));
    operation.change.revision.attachments.push(AttachmentIntent {
        name: "新图.png".into(),
        digest: blake3::hash(b"new attachment").to_hex().to_string(),
        markdown_targets: vec![],
        local_path: None,
    });
    assert!(matches!(
        prepare_bound_edit(&fixture.store, &fixture.baseline, &operation),
        Err(Error::UnverifiedAttachment)
    ));
}

#[test]
fn reuses_confirmed_image_aliases_before_diffing_unchanged_complex_blocks() {
    let complex = "<p style='color:red'>原色 <IMG ref='first' src='data:image/gif;base64,Wg==' alt='截图' width='530'> 保留</p>";
    let simple_image = "<img ref='first' src='data:image/gif;base64,Wg==' alt='截图'>";
    let html = format!("{complex}<!-- 可编辑段落 -->\n<p>原来 {simple_image}</p>");
    let mut fixture = Fixture::new(json!(8), "原标题", &html, true);
    fixture.alias("材料 A.png", "z", "first", b'Z');
    let operation = fixture.operation(
        ChangeKind::Edit,
        "原标题",
        "原色 ![截图](材料%20A.png) 保留\n\n已经修订 ![截图](./材料%20A.png)\n",
    );

    let prepared = fixture.prepared(&operation);
    assert!(prepared.request.files().is_empty());
    assert_eq!(
        prepared.request.parameters()["content"],
        format!("{complex}<!-- 可编辑段落 -->\n<p>已经修订 {simple_image}</p>"),
    );
}

#[test]
fn equal_archived_urls_do_not_collapse_two_confirmed_remote_refs() {
    let first = "<img ref='first' src='data:image/gif;base64,Wg==' alt='截图'>";
    let second = "<img ref='second' src='data:image/gif;base64,Wg==' alt='截图'>";
    let html = format!("<p>两张图 {first} 和 {second}</p>");
    let files = BTreeMap::from([("z".into(), vec![b'Z']), ("a".into(), vec![b'Z'])]);
    let mut fixture = Fixture::with_files(json!(8), "原标题", &html, files);
    fixture.alias("一图.png", "z", "first", b'Z');
    fixture.alias("二图.png", "a", "second", b'Z');
    let operation = fixture.operation(
        ChangeKind::Edit,
        "原标题",
        "两张图 ![截图](二图.png) 和 ![截图](一图.png)\n",
    );

    let prepared = fixture.prepared(&operation);
    assert!(prepared.request.files().is_empty());
    assert_eq!(
        prepared.request.parameters()["content"],
        format!("<p>两张图 {second} 和 {first}</p>")
    );
}

#[test]
fn new_image_bytes_take_precedence_over_an_unchanged_local_markdown_source() {
    let old_image = "<img ref='first' src='data:image/gif;base64,Wg==' alt='截图'>";
    let mut fixture = Fixture::new(json!(8), "原标题", &format!("<p>说明 {old_image}</p>"), true);
    fixture.alias("材料.png", "z", "first", b'Z');
    let local = "说明 ![截图](材料.png)\n";
    fixture.baseline.local_markdown =
        Some(fixture.store.put_object(local.as_bytes()).expect("登记已确认本地正文"));
    let mut operation = fixture.operation(ChangeKind::Edit, "原标题", local);
    let digest = fixture.store.put_object(b"changed illustration").expect("保存新的图片内容");
    operation.change.revision.attachments.push(AttachmentIntent {
        name: "材料.png".into(),
        digest: digest.clone(),
        markdown_targets: vec!["材料.png".into()],
        local_path: Some("周会/材料.png".into()),
    });

    let prepared = fixture.prepared(&operation);
    let fields = prepared.request.parameters();
    let new_ref = fields["attachment"][0]["ref"].as_str().expect("图片上传有新引用");
    let outgoing = fields["content"].as_str().expect("图片替换改变正文");
    assert!(outgoing.contains(&format!("ref=\"{new_ref}\"")));
    assert!(!outgoing.contains("ref='first'"));
    assert_eq!(prepared.file_digests, [digest.as_str()]);
}

#[test]
fn a_local_alias_requires_the_confirmed_reference_and_file_identity() {
    let html = "<p>原段 <img ref='first' src='data:image/gif;base64,Wg==' alt='截图'></p>";
    let files = BTreeMap::from([("z".into(), vec![b'Z']), ("a".into(), vec![b'Z'])]);
    let mut fixture = Fixture::with_files(json!(8), "原标题", html, files);
    fixture.alias("材料.png", "a", "first", b'Z');
    let operation = fixture.operation(ChangeKind::Edit, "原标题", "改段 ![截图](材料.png)\n");

    assert!(matches!(
        prepare_bound_edit(&fixture.store, &fixture.baseline, &operation),
        Err(Error::InvalidSnapshot)
    ));
}

#[test]
fn prepares_a_new_markdown_note_from_its_approved_save() {
    let fixture = Fixture::new(json!(1), "旧笔记", "<p>仍然存在</p>", false);
    let queue = Outbox::open(&fixture.store).expect("打开发送队列");
    let markdown = "# 周会\n\n请 **确认** 决议。\n";
    let operation = queue
        .enqueue(
            &fixture.source,
            NoteId::generate(),
            Change {
                kind: ChangeKind::Create,
                notebook_id: "book".into(),
                base: None,
                revision: SavedRevision {
                    title: "新的周会".into(),
                    markdown_digest: fixture
                        .store
                        .put_object(markdown.as_bytes())
                        .expect("保存正文"),
                    attachments: vec![],
                },
            },
        )
        .expect("已批准的操作可入队");
    let prepared = notora_sync::outbound_projection::prepare_create(&fixture.store, &operation)
        .expect("可准备新建请求");
    let parameters = prepared.request.parameters();
    let html = parameters["content"].as_str().expect("请求正文为 HTML");
    assert!(html.contains("<h1>周会</h1>"));
    assert!(html.contains("<strong>确认</strong>"));
    assert_eq!(parameters["parent_id"], "book");
    assert_eq!(parameters["title"], "新的周会");
    assert_eq!(prepared.expected.body_digest, blake3::hash(html.as_bytes()).to_hex().as_str());
}

#[test]
fn prepares_multipart_create_using_only_approved_bytes_and_local_references() {
    let fixture = Fixture::new(json!(1), "别的笔记", "<p>仍然存在</p>", false);
    let save = |original: &[u8]| fixture.store.put_object(original).expect("保存不可变对象");
    let image = save(b"same embedded image");
    let document = save(b"ordinary file original");
    let saved = "![图](材料.png) 和 ![图](./材料.png)\n\n[**资料**](附件.pdf)\n";
    let queue = Outbox::open(&fixture.store).expect("打开发送队列");
    let mut operation = queue
        .enqueue(
            &fixture.source,
            NoteId::generate(),
            Change {
                kind: ChangeKind::Create,
                notebook_id: "book".into(),
                base: None,
                revision: SavedRevision {
                    title: "含原件的笔记".into(),
                    markdown_digest: save(saved.as_bytes()),
                    attachments: vec![
                        AttachmentIntent {
                            name: "材料.png".into(),
                            digest: image.clone(),
                            markdown_targets: vec!["材料.png".into(), "./材料.png".into()],
                            local_path: Some("周会/材料.png".into()),
                        },
                        AttachmentIntent {
                            name: "附件.pdf".into(),
                            digest: document.clone(),
                            markdown_targets: vec![],
                            local_path: Some("周会/附件.pdf".into()),
                        },
                    ],
                },
            },
        )
        .expect("审批含原件的新建");
    let path = Path::new("周会/含原件的笔记.md");
    let prepared =
        prepare_multipart_create(&fixture.store, &operation, path).expect("准备 multipart 新建");
    let parameters = prepared.request.parameters();
    let html = parameters["content"].as_str().expect("正文存为 HTML");
    let reference = parameters["attachment"][0]["ref"].as_str().expect("内嵌图有引用");
    assert_eq!(html.matches(&format!(r#"ref="{reference}""#)).count(), 2);
    assert!(html.contains("<strong>资料</strong>"));
    assert!(!html.contains("附件.pdf"));
    assert_eq!(prepared.request.method(), "create");
    assert_eq!(parameters["parent_id"], "book");
    assert!(parameters.get("object_id").is_none());
    assert!(parameters["attachment"][1].get("ref").is_none());
    assert_eq!(prepared.request.files().len(), 2);
    assert_eq!(prepared.file_digests, [image.as_str(), document.as_str()]);
    assert_eq!(prepared.expected.body_digest, blake3::hash(html.as_bytes()).to_hex().as_str());
    assert!(prepared.expected.attachments.is_empty());
    assert!(matches!(
        prepare_multipart_create(&fixture.store, &operation, Path::new("另处/笔记.md")),
        Err(Error::UnverifiedAttachment)
    ));
    operation.change.revision.attachments[0].markdown_targets.push("orphan.png".into());
    assert!(matches!(
        prepare_multipart_create(&fixture.store, &operation, path),
        Err(Error::UnverifiedAttachment)
    ));
}
