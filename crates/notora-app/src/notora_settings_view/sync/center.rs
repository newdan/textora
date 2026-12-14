//! 工作区同步概览和按需查看的详情页。页面切换只改变本地视图。
use super::*;
use crate::notora_settings_view::ProductCategory;
use crate::state::SyncCenterTarget;

pub(super) const RECORDS_ID: WidgetId = WidgetId(0x6e73_796e_0001_0001);
pub(super) const OUTBOX_ID: WidgetId = WidgetId(0x6e73_796e_0001_0002);
const SETTINGS_ID: WidgetId = WidgetId(0x6e73_796e_0001_0003);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CenterPage {
    Overview,
    CurrentNote,
    Records,
    Outbox,
}

pub(in crate::notora_settings_view) struct CenterNavigation {
    entry: SyncCenterTarget,
    pub(super) page: CenterPage,
    previous_category: &'static ProductCategory,
}

impl NotoraSettingsView {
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

    fn reset_page_controls(&mut self) {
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
        center.page = match id {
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
            CenterPage::Overview => vec![self.overview_section(snapshot)],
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

    fn overview_section(&self, snapshot: &SyncView) -> FormSection {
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
        let status = snapshot.short_status().unwrap_or_else(|| "尚未连接群晖".into());
        let mut rows = vec![self.primary_row(snapshot, &status)];
        if let SyncPhase::Note { notebook_id, title, activity } = &snapshot.phase {
            let notebook = result_notebook_title(snapshot, notebook_id);
            rows.push(self.sync_detail_row(&format!("{notebook} · {title}"), &activity.label()));
        }
        if let Some(description) = queue_summary(&snapshot.outbox) {
            rows.push(self.sync_button(OUTBOX_ID, "待发送队列", &description, "查看队列", true));
        }
        let abnormal = snapshot
            .items
            .iter()
            .any(|item| item.state.requires_attention() || snapshot.has_active_conflict(item));
        let description = snapshot.full_pull_failure.as_deref().unwrap_or(&snapshot.message);
        rows.push(self.sync_button(
            RECORDS_ID,
            "同步记录",
            description,
            if abnormal { "查看问题" } else { "查看记录" },
            true,
        ));
        if primary_action(snapshot).0 != SETTINGS_ID {
            let mode =
                if snapshot.has_enabled_writeback() { "已启用写入" } else { "只读同步" };
            rows.push(self.sync_button(SETTINGS_ID, "同步设置", mode, "设置", true));
        }
        FormSection::new(
            Label::new(title, LabelStyle::form_section_title()),
            None,
            rows,
            SettingsSectionSpec::standard_style(self.row_height_logical()),
        )
    }

    fn primary_row(&self, snapshot: &SyncView, status: &str) -> FormRow {
        let (id, label) = primary_action(snapshot);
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
        settings_form_row(
            status,
            Some(&last_success(snapshot)),
            Box::new(button),
            self.schema().row_style(),
        )
        .with_column_control_width_logical(TEXT_BOX_WIDTH_LOGICAL)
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
        _ if !snapshot.connected || snapshot.mappings.is_empty() => (SETTINGS_ID, "同步设置"),
        _ if !snapshot.mappings_reviewed => (SETTINGS_ID, "核对首次同步"),
        SyncPhase::Paused => (PULL_ID, "继续同步"),
        SyncPhase::Idle if !snapshot.busy => (PULL_ID, "立即同步"),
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
    let Some(success) = snapshot.last_success else { return "尚未完成首次同步".into() };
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
    fn sync_center_defers_first_confirmation_to_the_preview_in_settings() {
        let mut input = configured();
        input.sync.mappings_reviewed = false;
        input.sync.preview = Some(5);
        for phase in [SyncPhase::Idle, SyncPhase::Paused] {
            input.sync.phase = phase;
            let mut view = NotoraSettingsView::new(input.clone());
            view.set_center_target(Some(SyncCenterTarget::Workspace));
            let labels = painted_sync_form_labels(&mut view);
            assert!(labels.iter().any(|s| s == "核对首次同步"), "{labels:?}");
            assert!(!labels.iter().any(|s| matches!(s.as_str(), "立即同步" | "继续同步")));
            assert_eq!(
                view.activate_sync_control(SETTINGS_ID),
                Some(SettingsOverlayAction::OpenSyncSettings)
            );
        }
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
