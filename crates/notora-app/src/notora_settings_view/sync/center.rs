//! 工作区同步概览和按需查看的详情页。页面切换只改变本地视图。
use super::*;
use crate::notora_settings_view::ProductCategory;
use crate::state::SyncCenterTarget;

pub(super) const RECORDS_ID: WidgetId = WidgetId(0x6e73_796e_0001_0001);
pub(super) const OUTBOX_ID: WidgetId = WidgetId(0x6e73_796e_0001_0002);
const SETTINGS_ID: WidgetId = WidgetId(0x6e73_796e_0001_0003);
pub(super) const ISSUES_ID: WidgetId = WidgetId(0x6e73_796e_0001_0005);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CenterPage {
    Overview,
    CurrentNote,
    Records,
    Outbox,
    Issues,
}

pub(in crate::notora_settings_view) struct CenterNavigation {
    entry: SyncCenterTarget,
    pub(super) page: CenterPage,
    previous_category: &'static ProductCategory,
}

impl NotoraSettingsView {
    pub(crate) fn shows_sync_issues(&self) -> bool {
        self.center.as_ref().is_some_and(|center| center.page == CenterPage::Issues)
    }

    pub(crate) fn center_is_open(&self) -> bool {
        self.center.is_some()
    }

    pub(crate) fn set_center_target(&mut self, target: Option<SyncCenterTarget>) -> bool {
        if self.center.as_ref().map(|center| center.entry) == target {
            return false;
        }
        let previous_category =
            self.center.take().map_or(self.active_category, |center| center.previous_category);
        self.clear_sync_workspace_drafts();
        self.notebook_menu = None;
        self.validation = None;
        self.center = target.map(|entry| CenterNavigation {
            entry,
            page: match entry {
                SyncCenterTarget::Workspace => CenterPage::Overview,
                SyncCenterTarget::CurrentNote => CenterPage::CurrentNote,
            },
            previous_category,
        });
        self.active_category =
            if self.center.is_some() { &super::super::SYNC_CATEGORY } else { previous_category };
        self.sync_category_selection();
        self.reset_page_controls();
        true
    }

    pub(super) fn reset_page_controls(&mut self) {
        self.set_control_focus(None);
        self.form.reset_scroll();
        self.form_needs_layout = true;
    }

    pub(in crate::notora_settings_view) fn reset_center_page(&mut self) {
        if let Some(center) = &mut self.center {
            center.page = CenterPage::Overview;
            self.reset_page_controls();
        }
    }

    pub(crate) fn navigate_back(&mut self) -> Option<SettingsOverlayAction> {
        if self.active_category.navigation.id != CATEGORY_ID {
            return None;
        }
        if let Some(dismiss) = self.dismiss_visible_review() {
            return Some(SettingsOverlayAction::NoteStation(dismiss));
        }
        match self.center.as_ref().map(|center| center.page) {
            Some(CenterPage::Issues) if self.back_from_issue() => {
                Some(SettingsOverlayAction::ViewChanged)
            }
            Some(CenterPage::Overview) => None,
            Some(_) => {
                self.reset_center_page();
                Some(SettingsOverlayAction::ViewChanged)
            }
            None => self.settings_back(),
        }
    }

    pub(super) fn center_control(&mut self, id: WidgetId) -> Option<SettingsOverlayAction> {
        let center = self.center.as_mut()?;
        if id == ISSUES_ID {
            self.sync_draft.review = None;
            self.sync_draft.issues.show_list(&self.input.sync);
        }
        center.page = match id {
            ISSUES_ID => CenterPage::Issues,
            RECORDS_ID => CenterPage::Records,
            OUTBOX_ID => CenterPage::Outbox,
            SETTINGS_ID => return Some(SettingsOverlayAction::OpenSyncSettings),
            _ => return None,
        };
        self.reset_page_controls();
        Some(SettingsOverlayAction::ViewChanged)
    }

    pub(super) fn center_sections(
        &mut self,
        page: CenterPage,
        snapshot: &SyncView,
    ) -> Vec<FormSection> {
        match page {
            CenterPage::Issues => self.issue_sections(snapshot),
            CenterPage::Overview => {
                let mut sections = vec![self.overview_section(snapshot)];
                if first_sync_available(snapshot)
                    && snapshot.preview.is_some()
                    && !snapshot.busy
                    && !snapshot.legacy_candidates.is_empty()
                {
                    sections.push(self.legacy_section());
                }
                sections
            }
            CenterPage::CurrentNote => {
                vec![self.current_sync_note_section(snapshot).unwrap_or_else(|| {
                    self.schema().section("当前笔记", "这篇笔记没有同步记录。", vec![])
                })]
            }
            CenterPage::Records => self.results_sections(),
            CenterPage::Outbox => {
                vec![self.outbox_section(snapshot.outbox.clone()).unwrap_or_else(|| {
                    self.schema().section("待发送队列", "没有待发送的变更。", vec![])
                })]
            }
        }
    }

    pub(crate) fn center_shows_detail(&self) -> bool {
        self.center.as_ref().is_some_and(|center| center.page != CenterPage::Overview)
    }

    fn overview_section(&mut self, snapshot: &SyncView) -> FormSection {
        let workspace = if snapshot.workspace_name.is_empty() {
            "当前工作区"
        } else {
            &snapshot.workspace_name
        };
        let target = match snapshot.mappings.as_slice() {
            [] => "尚未选择笔记本".to_owned(),
            [mapping] => mapped_notebook_title(snapshot, &mapping.notebook_id),
            mappings => format!("{} 个旧目录映射", mappings.len()),
        };
        let title = format!("{workspace}  ·  {target}");
        let (action, label) = primary_action(snapshot);
        let first_sync = first_sync_available(snapshot);
        let mut rows = if matches!(action, PREVIEW_ID | PULL_ID)
            && first_sync
            && matches!(snapshot.mappings.as_slice(), [mapping] if mapping.directory.as_os_str().is_empty())
        {
            self.first_sync_rows(snapshot, action, label)
        } else {
            vec![self.primary_row(snapshot, action, label)]
        };
        if first_sync && snapshot.preview.is_some() && !snapshot.busy {
            rows.push(self.sync_button(
                PREVIEW_ID,
                "笔记列表",
                "重新核对本地及群晖笔记。",
                "刷新预览",
                true,
            ));
        }
        let issues = snapshot.review_entries();
        if !issues.is_empty() {
            let conflicts = issues
                .iter()
                .filter(|entry| {
                    matches!(entry.task, crate::note_station::review::Task::Conflict(..))
                })
                .count();
            let label = format!("{} 篇笔记待处理", issues.len());
            rows.insert(
                0,
                self.sync_button(
                    ISSUES_ID,
                    &label,
                    &format!("{conflicts} 篇冲突 · 可逐篇比较或批量处理"),
                    "处理问题",
                    true,
                ),
            );
        } else if !snapshot.review.history.is_empty() {
            rows.push(self.sync_button(
                ISSUES_ID,
                "处理记录",
                "查看本次连接期间的处理结果。",
                "查看结果",
                true,
            ));
        }
        if let SyncPhase::Note { notebook_id, title, activity } = &snapshot.phase {
            let notebook = result_notebook_title(snapshot, notebook_id);
            rows.push(self.sync_detail_row(&format!("{notebook} · {title}"), &activity.label()));
        }
        if let Some(description) = queue_summary(&snapshot.outbox) {
            rows.push(self.sync_button(OUTBOX_ID, "待发送队列", &description, "查看队列", true));
        }
        if snapshot.mappings_reviewed || !snapshot.connected {
            for mapping in snapshot.mappings.iter() {
                rows.push(self.local_preview_row(mapping));
            }
        }
        if !first_sync || !snapshot.items.is_empty() {
            rows.push(self.records_row(snapshot, first_sync));
        }
        if action != SETTINGS_ID {
            let mode = if first_sync {
                match self.sync_draft.first_choice.transfer(snapshot) {
                    Some(FirstTransfer::Merge) => "双向同步",
                    Some(FirstTransfer::Upload) => "仅本次上传",
                    None => "仅下载",
                }
            } else if snapshot.has_enabled_writeback() {
                "双向同步"
            } else if snapshot
                .mapping_writeback
                .iter()
                .any(|setting| setting.preference == WritebackPreference::Enabled)
            {
                "双向同步 · 上传暂不可用"
            } else {
                "仅下载"
            };
            rows.push(self.sync_button(SETTINGS_ID, "同步设置", mode, "设置", true));
        }
        let summary = if first_sync
            && self.sync_draft.first_choice.transfer(snapshot).is_some()
            && snapshot.preview.is_some()
        {
            ""
        } else if first_sync {
            snapshot.message.as_str()
        } else if action != PULL_ID {
            ""
        } else if snapshot.has_enabled_writeback() {
            "先发送已授权的本地变更，再下载群晖更新。"
        } else {
            "仅从群晖下载笔记和附件，不上传本地更改。"
        };
        self.schema().section(&title, summary, rows)
    }

    fn first_sync_rows(
        &mut self,
        snapshot: &SyncView,
        action: WidgetId,
        label: &str,
    ) -> Vec<FormRow> {
        let (selected, description) = match self.sync_draft.first_choice.transfer(snapshot) {
            None => (FIRST_DOWNLOAD_ID, "从群晖下载，保留本地笔记。"),
            Some(FirstTransfer::Upload) => {
                (FIRST_UPLOAD_ID, "只新增，不下载。完成后关闭自动同步。")
            }
            Some(FirstTransfer::Merge) => {
                let verified = snapshot.mapping_writeback.iter().any(|setting| {
                    setting.can_create
                        && snapshot.editable_notebooks.contains(&setting.mapping.notebook_id)
                });
                let description = if !verified {
                    "本次合并会上传预览中的笔记。后续自动上传需通过写入验证。"
                } else if snapshot.automatic {
                    "合并后自动上传新建和修改的笔记。两端同时修改时保留冲突。"
                } else {
                    "合并后新建和修改会加入队列，点击「立即同步」后上传。"
                };
                (FIRST_MERGE_ID, description)
            }
        };
        let mut rows = vec![self.schema().field(SettingsFieldSpec::segmented(
            "首次同步",
            Some(description),
            &[(FIRST_DOWNLOAD_ID, "下载"), (FIRST_UPLOAD_ID, "上传"), (FIRST_MERGE_ID, "双向合并")],
            selected,
        ))];
        self.sync_draft.local_selection_controls.clear();
        if action == PREVIEW_ID || selected == FIRST_DOWNLOAD_ID {
            rows.push(self.primary_row(snapshot, action, label));
            return rows;
        }
        let Some(preview) = &snapshot.first_upload else {
            let reason = if snapshot.legacy_candidates.is_empty() {
                "需要可写的群晖笔记本及 v3 新建接口。"
            } else {
                "请先处理旧笔记，再刷新预览。"
            };
            rows.push(self.sync_button(CONFIRM_FIRST_ID, "无法上传", reason, "确认上传", false));
            return rows;
        };
        let plan = &preview.plan;
        let uploads = plan.upload_count() + self.sync_draft.selected_local_notes.len();
        let downloads = if selected == FIRST_MERGE_ID { preview.downloads } else { 0 };
        let totals =
            format!("下载 {downloads} 篇 · 上传 {uploads} 篇 · 同名 {} 篇", plan.conflicts().len());
        let explanation = format!("仅上传根目录无附件笔记，跳过 {} 篇。", plan.skipped_count());
        let confirm = if selected == FIRST_MERGE_ID { "确认合并" } else { "确认上传" };
        rows.push(self.sync_button(
            CONFIRM_FIRST_ID,
            &totals,
            &explanation,
            confirm,
            selected == FIRST_MERGE_ID || uploads > 0,
        ));
        for (title, reason) in plan.format_issues() {
            rows.push(self.sync_detail_row(&format!("仅本地 · {title}"), &reason.to_string()));
        }
        for entry in plan.conflicts() {
            let id = self.add_result_action(None);
            self.sync_draft.local_selection_controls.insert(id, entry.note_id);
            rows.push(self.switch_row(
                id,
                &format!("同名 · {}", entry.title),
                "另建一篇上传，不覆盖群晖原件。",
                self.sync_draft.selected_local_notes.contains(&entry.note_id),
            ));
        }
        rows
    }

    fn records_row(&self, snapshot: &SyncView, first_sync: bool) -> FormRow {
        let description = if first_sync {
            "查看之前的同步记录。"
        } else {
            snapshot.full_pull_failure.as_deref().unwrap_or(&snapshot.message)
        };
        self.sync_button(RECORDS_ID, "同步记录", description, "查看记录", true)
    }

    fn primary_row(&self, snapshot: &SyncView, id: WidgetId, label: &str) -> FormRow {
        let (status, description) = match id {
            PREVIEW_ID => ("同步预览".to_owned(), "核对笔记数量，确认后再同步。".to_owned()),
            PULL_ID if !snapshot.mappings_reviewed => {
                let description = "下载笔记和附件，不上传本地已有笔记。";
                ("确认同步".to_owned(), description.to_owned())
            }
            _ => {
                let status = snapshot.short_status().unwrap_or_else(|| "尚未连接群晖".into());
                (status, last_success(snapshot))
            }
        };
        let theme = self.settings_theme.application;
        let mut button = SettingsActionButton::new(id, label, true).build(theme);
        button.set_style(ui::button::ButtonStyle {
            background: theme.accent,
            foreground: theme.on_accent,
            hover_background: theme.accent,
            pressed_background: theme.accent,
            border: theme.accent,
            ..ui::button::ButtonStyle::action(theme)
        });
        settings_form_row(&status, Some(&description), Box::new(button), self.schema().row_style())
            .with_column_control_width_logical(TEXT_BOX_WIDTH_LOGICAL)
    }
}

pub(super) fn first_sync_available(snapshot: &SyncView) -> bool {
    snapshot.connected
        && !snapshot.mappings_reviewed
        && match snapshot.mappings.as_slice() {
            [] => false,
            [mapping] if mapping.directory.as_os_str().is_empty() => {
                snapshot.notebook_is_available(&mapping.notebook_id)
            }
            _ => true,
        }
}

fn primary_action(snapshot: &SyncView) -> (WidgetId, &'static str) {
    match snapshot.phase {
        SyncPhase::WaitingLogin | SyncPhase::WaitingOtp => (SETTINGS_ID, "重新登录"),
        SyncPhase::Listing
        | SyncPhase::WaitingWorkspace
        | SyncPhase::Transferring { .. }
        | SyncPhase::Note { .. }
        | SyncPhase::WaitingNetwork
        | SyncPhase::WaitingServer { .. }
            if !snapshot.mappings.is_empty() =>
        {
            (PAUSE_ID, "暂停")
        }
        _ if snapshot.busy || !snapshot.workspace_open => (SETTINGS_ID, "同步设置"),
        _ if !snapshot.connected => (SETTINGS_ID, "登录群晖"),
        _ if snapshot.mappings.is_empty() => (SETTINGS_ID, "选择笔记本"),
        _ if first_sync_available(snapshot) => match snapshot.preview {
            None => (PREVIEW_ID, "预览首次同步"),
            Some(_) => (PULL_ID, "开始首次同步"),
        },
        _ if !snapshot.mappings_reviewed => (SETTINGS_ID, "重新选择笔记本"),
        SyncPhase::Paused => (PULL_ID, "继续同步"),
        SyncPhase::Idle => (PULL_ID, "立即同步"),
        _ => (SETTINGS_ID, "同步设置"),
    }
}

fn queue_summary(outbox: &OutboxView) -> Option<String> {
    let OutboxView::Ready(operations) = outbox else {
        return Some("无法读取本地队列".into());
    };
    if operations.is_empty() {
        return None;
    }
    let waiting = operations.iter().filter(|op| op.state == QueuedNoteState::Waiting).count();
    let pending = operations.len() - waiting;
    Some(match (waiting, pending) {
        (0, _) => format!("{pending} 项待处理"),
        (_, 0) => format!("{waiting} 项待发送"),
        _ => format!("{waiting} 项待发送 · {pending} 项待处理"),
    })
}

fn last_success(snapshot: &SyncView) -> String {
    let Some(success) = snapshot.last_success else {
        return if snapshot.mappings_reviewed {
            "尚未完整下载群晖笔记"
        } else {
            "尚未完成首次同步"
        }
        .into();
    };
    let elapsed = success.elapsed().unwrap_or_default();
    const SECONDS_PER_MINUTE: u64 = 60;
    const MINUTES_PER_HOUR: u64 = 60;
    const MINUTES_PER_DAY: u64 = MINUTES_PER_HOUR * 24;
    let minutes = elapsed.as_secs() / SECONDS_PER_MINUTE;
    let ago = match minutes {
        0 => "刚刚".to_owned(),
        n if n < MINUTES_PER_HOUR => format!("{n} 分钟前"),
        n if n < MINUTES_PER_DAY => format!("{} 小时前", n / MINUTES_PER_HOUR),
        n => format!("{} 天前", n / MINUTES_PER_DAY),
    };
    format!("上次完整同步 · {ago}")
}

#[cfg(test)]
mod tests {
    use super::super::tests::painted_sync_form_labels;
    use super::*;
    use crate::settings_overlay::SettingsOverlayInput;

    fn configured() -> SettingsOverlayInput {
        let mut input = SettingsOverlayInput::default();
        input.sync.workspace_open = true;
        input.sync.workspace_name = "项目日志".into();
        input.sync.server = "https://nas.example".into();
        input.sync.connected = true;
        input.sync.mappings_reviewed = true;
        input.sync.notebooks = Arc::new(vec![Notebook {
            object_id: "meeting-id".into(),
            title: "周会".into(),
            kind: NotebookKind::Standard,
            access: NotebookAccess::ReadOnly,
        }]);
        input.sync.mappings =
            Arc::new(vec![Mapping { notebook_id: "meeting-id".into(), directory: PathBuf::new() }]);
        input
    }

    #[test]
    fn sync_center_previews_before_the_first_download_and_then_offers_manual_sync() {
        let mut input = configured();
        input.sync.mappings_reviewed = false;
        let mut view = NotoraSettingsView::new(input.clone());
        view.set_center_target(Some(SyncCenterTarget::Workspace));
        for phase in [SyncPhase::Idle, SyncPhase::Paused] {
            input.sync.phase = phase;
            view.set_input(input.clone());
            let labels = painted_sync_form_labels(&mut view);
            assert!(labels.iter().any(|s| s == "预览首次同步"), "{labels:?}");
            assert!(
                !labels
                    .iter()
                    .any(|s| matches!(s.as_str(), "立即同步" | "开始首次同步" | "继续同步"))
            );
            assert_eq!(
                view.activate_sync_control(PREVIEW_ID),
                Some(SettingsOverlayAction::NoteStation(SyncAction::Preview))
            );
        }
        input.sync.preview = Some(2);
        input.sync.message = "预览 · 新增 2 篇 · 已绑定 0 篇".into();
        input.sync.phase = SyncPhase::Idle;
        view.set_input(input.clone());
        let labels = painted_sync_form_labels(&mut view);
        assert_eq!(labels.iter().filter(|s| s.contains("新增 2 篇")).count(), 1, "{labels:?}");
        assert!(labels.iter().any(|s| s == "开始首次同步"), "{labels:?}");
        assert!(labels.iter().any(|s| s.contains("不上传")), "{labels:?}");
        assert_eq!(
            view.activate_sync_control(PULL_ID),
            Some(SettingsOverlayAction::NoteStation(SyncAction::Pull))
        );
        input.sync.mappings_reviewed = true;
        input.sync.automatic = false;
        view.set_input(input);
        let labels = painted_sync_form_labels(&mut view);
        assert!(labels.iter().any(|s| s == "立即同步"), "{labels:?}");
        assert!(labels.iter().any(|s| s == "已有笔记"));
        assert!(labels.iter().all(|s| s != "开始首次同步"));
        assert_eq!(
            view.activate_sync_control(PULL_ID),
            Some(SettingsOverlayAction::NoteStation(SyncAction::Pull))
        );
    }

    #[test]
    fn first_sync_requires_an_accessible_target_and_an_idle_connection() {
        let mut input = configured();
        input.sync.mappings_reviewed = false;
        input.sync.preview = Some(2);
        for phase in [SyncPhase::WaitingLogin, SyncPhase::WaitingOtp, SyncPhase::Listing] {
            input.sync.phase = phase;
            assert_ne!(primary_action(&input.sync).0, PULL_ID);
        }
        input.sync.phase = SyncPhase::Idle;
        input.sync.busy = true;
        assert_ne!(primary_action(&input.sync).0, PULL_ID);
        input.sync.busy = false;
        input.sync.notebooks = Arc::default();
        assert_eq!(primary_action(&input.sync).0, SETTINGS_ID);
    }

    #[test]
    fn manual_sync_explains_the_direction_and_routes_missing_setup_to_settings() {
        let mut input = configured();
        let mut view = NotoraSettingsView::new(input.clone());
        view.set_center_target(Some(SyncCenterTarget::Workspace));
        let labels = painted_sync_form_labels(&mut view);
        assert!(labels.iter().any(|s| s.contains("仅从群晖下载")), "{labels:?}");
        input.sync.mapping_writeback = Arc::new(vec![crate::note_station::MappingWriteSetting {
            source_id: uuid::Uuid::new_v4(),
            mapping: input.sync.mappings[0].clone(),
            preference: WritebackPreference::Enabled,
            can_enable: true,
            can_create: true,
            can_create_with_attachments: false,
        }]);
        view.set_input(input.clone());
        let labels = painted_sync_form_labels(&mut view);
        assert!(labels.iter().any(|s| s.contains("先发送")), "{labels:?}");
        input.sync.mappings = Arc::default();
        assert_eq!(primary_action(&input.sync), (SETTINGS_ID, "选择笔记本"));
        input.sync.connected = false;
        assert_eq!(primary_action(&input.sync), (SETTINGS_ID, "登录群晖"));
    }

    #[test]
    fn sync_center_overview_follows_connection_without_exposing_configuration() {
        let mut input = configured();
        let mut view = NotoraSettingsView::new(input.clone());
        view.set_center_target(Some(SyncCenterTarget::Workspace));
        for (phase, action) in [
            (SyncPhase::Idle, "立即同步"),
            (SyncPhase::Listing, "暂停"),
            (SyncPhase::Paused, "继续同步"),
            (SyncPhase::WaitingLogin, "重新登录"),
            (SyncPhase::WaitingNetwork, "暂停"),
        ] {
            input.sync.phase = phase;
            view.set_input(input.clone());
            let labels = painted_sync_form_labels(&mut view);
            assert!(labels.iter().any(|s| s == action), "{labels:?}");
            assert!(labels.iter().any(|s| s.contains("项目日志") && s.contains("周会")));
            assert!(
                !labels
                    .iter()
                    .any(|s| matches!(s.as_str(), "密码" | "服务地址" | "待发送队列" | "验证码"))
            );
        }
    }

    #[test]
    fn sync_center_records_are_local_navigation_and_workspace_switch_clears_selection() {
        let mut input = configured();
        let mut view = NotoraSettingsView::new(input.clone());
        view.set_center_target(Some(SyncCenterTarget::Workspace));
        assert_eq!(
            view.activate_sync_control(RECORDS_ID),
            Some(SettingsOverlayAction::ViewChanged)
        );
        assert_eq!(view.navigate_back(), Some(SettingsOverlayAction::ViewChanged));
        assert_eq!(view.navigate_back(), None);
        view.set_center_target(Some(SyncCenterTarget::CurrentNote));
        input.sync.workspace_key = Some((notora_core::WorkspaceId::generate(), 1));
        view.set_input(input);
        assert_eq!(view.navigate_back(), None);
        assert_eq!(
            view.activate_sync_control(SETTINGS_ID),
            Some(SettingsOverlayAction::OpenSyncSettings)
        );
    }

    #[test]
    fn sync_center_new_entry_does_not_resume_a_previous_review() {
        let mut input = crate::settings_overlay::SettingsOverlayInput::default();
        input.sync.workspace_open = true;
        input.sync.recycle_preview = Some(Arc::default());
        let mut view = NotoraSettingsView::new(input);
        view.focus_sync_category();
        view.track_review(&SyncAction::PreviewRecycleBatch);
        assert!(painted_sync_form_labels(&mut view).iter().any(|s| s == "回收同步预览"));
        view.leave_sync_page();
        for entry in [SyncCenterTarget::Workspace, SyncCenterTarget::CurrentNote] {
            view.set_center_target(Some(entry));
            let labels = painted_sync_form_labels(&mut view);
            assert!(!labels.iter().any(|s| s.contains("回收同步预览")), "{labels:?}");
            assert!(!matches!(view.navigate_back(), Some(SettingsOverlayAction::NoteStation(_))));
        }
    }

    #[test]
    fn sync_center_primary_action_is_visible_and_clickable_in_a_narrow_window() {
        use ui::{
            AccessibilityContext, Event, EventCtx, LayoutCtx, MouseButton, NoopMeasure, Rect,
            Widget,
        };
        let mut input = configured();
        input.sync.workspace_name = "非常长的项目名称".repeat(10);
        input.sync.mappings = Arc::new(vec![Mapping {
            notebook_id: "长笔记本名".repeat(10),
            directory: PathBuf::new(),
        }]);
        for (theme, dpi) in [(ui::theme::test_theme(), 1.0), (ui::theme::test_light_theme(), 2.0)] {
            let mut view = NotoraSettingsView::new(input.clone());
            view.set_center_target(Some(SyncCenterTarget::Workspace));
            let mut measure = NoopMeasure;
            view.set_rect(
                Rect::new(0.0, 0.0, 380.0 * dpi, 320.0 * dpi),
                &mut LayoutCtx { ui_measure: None, measure: &mut measure, theme: &theme, dpi },
            );
            let mut nodes = Vec::new();
            view.form.collect_accessibility_nodes(
                &AccessibilityContext::new(view.form_rect.x, view.form_rect.y),
                &mut nodes,
            );
            let button = nodes
                .iter()
                .flat_map(|node| &node.children)
                .find(|node| node.id == PULL_ID.into())
                .expect("同步按钮首屏可见")
                .bounds;
            assert!(button.y >= view.form_rect.y && button.bottom() <= view.form_rect.bottom());
            let (px, py) = (button.x + button.w * 0.5, button.y + button.h * 0.5);
            let mut context = EventCtx::new(&theme, dpi);
            let press = view
                .route_event(&Event::MouseDown { px, py, button: MouseButton::Left }, &mut context);
            assert!(!matches!(press, Some(SettingsOverlayAction::NoteStation(_))));
            assert_eq!(
                view.route_event(
                    &Event::MouseUp { px, py, button: MouseButton::Left },
                    &mut context
                ),
                Some(SettingsOverlayAction::NoteStation(SyncAction::Pull))
            );
        }
    }
}
