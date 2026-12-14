use super::*;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum ConfigurationPage {
    #[default]
    Overview,
    Connection,
    Maintenance,
}

impl NotoraSettingsView {
    pub(super) fn configuration_sections(&mut self, snapshot: &SyncView) -> Vec<FormSection> {
        match self.sync_draft.configuration_page {
            ConfigurationPage::Connection => return vec![self.connection_management(snapshot)],
            ConfigurationPage::Maintenance => return vec![self.maintenance_section(snapshot)],
            ConfigurationPage::Overview => {}
        }
        let mut sections = vec![self.workspace_notebook_section(snapshot)];
        if !snapshot.connected {
            let status = if snapshot.message.is_empty() {
                "登录 DSM 后选择同步笔记本。"
            } else {
                &snapshot.message
            };
            sections.push(self.schema().section(
                "Synology Note Station",
                status,
                self.login_rows(snapshot),
            ));
        }
        if !snapshot.server.is_empty()
            && (!snapshot.mappings_reviewed
                || snapshot
                    .mappings
                    .iter()
                    .any(|mapping| !mapping.directory.as_os_str().is_empty()))
            && !snapshot.mappings.is_empty()
        {
            sections.push(self.setup_section(snapshot));
        }
        if let [mapping] = snapshot.mappings.as_slice()
            && mapping.directory.as_os_str().is_empty()
        {
            sections.push(self.existing_notes_section(mapping));
        }
        if !snapshot.legacy_candidates.is_empty() {
            sections.push(self.legacy_section());
        }
        if snapshot.diagnostics_available || !snapshot.baselines.is_empty() {
            let row = self.sync_button(
                MAINTENANCE_ID,
                "诊断与维护",
                "检查附件、查看回收预览或导出诊断。",
                "维护选项",
                true,
            );
            sections.push(self.schema().section("高级", "", vec![row]));
        }
        sections
    }

    pub(super) fn workspace_controls(&self, snapshot: &SyncView) -> Vec<FormRow> {
        let mut rows = Vec::new();
        if !snapshot.server.is_empty() {
            let account = format!("{} · {}", snapshot.account, snapshot.server);
            rows.push(self.sync_button(
                MANAGE_CONNECTION_ID,
                "DSM 账号",
                &account,
                "管理",
                !snapshot.busy,
            ));
            rows.push(self.switch_row(
                AUTOMATIC_ID,
                "自动同步",
                "打开工作区时检查，之后每 10 分钟检查。",
                snapshot.automatic,
            ));
        }
        rows.push(self.sync_button(
            OPEN_CENTER_ID,
            "同步进度与记录",
            "查看进度或处理同步问题。",
            "打开同步中心",
            true,
        ));
        rows
    }

    fn login_rows(&self, snapshot: &SyncView) -> Vec<FormRow> {
        let mut rows = vec![
            self.text_row(
                SERVER_ID,
                "服务地址",
                "HTTPS，可指定 DSM 端口。",
                &snapshot.server,
                "https://nas.example:5001",
            ),
            self.text_row(ACCOUNT_ID, "账号", "DSM 登录账号。", &snapshot.account, ""),
            self.secret_row(PASSWORD_ID, "密码", self.sync_draft.password.as_ref()),
        ];
        if !snapshot.connected && snapshot.phase == SyncPhase::WaitingOtp {
            rows.push(self.secret_row(OTP_ID, "验证码", self.sync_draft.otp.as_ref()));
        }
        if snapshot.remember_available {
            rows.push(self.switch_row(
                REMEMBER_ID,
                "记住登录",
                "保存在此设备的系统凭据库。",
                self.remember_login_checked(),
            ));
        }
        rows.push(self.sync_button(
            CONNECT_ID,
            "DSM 连接",
            "验证 HTTPS、会话和笔记本读取权限。",
            "测试连接",
            !snapshot.busy && snapshot.phase != SyncPhase::Disconnecting,
        ));
        rows
    }

    fn connection_management(&self, snapshot: &SyncView) -> FormSection {
        let mut rows = self.login_rows(snapshot);
        rows.insert(0, self.configuration_back_row());
        if !snapshot.server.is_empty() {
            rows.push(self.sync_button(
                DISCONNECT_ID,
                "断开连接",
                "保留工作区中的笔记和附件。",
                "断开",
                snapshot.phase != SyncPhase::Disconnecting,
            ));
        }
        self.schema().section("管理连接", &snapshot.message, rows)
    }

    fn setup_section(&mut self, snapshot: &SyncView) -> FormSection {
        let mut rows = Vec::new();
        if !snapshot.mappings_reviewed && !snapshot.mappings.is_empty() {
            rows.extend(self.first_preview_rows(snapshot));
        }
        for mapping in
            snapshot.mappings.iter().filter(|mapping| !mapping.directory.as_os_str().is_empty())
        {
            rows.push(self.mapping_writeback_row(mapping));
            rows.push(self.sync_action_row(
                SyncAction::PreviewLocalChanges(mapping.notebook_id.clone()),
                "本地变更",
                &mapping_directory_title(&mapping.directory),
                "预览变更",
            ));
        }
        let summary = if snapshot.mappings_reviewed { "" } else { &snapshot.message };
        let title = if snapshot.mappings_reviewed { "目录映射" } else { "首次同步" };
        self.schema().section(title, summary, rows)
    }

    fn first_preview_rows(&self, snapshot: &SyncView) -> Vec<FormRow> {
        let ready = snapshot.connected && !snapshot.busy;
        let mut rows = vec![self.sync_button(
            PREVIEW_ID,
            "首次预览",
            "核对群晖笔记、可接管的本地笔记和待确认事项。",
            "预览",
            ready,
        )];
        if snapshot.preview.is_some() {
            rows.push(self.sync_button(
                PULL_ID,
                "确认预览",
                "同步笔记与附件。已有笔记的上传在独立预览中确认。",
                "开始首次同步",
                ready,
            ));
        }
        rows
    }

    fn maintenance_section(&mut self, snapshot: &SyncView) -> FormSection {
        let mut rows = vec![self.configuration_back_row()];
        if snapshot.diagnostics_available {
            rows.push(self.sync_button(
                DIAGNOSTICS_ID,
                "连接诊断",
                "导出操作耗时、能力版本及错误码。",
                "导出诊断",
                !snapshot.busy,
            ));
        }
        if snapshot.baselines.iter().any(|baseline| !baseline.resources.is_empty()) {
            rows.push(self.sync_button(
                CHECK_ATTACHMENTS_ID,
                "本地附件",
                "离线校验附件的位置、大小和内容。",
                "检查附件",
                !snapshot.busy,
            ));
        }
        if !snapshot.baselines.is_empty() {
            rows.push(self.sync_action_row(
                SyncAction::PreviewRecycleBatch,
                "本机回收",
                "查看哪些同步笔记已移入本机回收站。",
                "查看回收预览",
            ));
        }
        self.schema().section("维护", "", rows)
    }

    fn configuration_back_row(&self) -> FormRow {
        self.sync_button(SETTINGS_BACK_ID, "同步设置", "", "返回", true)
    }

    pub(super) fn open_configuration_page(
        &mut self,
        page: ConfigurationPage,
    ) -> Option<SettingsOverlayAction> {
        if self.center.is_some() {
            return None;
        }
        self.clear_sync_credentials();
        self.sync_draft.configuration_page = page;
        self.set_control_focus(None);
        self.form.reset_scroll();
        Some(SettingsOverlayAction::ViewChanged)
    }
}
