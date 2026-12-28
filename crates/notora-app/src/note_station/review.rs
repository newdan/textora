//! 同步中心的选择绑定具体快照、附件摘要或写入回执，不能按列表位置执行。
use super::*;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Comparison {
    pub base: Option<String>,
    pub differences: Vec<(String, String)>,
    pub local_modified: Option<SystemTime>,
    pub remote_modified: Option<SystemTime>,
    pub merge_start: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    Both,
    LocalCopy,
    Local,
    Remote,
    Merge { text: Arc<str>, expected: Option<Uuid> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Task {
    Conflict(ConflictVersion, Decision),
    Restore(Vec<Resource>),
    Verify { object_id: String, operation: Uuid },
    Retry(String),
}

impl Task {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Conflict(_, choice) => match choice {
                Decision::Both => "两份都保留",
                Decision::LocalCopy => "保留本机副本",
                Decision::Local => "用本机版",
                Decision::Remote => "用群晖版",
                Decision::Merge { .. } => "手动合并",
            },
            Self::Restore(_) => "恢复附件",
            Self::Verify { .. } => "检查上传结果",
            Self::Retry(_) => "重试下载",
        }
    }

    pub fn effect(&self) -> &'static str {
        match self {
            Self::Conflict(_, choice) => match choice {
                Decision::Both => "本机版另存为新笔记，确认上传后用群晖版更新原笔记。",
                Decision::LocalCopy => "本机版只在本机另存副本，原笔记采用群晖版。",
                Decision::Local => "用本机内容替换群晖原件，其他设备同步后也会更新。",
                Decision::Remote => "用群晖版替换本机内容，群晖原件不变。",
                Decision::Merge { .. } => "用合并稿替换本机和群晖内容。",
            },
            Self::Restore(_) => "从本机备份补回缺失附件，不替换已有文件。",
            Self::Verify { .. } => "核对群晖是否收到变更，不重复提交。",
            Self::Retry(_) => "重新读取这篇笔记，不提交本机修改。",
        }
    }

    pub fn replaces(&self) -> bool {
        matches!(
            self,
            Self::Conflict(_, Decision::Local | Decision::Remote | Decision::Merge { .. })
        )
    }

    pub fn same_target(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Conflict(a, _), Self::Conflict(b, _)) => a == b,
            _ => self == other,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub note_id: NoteId,
    pub title: String,
    pub task: Task,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Batch {
    pub id: Uuid,
    pub generation: Uuid,
    pub entries: Vec<Entry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub note_id: NoteId,
    pub original: Option<ConflictVersion>,
    pub title: String,
    pub action: &'static str,
    pub result: Result<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    pub id: Uuid,
    pub total: usize,
    pub outcomes: Vec<Outcome>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReviewState {
    pub versions: Arc<HashMap<String, ConflictVersion>>,
    pub report: Option<Arc<Report>>,
    pub history: Arc<Vec<Outcome>>,
}

impl SyncView {
    pub(crate) fn choices(&self, id: &str) -> Vec<Decision> {
        let Some(base) = self.baselines.iter().find(|b| b.object_id == id) else { return vec![] };
        let Some(mapping) = self.mappings.iter().find(|m| m.notebook_id == base.notebook_id) else {
            return vec![];
        };
        let mut choices =
            vec![if self.can_queue_copy(mapping) { Decision::Both } else { Decision::LocalCopy }];
        if self.can_queue(&base.notebook_id)
            && self.editable_notebooks.contains(&base.notebook_id)
            && self
                .mapping_write_setting(mapping)
                .is_some_and(|s| s.preference == WritebackPreference::Enabled)
        {
            choices.push(Decision::Local);
        }
        choices.push(Decision::Remote);
        choices
    }

    pub(crate) fn review_entries(&self) -> Vec<Entry> {
        let mut entries = Vec::new();
        let mut seen = HashSet::new();
        for item in self.items.iter() {
            let Some(note_id) = item.note_id else { continue };
            if !self.has_active_conflict(item) {
                continue;
            }
            seen.insert(note_id);
            if let Some(version) = self.review.versions.get(&item.object_id)
                && let Some(choice) = self.choices(&item.object_id).into_iter().next()
            {
                entries.push(Entry {
                    note_id,
                    title: item.title.clone(),
                    task: Task::Conflict(version.clone(), choice),
                });
            }
        }
        if let OutboxView::Ready(operations) = &self.outbox {
            for op in operations.iter() {
                if let Some(id) = op.state.readback_object_id()
                    && self.notebook_is_available(&op.notebook_id)
                    && self.mappings.iter().any(|m| m.notebook_id == op.notebook_id)
                    && seen.insert(op.note_id)
                {
                    entries.push(Entry {
                        note_id: op.note_id,
                        title: op.title.clone(),
                        task: Task::Verify { object_id: id.to_owned(), operation: op.operation_id },
                    });
                }
            }
        }
        if !self.attachment_issues.is_empty() {
            for base in self.baselines.iter() {
                let missing: Vec<_> = self
                    .note_attachments(base)
                    .filter(|r| {
                        self.attachment_issues.get(&r.relative_path)
                            == Some(&AttachmentIssue::MissingWithLocalCopy)
                    })
                    .cloned()
                    .collect();
                if !missing.is_empty() && seen.insert(base.note_id) {
                    entries.push(Entry {
                        note_id: base.note_id,
                        title: base.title.clone(),
                        task: Task::Restore(missing),
                    });
                }
            }
        }
        for item in self.items.iter() {
            if let Some(note_id) = item.note_id
                && matches!(item.state, ItemState::Failed(_))
                && seen.insert(note_id)
            {
                entries.push(Entry {
                    note_id,
                    title: item.title.clone(),
                    task: Task::Retry(item.object_id.clone()),
                });
            }
        }
        entries
    }
}
