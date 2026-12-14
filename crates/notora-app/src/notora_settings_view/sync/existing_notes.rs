use super::*;
use crate::note_station::ExistingNotes;

impl ExistingNotes {
    pub(super) fn summary(&self) -> String {
        format!("可批量新增 {} 篇 · 另有 {} 篇单独核对", self.candidates.len(), self.separate)
    }
}

impl NotoraSettingsView {
    pub(super) fn existing_notes_section(&mut self, mapping: &Mapping) -> FormSection {
        let snapshot = &self.input.sync;
        let description = if snapshot.write_review_required {
            "请先完成一次同步，核对本机记录。待发送内容会保留。"
        } else if snapshot.can_write_workspace(mapping) {
            "新保存的内容按下方设置同步。已有笔记须确认后才上传。"
        } else {
            "当前只读。已有笔记保留在本机，预览不会上传。"
        };
        let mut rows = Vec::new();
        if !snapshot.write_review_required
            && snapshot.mapping_write_setting(mapping).is_some_and(|setting| {
                setting.can_enable || setting.preference == WritebackPreference::Enabled
            })
        {
            rows.push(self.mapping_writeback_row(mapping));
        }
        rows.push(self.sync_action_row(
            SyncAction::PreviewLocalChanges(mapping.notebook_id.clone()),
            "已有笔记",
            "查看哪些笔记可以上传，哪些需要单独核对。",
            "查看预览",
        ));
        self.schema().section("本地笔记", description, rows)
    }

    pub(super) fn existing_notes_description(&self, mapping: &Mapping, may_queue: bool) -> String {
        let target = mapped_notebook_title(&self.input.sync, &mapping.notebook_id);
        if may_queue {
            format!("目标「{target}」· 仅将勾选的笔记加入待发送队列。")
        } else {
            format!("目标「{target}」· 当前只读，预览不会上传。")
        }
    }

    pub(super) fn existing_batch_section(
        &mut self,
        review: &Arc<WritebackReview>,
        batch: &ExistingNotes,
        mut rows: Vec<FormRow>,
    ) -> FormSection {
        let count = batch.candidates.len();
        let target = mapped_notebook_title(&self.input.sync, &review.mapping().notebook_id);
        rows.push(self.sync_action_row(
            SyncAction::QueueExistingNotes {
                review: review.clone(),
                selected: batch.candidates.clone(),
            },
            &format!("新增到「{target}」"),
            "仅将下列纯正文笔记加入待发送队列，不覆盖群晖笔记。",
            &format!("确认新增 {count} 篇"),
        ));
        rows.push(self.sync_button(
            CHOOSE_INDIVIDUALLY_ID,
            "自选范围",
            "可单独核对重名、带附件或有其他变更的笔记。",
            "逐篇选择",
            !self.input.sync.busy,
        ));
        let included: HashSet<_> = batch.candidates.iter().copied().collect();
        let limit = (self.sync_draft.result_pages + 1).saturating_mul(RESULTS_PAGE_SIZE);
        for entry in
            review.entries().iter().filter(|entry| included.contains(&entry.note_id)).take(limit)
        {
            rows.push(
                self.sync_detail_row(&entry.title, &entry.relative_path.display().to_string()),
            );
        }
        if count > limit {
            rows.push(self.sync_button(
                MORE_ID,
                "新增明细",
                &format!("已显示 {limit} / {count} 篇"),
                "加载更多",
                true,
            ));
        }
        let message = &self.input.sync.message;
        let summary = if message.is_empty() { batch.summary() } else { message.clone() };
        self.schema().section("已有笔记", &summary, rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::note_station::MappingWriteSetting;
    use crate::settings_overlay::SettingsOverlayInput;
    use notora_core::{Catalog, Workspace, scan::scan_workspace};
    use notora_sync::store::Store;
    use notora_sync::synology::{Notebook, NotebookAccess, NotebookKind};
    use std::fs;

    const BOOK: &str = "history-book";

    fn history_preview() -> (SettingsOverlayInput, NoteId) {
        let directory = tempfile::tempdir().expect("创建预览工作区");
        let workspace = Workspace::open_or_initialize(directory.path()).expect("打开预览工作区");
        let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
            .expect("索引可用");
        let store = Store::open(&workspace).expect("打开同步存储");
        let source = store.select_source("https://nas.example", "writer").expect("选择连接");
        store.select_root_mapping(&source, BOOK).expect("选择工作区根目录");
        for (path, body) in [
            ("可新增.md", "第一篇"),
            ("重名.md", "第二篇"),
            ("有附件.md", "[附件](report.pdf)"),
            ("report.pdf", "附件原件"),
        ] {
            fs::write(workspace.root().join(path), body).expect("写入测试文件");
        }
        scan_workspace(&workspace, &catalog).expect("扫描工作区");
        let review = notora_sync::writeback_review::preview(&store, &catalog, &source, BOOK)
            .expect("生成本地变更预览");
        let note = |path: &str| {
            review
                .entries()
                .iter()
                .find(|entry| entry.relative_path == Path::new(path))
                .expect("已索引测试笔记")
        };
        let candidate = note("可新增.md").note_id;
        let mapping = review.mapping().clone();
        let mut input = SettingsOverlayInput::default();
        input.sync.workspace_open = true;
        input.sync.connected = true;
        input.sync.notebooks = Arc::new(vec![Notebook {
            object_id: BOOK.into(),
            title: "个人记录".into(),
            access: NotebookAccess::ReadWrite,
            kind: NotebookKind::Standard,
        }]);
        input.sync.items = Arc::new(vec![Item {
            object_id: "remote-note".into(),
            notebook_id: BOOK.into(),
            note_id: None,
            title: format!(" {} ", note("重名.md").title),
            state: ItemState::Applied,
        }]);
        input.sync.mappings = Arc::new(vec![mapping.clone()]);
        input.sync.mappings_reviewed = true;
        input.sync.mapping_writeback = Arc::new(vec![MappingWriteSetting {
            source_id: source.id,
            mapping,
            preference: WritebackPreference::Enabled,
            can_enable: true,
            can_create: true,
            can_create_with_attachments: false,
        }]);
        input.sync.local_changes = Some(Arc::new(review));
        (input, candidate)
    }

    #[test]
    fn history_batch_offers_only_plain_unique_notes_and_yields_to_manual_selection() {
        let (input, candidate) = history_preview();
        let mut view = NotoraSettingsView::new(input);
        view.focus_sync_category();
        view.track_review(&SyncAction::PreviewLocalChanges(
            view.input.sync.mappings[0].notebook_id.clone(),
        ));
        let labels = super::super::tests::painted_sync_form_labels(&mut view);
        assert!(labels.iter().any(|label| label == "确认新增 1 篇"), "{labels:?}");
        assert!(labels.iter().any(|label| label.contains("另有 2 篇单独核对")));
        assert!(view.sync_draft.local_selection_controls.is_empty());
        assert!(view.sync_draft.selected_local_notes.is_empty());
        let actions = &view.sync_draft.result_actions;
        let bulk = actions
            .iter()
            .find_map(|(id, action)| {
                matches!(action, SyncAction::QueueExistingNotes { selected, .. }
                if selected == &[candidate])
                .then_some(*id)
            })
            .expect("只提供无同名和无附件的新增项");
        assert!(matches!(
            view.activate_sync_control(bulk),
            Some(SettingsOverlayAction::NoteStation(SyncAction::QueueExistingNotes { .. }))
        ));
        view.activate_sync_control(CHOOSE_INDIVIDUALLY_ID);
        let labels = super::super::tests::painted_sync_form_labels(&mut view);
        assert!(labels.iter().any(|label| label.contains("发现同名笔记")));
        assert!(!labels.iter().any(|label| label.contains("确认新增")));
        let toggle = view
            .sync_draft
            .local_selection_controls
            .iter()
            .find_map(|(id, note)| (*note == candidate).then_some(*id))
            .expect("可逐篇切换");
        view.sync_control(ControlAction::Toggled { id: toggle, checked: true });
        view.sync_sections();
        assert!(view.sync_draft.result_actions.contains_key(&QUEUE_LOCAL_ID));
        assert!(
            !view
                .sync_draft
                .result_actions
                .values()
                .any(|action| matches!(action, SyncAction::QueueExistingNotes { .. }))
        );
    }

    #[test]
    fn history_batch_is_preview_only_for_unverified_or_paused_workspace() {
        let (mut input, _) = history_preview();
        for (can_enable, preference) in [
            (false, WritebackPreference::Enabled),
            (true, WritebackPreference::Paused),
            (true, WritebackPreference::ReadOnly),
        ] {
            let setting = &mut Arc::make_mut(&mut input.sync.mapping_writeback)[0];
            setting.can_enable = can_enable;
            setting.preference = preference;
            let mut view = NotoraSettingsView::new(input.clone());
            view.focus_sync_category();
            view.track_review(&SyncAction::PreviewLocalChanges(
                view.input.sync.mappings[0].notebook_id.clone(),
            ));
            let labels = super::super::tests::painted_sync_form_labels(&mut view);
            assert!(labels.iter().any(|label| label.contains("当前只读")));
            assert!(view.sync_draft.local_selection_controls.is_empty());
            assert!(!view.sync_draft.result_actions.values().any(|action| matches!(
                action,
                SyncAction::QueueExistingNotes { .. } | SyncAction::QueueLocalChanges { .. }
            )));
        }
    }
}
