use super::{ReviewScope, ReviewState, enqueue_review_locked, preview};
use crate::conflict::ConflictVersion;
use crate::engine::{ConflictResolution, ConflictResolutionJob, ItemState, Reader};
use crate::outbox::{Operation, Outbox};
use crate::store::Mapping;
use crate::write_dispatch::VerifiedWriteCapabilities;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictWrite {
    Overwrite,
    SaveCopy,
    Merge(Uuid),
}

pub fn enqueue_conflict_write(
    job: &ConflictResolutionJob<'_, impl Reader>,
    mapping: &Mapping,
    expected: &ConflictVersion,
    choice: ConflictWrite,
    policy: &VerifiedWriteCapabilities,
) -> Result<Uuid, Box<dyn std::error::Error>> {
    Ok(enqueue_reviewed_conflict(job, mapping, expected, choice, policy)?.id)
}

/// 连续保存可能复用队列 ID。持有写锁时取得完整操作，发送前再逐字段核对。
pub fn enqueue_reviewed_conflict(
    job: &ConflictResolutionJob<'_, impl Reader>,
    mapping: &Mapping,
    expected: &ConflictVersion,
    choice: ConflictWrite,
    policy: &VerifiedWriteCapabilities,
) -> Result<Operation, Box<dyn std::error::Error>> {
    let notebook = &mapping.notebook_id;
    let mut conflict = job
        .store
        .conflicts(job.source)?
        .into_iter()
        .find(|item| item.remote.object_id == expected.object_id)
        .ok_or("冲突已经变化，请重新核对")?;
    let base = conflict.base.as_ref().ok_or("缺少共同基线")?;
    if &base.notebook_id != notebook
        || &conflict.remote.notebook_id != notebook
        || !job.store.writeback_enabled(job.source, mapping)?
        || !job.store.mappings(job.source)?.contains(mapping)
        || job
            .store
            .conflict_snapshot(job.source, &expected.object_id)?
            .is_none_or(|snapshot| snapshot.version != *expected)
    {
        return Err("笔记归属、写入授权或冲突版本已变化".into());
    }
    let note_id = match choice {
        ConflictWrite::Merge(revision) if policy.allows_edit(notebook) => {
            let draft = job
                .store
                .merge_draft(job.source, expected)?
                .filter(|draft| draft.revision == revision)
                .ok_or("合并稿已变化，请重新确认")?;
            if job.resolve(expected, ConflictResolution::UseMergeDraft(revision))?
                != ItemState::Applied
            {
                return Err("请结束编辑并重新核对冲突".into());
            }
            conflict.local = Some(job.store.put_object(draft.markdown.as_bytes())?);
            base.note_id
        }
        ConflictWrite::Overwrite if policy.allows_edit(notebook) => {
            if job.resolve(expected, ConflictResolution::UseLocalSnapshot)? != ItemState::Applied {
                return Err("请结束编辑并重新核对冲突".into());
            }
            base.note_id
        }
        ConflictWrite::SaveCopy if policy.allows_create(notebook) => {
            job.publish_outbound_copy(expected, mapping)?.note_id
        }
        _ => return Err("此笔记本没有对应的写入资格".into()),
    };
    let review = preview(job.store, job.catalog, job.source, notebook)?;
    if review.mapping() != mapping {
        return Err("笔记本映射已变化".into());
    }
    validate_choice(&review, note_id, &conflict, expected, choice, policy)?;
    let lease = job.store.acquire_writer()?;
    let id = enqueue_review_locked(
        job.store,
        job.catalog,
        job.source,
        &review,
        &[note_id],
        ReviewScope::Individual,
        &lease,
    )?
    .pop()
    .ok_or("没有可发送的变更")?
    .operation?;
    Outbox::open(job.store)?
        .operations(job.source)?
        .into_iter()
        .find(|operation| operation.id == id && operation.note_id == note_id)
        .ok_or_else(|| "找不到刚确认的发送记录".into())
}

fn validate_choice(
    review: &super::WritebackReview,
    note_id: notora_core::NoteId,
    conflict: &crate::engine::Conflict,
    expected: &ConflictVersion,
    choice: ConflictWrite,
    policy: &VerifiedWriteCapabilities,
) -> Result<(), Box<dyn std::error::Error>> {
    let notebook = &review.mapping().notebook_id;
    let entry = review
        .entries()
        .iter()
        .find(|entry| entry.note_id == note_id)
        .ok_or("请重新预览本地变更")?;
    let ReviewState::Changed(change) = &entry.state else {
        return Err("本地版本已保留，请核对变更及附件后再发送".into());
    };
    let valid = match choice {
        ConflictWrite::Overwrite | ConflictWrite::Merge(_) => {
            conflict.local.as_ref() == Some(&change.markdown_digest)
                && conflict.local_title.as_ref() == Some(&entry.title)
                && change.remote.as_ref().is_some_and(|remote| {
                    remote.object_id == expected.object_id
                        && remote.version == expected.remote_version
                        && &remote.notebook_id == notebook
                })
        }
        ConflictWrite::SaveCopy => {
            entry.is_unqueued_copy()
                && change.kind == super::ReviewChange::Create
                && (change.attachments.is_empty() || policy.allows_multipart_create(notebook))
        }
    };
    if !valid {
        return Err("预览与选中的版本不一致，请重新核对".into());
    }
    Ok(())
}
