use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use notora_core::{
    Catalog, CatalogNote, DocumentKind, NoteEncryption, NoteId, TitleInitialization, Workspace,
};
use rusqlite::params;

use super::*;
use crate::engine::{
    Baseline, DetachError, DetachOutcome, LocalAttachmentAlias, Resource, confirm_detach,
};
use crate::outbox::{ExpectedReadBack, RemoteDisposition};
use crate::send_engine::AttachmentCapability;
use crate::store::{Mapping, Source, Store};
use crate::writeback_lifecycle::LifecyclePolicy;

const BOOK: &str = "fixture-notebook";
const NOTES: &str = "会议";

#[test]
fn history_batch_rechecks_approval_queue_and_all_revisions_before_creating() {
    let fixture = Fixture::new();
    fixture.store.remove_mapping(&fixture.source, BOOK).expect("清除子目录映射");
    fixture.store.select_root_mapping(&fixture.source, BOOK).expect("选择笔记本");
    let first = fixture.note("一.md", "一", "第一篇", DocumentKind::Markdown);
    let second = fixture.note("二.md", "二", "第二篇", DocumentKind::Markdown);
    let review = fixture.preview();
    let enqueue = |review, selected: &[NoteId]| {
        enqueue_existing_notes(&fixture.store, &fixture.catalog, &fixture.source, review, selected)
    };
    assert!(enqueue(&review, &[first, second]).is_err());
    fixture
        .store
        .confirm_mappings(&fixture.source, std::slice::from_ref(review.mapping()))
        .expect("确认首次同步");
    fixture.enable_capture();
    let review = fixture.preview();
    fixture.save_indexed(second, "二.md", "预览后修改");
    assert!(enqueue(&review, &[first, second]).is_err());
    assert!(fixture.queued_operations().is_empty());
    let review = fixture.preview();
    assert_eq!(enqueue(&review, &[first]).expect("明确批准").len(), 1);
    assert!(enqueue(&review, &[first, second]).is_err());
    assert_eq!(fixture.queued_operations().len(), 1);
    fixture
        .store
        .set_writeback_enabled(&fixture.source, review.mapping(), false)
        .expect("暂停写回");
    assert!(enqueue(&review, &[second]).is_err());
    assert_eq!(fixture.queued_operations().len(), 1);
}

#[test]
fn root_mapping_captures_root_and_child_notes_without_internal_files_and_reopens_outbox() {
    let fixture = Fixture::new();
    let old_path = "会议/已有笔记.md";
    let old_body = "选择根映射之前的正文";
    let old_note = fixture.note(old_path, "已有笔记", old_body, DocumentKind::Markdown);
    fixture.enable_capture();
    fixture.store.remove_mapping(&fixture.source, BOOK).expect("移除初始子目录映射");
    fixture.store.select_root_mapping(&fixture.source, BOOK).expect("选择工作区根映射");
    let untouched = || fixture.capture(&[observed_save(old_note, old_path, old_body)]);
    assert!(untouched().is_empty(), "新映射默认只读");
    fixture.enable_capture();
    assert!(untouched().is_empty(), "现有的未修改正文仍需单独批准");

    let body = "保存后送往同一本笔记本的正文";
    let mut expected_notes = Vec::new();
    for path in ["根笔记.md", "子目录/笔记.md"] {
        let note = fixture.note(path, "待发送", body, DocumentKind::Markdown);
        let captured = fixture.capture(&[observed_save(note, path, body)]);
        assert!(captured[0].operation.is_ok());
        expected_notes.push(note);
    }
    for path in [".notora/内部.md", "Note Station 资源/内部.md"] {
        let note = fixture.note(path, "内部文件", body, DocumentKind::Markdown);
        assert!(fixture.capture(&[observed_save(note, path, body)]).is_empty());
    }

    let reopened = Store::open(&fixture.workspace).expect("重开工作区以检查操作队列");
    let operations = Outbox::open(&reopened)
        .expect("重开操作队列")
        .operations(&fixture.source)
        .expect("重读根映射产生的操作");
    assert_eq!(operations.len(), expected_notes.len());
    let mapping = fixture.preview();
    for operation in operations {
        assert!(expected_notes.contains(&operation.note_id));
        assert_eq!(operation.change.kind, ChangeKind::Create);
        assert_eq!(operation.change.notebook_id, BOOK);
        assert_eq!(
            operation.create_directory.as_deref(),
            Some(mapping.mapping().directory.as_path())
        );
    }
}

#[test]
fn root_mapping_keeps_internal_attachments_out_of_writeback() {
    let fixture = Fixture::new();
    fixture.store.remove_mapping(&fixture.source, BOOK).expect("移除初始子目录映射");
    fixture.store.select_root_mapping(&fixture.source, BOOK).expect("选择工作区根映射");
    for (name, path, target) in [
        ("元数据", ".notora/private.bin", ".notora/private.bin"),
        ("同步资源", "Note Station 资源/private.bin", "Note%20Station%20资源/private.bin"),
        ("隐藏文件", "子目录/.hidden/private.bin", "子目录/.hidden/private.bin"),
    ] {
        fixture.write(path, "保留文件的字节");
        let markdown = format!("[文件]({target})");
        let note = fixture.note(&format!("{name}.md"), name, &markdown, DocumentKind::Markdown);
        assert_eq!(
            entry(&fixture.preview(), note).state,
            ReviewState::Skipped(SkipReason::UnsafePath)
        );
    }
}

#[test]
fn reviewed_copy_queues_an_independent_create_with_both_kinds_of_attachment() {
    let fixture = Fixture::new();
    let path = "会议/原笔记.md";
    let original = fixture.bound_note(path, "原笔记", "共同正文");
    let edited = "本地编辑\n\n![截图](截图.png)\n\n[报告](报告.pdf)\n";
    fixture.write("会议/截图.png", "合成截图");
    fixture.write("会议/报告.pdf", "合成报告");
    fixture.save_indexed(original, path, edited);
    let obsolete = fixture.preview();
    let epoch = fixture.restart_approval();
    assert!(matches!(
        fixture.enqueue_copy(&obsolete, original, AttachmentCapability::Atomic),
        Err(Error::StaleReview)
    ));
    let review = fixture.preview();
    assert!(review.copy_requires_attachments(original));
    let publish =
        |attachment_capability| fixture.enqueue_copy(&review, original, attachment_capability);
    assert!(matches!(
        publish(AttachmentCapability::Unavailable),
        Err(Error::CopyAttachmentsUnavailable)
    ));
    assert!(fixture.queued_operations().is_empty());
    for attachment in ["合成截图", "合成报告"] {
        assert!(!fixture.store.object_is_cached(&digest(attachment), attachment.len() as u64));
    }
    assert_eq!(fixture.catalog.active_notes().expect("读本地笔记目录").len(), 1);

    fixture.enqueue(&review, &[original]).expect("队列含原笔记编辑")[0]
        .operation
        .as_ref()
        .expect("原审批入队");
    let old = fixture.queued_operations();
    let copy = publish(AttachmentCapability::Atomic).expect("仅批准另存为新笔记");
    assert_ne!(copy.note_id, original);
    assert_eq!(publish(AttachmentCapability::Atomic).expect("重试复用同一副本"), copy);
    assert_eq!(
        fs::read_to_string(fixture.workspace.root().join(path)).expect("原笔记仍可读"),
        edited
    );
    let operations = fixture.queued_operations();
    assert_eq!(operations.len(), 2);
    assert!(operations.contains(&old[0]));
    let create = operations
        .iter()
        .find(|operation| operation.note_id == copy.note_id)
        .expect("另一个 NoteId 对应新建操作");
    assert_eq!(create.change.kind, ChangeKind::Create);
    assert!(create.change.base.is_none() && create.can_submit_in_epoch(epoch));
    assert_eq!(
        crate::engine::create_candidate_path(
            &fixture.store,
            &fixture.catalog,
            &fixture.source,
            copy.note_id,
            review.mapping(),
        )
        .expect("副本只作为新建目标核对"),
        Some(copy.relative_path.clone())
    );
    assert_eq!(create.change.revision.attachments.len(), 2);
    assert_eq!(
        create
            .change
            .revision
            .attachments
            .iter()
            .filter(|asset| asset.markdown_targets.is_empty())
            .count(),
        1
    );
    assert!(
        crate::outbound_projection::prepare_multipart_create(
            &fixture.store,
            create,
            &copy.relative_path
        )
        .is_ok()
    );
    assert!(fixture.capture(&[SavedObservation::Watcher(copy.relative_path)]).is_empty());
}

#[test]
fn a_published_copy_can_be_reviewed_again_after_its_approval_expires() {
    let fixture = Fixture::new();
    let path = "会议/原笔记.md";
    let original = fixture.bound_note(path, "原笔记", "共同正文");
    fixture.restart_approval();
    fixture.write("会议/材料.pdf", "第一份原件");
    fixture.save_indexed(original, path, "已批准正文\n\n[材料](材料.pdf)\n");
    let copy = fixture
        .enqueue_copy(&fixture.preview(), original, AttachmentCapability::Atomic)
        .expect("另存独立副本");
    assert_eq!(
        entry(&fixture.preview(), copy.note_id).state,
        ReviewState::Skipped(SkipReason::LocalConflictCopy)
    );
    let first = fixture.queued_operations().remove(0);
    let epoch = fixture.restart_approval();
    let asset = &first.change.revision.attachments[0];
    let file = fixture.workspace.root().join(asset.local_path.as_ref().expect("副本附件路径"));
    fs::write(&file, "第二份原件").expect("审批过期后将副本附件换成同样大小的文件");
    assert!(matches!(
        fixture.enqueue_copy(&fixture.preview(), original, AttachmentCapability::Atomic),
        Err(Error::CopyReviewRequired)
    ));
    assert_eq!(fixture.queued_operations(), std::slice::from_ref(&first));

    fixture.save_indexed(original, path, "原笔记后来继续编辑");
    assert!(fixture.capture(&[SavedObservation::Watcher(copy.relative_path.clone())]).is_empty());
    fs::remove_file(&file).expect("模拟备份只保留同步存档，缺失副本的附件缓存");
    let archive = fixture.workspace.metadata_directory().join("sync/objects").join(&asset.digest);
    fs::write(&archive, "第二份原件").expect("模拟同长度的归档损坏");
    assert_eq!(
        entry(&fixture.preview(), copy.note_id).state,
        ReviewState::Skipped(SkipReason::CopyAttachmentArchiveUnavailable)
    );
    fs::write(archive, "第一份原件").expect("恢复正确的合成归档");
    let recovered = fixture.preview();
    assert!(
        matches!(&entry(&recovered, copy.note_id).state, ReviewState::Changed(change) if change.kind == ReviewChange::Create)
    );
    assert!(!file.exists(), "预览不会恢复附件文件");

    fs::write(&file, "第二份原件").expect("核对后将本机附件换成同样大小的文件");
    let approve = || fixture.enqueue(&recovered, &[copy.note_id]);
    assert!(matches!(approve(), Err(Error::CandidateChanged(note_id)) if note_id == copy.note_id));
    assert_eq!(fs::read_to_string(&file).expect("保留替换后的本机文件"), "第二份原件");
    fs::remove_file(&file).expect("再次模拟只缺少本机缓存");
    let selection = approve().expect("重新逐项批准原副本");
    assert_eq!(fs::read_to_string(&file).expect("确认时从存档补回原件"), "第一份原件");
    assert_eq!(*selection[0].operation.as_ref().expect("恢复原新建意图"), first.id);
    let operation = fixture.queued_operations().remove(0);
    assert_eq!(operation.change, first.change);
    assert!(operation.can_submit_in_epoch(epoch));
    assert_eq!(fixture.queued_operations().len(), 1);
    assert_eq!(
        fs::read_to_string(fixture.workspace.root().join(path)).expect("原笔记仍可读"),
        "原笔记后来继续编辑"
    );
}

#[test]
fn a_copy_saved_before_queue_failure_can_be_recovered_in_its_original_mapping() {
    check_copy_recovery("INSERT ON outbox_operations", 0);
}

#[test]
fn a_copy_saved_before_the_publication_marker_can_still_be_queued_after_restart() {
    check_copy_recovery("UPDATE OF completed ON local_conflict_copies", 1);
}

fn check_copy_recovery(interrupted_statement: &str, publications_to_recover: usize) {
    let fixture = Fixture::new();
    let path = "会议/原笔记.md";
    let original = fixture.bound_note(path, "原笔记", "共同正文");
    fixture.restart_approval();
    fixture.save_indexed(original, path, "选中另存的正文");
    fixture.outbox();
    fixture
        .store
        .connection()
        .execute_batch(&format!(
            "CREATE TRIGGER stop_before_queue BEFORE {interrupted_statement}
             BEGIN SELECT RAISE(ABORT, 'interrupted before queue'); END;",
        ))
        .expect("在新建意图提交前模拟中断");
    let review = fixture.preview();
    assert!(matches!(
        fixture.enqueue_copy(&review, original, AttachmentCapability::Unavailable),
        Err(Error::Queue(_) | Error::Copy(_))
    ));
    let copy = fixture
        .catalog
        .active_notes()
        .expect("查找已落盘副本")
        .into_iter()
        .find(|note| note.note_id != original)
        .expect("副本正文和目录已经提交");
    assert!(fixture.queued_operations().is_empty());
    fixture
        .store
        .connection()
        .execute_batch("DROP TRIGGER stop_before_queue;")
        .expect("恢复发送队列的写入");
    let reopened = Store::open(&fixture.workspace).expect("重开同步存储");
    assert_eq!(
        crate::engine::recover_published(&fixture.workspace, &fixture.catalog)
            .expect("重开工作区时完成已发布的副本"),
        publications_to_recover
    );
    assert!(matches!(
        enqueue_reviewed_copy(
            &reopened,
            &fixture.catalog,
            &fixture.source,
            &fixture.preview(),
            original,
            AttachmentCapability::Unavailable,
        ),
        Err(Error::CopyReviewRequired)
    ));
    assert!(fixture.queued_operations().is_empty());
    fixture.save_indexed(original, path, "原笔记继续编辑");

    let mapping = review.mapping();
    let other = Mapping { notebook_id: "replacement".into(), ..mapping.clone() };
    reopened.remove_mapping(&fixture.source, BOOK).expect("解除原映射");
    reopened.save_mapping(&fixture.source, &other).expect("将相同目录映射到另一笔记本");
    let different = preview(&reopened, &fixture.catalog, &fixture.source, &other.notebook_id)
        .expect("检查新映射是否能审批旧副本");
    assert!(!entry(&different, copy.note_id).is_copy_reapproval());
    reopened.remove_mapping(&fixture.source, &other.notebook_id).expect("解除替代映射");
    reopened.save_mapping(&fixture.source, mapping).expect("恢复原映射");
    reopened.set_writeback_enabled(&fixture.source, mapping, true).expect("启用原映射写入");
    assert!(fixture.capture(&[SavedObservation::Watcher(copy.relative_path)]).is_empty());

    let recovered =
        preview(&reopened, &fixture.catalog, &fixture.source, BOOK).expect("预览已落盘副本");
    assert!(
        entry(&recovered, copy.note_id).is_unqueued_copy(),
        "应允许单独确认已落盘但未入队的副本"
    );
    let approved = enqueue_selection(
        &reopened,
        &fixture.catalog,
        &fixture.source,
        &recovered,
        &[copy.note_id],
    )
    .expect("确认已落盘的副本");
    assert!(approved[0].operation.is_ok());
    let queue = fixture.queued_operations();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].note_id, copy.note_id);
    assert_eq!(queue[0].change.revision.markdown_digest, digest("选中另存的正文"));
}

#[test]
fn restored_drafts_need_a_current_item_review_without_blocking_other_notes() {
    let fixture = Fixture::new();
    let path = "会议/等待重新审批.md";
    let note = fixture.bound_note(path, "等待审批", "共同正文");
    let old_epoch = fixture.restart_approval();
    let prepared = fixture.save_and_capture(note, path, "旧的准备正文");
    assert!(prepared[0].operation.is_ok());
    let queue = fixture.outbox();
    let first = queue.claim(&fixture.source).expect("读取队列").expect("领取旧保存");
    assert!(fixture.save_and_capture(note, path, "旧的后续正文")[0].operation.is_ok());
    let old_review = fixture.preview();
    let new_epoch = fixture.restart_approval();
    assert_ne!(old_epoch, new_epoch);
    fixture.save_indexed(note, path, "恢复后新正文");
    let other_path = "会议/独立笔记.md";
    let other = fixture.note(other_path, "独立笔记", "另一篇新保存", DocumentKind::Markdown);

    let automatic = fixture.capture(&[
        observed_save(note, path, "恢复后新正文"),
        observed_save(other, other_path, "另一篇新保存"),
    ]);
    assert_eq!(automatic.iter().map(|selection| selection.note_id).collect::<Vec<_>>(), [other]);
    assert!(automatic[0].operation.is_ok());
    assert!(matches!(fixture.enqueue(&old_review, &[note]), Err(Error::StaleReview)));
    assert!(
        !fixture
            .queued_operations()
            .iter()
            .find(|operation| operation.id == first.id)
            .expect("保留旧条目")
            .can_submit_in_epoch(new_epoch)
    );

    let refreshed = fixture.preview();
    let approved = fixture.enqueue(&refreshed, &[note]).expect("使用当前预览逐项审批");
    assert!(approved[0].operation.is_ok());
    let operations = fixture.queued_operations();
    let [draft] =
        operations.iter().filter(|operation| operation.note_id == note).collect::<Vec<_>>()[..]
    else {
        panic!("新审批替换同一笔记尚未发送的旧正文历史");
    };
    assert_eq!(draft.phase, Phase::Queued);
    assert!(draft.can_submit_in_epoch(new_epoch));
    assert_eq!(draft.change.revision.markdown_digest, digest("恢复后新正文"));
}

#[test]
fn restored_in_flight_edit_keeps_its_identity_and_accepts_a_current_successor() {
    let fixture = Fixture::new();
    let path = "会议/发送进行中.md";
    let note = fixture.bound_note(path, "发送进行中", "共同正文");
    fixture.restart_approval();
    assert!(fixture.save_and_capture(note, path, "已发正文")[0].operation.is_ok());
    let queue = fixture.outbox();
    let preparing = queue.claim(&fixture.source).expect("读取队列").expect("领取已审批保存");
    let expected = expected_readback("发送进行中", digest("已发 HTML"));
    let submitting = queue
        .begin_submission(&fixture.source, preparing.id, preparing.change.base.as_ref(), expected)
        .expect("初次提交进入在途状态");
    let epoch = fixture.restart_approval();
    let captured = fixture.save_and_capture(note, path, "恢复后保存");
    assert_eq!(captured.len(), 1);
    let operations = fixture.queued_operations();
    assert_eq!(operations.len(), 2);
    assert_eq!(operations[0], submitting);
    assert!(operations[1].can_submit_in_epoch(epoch));
    assert_eq!(operations[1].change.revision.markdown_digest, digest("恢复后保存"));
    assert!(queue.claim(&fixture.source).expect("读取队列").is_none());
}

#[test]
fn restoring_local_content_to_baseline_does_not_withdraw_an_unreviewed_old_intent() {
    let fixture = Fixture::new();
    let path = "会议/回到共同正文.md";
    let note = fixture.bound_note(path, "恢复正文", "共同正文");
    fixture.restart_approval();
    assert!(fixture.save_and_capture(note, path, "恢复前排队正文")[0].operation.is_ok());
    let original = fixture.queued_operations();
    fixture.restart_approval();
    assert!(fixture.save_and_capture(note, path, "共同正文").is_empty());
    assert_eq!(fixture.queued_operations(), original);
}

#[test]
fn approving_the_same_saved_bytes_can_refresh_a_legacy_draft() {
    let fixture = Fixture::new();
    let path = "会议/旧版草稿.md";
    let body = "旧版排队正文";
    let note = fixture.bound_note(path, "旧版草稿", "共同正文");
    fixture.enable_capture();
    let captured = fixture.save_and_capture(note, path, body);
    let original = *captured[0].operation.as_ref().expect("旧版操作已入队");
    let epoch = fixture.restart_approval();

    let approved =
        fixture.enqueue(&fixture.preview(), &[note]).expect("用户重新审批相同的正文版本");
    assert_eq!(*approved[0].operation.as_ref().expect("重批成功"), original);
    let operations = fixture.queued_operations();
    assert_eq!(operations.len(), 1);
    assert!(operations[0].can_submit_in_epoch(epoch));
}

#[test]
fn recovery_cannot_reset_a_preparing_edit_that_already_uploaded_an_attachment() {
    let fixture = Fixture::new();
    let path = "会议/上传中断.md";
    let local = "保存 [文档](原件.pdf)";
    let note = fixture.bound_note(path, "上传中断", "共同正文");
    fixture.restart_approval();
    fixture.write("会议/原件.pdf", "PDF fixture");
    let staged = fixture.save_and_capture(note, path, local);
    assert!(staged[0].operation.is_ok());
    let queue = fixture.outbox();
    let pending = queue.claim(&fixture.source).expect("读取队列").expect("领取附件操作");
    queue.begin_attachment(&fixture.source, pending.id).expect("附件开始上传");
    let uploaded = crate::outbox::UploadedAttachment {
        file_id: "uploaded".into(),
        reference: "file-ref".into(),
        digest: pending.change.revision.attachments[0].digest.clone(),
    };
    let preparing =
        queue.attachment_sent(&fixture.source, pending.id, uploaded).expect("附件已提交");
    let epoch = fixture.restart_approval();

    let approved = fixture.enqueue(&fixture.preview(), &[note]).expect("已上传操作仍可见");
    assert!(matches!(approved[0].operation, Err(outbox::Error::Transition)));
    assert_eq!(fixture.queued_operations().as_slice(), std::slice::from_ref(&preparing));
    assert!(!preparing.can_submit_in_epoch(epoch));
}

#[test]
fn enabling_keeps_existing_differences_local_until_a_new_save_or_manual_selection() {
    let fixture = Fixture::new();
    let bound_path = "会议/上一版.md";
    let unbound_path = "会议/原有笔记.md";
    let bound = fixture.bound_note(bound_path, "已有编辑", "共同正文");
    let unbound = fixture.note(unbound_path, "已有笔记", "历史笔记", DocumentKind::Markdown);
    fixture.save_indexed(bound, bound_path, "已有修改");
    fixture.enable_capture();

    let observations = [
        observed_save(bound, bound_path, "已有修改"),
        SavedObservation::Watcher(unbound_path.into()),
    ];
    assert!(fixture.capture(&observations).is_empty());
    assert!(fixture.queued_operations().is_empty());

    let reviewed = fixture.preview();
    let selected = fixture.enqueue(&reviewed, &[unbound]).expect("用户仍可明确选择启用前的笔记");
    assert!(selected[0].operation.is_ok());

    fixture.save_indexed(bound, bound_path, "启用后保存");
    let captured = fixture.watch(bound_path);
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].note_id, bound);
    assert!(captured[0].operation.is_ok());
    assert_eq!(fixture.queued_operations().len(), 2);
}

#[test]
fn observed_batch_queues_each_new_save_once_and_filters_pull_echo() {
    let fixture = Fixture::new();
    let first_path = "会议/跟踪.md";
    let first = fixture.bound_note(first_path, "跟踪", "拉取正文");
    let second_mapping =
        Mapping { notebook_id: "second-notebook".into(), directory: "项目".into() };
    fixture.store.save_mapping(&fixture.source, &second_mapping).expect("登记第二映射");
    fixture.enable_capture();
    enable_observed_writeback(&fixture.store, &fixture.catalog, &fixture.source, &second_mapping)
        .expect("开启第二映射");
    assert!(
        fixture
            .capture(&[
                SavedObservation::Watcher(first_path.into()),
                observed_save(first, first_path, "拉取正文"),
            ])
            .is_empty()
    );

    fixture.save_indexed(first, first_path, "已保存编辑");
    let second_path = "项目/新增.md";
    let second = fixture.note(second_path, "新增", "本地新增", DocumentKind::Markdown);
    let observations = [
        observed_save(first, first_path, "已保存编辑"),
        SavedObservation::Watcher(first_path.into()),
        SavedObservation::Watcher(second_path.into()),
    ];
    let captured = fixture.capture(&observations);
    assert_eq!(
        captured.iter().map(|selection| selection.note_id).collect::<Vec<_>>(),
        [first, second]
    );
    assert!(captured.iter().all(|selection| selection.operation.is_ok()));
    assert!(fixture.capture(&observations).is_empty());
    assert_eq!(fixture.queued_operations().len(), 2);
}

#[test]
fn stale_editor_identity_or_digest_and_watch_events_ahead_of_index_are_ignored() {
    let fixture = Fixture::new();
    let path = "会议/尚未更新索引.md";
    let note = fixture.bound_note(path, "索引", "旧内容");
    fixture.enable_capture();
    fixture.write(path, "新内容");

    assert!(
        fixture
            .capture(&[
                observed_save(note, path, "旧内容"),
                observed_save(NoteId::generate(), path, "新内容"),
                observed_save(note, "会议/错误路径.md", "新内容"),
                SavedObservation::Watcher(path.into()),
            ])
            .is_empty()
    );

    let captured = fixture.capture(&[observed_save(note, path, "新内容")]);
    assert_eq!(captured.len(), 1, "编辑器已保存摘要可独立于索引验证");
    assert!(captured[0].operation.is_ok());
    assert_eq!(fixture.queued_operations()[0].change.revision.markdown_digest, digest("新内容"));
}

#[test]
fn observed_title_queues_only_the_current_catalog_revision_once() {
    let fixture = Fixture::new();
    let path = "会议/独立标题.md";
    let body = "保留正文";
    let note = fixture.bound_note(path, "原有标题", body);
    fixture.enable_capture();
    let stale = fixture.save_title(note, path, "第一次改名");
    let current = fixture.save_title(note, path, "第二次改名");
    let SavedObservation::Title { title_revision, .. } = current else {
        panic!("目录中的标题修订可供观察");
    };
    assert!(
        fixture
            .capture(&[
                stale,
                SavedObservation::Title {
                    note_id: NoteId::generate(),
                    relative_path: path.into(),
                    title_revision
                },
                SavedObservation::Title {
                    note_id: note,
                    relative_path: "会议/不同路径.md".into(),
                    title_revision
                },
            ])
            .is_empty()
    );
    let captured = fixture.capture(std::slice::from_ref(&current));
    assert_eq!(captured.len(), 1);
    assert!(captured[0].operation.is_ok());
    assert!(fixture.capture(&[current]).is_empty());

    let operations = fixture.queued_operations();
    assert_eq!(operations.len(), 1);
    assert_eq!(operations[0].change.kind, ChangeKind::Rename);
    assert_eq!(operations[0].change.revision.title, "第二次改名");
    assert_eq!(operations[0].change.revision.markdown_digest, digest(body));
}

#[test]
fn observed_title_bound_rename_uses_the_path_committed_by_the_title_command() {
    use notora_core::{NoteCommand, UpdateNoteTitleRequest, execute_note_command};

    let fixture = Fixture::new();
    let old_path = "会议/原有标题.md";
    let note = fixture.bound_note(old_path, "原有标题", "保持正文");
    fixture.enable_capture();
    let original =
        fixture.catalog.note_editor_metadata(note).expect("读取元数据").expect("活动笔记");
    let renamed = execute_note_command(
        &fixture.workspace,
        &fixture.catalog,
        NoteCommand::UpdateTitle(UpdateNoteTitleRequest {
            note_id: note,
            title: "新标题".into(),
            expected_title_revision: original.title_revision,
        }),
    )
    .expect("标题命令同时提交新文件路径");
    let metadata =
        fixture.catalog.note_editor_metadata(note).expect("读取新标题修订").expect("活动笔记");
    assert_eq!(renamed.note.relative_path, Path::new("会议/新标题.md"));
    assert!(
        fixture
            .capture(&[SavedObservation::Title {
                note_id: note,
                relative_path: old_path.into(),
                title_revision: metadata.title_revision,
            }])
            .is_empty()
    );

    let captured = fixture.capture(&[SavedObservation::Title {
        note_id: note,
        relative_path: renamed.note.relative_path,
        title_revision: metadata.title_revision,
    }]);
    assert_eq!(captured.len(), 1);
    assert!(captured[0].operation.is_ok());
    let operations = fixture.queued_operations();
    assert_eq!(operations[0].change.kind, ChangeKind::Rename);
    assert_eq!(operations[0].change.revision.title, "新标题");
}

#[test]
fn observed_title_waits_until_the_index_confirms_the_disk_body() {
    let fixture = Fixture::new();
    let path = "会议/外部同时保存.md";
    let note = fixture.bound_note(path, "原有标题", "正文 AAAA");
    fixture.enable_capture();
    fixture.write(path, "正文 BBBB");
    let observation = fixture.save_title(note, path, "另存标题");
    assert!(fixture.capture(std::slice::from_ref(&observation)).is_empty());
    assert!(fixture.queued_operations().is_empty());

    fixture.save_indexed(note, path, "正文 BBBB");
    let captured = fixture.capture(&[observation]);
    assert_eq!(captured.len(), 1);
    assert!(captured[0].operation.is_ok());
    let operations = fixture.queued_operations();
    assert_eq!(operations[0].change.kind, ChangeKind::Edit);
    assert_eq!(operations[0].change.revision.title, "另存标题");
    assert_eq!(operations[0].change.revision.markdown_digest, digest("正文 BBBB"));
}

#[test]
fn observed_title_reversion_withdraws_only_a_proven_title_change() {
    let fixture = Fixture::new();
    let path = "会议/恢复标题.md";
    let note = fixture.bound_note(path, "共同标题", "共同正文");
    fixture.enable_capture();
    let renamed = fixture.save_title(note, path, "临时标题");
    let captured = fixture.capture(std::slice::from_ref(&renamed));
    assert_eq!(captured.len(), 1);
    let operation_id = *captured[0].operation.as_ref().expect("标题改动已排队");
    let restored = fixture.save_title(note, path, "共同标题");
    assert!(fixture.capture(&[renamed, SavedObservation::Watcher(path.into())]).is_empty());
    assert_eq!(fixture.queued_operations()[0].id, operation_id);

    let withdrawn = fixture.capture(&[restored]);
    assert_eq!(withdrawn.len(), 1);
    assert_eq!(*withdrawn[0].operation.as_ref().expect("撤回未发送标题修改"), operation_id);
    assert!(fixture.queued_operations().is_empty());
}

#[test]
fn observations_leave_read_only_and_paused_mappings_idle() {
    let fixture = Fixture::new();
    let path = "会议/暂停.md";
    let note = fixture.bound_note(path, "暂停", "共同正文");
    fixture.save_indexed(note, path, "尚未开启");
    assert!(fixture.watch(path).is_empty());

    fixture.enable_capture();
    fixture
        .store
        .set_writeback_enabled(&fixture.source, fixture.preview().mapping(), false)
        .expect("暂停映射");
    assert!(fixture.save_and_capture(note, path, "暂停时保存").is_empty());
    assert!(fixture.queued_operations().is_empty());
    fixture.enable_capture();
    assert!(fixture.watch(path).is_empty());
}

#[test]
fn queued_save_can_return_to_the_revision_excluded_at_enablement() {
    let fixture = Fixture::new();
    let path = "会议/继续编辑.md";
    let note = fixture.bound_note(path, "继续编辑", "共同正文");
    fixture.save_indexed(note, path, "启用前草稿");
    fixture.enable_capture();
    let queued = fixture.save_and_capture(note, path, "下一次保存");
    let id = *queued[0].operation.as_ref().expect("保存已入队");
    let reverted = fixture.save_and_capture(note, path, "启用前草稿");
    assert_eq!(reverted.len(), 1);
    assert_eq!(*reverted[0].operation.as_ref().expect("以最后保存版本合并"), id);
    let operations = fixture.queued_operations();
    assert_eq!(operations.len(), 1);
    assert_eq!(operations[0].change.revision.markdown_digest, digest("启用前草稿"));
}

#[test]
fn withdrawing_a_later_save_does_not_restore_the_enabling_time_exclusion() {
    let fixture = Fixture::new();
    let path = "会议/再次编辑.md";
    let baseline = "共同正文";
    let excluded = "启用前草稿";
    let changed = "下一次保存";
    let note = fixture.bound_note(path, "再次编辑", baseline);
    fixture.save_indexed(note, path, excluded);
    fixture.enable_capture();
    assert!(fixture.capture(&[observed_save(note, path, excluded)]).is_empty());

    assert!(fixture.save_and_capture(note, path, changed)[0].operation.is_ok());
    assert!(fixture.save_and_capture(note, path, baseline)[0].operation.is_ok());
    assert!(fixture.queued_operations().is_empty());

    let reopened = Store::open(&fixture.workspace).expect("重开同步数据库");
    fixture.save_indexed(note, path, excluded);
    let queued = capture_observed(
        &reopened,
        &fixture.catalog,
        &fixture.source,
        &[observed_save(note, path, excluded)],
    )
    .expect("采用重新保存的草稿");
    assert_eq!(queued.len(), 1);
    assert!(queued[0].operation.is_ok());
    let operations = fixture.queued_operations();
    assert_eq!(operations.len(), 1);
    assert_eq!(operations[0].change.revision.markdown_digest, digest(excluded));
}

#[test]
fn interrupted_pull_publication_cannot_enqueue_the_newly_indexed_note() {
    let fixture = Fixture::new();
    let path = "会议/发布中断.md";
    let note = fixture.bound_note(path, "发布中断", "拉取正文");
    fixture
        .store
        .set_writeback_enabled(&fixture.source, fixture.preview().mapping(), true)
        .expect("启用写回");
    let store = &fixture.store;
    let target = store.baselines(&fixture.source).expect("读取准备发布的笔记").remove(0);
    let record = serde_json::json!({ "target": target });
    store
        .connection()
        .execute("DELETE FROM bindings WHERE note_id = ?1", [note.to_string()])
        .expect("模拟尚未提交的基线");
    store
        .connection()
        .execute(
            "INSERT INTO intents VALUES (?1, ?2, ?3)",
            params![fixture.source.id.to_string(), target.object_id, record.to_string()],
        )
        .expect("留存中断的拉取发布意图");

    assert!(fixture.watch(path).is_empty());
    assert!(fixture.queued_operations().is_empty());
}

#[test]
fn notes_bound_to_another_source_are_not_new_notes_for_the_active_account() {
    let fixture = Fixture::new();
    let existing_path = "会议/原账号笔记.md";
    let existing = fixture.bound_note(existing_path, "原账号笔记", "已同步正文");
    fixture.enable_capture();
    let original_save = fixture.save_and_capture(existing, existing_path, "原账号的本地编辑");
    assert_eq!(original_save.len(), 1);
    let original_operation = fixture.queued_operations().remove(0);

    let (other, mapping, review) = fixture.enable_other_account(&fixture.store);
    fixture.save_indexed(existing, existing_path, "切换账号后的又一次本地编辑");

    let fresh_path = "会议/真正的新笔记.md";
    let fresh = fixture.note(fresh_path, "真正的新笔记", "新建正文", DocumentKind::Markdown);
    let captured = capture_observed_in_mapping(
        &fixture.store,
        &fixture.catalog,
        &other,
        &mapping,
        &[
            SavedObservation::Watcher(existing_path.into()),
            SavedObservation::Watcher(fresh_path.into()),
        ],
    )
    .expect("保存观察只处理新账号的候选");
    assert_eq!(captured.iter().map(|result| result.note_id).collect::<Vec<_>>(), [fresh]);
    assert!(captured[0].operation.is_ok());
    assert_eq!(
        entry(&review, existing).state,
        ReviewState::Skipped(SkipReason::DifferentSourceBinding)
    );

    let queue = fixture.outbox();
    let new_operations = queue.operations(&other).expect("读取新账号队列");
    assert_eq!(new_operations.len(), 1);
    assert_eq!(new_operations[0].change.kind, ChangeKind::Create);
    assert_eq!(
        queue.operations(&fixture.source).expect("原账号的修改仍留在原队列"),
        [original_operation]
    );
}

#[test]
fn mapping_captured_with_event_cannot_follow_a_reassigned_directory() {
    let fixture = Fixture::new();
    let original = fixture.preview().mapping().clone();
    let replacement = Mapping { notebook_id: "replacement".into(), ..original.clone() };
    fixture.store.remove_mapping(&fixture.source, &original.notebook_id).expect("移除旧映射");
    fixture.store.save_mapping(&fixture.source, &replacement).expect("原目录映射到其他笔记本");
    fixture.store.set_writeback_enabled(&fixture.source, &replacement, true).expect("开启新映射");
    let path = "会议/保存.md";
    let note = fixture.note(path, "保存", "当前正文", DocumentKind::Markdown);

    let captured = capture_observed_in_mapping(
        &fixture.store,
        &fixture.catalog,
        &fixture.source,
        &original,
        &[observed_save(note, path, "当前正文")],
    )
    .expect("过期映射事件可被忽略");
    assert!(captured.is_empty());
    assert!(fixture.queued_operations().is_empty());
}

#[test]
fn explicit_restore_to_baseline_withdraws_an_unsent_edit() {
    let fixture = Fixture::new();
    let path = "会议/撤回.md";
    let note = fixture.bound_note(path, "撤回", "共同正文");
    fixture.enable_capture();
    let queued = fixture.save_and_capture(note, path, "排队修改");
    let id = *queued[0].operation.as_ref().expect("保存已入队");
    fixture.save_indexed(note, path, "共同正文");
    assert!(fixture.watch(path).is_empty());
    assert_eq!(fixture.queued_operations()[0].id, id);

    let withdrawn = fixture.capture(&[observed_save(note, path, "共同正文")]);
    assert_eq!(withdrawn.len(), 1);
    assert_eq!(*withdrawn[0].operation.as_ref().expect("已撤回未发送修改"), id);
    assert!(fixture.queued_operations().is_empty());
}

#[test]
fn explicit_restore_to_baseline_queues_a_successor_to_an_in_flight_edit() {
    let fixture = Fixture::new();
    let path = "会议/提交后撤回.md";
    let note = fixture.bound_note(path, "提交后撤回", "共同正文");
    fixture.enable_capture();
    let queued = fixture.save_and_capture(note, path, "排队修改");
    let id = *queued[0].operation.as_ref().expect("保存已入队");
    let outbox = fixture.outbox();
    let operation = outbox.claim(&fixture.source).expect("领取排队意图").expect("存在排队意图");
    outbox
        .begin_submission(
            &fixture.source,
            id,
            operation.change.base.as_ref(),
            expected_readback("提交后撤回", digest("模拟提交正文")),
        )
        .expect("意图已进入提交态");
    let restored = fixture.save_and_capture(note, path, "共同正文");
    assert_eq!(restored.len(), 1);
    let operations = fixture.queued_operations();
    assert_eq!(operations.len(), 2);
    assert_eq!(operations[0].id, id);
    assert!(matches!(operations[0].phase, Phase::Submitting { .. }));
    assert_eq!(operations[1].phase, Phase::Queued);
    assert_eq!(operations[1].change.revision.markdown_digest, digest("共同正文"));
}

fn expected_readback(title: &str, body_digest: String) -> ExpectedReadBack {
    ExpectedReadBack {
        notebook_id: BOOK.into(),
        title: title.into(),
        body_digest,
        attachments: vec![],
        disposition: RemoteDisposition::Active,
    }
}

fn observed_save(note_id: NoteId, relative_path: &str, markdown: &str) -> SavedObservation {
    SavedObservation::Editor {
        note_id,
        relative_path: relative_path.into(),
        digest: digest(markdown),
    }
}

#[test]
fn preview_is_read_only_and_queues_exactly_the_selected_notes() {
    let fixture = Fixture::new();
    let created = fixture.note("会议/新增.md", "新增", "本地新建", DocumentKind::Markdown);
    let edited = fixture.bound_note("会议/编辑.md", "编辑", "早期正文");
    let renamed = fixture.bound_note("会议/改名.md", "改名前", "保持正文");
    let unchanged = fixture.bound_note("会议/未变.md", "未变", "共同正文");
    let mindmap = fixture.note("会议/图.mmap.md", "图", "# 图", DocumentKind::Mindmap);
    let attachment =
        fixture.note("会议/附件.md", "附件", "![图](尚未处理.png)", DocumentKind::Markdown);
    let encrypted = fixture.note(
        "会议/加密.md",
        "加密",
        "<!-- textora-encrypted-markdown:v99",
        DocumentKind::Markdown,
    );
    fixture.note("其他/范围外.md", "范围外", "本地正文", DocumentKind::Markdown);
    fixture.note("Note Station 资源/资源.md", "资源", "附件内容", DocumentKind::Markdown);
    fixture.write("会议/编辑.md", "编辑过的正文");
    fixture.catalog.update_note_title(renamed, "改名后").expect("rename metadata");

    let review = fixture.preview();
    for (note_id, expected) in [
        (created, ReviewChange::Create),
        (edited, ReviewChange::Edit),
        (renamed, ReviewChange::Rename),
    ] {
        assert!(
            matches!(&entry(&review, note_id).state, ReviewState::Changed(change) if change.kind == expected)
        );
    }
    assert!(matches!(entry(&review, unchanged).state, ReviewState::Unchanged));
    assert!(matches!(
        entry(&review, mindmap).state,
        ReviewState::Skipped(SkipReason::UnsupportedKind)
    ));
    assert!(matches!(
        entry(&review, attachment).state,
        ReviewState::Skipped(SkipReason::AttachmentReview)
    ));
    assert!(matches!(entry(&review, encrypted).state, ReviewState::Skipped(SkipReason::Encrypted)));
    assert_eq!(review.entries().len(), 7);
    assert!(fixture.store.object(&digest("本地新建")).is_err());
    let queue = fixture.outbox();
    assert!(queue.operations(&fixture.source).expect("read outbox").is_empty());

    let result = fixture.enqueue(&review, &[edited, created]).expect("apply reviewed selection");
    assert_eq!(
        result.iter().map(|selection| selection.note_id).collect::<Vec<_>>(),
        [edited, created]
    );
    assert!(result.iter().all(|selection| selection.operation.is_ok()));
    let queued = queue.operations(&fixture.source).expect("read queued revisions");
    assert_eq!(
        queued.iter().map(|operation| operation.note_id).collect::<Vec<_>>(),
        [edited, created]
    );
    assert_eq!(
        queued[0].change.base.as_ref().expect("edited note keeps remote base").version,
        "远端修订"
    );
    for (operation, body) in queued.iter().zip(["编辑过的正文", "本地新建"]) {
        assert_eq!(
            fixture
                .store
                .object(&operation.change.revision.markdown_digest)
                .expect("load immutable saved revision"),
            body.as_bytes()
        );
    }
}

#[test]
fn confirmation_rejects_changed_files_and_forged_selections_before_enqueuing() {
    let fixture = Fixture::new();
    let first = fixture.note("会议/一.md", "一", "第一份", DocumentKind::Markdown);
    let second = fixture.note("会议/二.md", "二", "第二份", DocumentKind::Markdown);
    let review = fixture.preview();
    let apply = |selection: &[NoteId]| fixture.enqueue(&review, selection);
    assert!(matches!(apply(&[first, first]), Err(Error::InvalidSelection(_))));
    assert!(matches!(apply(&[NoteId::generate()]), Err(Error::InvalidSelection(_))));
    fixture.write("会议/二.md", "第二份已经被修改");
    assert!(
        matches!(apply(&[first, second]), Err(Error::CandidateChanged(changed)) if changed == second)
    );
    assert!(fixture.queued_operations().is_empty());
}

#[test]
fn stages_an_attachment_once_for_repeated_images_and_document_links() {
    let fixture = Fixture::new();
    let note = fixture.note(
        "会议/截图.md",
        "截图",
        "![首次](材料%20A.png) ![又一次](./材料%20A.png) [原件](<材料 A.png>) [普通笔记](另一篇.md)",
        DocumentKind::Markdown,
    );
    fixture.write("会议/材料 A.png", "image fixture bytes");
    let review = fixture.preview();
    assert!(matches!(entry(&review, note).state, ReviewState::Changed(_)));
    assert!(fixture.store.object(&digest("image fixture bytes")).is_err());

    let queued = fixture.enqueue(&review, &[note]).expect("确认快照并排队");
    assert!(queued[0].operation.is_ok());
    let queue = fixture.outbox();
    let operations = queue.operations(&fixture.source).expect("读取附件意图");
    let asset = only(&operations[0].change.revision.attachments);
    assert_eq!(asset.name, "材料 A.png");
    assert_eq!(asset.markdown_targets, ["./材料%20A.png", "材料%20A.png"]);
    assert_eq!(fixture.object(&asset.digest), b"image fixture bytes");
}

#[test]
fn repeated_ordinary_links_queue_one_file_without_inline_destinations() {
    let fixture = Fixture::new();
    let note = fixture.note(
        "会议/材料目录.md",
        "材料目录",
        "[材料](材料%20A.pdf) [下载副本](<./材料 A.pdf>)\n\n[另一篇笔记](另一篇.md) [远端网页](https://example.test/document.pdf)",
        DocumentKind::Markdown,
    );
    fixture.write("会议/材料 A.pdf", "普通附件内容");
    let review = fixture.preview();
    let change = reviewed_change(&review, note);
    let asset = only(&change.attachments);
    assert_eq!(asset.relative_path, Path::new("会议/材料 A.pdf"));
    assert!(asset.markdown_targets.is_empty());
    assert!(fixture.store.object(&digest("普通附件内容")).is_err());

    fixture.enqueue(&review, &[note]).expect("确认并排队普通附件");
    let operations = fixture.queued_operations();
    let asset = only(&operations[0].change.revision.attachments);
    assert_eq!(asset.name, "材料 A.pdf");
    assert_eq!(asset.local_path.as_deref(), Some(Path::new("会议/材料 A.pdf")));
    assert!(asset.markdown_targets.is_empty());
    assert_eq!(fixture.object(&asset.digest), "普通附件内容".as_bytes());
}

#[test]
fn confirmation_rejects_same_size_attachment_edits_before_queueing_any_selection() {
    let fixture = Fixture::new();
    let selected = fixture.note("会议/附件.md", "附件", "[文档](原稿.pdf)", DocumentKind::Markdown);
    let first = fixture.note("会议/先选.md", "先选", "先选择这篇", DocumentKind::Markdown);
    fixture.write("会议/原稿.pdf", "AAAA");
    let review = fixture.preview();
    fixture.write("会议/原稿.pdf", "BBBB");
    let result = fixture.enqueue(&review, &[first, selected]);

    assert!(matches!(result, Err(Error::CandidateChanged(id)) if id == selected));
    assert!(fixture.queued_operations().is_empty());
}

#[test]
fn retained_remote_resources_are_not_queued_as_local_attachments() {
    let fixture = Fixture::new();
    let note = fixture.bound_note("会议/已有.md", "已有", "历史正文");
    let mut base = fixture.baseline();
    base.resources.push(Resource {
        name: "原件.pdf".into(),
        relative_path: "Note Station 资源/已绑定/原件.pdf".into(),
        digest: digest("原件"),
        size: 6,
    });
    fixture.update_binding(note, &base);
    fixture
        .write("会议/已有.md", "修改正文，保留 [原件](../Note%20Station%20资源/已绑定/原件.pdf)");
    let review = fixture.preview();
    assert!(matches!(entry(&review, note).state, ReviewState::Changed(_)));

    fixture.enqueue(&review, &[note]).expect("确认编辑");
    let operations = fixture.queued_operations();
    assert!(operations[0].change.revision.attachments.is_empty());
}

const ALIAS_NOTE_PATH: &str = "会议/已确认.md";
const ALIAS_IMAGE_PATH: &str = "会议/截图 A.png";
const ALIAS_MARKDOWN: &str = "![首处](截图%20A.png) ![再次](./截图%20A.png)";
const ALIAS_CONFIRMED_BYTES: &str = "AAAA";
const ALIAS_UPDATED_BYTES: &str = "BBBB";
const DRAFT_NOTE_PATH: &str = "会议/待发送.md";
const DRAFT_FILE_PATH: &str = "会议/换稿.pdf";
const DRAFT_MARKDOWN: &str = "供审核的[原稿](换稿.pdf)";

#[test]
fn watching_a_new_drafts_attachment_updates_the_same_unsent_create() {
    let fixture = Fixture::new();
    let original = queue_draft_with_attachment(&fixture);
    let observation = SavedObservation::Watcher(DRAFT_FILE_PATH.into());
    fixture.write(DRAFT_FILE_PATH, ALIAS_UPDATED_BYTES);

    let saved = fixture.capture(std::slice::from_ref(&observation));
    let selection = only(&saved);
    assert_eq!(selection.note_id, original.note_id);
    assert_eq!(selection.operation.as_ref().expect("更新原新建"), &original.id);
    let operations = fixture.queued_operations();
    let updated = only(&operations);
    assert_eq!(updated.change.kind, ChangeKind::Create);
    assert_eq!(updated.change.revision.markdown_digest, digest(DRAFT_MARKDOWN));
    assert_eq!(updated.change.revision.attachments[0].digest, digest(ALIAS_UPDATED_BYTES));
    assert_eq!(
        fixture.object(&updated.change.revision.attachments[0].digest),
        ALIAS_UPDATED_BYTES.as_bytes()
    );
    assert!(fixture.capture(&[observation]).is_empty());
}

#[test]
fn watching_a_new_drafts_attachment_during_submission_keeps_the_original_snapshot() {
    use crate::outbox::{Observation, UploadedAttachment};

    let fixture = Fixture::new();
    let original = queue_draft_with_attachment(&fixture);
    let outbox = fixture.outbox();
    outbox.claim(&fixture.source).expect("领取新建操作").expect("有待发送的新建");
    let mut content =
        expected_readback(&original.change.revision.title, digest("<p>供审核的原稿</p>"));
    let submitted = outbox
        .begin_acknowledged_multipart_create(&fixture.source, original.id, content.clone())
        .expect("保存在途 multipart 新建");
    fixture.write(DRAFT_FILE_PATH, ALIAS_UPDATED_BYTES);

    let saved = fixture.watch(DRAFT_FILE_PATH);
    let selection = only(&saved);
    assert_ne!(selection.operation.as_ref().expect("创建后继"), &submitted.id);
    let reopened = Store::open(&fixture.workspace).expect("重开同步库");
    let outbox = Outbox::open(&reopened).expect("从磁盘打开队列");
    let operations = outbox.operations(&fixture.source).expect("读取在途项和后继项");
    let [in_flight, successor] = operations.as_slice() else {
        panic!("保留在途项和后继项")
    };
    assert_eq!(in_flight, &submitted);
    assert_eq!(in_flight.change.revision.attachments[0].digest, digest(ALIAS_CONFIRMED_BYTES));
    assert_eq!(successor.phase, Phase::Queued);
    assert_eq!(successor.change.revision.attachments[0].digest, digest(ALIAS_UPDATED_BYTES));
    assert!(outbox.claim(&fixture.source).expect("检查调度").is_none());

    let remote = RemoteRevision {
        notebook_id: BOOK.into(),
        object_id: "created".into(),
        version: "1".into(),
    };
    let file_id = "original-file";
    content.attachments.push(UploadedAttachment {
        file_id: file_id.into(),
        reference: String::new(),
        digest: digest(ALIAS_CONFIRMED_BYTES),
    });
    outbox
        .submission_response(&fixture.source, in_flight.id, remote.clone())
        .expect("保存新建回执");
    let confirmed = outbox
        .confirm(
            &fixture.source,
            in_flight.id,
            Observation {
                remote: remote.clone(),
                content,
                attachment_names: [(file_id.into(), "换稿.pdf".into())].into(),
                located_by_operation: None,
            },
        )
        .expect("回读在途修订使用的旧附件");
    assert!(matches!(confirmed.phase, Phase::Confirmed { .. }));
    let operations = outbox.operations(&fixture.source).expect("读取衔接后的后继项");
    assert_eq!(operations[1].id, successor.id);
    assert_eq!(operations[1].change.kind, ChangeKind::Edit);
    assert_eq!(operations[1].change.base.as_ref(), Some(&remote));
    assert_eq!(operations[1].change.revision.attachments, successor.change.revision.attachments);
}

#[test]
fn watching_a_new_drafts_attachment_respects_its_original_approval_epoch() {
    let fixture = Fixture::new();
    let original = queue_draft_with_attachment(&fixture);
    fixture.restart_approval();
    fixture.write(DRAFT_FILE_PATH, ALIAS_UPDATED_BYTES);

    assert!(fixture.watch(DRAFT_FILE_PATH).is_empty());
    assert_eq!(fixture.queued_operations(), [original]);
}

fn queue_draft_with_attachment(fixture: &Fixture) -> Operation {
    fixture.enable_capture();
    let note = fixture.note(DRAFT_NOTE_PATH, "待发送", DRAFT_MARKDOWN, DocumentKind::Markdown);
    fixture.write(DRAFT_FILE_PATH, ALIAS_CONFIRMED_BYTES);
    assert!(fixture.watch(DRAFT_FILE_PATH).is_empty());
    let selection = fixture.capture(&[observed_save(note, DRAFT_NOTE_PATH, DRAFT_MARKDOWN)]);
    assert!(selection[0].operation.is_ok());
    fixture.queued_operations().remove(0)
}

#[test]
fn watching_an_attachment_uses_the_approved_body_of_a_pending_edit() {
    let fixture = Fixture::new();
    let note = fixture.note_with_confirmed_alias();
    fixture.enable_capture();
    let body = format!("{ALIAS_MARKDOWN}\n\n已观察到的正文保存");
    let captured = fixture.save_and_capture(note, ALIAS_NOTE_PATH, &body);
    let id = *captured[0].operation.as_ref().expect("正文保存已入队");
    fixture.write(ALIAS_IMAGE_PATH, ALIAS_UPDATED_BYTES);
    let observation = SavedObservation::Watcher(ALIAS_IMAGE_PATH.into());
    let updated = fixture.capture(std::slice::from_ref(&observation));
    assert_eq!(updated[0].operation.as_ref().expect("合并附件替换"), &id);
    let pending = fixture.queued_operations();
    assert_eq!(pending[0].change.revision.markdown_digest, digest(&body));
    assert_eq!(pending[0].change.revision.attachments[0].digest, digest(ALIAS_UPDATED_BYTES));

    fixture.save_indexed(note, ALIAS_NOTE_PATH, "另一份正文保存");
    fixture.write(ALIAS_IMAGE_PATH, "CCCC");
    assert!(fixture.capture(&[observation]).is_empty());
    assert_eq!(fixture.queued_operations(), pending);
}

#[test]
fn confirmed_aliases_do_not_upload_again_when_prose_changes_even_if_the_file_is_removed() {
    let fixture = Fixture::new();
    let note_id = fixture.note_with_confirmed_alias();
    assert_eq!(entry(&fixture.preview(), note_id).state, ReviewState::Unchanged);
    let markdown = format!("{ALIAS_MARKDOWN}\n\n保存新段落。");
    fixture.write(ALIAS_NOTE_PATH, &markdown);
    let review = fixture.preview();
    let change = reviewed_change(&review, note_id);
    assert_eq!(change.kind, ReviewChange::Edit);
    assert!(change.attachments.is_empty(), "服务器已经拥有此附件");

    fs::remove_file(fixture.workspace.root().join(ALIAS_IMAGE_PATH)).expect("用户可以清理本地原图");
    let without_local_file = fixture.preview();
    assert_eq!(entry(&without_local_file, note_id), entry(&review, note_id));
    let queued = fixture.enqueue(&review, &[note_id]).expect("仍能使用已确认的远端图片保存正文");
    assert!(queued[0].operation.is_ok());
    let operations = fixture.queued_operations();
    assert!(operations[0].change.revision.attachments.is_empty());
    assert_eq!(fixture.object(&operations[0].change.revision.markdown_digest), markdown.as_bytes());
}

#[test]
fn changed_bytes_at_an_existing_alias_are_an_edit_without_markdown_changes() {
    let fixture = Fixture::new();
    let note_id = fixture.note_with_confirmed_alias();
    fixture.write(ALIAS_IMAGE_PATH, ALIAS_UPDATED_BYTES);
    let review = fixture.preview();
    let change = reviewed_change(&review, note_id);
    assert_eq!(change.kind, ReviewChange::Edit);
    let attachment = only(&change.attachments);
    assert_eq!(attachment.relative_path, PathBuf::from(ALIAS_IMAGE_PATH));
    assert_eq!(attachment.markdown_targets, ["./截图%20A.png", "截图%20A.png"]);

    let queued = fixture.enqueue(&review, &[note_id]).expect("确认仅附件字节变化");
    assert!(queued[0].operation.is_ok());
    let operations = fixture.queued_operations();
    let attachment = only(&operations[0].change.revision.attachments);
    assert_eq!(attachment.local_path, Some(PathBuf::from(ALIAS_IMAGE_PATH)));
    assert_eq!(attachment.digest, digest(ALIAS_UPDATED_BYTES));
    assert_eq!(fixture.object(&attachment.digest), ALIAS_UPDATED_BYTES.as_bytes());
}

#[test]
fn watching_a_confirmed_attachment_replacement_captures_its_saved_bytes() {
    let fixture = Fixture::new();
    let note = fixture.note_with_confirmed_alias();
    fixture.enable_capture();
    fixture.write(ALIAS_IMAGE_PATH, ALIAS_UPDATED_BYTES);
    assert!(fixture.watch("会议/无关.png").is_empty());

    let observation = SavedObservation::Watcher(ALIAS_IMAGE_PATH.into());
    let saved = fixture.capture(std::slice::from_ref(&observation));
    let change = only(&saved);
    assert_eq!(change.note_id, note);
    let id = *change.operation.as_ref().expect("只修改附件也应持久化一条编辑记录");
    let operations = fixture.queued_operations();
    assert_eq!(operations.len(), 1);
    assert_eq!(operations[0].id, id);
    assert_eq!(operations[0].change.kind, ChangeKind::Edit);
    let revision = &operations[0].change.revision;
    assert_eq!(revision.markdown_digest, digest(ALIAS_MARKDOWN));
    let image = only(&revision.attachments);
    assert_eq!(image.markdown_targets, ["./截图%20A.png", "截图%20A.png"]);
    assert_eq!(fixture.object(&image.digest), ALIAS_UPDATED_BYTES.as_bytes());
    assert!(fixture.capture(&[observation]).is_empty());
    assert_eq!(fixture.queued_operations(), operations);
}

#[test]
fn watching_a_confirmed_attachment_does_not_approve_a_separate_body_edit() {
    let fixture = Fixture::new();
    let note = fixture.note_with_confirmed_alias();
    fixture.enable_capture();
    fixture.save_indexed(note, ALIAS_NOTE_PATH, &format!("{ALIAS_MARKDOWN}\n\n另存的正文"));
    fixture.write(ALIAS_IMAGE_PATH, ALIAS_UPDATED_BYTES);

    assert!(fixture.watch(ALIAS_IMAGE_PATH).is_empty());
    assert!(fixture.queued_operations().is_empty());
    let saved = fixture.watch(ALIAS_NOTE_PATH);
    assert_eq!(saved.len(), 1);
    assert!(saved[0].operation.is_ok());
}

#[test]
fn watching_a_confirmed_attachment_preserves_an_unobserved_pending_change() {
    const FILE: &str = "会议/原稿 A.pdf";
    const LATER_BYTES: &str = "CCCC";
    let fixture = Fixture::new();
    let markdown = format!("{ALIAS_MARKDOWN}\n\n[原稿](原稿%20A.pdf)");
    let note = fixture.note_with_confirmed_resource(
        ALIAS_IMAGE_PATH,
        &markdown,
        "![远端](../Note%20Station%20资源/verified/image.png)",
        "verified-ref",
    );
    fixture.add_resource_alias(note, FILE, "verified-file-2", "");
    fixture.enable_capture();
    let image_observation = SavedObservation::Watcher(ALIAS_IMAGE_PATH.into());
    let file_observation = SavedObservation::Watcher(FILE.into());
    fixture.write(ALIAS_IMAGE_PATH, ALIAS_UPDATED_BYTES);
    assert_eq!(fixture.capture(std::slice::from_ref(&image_observation)).len(), 1);
    fixture.write(FILE, ALIAS_UPDATED_BYTES);
    assert_eq!(fixture.capture(std::slice::from_ref(&file_observation)).len(), 1);
    let pending = fixture.queued_operations();
    assert_eq!(pending[0].change.revision.attachments.len(), 2);

    fixture.write(ALIAS_IMAGE_PATH, ALIAS_CONFIRMED_BYTES);
    fixture.write(FILE, LATER_BYTES);
    assert!(fixture.capture(std::slice::from_ref(&file_observation)).is_empty());
    assert_eq!(fixture.queued_operations(), pending);
    assert_eq!(fixture.capture(&[image_observation, file_observation]).len(), 1);
    let operations = fixture.queued_operations();
    assert_eq!(operations[0].id, pending[0].id);
    let file = only(&operations[0].change.revision.attachments);
    assert_eq!(file.digest, digest(LATER_BYTES));
}

#[test]
fn watching_a_confirmed_file_respects_changes_present_before_writeback_was_enabled() {
    const FILE: &str = "会议/原稿 A.pdf";
    const LATER_BYTES: &str = "CCCC";
    let fixture = Fixture::new();
    fixture.note_with_confirmed_resource(FILE, "[原稿](原稿%20A.pdf)", "附件栏中的原稿", "");
    fixture.write(FILE, ALIAS_UPDATED_BYTES);
    fixture.enable_capture();
    let observation = SavedObservation::Watcher(FILE.into());
    assert!(fixture.capture(std::slice::from_ref(&observation)).is_empty());

    fixture.write(FILE, LATER_BYTES);
    let saved = fixture.capture(&[observation]);
    assert_eq!(saved.len(), 1);
    assert!(saved[0].operation.is_ok());
    let operations = fixture.queued_operations();
    let file = only(&operations[0].change.revision.attachments);
    assert!(file.markdown_targets.is_empty());
    assert_eq!(file.digest, digest(LATER_BYTES));
}

#[test]
fn changed_bytes_at_a_confirmed_ordinary_file_alias_keep_it_standalone() {
    let fixture = Fixture::new();
    let file = "会议/原稿 A.pdf";
    let markdown = "[原稿](原稿%20A.pdf) [下载](<./原稿 A.pdf>)";
    let note = fixture.note_with_confirmed_resource(file, markdown, "原稿已在附件列表中", "");
    assert_eq!(entry(&fixture.preview(), note).state, ReviewState::Unchanged);
    fixture.write(file, ALIAS_UPDATED_BYTES);
    let review = fixture.preview();
    let change = reviewed_change(&review, note);
    assert_eq!(change.kind, ReviewChange::Edit);
    let asset = only(&change.attachments);
    assert_eq!(asset.relative_path, Path::new(file));
    assert!(asset.markdown_targets.is_empty());
    assert_eq!(asset.digest, digest(ALIAS_UPDATED_BYTES));

    fixture.enqueue(&review, &[note]).expect("确认替换普通附件");
    let operations = fixture.queued_operations();
    let asset = only(&operations[0].change.revision.attachments);
    assert!(asset.markdown_targets.is_empty());
    assert_eq!(asset.local_path.as_deref(), Some(Path::new(file)));
    assert_eq!(fixture.object(&asset.digest), ALIAS_UPDATED_BYTES.as_bytes());
}

#[test]
fn a_saved_attachment_switched_to_inline_needs_a_remote_image_reference() {
    let fixture = Fixture::new();
    let note = fixture.note_with_confirmed_resource(
        ALIAS_IMAGE_PATH,
        "[附件](截图%20A.png)",
        "图片已在附件列表中",
        "",
    );
    fixture.write(ALIAS_NOTE_PATH, ALIAS_MARKDOWN);
    let review = fixture.preview();
    let change = reviewed_change(&review, note);
    let asset = only(&change.attachments);
    assert_eq!(asset.markdown_targets, ["./截图%20A.png", "截图%20A.png"]);
    assert_eq!(asset.digest, digest(ALIAS_CONFIRMED_BYTES));
    fixture.enqueue(&review, &[note]).expect("确认从普通附件改为内嵌图");
    let operations = fixture.queued_operations();
    assert_eq!(
        operations[0].change.revision.attachments[0].markdown_targets,
        ["./截图%20A.png", "截图%20A.png"]
    );
}

#[test]
fn an_inline_image_switched_to_a_link_reuses_its_confirmed_file() {
    let fixture = Fixture::new();
    let note = fixture.note_with_confirmed_alias();
    fixture.write(ALIAS_NOTE_PATH, "[图片原件](截图%20A.png)");
    let review = fixture.preview();
    let change = reviewed_change(&review, note);
    assert!(change.attachments.is_empty());
}

#[cfg(unix)]
#[test]
fn a_confirmed_alias_does_not_authorize_a_path_replaced_with_a_symlink() {
    let fixture = Fixture::new();
    let note_id = fixture.note_with_confirmed_alias();
    let local_image = fixture.workspace.root().join(ALIAS_IMAGE_PATH);
    fs::remove_file(&local_image).expect("移除已上传的原图");
    fixture.write("已有外部.png", ALIAS_CONFIRMED_BYTES);
    std::os::unix::fs::symlink(fixture.workspace.root().join("已有外部.png"), local_image)
        .expect("模拟同字节但跨映射的符号链接");
    assert_eq!(
        entry(&fixture.preview(), note_id).state,
        ReviewState::Skipped(SkipReason::UnsafePath)
    );
}

#[test]
fn unsafe_attachment_paths_never_enter_the_review() {
    let fixture = Fixture::new();
    fixture.write("保密.pdf", "已有但在映射外");
    fixture.write("会议/.internal/session.bin", "隐藏附件");
    for (name, body) in [
        ("越界", "![图片](../../外部.png)"),
        ("映射外", "[文件](../保密.pdf)"),
        ("隐藏", "[文件](.internal/session.bin)"),
        ("绝对", "![图片](file:///tmp/外部.png)"),
    ] {
        let note = fixture.note(&format!("会议/{name}.md"), name, body, DocumentKind::Markdown);
        assert_eq!(
            entry(&fixture.preview(), note).state,
            ReviewState::Skipped(SkipReason::UnsafePath)
        );
    }
}

#[cfg(unix)]
#[test]
fn confirmation_rejects_a_symlinked_attachment_with_identical_bytes() {
    let fixture = Fixture::new();
    let note = fixture.note("会议/附件.md", "附件", "[附件](原件.pdf)", DocumentKind::Markdown);
    fixture.write("会议/原件.pdf", "完全相同");
    fixture.write("会议/替代.pdf", "完全相同");
    let review = fixture.preview();
    let original = fixture.workspace.root().join("会议/原件.pdf");
    fs::remove_file(&original).expect("替换审批过的原文件");
    std::os::unix::fs::symlink(fixture.workspace.root().join("会议/替代.pdf"), original)
        .expect("建立同字节符号链接");

    assert!(matches!(
        fixture.enqueue(&review, &[note]),
        Err(Error::CandidateChanged(id)) if id == note
    ));
    assert_eq!(entry(&fixture.preview(), note).state, ReviewState::Skipped(SkipReason::UnsafePath));
}

#[test]
fn confirmation_rejects_changed_mapping_and_inactive_connection() {
    let fixture = Fixture::new();
    let note = fixture.note("会议/已有.md", "已有", "正文", DocumentKind::Markdown);
    let review = fixture.preview();
    fixture
        .store
        .save_mapping(
            &fixture.source,
            &Mapping { notebook_id: BOOK.into(), directory: "新位置".into() },
        )
        .expect("move mapping");
    assert!(matches!(fixture.enqueue(&review, &[note]), Err(Error::StaleReview)));
    fixture.store.select_source("https://other.example", "another-source").expect("switch source");
    assert!(fixture.enqueue(&review, &[note]).is_err());
}

#[test]
fn a_detached_binding_stays_excluded_after_the_same_note_returns_to_its_mapping() {
    use notora_core::note_command::{MoveNoteRequest, NoteCommand, execute_note_command};

    let fixture = Fixture::new();
    let path = "会议/曾同步.md";
    let note_id = fixture.bound_note(path, "曾同步", "共同正文");
    fixture.restart_approval();
    fixture.save_indexed(note_id, path, "已经审批但从未发送的正文");
    let review = fixture.preview();
    let selected = fixture.enqueue(&review, &[note_id]).expect("批准仍位于同步目录中的正文");
    let queued = fixture.queued_operations().remove(0);
    assert_eq!(selected[0].operation.as_ref().expect("入队成功"), &queued.id);
    fixture.save_indexed(note_id, path, "用户正文");
    fs::create_dir(fixture.workspace.root().join("归档")).expect("create unmapped directory");
    let move_to = |directory: &str| {
        execute_note_command(
            &fixture.workspace,
            &fixture.catalog,
            NoteCommand::Move(MoveNoteRequest {
                note_id,
                target_directory: PathBuf::from(directory),
            }),
        )
        .expect("move the same NoteId")
    };
    move_to("归档");
    let baseline = fixture.baseline();
    {
        let policy = LifecyclePolicy::default();
        let detach = fixture.preview_detachment(&baseline, &policy);
        fixture
            .store
            .connection()
            .execute_batch(
                "CREATE TRIGGER stop_detach BEFORE DELETE ON bindings
             BEGIN SELECT RAISE(ABORT, 'interrupted detach'); END;",
            )
            .expect("模拟归档写入后、绑定解除前的数据库故障");
        assert!(detach().is_err());
        assert_eq!(fixture.queued_operations(), std::slice::from_ref(&queued));
        assert_eq!(
            fixture.store.baselines(&fixture.source).expect("失败后保留共同基线").as_slice(),
            std::slice::from_ref(&baseline)
        );
        fixture
            .store
            .connection()
            .execute_batch("DROP TRIGGER stop_detach;")
            .expect("解除注入故障");
        assert_eq!(detach().expect("detach binding"), DetachOutcome::Detached);
    }
    assert!(fixture.queued_operations().is_empty());
    let reopened = Store::open(&fixture.workspace).expect("重开工作区核对解除归档");
    let archived: String = reopened
        .connection()
        .query_row(
            "SELECT record FROM outbox_detached_writes WHERE source_id = ?1 AND object_id = ?2",
            params![fixture.source.id.to_string(), baseline.object_id],
            |row| row.get(0),
        )
        .expect("旧操作保存在本机归档");
    assert_eq!(serde_json::from_str::<Operation>(&archived).expect("读取原操作记录"), queued);
    assert_eq!(
        reopened.object(&queued.change.revision.markdown_digest).expect("读取原审批的正文"),
        "已经审批但从未发送的正文".as_bytes()
    );
    let returned = move_to(NOTES);
    assert_eq!(returned.note.note_id, note_id);

    let review = fixture.preview();
    assert!(
        matches!(entry(&review, note_id).state, ReviewState::Skipped(SkipReason::DetachedBinding)),
        "returning the same detached note must not offer a fresh remote creation"
    );
    assert!(
        matches!(fixture.enqueue(&review, &[note_id]), Err(Error::InvalidSelection(id)) if id == note_id)
    );
    assert_eq!(
        fs::read_to_string(fixture.workspace.root().join(returned.note.relative_path))
            .expect("local note remains"),
        "用户正文"
    );

    let (other, mapping, review) = fixture.enable_other_account(&reopened);
    assert_eq!(
        entry(&review, note_id).state,
        ReviewState::Skipped(SkipReason::DifferentSourceBinding)
    );
    fixture.save_indexed(note_id, path, "切换账号后的本地保存");
    assert!(
        capture_observed_in_mapping(
            &reopened,
            &fixture.catalog,
            &other,
            &mapping,
            &[SavedObservation::Watcher(path.into())],
        )
        .expect("读取监听结果")
        .is_empty()
    );
    assert_eq!(
        crate::engine::create_candidate_path(
            &reopened,
            &fixture.catalog,
            &other,
            note_id,
            &mapping
        )
        .expect("核对旧队列的新建资格"),
        None
    );

    let active_binding = Baseline { object_id: "other-account-object".into(), ..baseline };
    insert_binding(&reopened, &other, &active_binding);
    let review =
        preview(&reopened, &fixture.catalog, &other, BOOK).expect("重新预览已有绑定的笔记");
    assert!(matches!(
        &entry(&review, note_id).state,
        ReviewState::Changed(change) if change.kind == ReviewChange::Edit
    ));
}

#[test]
fn an_edit_with_an_uncertain_receipt_blocks_detachment() {
    let fixture = Fixture::new();
    let path = "会议/编辑.md";
    let note_id = fixture.bound_note(path, "编辑", "共同正文");
    fixture.restart_approval();
    fixture.save_indexed(note_id, path, "等待回读的正文");
    let review = fixture.preview();
    assert!(fixture.enqueue(&review, &[note_id]).expect("批准编辑")[0].operation.is_ok());
    let queue = fixture.outbox();
    let claimed = queue.claim(&fixture.source).expect("领取待发送编辑").expect("队列含编辑");
    queue
        .begin_submission(
            &fixture.source,
            claimed.id,
            claimed.change.base.as_ref(),
            expected_readback(
                &claimed.change.revision.title,
                fixture.store.put_object(b"<p>submitted edit</p>").expect("保存已提交的表示"),
            ),
        )
        .expect("记录提交");
    let pending = queue.require_reconciliation(&fixture.source, claimed.id).expect("模拟回执丢失");
    fixture.store.remove_mapping(&fixture.source, BOOK).expect("使笔记离开同步范围");

    let baseline = fixture.baseline();
    let policy = LifecyclePolicy::default();
    let detach = fixture.preview_detachment(&baseline, &policy);
    assert!(matches!(detach(), Err(DetachError::PendingWrite)));
    assert_eq!(fixture.queued_operations(), [pending]);
    assert_eq!(
        fixture.store.baselines(&fixture.source).expect("保留绑定"),
        std::slice::from_ref(&baseline)
    );
}

#[test]
fn retrying_a_selection_does_not_duplicate_an_operation_with_a_changed_remote_base() {
    let fixture = Fixture::new();
    let note = fixture.bound_note("会议/本地.md", "本地", "共同正文");
    fixture.write("会议/本地.md", "本地已编辑");
    let review = fixture.preview();
    let apply = || fixture.enqueue(&review, &[note]);
    let selected = apply().expect("queue review").pop().expect("one result");
    let operation_id = selected.operation.expect("writeback selected");
    let outbox = fixture.outbox();
    let operation = outbox.claim(&fixture.source).expect("claim work").expect("work exists");
    let mut changed_remote = operation.change.base.expect("base revision");
    changed_remote.version = "不同的远端版本".into();
    let expected = expected_readback("本地", digest("提交正文"));
    assert_eq!(
        outbox
            .begin_submission(&fixture.source, operation_id, Some(&changed_remote), expected)
            .expect("detect changed base")
            .phase,
        Phase::BaseChanged
    );

    let repeated = apply().expect("read selected retry").pop().expect("one result");
    assert!(matches!(repeated.operation, Err(outbox::Error::Transition)));
    assert_eq!(outbox.operations(&fixture.source).expect("read pending work").len(), 1);
}

#[test]
fn a_confirmed_local_revision_does_not_look_edited_after_remote_reprojection() {
    let fixture = Fixture::new();
    let note = fixture.bound_note("会议/已确认.md", "已确认", "本地等价语法");
    let mut baseline = fixture.baseline();
    baseline.local_markdown = Some(baseline.markdown.clone());
    baseline.markdown = fixture
        .store
        .put_object("读取后重新投影的语法".as_bytes())
        .expect("store projected Markdown");
    fixture
        .store
        .connection()
        .execute(
            "UPDATE bindings SET baseline = ?1 WHERE source_id = ?2 AND object_id = ?3",
            params![
                serde_json::to_string(&baseline).expect("serialize baseline"),
                fixture.source.id.to_string(),
                baseline.object_id
            ],
        )
        .expect("update confirmed baseline");
    assert_eq!(entry(&fixture.preview(), note).state, ReviewState::Unchanged);
}

#[cfg(unix)]
#[test]
fn confirmation_rejects_a_symlink_replacement_even_with_identical_bytes() {
    let fixture = Fixture::new();
    let note = fixture.note("会议/待写回.md", "待写回", "正文相同", DocumentKind::Markdown);
    fixture.write("会议/另一份.md", "正文相同");
    let review = fixture.preview();
    let original = fixture.workspace.root().join("会议/待写回.md");
    fs::remove_file(&original).expect("remove original fixture file");
    std::os::unix::fs::symlink(fixture.workspace.root().join("会议/另一份.md"), &original)
        .expect("replace fixture with link");
    let result = fixture.enqueue(&review, &[note]);
    assert!(matches!(result, Err(Error::CandidateChanged(changed)) if changed == note));
    assert_eq!(entry(&fixture.preview(), note).state, ReviewState::Skipped(SkipReason::UnsafePath));
}

#[track_caller]
fn only<T>(items: &[T]) -> &T {
    let [item] = items else { panic!("预期只有一项，实际有 {} 项", items.len()) };
    item
}

#[track_caller]
fn reviewed_change(review: &WritebackReview, note_id: NoteId) -> &ReviewedChange {
    let state = &entry(review, note_id).state;
    let ReviewState::Changed(change) = state else {
        panic!("预期笔记 {note_id} 有变更，实际为 {state:?}")
    };
    change
}

fn entry(review: &WritebackReview, note_id: NoteId) -> &ReviewEntry {
    review.entries().iter().find(|entry| entry.note_id == note_id).expect("fixture row exists")
}

struct Fixture {
    _directory: tempfile::TempDir,
    workspace: Workspace,
    catalog: Catalog,
    store: Store,
    source: Source,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().expect("isolated review workspace");
        let workspace =
            Workspace::open_or_initialize(directory.path()).expect("initialize workspace");
        let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
            .expect("open catalog");
        let store = Store::open(&workspace).expect("open store");
        let source = store
            .select_source("https://nas.example", "fixture-source")
            .expect("select active source");
        store
            .save_mapping(&source, &Mapping { notebook_id: BOOK.into(), directory: NOTES.into() })
            .expect("set mapping");
        Self { _directory: directory, workspace, catalog, store, source }
    }

    fn object(&self, digest: &str) -> Vec<u8> {
        self.store.object(digest).expect("读取已归档的文件快照")
    }

    fn outbox(&self) -> Outbox<'_> {
        Outbox::open(&self.store).expect("打开队列")
    }

    fn enqueue(
        &self,
        review: &WritebackReview,
        selected: &[NoteId],
    ) -> Result<Vec<QueuedSelection>, Error> {
        enqueue_selection(&self.store, &self.catalog, &self.source, review, selected)
    }

    fn enqueue_copy(
        &self,
        review: &WritebackReview,
        original: NoteId,
        capability: AttachmentCapability,
    ) -> Result<ConflictCopy, Error> {
        enqueue_reviewed_copy(
            &self.store,
            &self.catalog,
            &self.source,
            review,
            original,
            capability,
        )
    }

    fn watch(&self, path: &str) -> Vec<QueuedSelection> {
        self.capture(&[SavedObservation::Watcher(path.into())])
    }

    fn save_and_capture(&self, note: NoteId, path: &str, body: &str) -> Vec<QueuedSelection> {
        self.save_indexed(note, path, body);
        self.capture(&[observed_save(note, path, body)])
    }

    fn preview(&self) -> WritebackReview {
        preview(&self.store, &self.catalog, &self.source, BOOK).expect("review mapping")
    }

    fn enable_other_account(&self, store: &Store) -> (Source, Mapping, WritebackReview) {
        let other = store
            .select_source("https://nas.example", "another-account")
            .expect("切换到同一服务的另一个账号");
        let mapping = Mapping { notebook_id: BOOK.into(), directory: NOTES.into() };
        store.save_mapping(&other, &mapping).expect("新账号复用原目录");
        let review = enable_observed_writeback(store, &self.catalog, &other, &mapping)
            .expect("预览并开启新账号的文件监听");
        (other, mapping, review)
    }

    fn preview_detachment<'a>(
        &'a self,
        baseline: &'a Baseline,
        policy: &'a LifecyclePolicy,
    ) -> impl Fn() -> Result<DetachOutcome, DetachError> + 'a {
        use crate::writeback_lifecycle::{Decision, LifecycleRequest, RemoteEvidence, plan};
        let request = move || LifecycleRequest {
            store: &self.store,
            catalog: &self.catalog,
            source: &self.source,
            baseline,
            policy,
            remote: RemoteEvidence::NotListed,
        };
        let Decision::Detach(review) = plan(request()).expect("预览解除绑定") else {
            panic!("笔记已移出同步范围，应能预览解除绑定");
        };
        move || confirm_detach(request(), &review)
    }

    fn enable_capture(&self) {
        enable_observed_writeback(
            &self.store,
            &self.catalog,
            &self.source,
            self.preview().mapping(),
        )
        .expect("开启保存观察");
    }

    fn restart_approval(&self) -> Uuid {
        let lease = self.store.acquire_writer().expect("锁定同步工作区");
        self.store.hold_writeback_locked(&self.source, &lease).expect("开始新的恢复审批轮次");
        drop(lease);
        self.store
            .set_writeback_enabled(&self.source, self.preview().mapping(), true)
            .expect("测试重新启用观察");
        self.store
            .writeback_state(&self.source)
            .expect("读取审批状态")
            .expect("已有审批轮次")
            .approval_epoch
    }

    fn capture(&self, observations: &[SavedObservation]) -> Vec<QueuedSelection> {
        capture_observed(&self.store, &self.catalog, &self.source, observations)
            .expect("处理保存观察")
    }

    fn queued_operations(&self) -> Vec<crate::outbox::Operation> {
        self.outbox().operations(&self.source).expect("读取队列")
    }

    fn save_indexed(&self, note_id: NoteId, relative_path: &str, markdown: &str) {
        self.write(relative_path, markdown);
        let mut note = self.catalog.active_note(note_id).expect("读取索引").expect("存在活动笔记");
        note.content_hash = blake3::hash(markdown.as_bytes()).as_bytes().to_vec();
        note.file_size = markdown.len() as u64;
        self.catalog.upsert_active_note(&note).expect("更新索引摘要");
    }

    fn save_title(&self, note_id: NoteId, relative_path: &str, title: &str) -> SavedObservation {
        let metadata =
            self.catalog.note_editor_metadata(note_id).expect("读取索引").expect("活动笔记");
        let title_revision = self
            .catalog
            .commit_title_metadata(note_id, metadata.title_revision, title)
            .expect("保存编辑器提交的标题")
            .expect("当前标题修订有效");
        SavedObservation::Title { note_id, relative_path: relative_path.into(), title_revision }
    }

    fn write(&self, relative_path: &str, markdown: &str) {
        let absolute = self.workspace.root().join(relative_path);
        fs::create_dir_all(absolute.parent().expect("fixture note directory"))
            .expect("create fixture directory");
        fs::write(absolute, markdown).expect("write fixture note");
    }

    fn note(&self, relative_path: &str, title: &str, markdown: &str, kind: DocumentKind) -> NoteId {
        self.write(relative_path, markdown);
        let note_id = NoteId::generate();
        self.catalog
            .create_active_note(
                &CatalogNote {
                    note_id,
                    relative_path: Path::new(relative_path).to_path_buf(),
                    kind,
                    title: title.into(),
                    excerpt: String::new(),
                    modified_at: SystemTime::now(),
                    file_size: markdown.len() as u64,
                    content_hash: blake3::hash(markdown.as_bytes()).as_bytes().to_vec(),
                    starred: false,
                },
                NoteEncryption::Unencrypted,
                TitleInitialization::Independent,
            )
            .expect("index fixture note");
        note_id
    }

    fn bound_note(&self, relative_path: &str, title: &str, markdown: &str) -> NoteId {
        let note_id = self.note(relative_path, title, markdown, DocumentKind::Markdown);
        let baseline = Baseline {
            object_id: format!("remote-{note_id}"),
            notebook_id: BOOK.into(),
            version: "远端修订".into(),
            note_id,
            relative_path: PathBuf::from(relative_path),
            title: title.into(),
            markdown: self
                .store
                .put_object(markdown.as_bytes())
                .expect("persist baseline Markdown"),
            local_markdown: None,
            local_title: None,
            html: digest("示例原文"),
            metadata: digest("{}"),
            projection: digest("[]"),
            converter_version: crate::conversion::CONVERTER_VERSION,
            format_limitations: 0,
            resources: Vec::new(),
            local_attachment_aliases: Vec::new(),
        };
        insert_binding(&self.store, &self.source, &baseline);
        note_id
    }

    fn note_with_confirmed_alias(&self) -> NoteId {
        self.note_with_confirmed_resource(
            ALIAS_IMAGE_PATH,
            ALIAS_MARKDOWN,
            "![远端](../Note%20Station%20资源/verified/image.png)",
            "verified-ref",
        )
    }

    fn note_with_confirmed_resource(
        &self,
        attachment_path: &str,
        markdown: &str,
        remote_markdown: &str,
        remote_reference: &str,
    ) -> NoteId {
        let note_id = self.bound_note(ALIAS_NOTE_PATH, "已确认", markdown);
        self.write(attachment_path, ALIAS_CONFIRMED_BYTES);
        let mut baseline = self.baseline();
        let remote_projection =
            self.store.put_object(remote_markdown.as_bytes()).expect("保留远端附件投影");
        baseline.local_markdown =
            Some(std::mem::replace(&mut baseline.markdown, remote_projection));
        baseline.local_attachment_aliases.push(LocalAttachmentAlias {
            local_path: attachment_path.into(),
            digest: digest(ALIAS_CONFIRMED_BYTES),
            remote_reference: remote_reference.into(),
            remote_file_id: "verified-file".into(),
        });
        self.update_binding(note_id, &baseline);
        note_id
    }

    fn add_resource_alias(&self, note: NoteId, path: &str, file_id: &str, reference: &str) {
        self.write(path, ALIAS_CONFIRMED_BYTES);
        let mut baseline = self.baseline();
        baseline.local_attachment_aliases.push(LocalAttachmentAlias {
            local_path: path.into(),
            digest: digest(ALIAS_CONFIRMED_BYTES),
            remote_reference: reference.into(),
            remote_file_id: file_id.into(),
        });
        self.update_binding(note, &baseline);
    }

    fn baseline(&self) -> Baseline {
        self.store.baselines(&self.source).expect("读取绑定").remove(0)
    }

    fn update_binding(&self, note: NoteId, baseline: &Baseline) {
        self.store
            .connection()
            .execute(
                "UPDATE bindings SET baseline = ?1 WHERE note_id = ?2",
                params![serde_json::to_string(&baseline).expect("生成绑定记录"), note.to_string()],
            )
            .expect("更新绑定记录");
    }
}

fn insert_binding(store: &Store, source: &Source, baseline: &Baseline) {
    store
        .connection()
        .execute(
            "INSERT INTO bindings VALUES (?1, ?2, ?3, ?4)",
            params![
                source.id.to_string(),
                baseline.object_id,
                baseline.note_id.to_string(),
                serde_json::to_string(baseline).expect("序列化绑定基线")
            ],
        )
        .expect("写入测试绑定");
}

fn digest(body: &str) -> String {
    blake3::hash(body.as_bytes()).to_hex().to_string()
}
