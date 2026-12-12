//! Durable evidence from independently verified conditional writes and multipart creates.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;

use super::checkpoint::Archive::VerifiedWrite;
use super::checkpoint::{self, current_operation};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::engine::Detail;
use crate::outbox::{
    ChangeKind, ExpectedReadBack, Observation, Operation, Phase, RemoteDisposition, RemoteRevision,
    SubmissionExpectation, UploadedAttachment, pending_submission,
    verifies_pending_atomic_readback,
};
use crate::store::{Error, Source, Store, valid_digest};
use crate::synology::{Attachment, read_attachment_names, read_attachments};

#[derive(Serialize, Deserialize)]
struct Snapshot {
    remote: RemoteRevision,
    content: ExpectedReadBack,
    metadata: Value,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    attachment_names: BTreeMap<String, String>,
}

/// Save the independently checked target detail and downloaded manifest before outbox confirmation.
pub(super) fn persist_verified(
    store: &Store,
    source: &Source,
    operation_id: Uuid,
    metadata: &Value,
    observation: &Observation,
) -> Result<(), Error> {
    store.require_active(source)?;
    let Some(operation) = current_operation(store, source, operation_id)? else { return Ok(()) };
    if !matches_pending(&operation, observation) {
        return Ok(());
    }
    let mut content = observation.content.clone();
    content.attachments.sort();
    content.attachments.dedup();
    let snapshot = Snapshot {
        remote: observation.remote.clone(),
        content,
        metadata: metadata.clone(),
        attachment_names: if stores_attachment_names(operation.change.kind) {
            observation.attachment_names.clone()
        } else {
            BTreeMap::new()
        },
    };
    snapshot.checked_detail(operation.change.kind).ok_or(Error::InvalidObject)?;
    if stores_attachment_names(operation.change.kind) {
        snapshot.verify_originals(store)?;
    }
    VerifiedWrite.save(store, source, operation_id, &snapshot)
}

/// Recover a verified observation after interruption before confirmation, with or without a reply.
pub(super) fn pending_observation(
    store: &Store,
    source: &Source,
    operation_id: Uuid,
    notebook_id: &str,
    object_id: &str,
) -> Result<Option<Observation>, Error> {
    store.require_active(source)?;
    let Some(snapshot) = VerifiedWrite.read::<Snapshot>(store, source, operation_id)? else {
        return Ok(None);
    };
    let Some(operation) = current_operation(store, source, operation_id)? else { return Ok(None) };
    let observation = snapshot.observation();
    if observation.remote.notebook_id != notebook_id
        || observation.remote.object_id != object_id
        || !matches_pending(&operation, &observation)
    {
        return Ok(None);
    }
    snapshot.checked_detail(operation.change.kind).ok_or(Error::InvalidObject)?;
    if stores_attachment_names(operation.change.kind) {
        match snapshot.verify_originals(store) {
            Err(Error::Io(error)) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result?,
        }
    }
    Ok(Some(observation))
}

pub(super) fn missing_submission_originals(
    store: &Store,
    source: &Source,
    operation_id: Uuid,
    remote: &RemoteRevision,
) -> Result<HashSet<String>, Error> {
    store.require_active(source)?;
    let Some(operation) = current_operation(store, source, operation_id)? else {
        return Ok(HashSet::new());
    };
    let Some((expected, response)) = pending_submission(&operation.phase) else {
        return Ok(HashSet::new());
    };
    let (retained, new_attachment_digests): (_, &[_]) = match expected {
        SubmissionExpectation::Exact(content)
            if targets_bound_edit(&operation, remote)
                && response.is_none_or(|receipt| receipt == remote) =>
        {
            (content, &[])
        }
        SubmissionExpectation::WithAttachments { retained, new_attachment_digests }
            if targets_atomic_edit(&operation, remote)
                && response.is_none_or(|receipt| receipt == remote) =>
        {
            (retained, new_attachment_digests)
        }
        SubmissionExpectation::ReceiptCreateWithAttachments {
            retained,
            new_attachment_digests,
        } if targets_multipart_create(&operation, remote) && response == Some(remote) => {
            (retained, new_attachment_digests)
        }
        _ => return Ok(HashSet::new()),
    };
    let expected = retained
        .attachments
        .iter()
        .map(|file| &file.digest)
        .chain(new_attachment_digests)
        .collect::<HashSet<_>>();
    let mut missing = HashSet::new();
    for digest in expected {
        match store.copy_object(digest, &mut io::sink()) {
            Err(Error::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                missing.insert(digest.clone());
            }
            result => result?,
        }
    }
    Ok(missing)
}

/// Rebuild the actual destination detail from the exact confirmed outbox revision.
pub(super) fn load(
    store: &Store,
    source: &Source,
    operation: &Operation,
) -> Result<Option<Detail>, Error> {
    let Phase::Confirmed { remote, content } = &operation.phase else { return Ok(None) };
    if !(targets_move(operation, remote)
        || targets_bound_edit(operation, remote)
        || targets_multipart_create(operation, remote))
    {
        return Ok(None);
    }
    store.require_active(source)?;
    let Some(snapshot) = VerifiedWrite.read::<Snapshot>(store, source, operation.id)? else {
        return Ok(None);
    };
    if snapshot.remote != *remote
        || snapshot.content != *content
        || current_operation(store, source, operation.id)?.as_ref() != Some(operation)
    {
        return Ok(None);
    }
    let (html, attachments) =
        snapshot.checked_detail(operation.change.kind).ok_or(Error::InvalidObject)?;
    if !operation.change.revision.attachments.is_empty()
        && operation.uploaded_attachments.is_empty()
        && !snapshot.matches_confirmed_uploads(operation)
    {
        return Err(Error::InvalidObject);
    }
    Ok(Some(Detail {
        listing: checkpoint::listing(remote, content),
        html: html.to_owned(),
        metadata: snapshot.metadata,
        attachments: attachments.into_iter().map(Into::into).collect(),
    }))
}

fn matches_pending(operation: &Operation, observation: &Observation) -> bool {
    match operation.change.kind {
        ChangeKind::Move => {
            targets_move(operation, &observation.remote)
                && matches_pending_exact(operation, observation)
        }
        ChangeKind::Edit | ChangeKind::Rename => {
            targets_bound_edit(operation, &observation.remote)
                && (matches_pending_exact(operation, observation)
                    || (targets_atomic_edit(operation, &observation.remote)
                        && verifies_pending_atomic_readback(operation, observation)))
        }
        ChangeKind::Create => {
            targets_multipart_create(operation, &observation.remote)
                && matches!(pending_submission(&operation.phase),
                    Some((SubmissionExpectation::ReceiptCreateWithAttachments { .. }, Some(receipt))) if *receipt == observation.remote)
                && verifies_pending_atomic_readback(operation, observation)
        }
        _ => false,
    }
}

fn matches_pending_exact(operation: &Operation, observation: &Observation) -> bool {
    let Some((SubmissionExpectation::Exact(expected), response)) =
        pending_submission(&operation.phase)
    else {
        return false;
    };
    let remote = &observation.remote;
    let mut content = observation.content.clone();
    content.attachments.sort();
    content.attachments.dedup();
    &content == expected
        && content.notebook_id == remote.notebook_id
        && content.disposition == RemoteDisposition::Active
        && response.is_none_or(|response| response == remote)
}

fn targets_move(operation: &Operation, remote: &RemoteRevision) -> bool {
    let (Some(base), Some(approval)) = (&operation.change.base, &operation.move_approval) else {
        return false;
    };
    operation.change.kind == ChangeKind::Move
        && operation.change.revision.attachments.is_empty()
        && operation.uploaded_attachments.is_empty()
        && base.notebook_id == approval.origin.notebook_id
        && base.notebook_id != remote.notebook_id
        && base.object_id == remote.object_id
        && operation.change.notebook_id == approval.destination.notebook_id
        && remote.notebook_id == approval.destination.notebook_id
        && !remote.version.is_empty()
}

fn targets_atomic_edit(operation: &Operation, remote: &RemoteRevision) -> bool {
    operation.change.kind == ChangeKind::Edit
        && !operation.change.revision.attachments.is_empty()
        && operation.uploaded_attachments.is_empty()
        && targets_bound_edit(operation, remote)
}

fn targets_bound_edit(operation: &Operation, remote: &RemoteRevision) -> bool {
    let Some(base) = &operation.change.base else { return false };
    matches!(operation.change.kind, ChangeKind::Edit | ChangeKind::Rename)
        && base.object_id == remote.object_id
        && base.notebook_id == remote.notebook_id
        && operation.change.notebook_id == remote.notebook_id
        && base.version != remote.version
        && !remote.version.is_empty()
}

fn targets_multipart_create(operation: &Operation, remote: &RemoteRevision) -> bool {
    operation.change.kind == ChangeKind::Create
        && operation.change.base.is_none()
        && !operation.change.revision.attachments.is_empty()
        && operation.uploaded_attachments.is_empty()
        && operation.change.notebook_id == remote.notebook_id
        && !remote.object_id.is_empty()
        && !remote.version.is_empty()
}

fn stores_attachment_names(kind: ChangeKind) -> bool {
    matches!(kind, ChangeKind::Create | ChangeKind::Edit | ChangeKind::Rename)
}

impl Snapshot {
    fn observation(&self) -> Observation {
        Observation {
            remote: self.remote.clone(),
            content: self.content.clone(),
            located_by_operation: None,
            attachment_names: self.attachment_names.clone(),
        }
    }

    fn verify_originals(&self, store: &Store) -> Result<(), Error> {
        let digests =
            self.content.attachments.iter().map(|file| &file.digest).collect::<HashSet<_>>();
        for digest in digests {
            store.copy_object(digest, &mut io::sink())?;
        }
        Ok(())
    }

    fn matches_confirmed_uploads(&self, operation: &Operation) -> bool {
        let mut occupied = HashSet::new();
        operation.change.revision.attachments.iter().enumerate().all(|(index, part)| {
            let Some(uploaded) = operation.confirmed_atomic_upload(index) else { return false };
            let name_matches = match self.attachment_names.get(&uploaded.file_id) {
                Some(name) => name == &part.name,
                None => operation.change.kind == ChangeKind::Edit,
            };
            occupied.insert(&uploaded.file_id)
                && (!part.markdown_targets.is_empty() || name_matches)
        })
    }

    fn checked_detail(&self, kind: ChangeKind) -> Option<(&str, Vec<Attachment>)> {
        let html = checkpoint::checked_html(&self.remote, &self.content, &self.metadata)?;
        if stores_attachment_names(kind)
            && read_attachment_names(&self.metadata).ok()? != self.attachment_names
        {
            return None;
        }
        let attachments = read_attachments(&self.metadata).ok()?;
        if let (Some(_), Some(alternate)) =
            (self.metadata.get("attachment"), self.metadata.get("attachments"))
        {
            let mut other = read_attachments(&json!({"attachments": alternate})).ok()?;
            let mut primary = attachments.clone();
            let by_identity = |left: &Attachment, right: &Attachment| {
                (&left.file_id, &left.reference).cmp(&(&right.file_id, &right.reference))
            };
            primary.sort_by(by_identity);
            other.sort_by(by_identity);
            if primary != other {
                return None;
            }
        }
        manifest_matches(&attachments, &self.content.attachments).then_some((html, attachments))
    }
}

fn manifest_matches(attachments: &[Attachment], expected: &[UploadedAttachment]) -> bool {
    if attachments.len() != expected.len() {
        return false;
    }
    let mut digests = HashMap::new();
    let mut identities = HashSet::new();
    for file in expected {
        if !valid_digest(&file.digest)
            || !identities.insert((&file.file_id, &file.reference))
            || digests
                .insert(&file.file_id, &file.digest)
                .is_some_and(|digest| digest != &file.digest)
        {
            return false;
        }
    }
    attachments.iter().all(|file| identities.remove(&(&file.file_id, &file.reference)))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use notora_core::{NoteId, Workspace};
    use serde_json::json;

    use super::*;
    use crate::outbox::{
        Change, ChangeKind, ExpectedReadBack, MoveApproval, Outbox, Phase, RemoteDisposition,
        RemoteRevision, SavedRevision, UploadedAttachment,
    };
    use crate::store::Mapping;

    const ORIGIN: &str = "origin-notebook";
    const DESTINATION: &str = "destination-notebook";
    const OBJECT: &str = "stable-object";
    const VERSION: &str = "opaque-revision";
    const TITLE: &str = "  跨映射移动  ";
    const HTML: &str = r#"<p>正文<img src="syno://picture.png"></p>"#;

    struct Fixture {
        _directory: tempfile::TempDir,
        workspace: Workspace,
        store: Store,
        source: Source,
        operation_id: Uuid,
        observation: Observation,
    }

    impl Fixture {
        fn new() -> Self {
            let directory = tempfile::tempdir().expect("创建工作区目录");
            let workspace = Workspace::open_or_initialize(directory.path()).expect("初始化工作区");
            let store = Store::open(&workspace).expect("打开同步库");
            let source = store.select_source("https://nas.example", "fixture").expect("选择来源");
            let origin = Mapping { notebook_id: ORIGIN.into(), directory: "origin".into() };
            let destination =
                Mapping { notebook_id: DESTINATION.into(), directory: "destination".into() };
            for mapping in [&origin, &destination] {
                fs::create_dir(workspace.root().join(&mapping.directory)).expect("创建映射目录");
                store.save_mapping(&source, mapping).expect("保存映射");
            }
            let base = RemoteRevision {
                notebook_id: ORIGIN.into(),
                object_id: OBJECT.into(),
                version: VERSION.into(),
            };
            let observation = Observation {
                remote: RemoteRevision { notebook_id: DESTINATION.into(), ..base.clone() },
                content: ExpectedReadBack {
                    notebook_id: DESTINATION.into(),
                    title: TITLE.into(),
                    body_digest: blake3::hash(HTML.as_bytes()).to_hex().to_string(),
                    attachments: vec![
                        attachment("picture", "syno://picture.png", b"picture bytes"),
                        attachment("file", "", b"other bytes"),
                    ],
                    disposition: RemoteDisposition::Active,
                },
                located_by_operation: None,
                attachment_names: Default::default(),
            };
            let outbox = Outbox::open(&store).expect("打开队列");
            let operation_id = outbox
                .enqueue_move(
                    &source,
                    NoteId::generate(),
                    Change {
                        kind: ChangeKind::Move,
                        notebook_id: DESTINATION.into(),
                        base: Some(base.clone()),
                        revision: SavedRevision {
                            title: TITLE.trim().into(),
                            markdown_digest: store
                                .put_object(b"existing Markdown")
                                .expect("保存正文"),
                            attachments: vec![],
                        },
                    },
                    MoveApproval {
                        local_path: destination.directory.join("note.md"),
                        origin,
                        destination,
                    },
                )
                .expect("批准移动")
                .id;
            outbox.claim(&source).expect("领取队列").expect("待移动项存在");
            outbox
                .begin_submission(&source, operation_id, Some(&base), observation.content.clone())
                .expect("持久化目标与原版本");
            outbox.require_reconciliation(&source, operation_id).expect("未获得显式版本回执");
            Self { _directory: directory, workspace, store, source, operation_id, observation }
        }

        fn persist(&self, metadata: &Value, observation: &Observation) -> Result<(), Error> {
            persist_verified(&self.store, &self.source, self.operation_id, metadata, observation)
        }

        fn recover(&self, notebook_id: &str, object_id: &str) -> Option<Observation> {
            pending_observation(
                &self.store,
                &self.source,
                self.operation_id,
                notebook_id,
                object_id,
            )
            .expect("读取移动快照")
        }
    }

    fn attachment(file_id: &str, reference: &str, bytes: &[u8]) -> UploadedAttachment {
        UploadedAttachment {
            file_id: file_id.into(),
            reference: reference.into(),
            digest: blake3::hash(bytes).to_hex().to_string(),
        }
    }

    fn metadata() -> Value {
        json!({
            "object_id": OBJECT,
            "parent_id": DESTINATION,
            "ver": VERSION,
            "title": TITLE,
            "content": HTML,
            "attachment": [
                {"file_id": "picture", "ref": "syno://picture.png", "name": "same.png",
                 "content_type": "image/png", "size": 13},
                {"file_id": "file", "name": "same.png", "size": 11},
            ],
        })
    }

    fn atomic_edit(original_available: bool) -> (Fixture, Value) {
        use crate::outbox::AttachmentIntent;

        let directory = tempfile::tempdir().expect("创建编辑快照工作区");
        let workspace = Workspace::open_or_initialize(directory.path()).expect("初始化工作区");
        let store = Store::open(&workspace).expect("打开同步库");
        let source = store.select_source("https://nas.example", "fixture").expect("选择来源");
        let base = RemoteRevision {
            notebook_id: ORIGIN.into(),
            object_id: OBJECT.into(),
            version: "1".into(),
        };
        let original = b"two byte-identical original files";
        if original_available {
            store.put_object(original).expect("保存两个同摘要部件的原件");
        }
        let mut retained = ExpectedReadBack {
            notebook_id: ORIGIN.into(),
            title: TITLE.into(),
            body_digest: blake3::hash(HTML.as_bytes()).to_hex().to_string(),
            attachments: vec![],
            disposition: RemoteDisposition::Active,
        };
        let outbox = Outbox::open(&store).expect("打开发送队列");
        let request = outbox
            .enqueue(
                &source,
                NoteId::generate(),
                Change {
                    kind: ChangeKind::Edit,
                    notebook_id: ORIGIN.into(),
                    base: Some(base.clone()),
                    revision: SavedRevision {
                        title: TITLE.into(),
                        markdown_digest: store.put_object(b"edited Markdown").expect("保存正文"),
                        attachments: ["A.pdf", "B.pdf"]
                            .into_iter()
                            .map(|name| AttachmentIntent {
                                name: name.into(),
                                digest: blake3::hash(original).to_hex().to_string(),
                                markdown_targets: vec![],
                                local_path: None,
                            })
                            .collect(),
                    },
                },
            )
            .expect("登记普通附件修改");
        outbox.claim(&source).expect("领取编辑").expect("已排队编辑存在");
        outbox
            .begin_atomic_submission(&source, request.id, Some(&base), retained.clone())
            .expect("保存条件修改的 multipart 预期");
        outbox.require_reconciliation(&source, request.id).expect("等待独立回读");
        retained.attachments =
            vec![attachment("z-file", "", original), attachment("a-file", "", original)];
        let observation = Observation {
            remote: RemoteRevision { version: "2".into(), ..base },
            content: retained,
            attachment_names: [
                ("z-file".into(), "A.pdf".into()),
                ("a-file".into(), "B.pdf".into()),
            ]
            .into(),
            located_by_operation: None,
        };
        let metadata = json!({"object_id": OBJECT, "parent_id": ORIGIN, "ver": 2, "title": TITLE,
            "content": HTML, "attachment": [{"file_id": "a-file", "name": "B.pdf"},
                {"file_id": "z-file", "file_name": "A.pdf"}] });
        (
            Fixture {
                _directory: directory,
                workspace,
                store,
                source,
                operation_id: request.id,
                observation,
            },
            metadata,
        )
    }

    #[test]
    fn resumes_an_atomic_edit_with_verified_names_and_binds_the_exact_snapshot_after_restart() {
        let (fixture, raw) = atomic_edit(true);
        fixture.persist(&raw, &fixture.observation).expect("保存可离线恢复的编辑快照");
        drop(fixture.store);
        let reopened = Store::open(&fixture.workspace).expect("重启同步库");
        let observed =
            pending_observation(&reopened, &fixture.source, fixture.operation_id, ORIGIN, OBJECT)
                .expect("从不可变快照恢复观察")
                .expect("不会再次下载旧版本");
        assert_eq!(observed.attachment_names, fixture.observation.attachment_names);
        let confirmed = Outbox::open(&reopened)
            .expect("再次打开队列")
            .confirm(&fixture.source, fixture.operation_id, observed)
            .expect("确认已核对的编辑");
        assert_eq!(
            confirmed.confirmed_atomic_upload(0).expect("A.pdf 有唯一远端身份").file_id,
            "z-file"
        );
        let detail = load(&reopened, &fixture.source, &confirmed)
            .expect("读取已确认远端原始详情")
            .expect("无网络也能推进本地绑定");
        assert_eq!(detail.metadata, raw);
        assert_eq!(detail.attachments[0].name, "B.pdf");
    }

    #[test]
    fn atomic_edit_cannot_cache_unreconciled_or_unsubstantiated_filename_evidence() {
        let (fixture, mut raw) = atomic_edit(true);
        raw["attachment"][0].as_object_mut().expect("读取附件元数据").remove("name");
        raw["attachment"][1].as_object_mut().expect("读取附件元数据").remove("file_name");
        let mut unnamed = fixture.observation.clone();
        unnamed.attachment_names.clear();
        fixture.persist(&raw, &unnamed).expect("保留歧义待核对");
        assert!(fixture.recover(ORIGIN, OBJECT).is_none());
        assert!(matches!(fixture.persist(&raw, &fixture.observation), Err(Error::InvalidObject)));
        assert!(fixture.recover(ORIGIN, OBJECT).is_none());
    }

    #[test]
    fn atomic_edit_cannot_advertise_a_recoverable_snapshot_without_original_objects() {
        let (fixture, raw) = atomic_edit(false);
        assert!(fixture.persist(&raw, &fixture.observation).is_err());
        assert!(fixture.recover(ORIGIN, OBJECT).is_none());
    }

    #[test]
    fn only_missing_approved_atomic_originals_can_be_recovered_from_the_target_note() {
        let (fixture, _) = atomic_edit(false);
        let missing = missing_submission_originals(
            &fixture.store,
            &fixture.source,
            fixture.operation_id,
            &fixture.observation.remote,
        )
        .expect("定位缺失的已批准原件");
        assert_eq!(
            missing,
            HashSet::from([fixture.observation.content.attachments[0].digest.clone()])
        );

        let wrong = RemoteRevision { object_id: "other-note".into(), ..fixture.observation.remote };
        assert!(
            missing_submission_originals(
                &fixture.store,
                &fixture.source,
                fixture.operation_id,
                &wrong
            )
            .expect("没有同一目标的持久计划")
            .is_empty()
        );
    }

    #[test]
    fn recovers_the_verified_move_with_original_attachments_without_another_remote_read() {
        let fixture = Fixture::new();
        fixture.persist(&metadata(), &fixture.observation).expect("保存已验证的移动快照");
        assert!(fixture.recover(ORIGIN, OBJECT).is_none());
        assert!(fixture.recover(DESTINATION, "other-object").is_none());
        drop(fixture.store);

        let reopened = Store::open(&fixture.workspace).expect("重启同步库");
        let observation = pending_observation(
            &reopened,
            &fixture.source,
            fixture.operation_id,
            DESTINATION,
            OBJECT,
        )
        .expect("读取已核实的移动")
        .expect("重启后恢复目标笔记本中的回读数据");
        let mut expected = fixture.observation;
        expected.content.attachments.sort();
        assert_eq!(observation, expected);

        let operation = Outbox::open(&reopened)
            .expect("打开队列")
            .confirm(&fixture.source, fixture.operation_id, observation)
            .expect("用持久化证据确认移动");
        assert!(matches!(operation.phase, Phase::Confirmed { .. }));
        let detail = load(&reopened, &fixture.source, &operation)
            .expect("读取已确认快照")
            .expect("无需再向远端读取旧版本");
        assert_eq!(detail.listing.version, VERSION);
        assert_eq!(detail.listing.notebook_id, DESTINATION);
        assert_eq!(detail.metadata, metadata());
        assert_eq!(detail.html, HTML);
        assert_eq!(detail.attachments.len(), 2);
        assert_eq!(detail.attachments[0].file_id, "picture");
        assert_eq!(detail.attachments[0].reference, "syno://picture.png");
        assert_eq!(detail.attachments[1].file_id, "file");
        assert_eq!(detail.attachments[1].name, detail.attachments[0].name);
    }

    #[test]
    fn rejects_raw_details_that_disagree_with_verified_move_identity_or_media() {
        let fixture = Fixture::new();
        for changed in [
            json!({"parent_id": ORIGIN}),
            json!({"object_id": "other-object"}),
            json!({"ver": 2}),
            json!({"title": "其他标题"}),
            json!({"content": "改过的内容"}),
            json!({"encrypt": true}),
            json!({"recycle": true}),
            json!({"attachment": [{"file_id": "file"}]}),
            json!({"attachment": [{"file_id": "file"}, {"file_id": "file"}]}),
            json!({"attachments": [{"file_id": "unexpected"}]}),
        ] {
            let mut raw = metadata();
            raw.as_object_mut()
                .expect("详情是对象")
                .extend(changed.as_object().expect("更新是对象").clone());
            assert!(matches!(
                fixture.persist(&raw, &fixture.observation),
                Err(Error::InvalidObject)
            ));
            assert!(fixture.recover(DESTINATION, OBJECT).is_none());
        }
    }

    #[test]
    fn preserves_first_verified_read_and_skips_a_manifest_with_different_bytes() {
        let fixture = Fixture::new();
        let mut changed = fixture.observation.clone();
        changed.content.attachments[0].digest = blake3::hash(b"new content").to_hex().to_string();
        fixture.persist(&metadata(), &changed).expect("忽略内容不符的观察");
        assert!(fixture.recover(DESTINATION, OBJECT).is_none());
        fixture.persist(&metadata(), &fixture.observation).expect("保存首次核实快照");
        fixture.persist(&metadata(), &fixture.observation).expect("重复保存同一份证据");

        let mut raw = metadata();
        raw["ver"] = json!("new-version");
        changed = fixture.observation.clone();
        changed.remote.version = "new-version".into();
        assert!(matches!(fixture.persist(&raw, &changed), Err(Error::InvalidObject)));
        assert_eq!(
            fixture.recover(DESTINATION, OBJECT).expect("读取原始快照").remote.version,
            VERSION
        );
    }

    #[test]
    fn rejects_duplicate_media_even_when_the_queue_would_canonicalize_the_observation() {
        let fixture = Fixture::new();
        let mut observed = fixture.observation.clone();
        observed.content.attachments.push(observed.content.attachments[1].clone());
        let mut raw = metadata();
        let attachments = raw["attachment"].as_array_mut().expect("详情含附件清单");
        attachments.push(attachments[1].clone());

        assert!(matches!(fixture.persist(&raw, &observed), Err(Error::InvalidObject)));
        assert!(fixture.recover(DESTINATION, OBJECT).is_none());
    }

    #[test]
    fn older_confirmed_moves_without_snapshots_remain_loadable_by_the_legacy_path() {
        let fixture = Fixture::new();
        let confirmed = Outbox::open(&fixture.store)
            .expect("打开队列")
            .confirm(&fixture.source, fixture.operation_id, fixture.observation.clone())
            .expect("由旧版队列直接确认移动");
        assert!(matches!(confirmed.phase, Phase::Confirmed { .. }));
        assert!(
            load(&fixture.store, &fixture.source, &confirmed)
                .expect("兼容没有快照表的同步库")
                .is_none()
        );

        fixture.persist(&metadata(), &fixture.observation).expect("忽略已确认的旧版记录");
        assert!(fixture.recover(DESTINATION, OBJECT).is_none());
        assert!(load(&fixture.store, &fixture.source, &confirmed).expect("快照仍缺失").is_none());
    }
}
