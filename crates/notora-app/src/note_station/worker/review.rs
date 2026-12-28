use super::*;
use crate::note_station::review::{Batch, Decision, Entry, Outcome, Report, Task};
use notora_sync::conflict::ConflictVersion;
use notora_sync::write_dispatch::WriteDispatchOutcome;
use notora_sync::writeback_review::ConflictWrite;

const HISTORY_LIMIT: usize = 100;

impl Worker {
    pub(super) fn apply_review(
        &mut self,
        batch: &Batch,
        emit: &impl Fn(WorkerUpdate),
    ) -> Result<(), Failure> {
        self.view.conflict_review = None;
        let mut report = Report { id: batch.id, total: batch.entries.len(), outcomes: Vec::new() };
        let mut seen = HashSet::new();
        for entry in &batch.entries {
            if self.control.is_paused()
                || self.configured.as_ref().map(|a| a.generation) != Some(batch.generation)
            {
                break;
            }
            if !seen.insert(entry.note_id) {
                continue;
            }
            self.view.review.report = Some(Arc::new(report.clone()));
            self.view.message = format!("正在处理「{}」", entry.title);
            emit(WorkerUpdate::View(self.view.clone()));
            let result = self.apply_entry(entry, emit);
            let stop =
                result.as_ref().err().and_then(|error| nas_error(&**error)).is_some_and(|error| {
                    error.retry_hint().is_some()
                        || error.kind() == ErrorKind::AuthenticationRequired
                });
            let outcome = Outcome {
                note_id: entry.note_id,
                original: match &entry.task {
                    Task::Conflict(version, _) => Some(version.clone()),
                    _ => None,
                },
                title: entry.title.clone(),
                action: entry.task.label(),
                result: result.as_ref().map(Clone::clone).map_err(ToString::to_string),
            };
            let history = Arc::make_mut(&mut self.view.review.history);
            history.insert(0, outcome.clone());
            history.truncate(HISTORY_LIMIT);
            report.outcomes.push(outcome);
            self.view.review.report = Some(Arc::new(report.clone()));
            if stop {
                result?;
            }
            if matches!(
                self.view.phase,
                SyncPhase::WaitingServer { .. }
                    | SyncPhase::WaitingNetwork
                    | SyncPhase::WaitingLogin
            ) {
                break;
            }
        }
        let success = report.outcomes.iter().filter(|outcome| outcome.result.is_ok()).count();
        self.view.message = format!("已完成 {success} 篇 · 未完成 {} 篇", report.total - success);
        self.view.review.report = Some(Arc::new(report));
        self.refresh()
    }

    fn apply_entry(
        &mut self,
        entry: &Entry,
        emit: &impl Fn(WorkerUpdate),
    ) -> Result<String, Failure> {
        self.active_store()?;
        if !self.view.review_entries().iter().any(|current| {
            current.note_id == entry.note_id && current.task.same_target(&entry.task)
        }) {
            return Err("笔记状态已变化，请重新核对。".into());
        }
        match &entry.task {
            Task::Conflict(version, decision) => {
                let result = self.apply_decision(version, decision);
                if let Err(error) = &result
                    && matches!(
                        error.downcast_ref::<engine::Error>(),
                        Some(engine::Error::RemoteChanged | engine::Error::ConflictLocalChanged)
                    )
                {
                    self.review_pull(&version.object_id, emit)?;
                    return Err("版本已变化，已重新读取，请再次比较。".into());
                }
                result
            }
            Task::Restore(files) => {
                for file in files {
                    self.restore_attachment(&file.relative_path)?;
                }
                Ok(format!("已恢复 {} 个附件", files.len()))
            }
            Task::Verify { object_id, operation } => {
                self.review_pull(object_id, emit)?;
                let OutboxView::Ready(queue) = &self.view.outbox else {
                    return Err("无法核对上传结果".into());
                };
                if queue.iter().any(|op| op.operation_id == *operation) {
                    return Err("提交结果仍待确认，请稍后重试。".into());
                }
                Ok("已核实上传结果".into())
            }
            Task::Retry(object_id) => {
                self.review_pull(object_id, emit)?;
                if self
                    .view
                    .items
                    .iter()
                    .any(|item| item.object_id == *object_id && !item.state.requires_attention())
                {
                    return Ok("重新读取成功".into());
                }
                Err("仍需处理，请查看同步记录。".into())
            }
        }
    }

    fn review_pull(
        &mut self,
        object_id: &str,
        emit: &impl Fn(WorkerUpdate),
    ) -> Result<(), Failure> {
        let scope = PullScope::Notes(HashSet::from([object_id.to_owned()]));
        self.run_sync_cycle(emit, &PullRequest::regular(scope), None)
    }

    fn apply_decision(
        &mut self,
        version: &ConflictVersion,
        choice: &Decision,
    ) -> Result<String, Failure> {
        let choices = self.view.choices(&version.object_id);
        let required =
            if matches!(choice, Decision::Merge { .. }) { &Decision::Local } else { choice };
        if !self.view.connected || !choices.contains(required) {
            return Err("连接或写入权限已变化，请重新核对。".into());
        }
        let write = match choice {
            Decision::LocalCopy => {
                self.preserve_conflict_copy(version)?;
                None
            }
            Decision::Remote => None,
            Decision::Both => Some(ConflictWrite::SaveCopy),
            Decision::Local => Some(ConflictWrite::Overwrite),
            Decision::Merge { text, expected } => {
                if text.trim().is_empty() {
                    return Err("请填写合并稿".into());
                }
                let (store, source) = self.active_store()?;
                let draft = store.save_merge_draft(&source, version, *expected, text)?;
                Some(ConflictWrite::Merge(draft.revision))
            }
        };
        if let Some(write) = write {
            let operation = self.queue_conflict_write(version, write)?;
            let sent = self.send_reviewed(&operation);
            self.refresh()?;
            sent?;
            if write != ConflictWrite::SaveCopy {
                if self.view.active_conflict_ids.contains(&version.object_id) {
                    return Err("已上传，但发现新的本机修改，请重新比较。".into());
                }
                if let Some(item) = Arc::make_mut(&mut self.view.items)
                    .iter_mut()
                    .find(|i| i.object_id == version.object_id)
                {
                    item.state = ItemState::Applied;
                }
                return Ok("已上传并核实两端版本".into());
            }
        }
        self.resolve_conflict(version, engine::ConflictResolution::AdoptRemote)?;
        if self.view.active_conflict_ids.contains(&version.object_id) {
            return Err(self.view.message.clone().into());
        }
        Ok(match choice {
            Decision::LocalCopy => "已保存本机副本，原笔记已更新",
            Decision::Both => "副本已上传，原笔记已更新",
            _ => "已采用群晖版",
        }
        .to_owned())
    }

    fn send_reviewed(&self, operation: &notora_sync::outbox::Operation) -> Result<(), Failure> {
        let (store, source) = self.active_store()?;
        let session = self.session_for_source(&source).ok_or("需要重新登录群晖")?;
        let lease = store.acquire_writer()?;
        let catalog = Catalog::open(&self.workspace.metadata_directory().join("catalog.sqlite3"))?;
        let job = WriteDispatchJob {
            store,
            catalog: &catalog,
            source: &source,
            session,
            control: &self.control,
            observe: self.write_observer.clone(),
        };
        match job.run_reviewed_locked(operation, &self.write_device, &lease)? {
            WriteDispatchOutcome::Advanced(actual) if actual == operation.id => Ok(()),
            WriteDispatchOutcome::LocalPending { reason, .. } => {
                Err(format!("待发送 · {reason}").into())
            }
            WriteDispatchOutcome::RemoteChanged(_) => Err("群晖版本已变化，请重新同步。".into()),
            _ => Err("写入尚未确认，请在待发送队列中查看。".into()),
        }
    }
}
