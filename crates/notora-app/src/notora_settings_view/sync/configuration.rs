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
            sections.push(self.sign_in_section(snapshot));
        } else if snapshot.mappings_reviewed && !snapshot.mappings.is_empty() {
            self.add_mapping_sections(snapshot, &mut sections);
        }
        if snapshot.diagnostics_available
            || !snapshot.baselines.is_empty()
            || (!snapshot.connected && !snapshot.server.is_empty())
        {
            let row = self.sync_button(
                MAINTENANCE_ID,
                "诊断与维护",
                if snapshot.connected {
                    "检查附件或导出诊断。"
                } else {
                    "打开同步中心、管理连接或导出诊断。"
                },
                "维护选项",
                true,
            );
            sections.push(self.schema().section("高级", "", vec![row]));
        }
        sections
    }

    fn add_mapping_sections(&mut self, snapshot: &SyncView, sections: &mut Vec<FormSection>) {
        if let [mapping] = snapshot.mappings.as_slice()
            && mapping.directory.as_os_str().is_empty()
        {
            if let Some(setting) = snapshot.mapping_write_setting(mapping) {
                let row = if setting.can_enable
                    && snapshot.editable_notebooks.contains(&mapping.notebook_id)
                {
                    self.sync_direction_row(snapshot, setting)
                } else if setting.preference == WritebackPreference::Enabled || setting.can_enable {
                    self.mapping_writeback_row(mapping)
                } else {
                    self.sync_detail_row("同步方向", "仅下载 · 当前笔记本尚未通过写入验证")
                };
                sections.push(self.schema().section("同步方式", "", vec![row]));
            }
            return;
        }
        let rows =
            snapshot.mappings.iter().map(|mapping| self.mapping_writeback_row(mapping)).collect();
        sections.push(self.schema().section("目录映射", "", rows));
    }

    fn sync_direction_row(
        &mut self,
        snapshot: &SyncView,
        setting: &crate::note_station::MappingWriteSetting,
    ) -> FormRow {
        let two_way = setting.preference == WritebackPreference::Enabled;
        let mut option = |enabled| {
            self.add_result_action((!snapshot.busy && enabled != two_way).then(|| {
                SyncAction::SetWritebackEnabled {
                    source_id: setting.source_id,
                    mapping: setting.mapping.clone(),
                    enabled,
                }
            }))
        };
        let merge = option(true);
        let download = option(false);
        let description = match (two_way, snapshot.automatic) {
            (true, true) => "保存后上传新建和修改的笔记。两端同时修改时保留冲突。",
            (true, false) => "新建和修改会加入队列，点击「立即同步」后上传。",
            (false, _) => "仅从群晖下载更新。本地修改和待发送记录会保留。",
        };
        self.schema().field(SettingsFieldSpec::segmented(
            "同步方向",
            Some(description),
            &[(merge, "双向同步"), (download, "仅下载")],
            if two_way { merge } else { download },
        ))
    }

    pub(super) fn workspace_controls(&self, snapshot: &SyncView) -> Vec<FormRow> {
        let mut rows = vec![self.sync_button(
            MANAGE_CONNECTION_ID,
            "DSM 账号",
            &format!("{} · {}", snapshot.account, snapshot.server),
            "管理",
            !snapshot.busy,
        )];
        if snapshot.mappings_reviewed && !snapshot.mappings.is_empty() {
            rows.push(self.switch_row(
                AUTOMATIC_ID,
                "自动同步",
                "打开工作区后定期检查群晖更新，双向同步时保存后自动上传。",
                snapshot.automatic,
            ));
        }
        rows.push(self.center_entry(snapshot));
        rows
    }

    fn center_entry(&self, snapshot: &SyncView) -> FormRow {
        if center::first_sync_available(snapshot) {
            return self.sync_button(
                OPEN_CENTER_ID,
                "同步中心",
                "预览并下载群晖笔记。",
                "前往首次同步",
                true,
            );
        }
        self.sync_button(
            OPEN_CENTER_ID,
            "同步中心",
            "手动同步、查看记录或处理问题。",
            "打开同步中心",
            true,
        )
    }

    fn sign_in_section(&self, snapshot: &SyncView) -> FormSection {
        if snapshot.phase == SyncPhase::WaitingOtp {
            let account = self.text_drafts.get(&ACCOUNT_ID).unwrap_or(&snapshot.account);
            let rows = vec![
                self.secret_row(OTP_ID, "验证码", self.sync_draft.otp.as_ref()),
                self.sync_button(CONNECT_ID, "双重验证", account, "验证并登录", !snapshot.busy),
                self.sync_button(MANAGE_CONNECTION_ID, "登录信息", "", "更换账号", !snapshot.busy),
            ];
            return self.schema().section("验证 DSM 账号", &snapshot.message, rows);
        }
        self.schema().section("登录群晖", &snapshot.message, self.login_rows(snapshot))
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
            self.text_row(ACCOUNT_ID, "DSM 账号", "需有群晖笔记访问权限。", &snapshot.account, ""),
            self.secret_row(PASSWORD_ID, "密码", self.sync_draft.password.as_ref()),
        ];
        if snapshot.remember_available {
            rows.push(self.switch_row(
                REMEMBER_ID,
                "记住登录",
                "密码加密保存在本机。",
                self.remember_login_checked(),
            ));
        }
        rows.push(self.sync_button(
            CONNECT_ID,
            "Note Station",
            if snapshot.connected {
                "验证成功后保存更改。"
            } else {
                "登录后可选择群晖笔记本。"
            },
            if snapshot.busy {
                "连接中…"
            } else if snapshot.connected {
                "保存并重新登录"
            } else {
                "登录"
            },
            !snapshot.busy && snapshot.phase != SyncPhase::Disconnecting,
        ));
        rows
    }

    fn connection_management(&self, snapshot: &SyncView) -> FormSection {
        let mut rows = self.login_rows(snapshot);
        rows.insert(0, self.configuration_back_row());
        if !snapshot.server.is_empty() {
            rows.push(self.disconnect_row(snapshot));
        }
        let message = if snapshot.phase == SyncPhase::WaitingOtp { "" } else { &snapshot.message };
        self.schema().section("管理连接", message, rows)
    }

    fn disconnect_row(&self, snapshot: &SyncView) -> FormRow {
        self.sync_button(
            DISCONNECT_ID,
            "断开连接",
            "清除本机登录信息，保留笔记和附件。",
            "断开",
            snapshot.phase != SyncPhase::Disconnecting,
        )
    }

    fn maintenance_section(&mut self, snapshot: &SyncView) -> FormSection {
        let mut rows = vec![self.configuration_back_row()];
        if !snapshot.connected && !snapshot.server.is_empty() {
            rows.push(self.center_entry(snapshot));
            for mapping in snapshot.mappings.iter() {
                if snapshot
                    .mapping_write_setting(mapping)
                    .is_some_and(|setting| setting.preference == WritebackPreference::Enabled)
                {
                    rows.push(self.mapping_writeback_row(mapping));
                }
                rows.push(self.selected_notebook_row(snapshot, mapping));
            }
            rows.push(self.disconnect_row(snapshot));
        }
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
        if self.input.sync.phase == SyncPhase::WaitingOtp {
            let submitted = self.sync_draft.submitted_login.take();
            self.clear_sync_credentials();
            if let Some(login) = submitted {
                self.text_drafts.insert(SERVER_ID, login.server.clone());
                self.text_drafts.insert(ACCOUNT_ID, login.account.clone());
                self.sync_draft.remember = login.remember;
                self.sync_draft.submitted_login = Some(login);
            }
        } else {
            self.clear_sync_credentials();
        }
        self.sync_draft.configuration_page = page;
        self.set_control_focus(None);
        self.form.reset_scroll();
        Some(SettingsOverlayAction::ViewChanged)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::painted_sync_form_labels;
    use super::*;
    use crate::settings_overlay::SettingsOverlayInput;

    const TARGET: &str = "1026_opaqueNotebookId";

    fn saved_target() -> SettingsOverlayInput {
        let mut input = SettingsOverlayInput::default();
        input.sync.workspace_open = true;
        input.sync.workspace_name = "tips".into();
        input.sync.server = "https://nas.example".into();
        input.sync.account = "reader".into();
        input.sync.phase = SyncPhase::WaitingLogin;
        input.sync.message = "请登录以继续同步".into();
        input.sync.mappings =
            Arc::new(vec![Mapping { notebook_id: TARGET.into(), directory: PathBuf::new() }]);
        input
    }

    fn book(id: &str, title: &str) -> Notebook {
        Notebook {
            object_id: id.into(),
            title: title.into(),
            kind: NotebookKind::Standard,
            access: NotebookAccess::ReadWrite,
        }
    }

    #[test]
    fn saved_target_before_login_has_a_single_account_form_and_no_remote_controls() {
        let mut view = NotoraSettingsView::new(saved_target());
        view.focus_sync_category();
        let labels = painted_sync_form_labels(&mut view);
        assert!(!labels.iter().any(|s| s.contains(TARGET) || s.starts_with('▾')), "{labels:?}");
        for visible in ["DSM 账号", "服务地址", "密码", "登录", "请登录以继续同步"]
        {
            assert_eq!(labels.iter().filter(|s| *s == visible).count(), 1, "{labels:?}");
        }
        for hidden in
            ["管理", "测试连接", "自动同步", "首次同步", "工作区写入", "已有笔记", "启用写入"]
        {
            assert!(!labels.iter().any(|s| s == hidden), "{labels:?}");
        }
        assert!(view.activate_sync_control(NOTEBOOK_PICKER_ID).is_none());
    }

    #[test]
    fn verification_asks_only_for_the_code_and_can_return_to_login() {
        let mut input = saved_target();
        input.sync.phase = SyncPhase::WaitingOtp;
        let mut view = NotoraSettingsView::new(input);
        view.focus_sync_category();
        let labels = painted_sync_form_labels(&mut view);
        assert!(labels.iter().any(|s| s == "验证码"));
        assert!(labels.iter().all(|s| !matches!(s.as_str(), "密码" | "服务地址" | "记住登录")));
        view.activate_sync_control(MANAGE_CONNECTION_ID);
        let labels = painted_sync_form_labels(&mut view);
        assert!(labels.iter().any(|s| s == "密码"));
        assert!(labels.iter().all(|s| s != "验证码"));
    }

    #[test]
    fn cancelling_account_change_preserves_the_original_verification_destination() {
        let mut input = saved_target();
        let mut view = NotoraSettingsView::new(input.clone());
        view.focus_sync_category();
        view.edit_sync_control(ACCOUNT_ID, TextPayload::Plain("first".into()));
        view.activate_sync_control(CONNECT_ID);
        input.sync.phase = SyncPhase::WaitingOtp;
        view.set_input(input);
        view.activate_sync_control(MANAGE_CONNECTION_ID);
        view.edit_sync_control(ACCOUNT_ID, TextPayload::Plain("second".into()));
        view.settings_back();
        view.edit_sync_control(OTP_ID, TextPayload::Sensitive(SensitiveText::new("123456".into())));
        assert!(matches!(view.activate_sync_control(CONNECT_ID),
            Some(SettingsOverlayAction::NoteStation(SyncAction::Connect {account, ..})) if account == "first"));
    }

    #[test]
    fn missing_target_allows_reselection_without_offering_a_first_pull() {
        let mut input = saved_target();
        input.sync.connected = true;
        input.sync.phase = SyncPhase::Idle;
        input.sync.notebooks = Arc::new(vec![book("replacement", "备用")]);
        let mut view = NotoraSettingsView::new(input);
        view.focus_sync_category();
        let labels = painted_sync_form_labels(&mut view);
        assert!(labels.iter().any(|s| s.contains("不可访问")));
        assert!(!labels.iter().any(|s| s.contains(TARGET) || s == "首次预览"));
        assert!(view.activate_sync_control(NOTEBOOK_PICKER_ID).is_some());
    }

    #[test]
    fn target_menu_uses_names_and_preserves_distinct_actions_for_duplicate_titles() {
        let mut input = saved_target();
        let sync = &mut input.sync;
        sync.connected = true;
        sync.notebooks =
            Arc::new(vec![book(TARGET, "项目"), book("other-a", "会议"), book("other-b", "会议")]);
        let choices = notebook_menu_options(sync, Some(TARGET));
        assert_eq!(choices[0].label, "项目");
        assert!(choices[0].selected);
        assert_ne!(choices[1].label, choices[2].label);
        assert_ne!(choices[1].action, choices[2].action);
        let long_title = "这是一份很长的群晖项目笔记本名称（2）";
        assert!(compact_picker_title(long_title).ends_with("…（2）"));
        assert_eq!(mapped_notebook_title(sync, TARGET), "项目");
        assert!(!mapped_notebook_title(sync, "missing-1234").contains("missing-1234"));
    }

    #[test]
    fn root_sync_settings_show_one_step_at_a_time() {
        let mut input = saved_target();
        input.sync.connected = true;
        input.sync.phase = SyncPhase::Idle;
        input.sync.message.clear();
        input.sync.notebooks = Arc::new(vec![book(TARGET, "项目")]);
        let mut view = NotoraSettingsView::new(input.clone());
        view.focus_sync_category();
        let labels = painted_sync_form_labels(&mut view);
        assert!(labels.iter().any(|s| s == "▾ 项目"), "{labels:?}");
        assert!(labels.iter().any(|s| s == "前往首次同步"));
        assert!(labels.iter().all(|s| !matches!(s.as_str(), "自动同步" | "已有笔记" | "启用写入")));
        input.sync.preview = Some(3);
        view.set_input(input.clone());
        let labels = painted_sync_form_labels(&mut view);
        assert!(labels.iter().all(|s| s != "开始首次同步"));
        assert!(labels.iter().all(|s| s != "首次预览"));
        input.sync.mappings_reviewed = true;
        view.set_input(input);
        let labels = painted_sync_form_labels(&mut view);
        assert!(labels.iter().any(|s| s == "自动同步"));
        assert!(
            labels.iter().all(|s| !matches!(s.as_str(), "首次同步" | "启用写入" | "开始首次同步"))
        );
    }

    #[test]
    fn editable_root_offers_two_way_sync_and_download_only() {
        use crate::note_station::MappingWriteSetting;
        let mut input = saved_target();
        input.sync.connected = true;
        input.sync.phase = SyncPhase::Idle;
        input.sync.mappings_reviewed = true;
        input.sync.notebooks = Arc::new(vec![book(TARGET, "项目")]);
        input.sync.editable_notebooks = Arc::new([TARGET.to_owned()].into_iter().collect());
        let mapping = input.sync.mappings[0].clone();
        for preference in [WritebackPreference::Enabled, WritebackPreference::Paused] {
            input.sync.mapping_writeback = Arc::new(vec![MappingWriteSetting {
                mapping: mapping.clone(),
                source_id: uuid::Uuid::new_v4(),
                preference,
                can_enable: true,
                can_create: true,
                can_create_with_attachments: true,
            }]);
            let mut view = NotoraSettingsView::new(input.clone());
            view.focus_sync_category();
            let labels = painted_sync_form_labels(&mut view);
            for label in ["同步方向", "双向同步", "仅下载"] {
                assert!(labels.iter().any(|v| v == label), "{labels:?}");
            }
            let enable = preference != WritebackPreference::Enabled;
            assert!(view.sync_draft.result_actions.values().any(|action| {
                matches!(action, SyncAction::SetWritebackEnabled { enabled, .. } if *enabled == enable)
            }));
        }
    }
}
