use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use notora_core::NoteId;
use notora_sync::engine::{Baseline, ConflictRemoteState, Disposition, Item, ItemState, Resource};
use notora_sync::legacy_import::{LegacyPreview, ReviewReason};
use notora_sync::store::{LegacyDecision, Mapping};
use notora_sync::synology::{Notebook, NotebookAccess, NotebookKind};
use notora_sync::write_settings::WritebackPreference;
use notora_sync::writeback_lifecycle::{
    DeferredReason, DetachIntent, RecycleReviewEntry, RecycleReviewState,
};
use notora_sync::writeback_review::{
    ReviewChange, ReviewEntry, ReviewState, SkipReason, WritebackReview,
};
use ui::core::widget::{ControlAction, SensitiveText, TextPayload, WidgetId};
use ui::form::{FormRow, FormSection};
use ui::label::{Label, LabelStyle};
use ui::settings_schema::{
    SettingsActionButton, SettingsFieldSpec, SettingsSectionSpec, settings_form_row,
    settings_text_box,
};

use crate::note_station::{
    AttachmentIssue, ConflictDocumentKind, ConflictReview, CreateReadback, FirstTransfer,
    MOVE_LOCAL_CHANGES_REVIEW, MoveReadback, MoveReadbackMappings, MoveReview, OutboxView,
    QueuedNote, QueuedNoteState, RememberLogin, SyncAction, SyncPhase, SyncView,
};
use crate::settings_overlay::SettingsOverlayAction;

use super::notebook_menu::{NotebookMenu, NotebookOption};
use super::{NotoraSettingsView, TEXT_BOX_WIDTH_LOGICAL};

#[cfg(test)]
mod first_pull_tests;

pub(super) mod center;
mod configuration;
mod existing_notes;
mod issues;
mod review_navigation;

pub(super) const CATEGORY_ID: WidgetId = WidgetId(0x6e73_796e_0000_0001);
const SERVER_ID: WidgetId = WidgetId(0x6e73_796e_0000_0002);
const ACCOUNT_ID: WidgetId = WidgetId(0x6e73_796e_0000_0003);
const PASSWORD_ID: WidgetId = WidgetId(0x6e73_796e_0000_0004);
const OTP_ID: WidgetId = WidgetId(0x6e73_796e_0000_0005);
const REMEMBER_ID: WidgetId = WidgetId(0x6e73_796e_0000_0006);
const CONNECT_ID: WidgetId = WidgetId(0x6e73_796e_0000_0007);
const DISCONNECT_ID: WidgetId = WidgetId(0x6e73_796e_0000_0008);
const PREVIEW_ID: WidgetId = WidgetId(0x6e73_796e_0000_0009);
const PULL_ID: WidgetId = WidgetId(0x6e73_796e_0000_000a);
const PAUSE_ID: WidgetId = WidgetId(0x6e73_796e_0000_000b);
const AUTOMATIC_ID: WidgetId = WidgetId(0x6e73_796e_0000_000c);
const MORE_ID: WidgetId = WidgetId(0x6e73_796e_0000_000d);
const DIAGNOSTICS_ID: WidgetId = WidgetId(0x6e73_796e_0000_000e);
const QUEUE_LOCAL_ID: WidgetId = WidgetId(0x6e73_796e_0000_000f);
const MORE_OUTBOX_ID: WidgetId = WidgetId(0x6e73_796e_0000_0010);
const CHECK_ATTACHMENTS_ID: WidgetId = WidgetId(0x6e73_796e_0000_0011);
const RETRY_FAILED_ID: WidgetId = WidgetId(0x6e73_796e_0000_0012);
const CHOOSE_INDIVIDUALLY_ID: WidgetId = WidgetId(0x6e73_796e_0000_0015);
const MANAGE_CONNECTION_ID: WidgetId = WidgetId(0x6e73_796e_0000_0016);
const MAINTENANCE_ID: WidgetId = WidgetId(0x6e73_796e_0000_0017);
const SETTINGS_BACK_ID: WidgetId = WidgetId(0x6e73_796e_0000_0018);
const OPEN_CENTER_ID: WidgetId = WidgetId(0x6e73_796e_0000_0019);
const FIRST_DOWNLOAD_ID: WidgetId = WidgetId(0x6e73_796e_0000_001a);
const FIRST_UPLOAD_ID: WidgetId = WidgetId(0x6e73_796e_0000_001b);
const FIRST_MERGE_ID: WidgetId = WidgetId(0x6e73_796e_0000_001c);
const CONFIRM_FIRST_ID: WidgetId = WidgetId(0x6e73_796e_0000_001d);
const RESULT_ID_START: u64 = 0x6e73_796e_0200_0000;
const RESULTS_PAGE_SIZE: usize = 20;
const PICKER_TITLE_CHARS: usize = 11;
const PICKER_TRAILING_CHARS: usize = 3;
pub(super) const NOTEBOOK_PICKER_ID: WidgetId = WidgetId(0x6e73_796e_0000_0013);
const LEGACY_PATH_ID_START: u64 = 0x6e73_796e_0400_0000;
const LEGACY_ID_START: u64 = 0x6e73_796e_0300_0000;

#[derive(Clone, Copy, Default)]
enum FirstSyncChoice {
    #[default]
    Automatic,
    Download,
    Transfer(FirstTransfer),
}

impl FirstSyncChoice {
    fn transfer(self, snapshot: &SyncView) -> Option<FirstTransfer> {
        match self {
            Self::Transfer(transfer) => Some(transfer),
            Self::Download => None,
            Self::Automatic if snapshot.preview.is_some() => {
                snapshot.first_upload.as_ref().map(|_| FirstTransfer::Merge)
            }
            Self::Automatic => {
                let [mapping] = snapshot.mappings.as_slice() else { return None };
                (mapping.directory.as_os_str().is_empty()
                    && snapshot.notebooks.iter().any(|book| {
                        book.object_id == mapping.notebook_id
                            && book.kind == NotebookKind::Standard
                            && book.access == NotebookAccess::ReadWrite
                    }))
                .then_some(FirstTransfer::Merge)
            }
        }
    }
}

#[derive(Default)]
pub(super) struct SyncDraft {
    issues: issues::IssueDraft,
    first_choice: FirstSyncChoice,
    review: Option<review_navigation::ReviewPage>,
    password: Option<SensitiveText>,
    otp: Option<SensitiveText>,
    remember: Option<RememberDraft>,
    configuration_page: configuration::ConfigurationPage,
    submitted_login: Option<SubmittedLogin>,
    result_pages: usize,
    next_result_index: u64,
    result_actions: HashMap<WidgetId, SyncAction>,
    local_selection_controls: HashMap<WidgetId, NoteId>,
    selected_local_notes: HashSet<NoteId>,
    existing_note_mode: ExistingNoteMode,
    outbox_pages: usize,
    legacy_actions: HashMap<WidgetId, SyncAction>,
    legacy_paths: HashMap<WidgetId, String>,
}

#[derive(Default, PartialEq)]
enum ExistingNoteMode {
    #[default]
    Summary,
    Individual,
}

struct SubmittedLogin {
    server: String,
    account: String,
    remember: Option<RememberDraft>,
}

#[derive(Clone, Copy)]
enum RememberDraft {
    Edited(bool),
    Submitted(bool),
}

impl NotoraSettingsView {
    pub(super) fn sync_sections(&mut self) -> Vec<FormSection> {
        self.sync_draft.legacy_actions.clear();
        self.sync_draft.legacy_paths.clear();
        let snapshot = self.input.sync.clone();
        if self.center.is_none() && !snapshot.workspace_open {
            return vec![self.schema().section(
                "Synology Note Station",
                "打开工作区后可设置同步。",
                Vec::new(),
            )];
        }
        if let Some(section) = self.review_section(&snapshot) {
            return vec![section];
        }
        self.sync_draft.result_actions.clear();
        self.sync_draft.next_result_index = 0;
        if let Some(center) = &self.center {
            return self.center_sections(center.page, &snapshot);
        }
        self.configuration_sections(&snapshot)
    }

    fn current_sync_note_section(&mut self, snapshot: &SyncView) -> Option<FormSection> {
        let selection = self.input.current_sync_note?;
        let operation = snapshot.first_queued_write(selection.note_id);
        let Some(baseline) =
            snapshot.baselines.iter().find(|base| base.note_id == selection.note_id)
        else {
            if let Some(detached) = snapshot.detached_attachments.get(&selection.note_id) {
                let mut rows = vec![self.sync_detail_row("同步状态", "已解除绑定")];
                rows.extend(self.attachment_rows(snapshot, None, &detached.resources));
                return Some(self.schema().section("当前笔记", &detached.title, rows));
            }
            let operation = operation?;
            let target = result_notebook_title(snapshot, &operation.notebook_id);
            let rows = vec![
                self.sync_detail_row("目标笔记本", &target),
                self.current_note_writeback_row(snapshot, operation),
            ];
            return Some(self.schema().section("当前笔记", &operation.title, rows));
        };
        let item = snapshot
            .items
            .iter()
            .find(|item| {
                item.object_id == baseline.object_id && item.note_id == Some(baseline.note_id)
            })
            .cloned()
            .unwrap_or_else(|| Item {
                object_id: baseline.object_id.clone(),
                notebook_id: baseline.notebook_id.clone(),
                title: baseline.title.clone(),
                note_id: Some(baseline.note_id),
                state: ItemState::Unchanged,
            });
        let mut rows = self.current_note_source_rows(snapshot, baseline);
        let status = current_note_status(snapshot, &item, selection.saved_locally_modified);
        rows.push(self.sync_detail_row("同步状态", &status));
        if let Some(operation) = operation {
            rows.push(self.current_note_writeback_row(snapshot, operation));
        }
        rows.push(self.sync_detail_row("已确认远端版本", &baseline.version));
        let availability = if snapshot.note_attachments(baseline).next().is_none() {
            "无附件".to_owned()
        } else {
            attachment_availability(snapshot, baseline)
        };
        rows.push(self.sync_detail_row("本地附件", &availability));
        if baseline.format_limitations > 0 {
            rows.push(self.sync_detail_row(
                "格式限制",
                &format!("{} 处格式保留在原文中", baseline.format_limitations),
            ));
        }
        self.append_conflict_rows(snapshot, &item, &mut rows);
        if matches!(
            item.state,
            ItemState::Failed(_) | ItemState::Deferred | ItemState::MissingRemote
        ) && snapshot.connected
            && operation.is_none()
        {
            rows.push(self.sync_action_row(
                SyncAction::Retry(item.object_id.clone()),
                "重新读取",
                "仅重试当前笔记。",
                "重试此项",
            ));
        }
        rows.extend(self.attachment_rows(
            snapshot,
            Some(&item),
            snapshot.note_attachments(baseline),
        ));
        Some(self.schema().section("当前笔记", &item.title, rows))
    }

    fn current_note_writeback_row(
        &mut self,
        snapshot: &SyncView,
        operation: &QueuedNote,
    ) -> FormRow {
        let status = queued_note_status(&operation.state);
        match queued_readback_action(snapshot, operation) {
            Some(action) => self.sync_action_row(action, "写回状态", &status, "回读此项"),
            None => self.sync_detail_row("写回状态", &status),
        }
    }

    fn current_note_source_rows(&self, snapshot: &SyncView, baseline: &Baseline) -> Vec<FormRow> {
        if snapshot.notebooks.iter().any(|notebook| notebook.object_id == baseline.notebook_id) {
            let source = result_notebook_title(snapshot, &baseline.notebook_id);
            return vec![self.sync_detail_row("来源笔记本", &source)];
        }
        let mut rows = vec![self.sync_detail_row("来源笔记本 ID", &baseline.notebook_id)];
        if let Some(mapping) =
            snapshot.mappings.iter().find(|mapping| mapping.notebook_id == baseline.notebook_id)
        {
            rows.push(
                self.sync_detail_row("本地映射目录", &mapping_directory_title(&mapping.directory)),
            );
        }
        rows
    }

    fn sync_detail_row(&self, label: &str, value: &str) -> FormRow {
        settings_form_row(
            label,
            None,
            Box::new(Label::new(value, LabelStyle::form_description())),
            self.schema().row_style(),
        )
    }

    fn workspace_notebook_section(&mut self, snapshot: &SyncView) -> FormSection {
        let workspace = if snapshot.workspace_name.is_empty() {
            "当前工作区".to_owned()
        } else {
            format!("当前工作区 · {}", snapshot.workspace_name)
        };
        if !snapshot.connected {
            let target = match snapshot.mappings.as_slice() {
                [] => "连接后选择一本笔记本".to_owned(),
                [mapping] => mapped_notebook_title(snapshot, &mapping.notebook_id),
                mappings => format!("已保留 {} 个目录映射", mappings.len()),
            };
            let row = self.sync_detail_row("同步目标", &target);
            return self.schema().section("群晖笔记本", &workspace, vec![row]);
        }
        let selected = match snapshot.mappings.as_slice() {
            [] => None,
            [mapping] if mapping.directory.as_os_str().is_empty() => Some(mapping),
            existing => {
                let mut rows: Vec<_> = existing
                    .iter()
                    .map(|mapping| self.selected_notebook_row(snapshot, mapping))
                    .collect();
                rows.extend(self.workspace_controls(snapshot));
                return self.schema().section(
                    "群晖笔记本",
                    &format!("{workspace} · 解除旧目录映射后，可为整个工作区单选一本。"),
                    rows,
                );
            }
        };
        let mut rows = vec![self.notebook_dropdown_row(snapshot, selected)];
        rows.extend(self.workspace_controls(snapshot));
        self.schema().section("群晖笔记本", &workspace, rows)
    }

    fn notebook_dropdown_row(&self, snapshot: &SyncView, selected: Option<&Mapping>) -> FormRow {
        let status = match selected {
            None if available_notebooks(snapshot).next().is_none() => {
                return self.sync_detail_row("同步目标", "没有可用的普通笔记本");
            }
            Some(mapping) if !snapshot.notebook_is_available(&mapping.notebook_id) => {
                "当前笔记本不可访问，可重新选择。"
            }
            Some(_) => "切换笔记本后需要重新预览。",
            None => "为当前工作区选择一本笔记本。",
        };
        let title = selected.map_or_else(
            || "选择笔记本".to_owned(),
            |mapping| mapped_notebook_title(snapshot, &mapping.notebook_id),
        );
        let label = format!("▾ {}", compact_picker_title(&title));
        let choice = SettingsActionButton::new(NOTEBOOK_PICKER_ID, &label, !snapshot.busy)
            .build(self.settings_theme.application);
        settings_form_row("同步目标", Some(status), Box::new(choice), self.schema().row_style())
            .with_column_control_width_logical(TEXT_BOX_WIDTH_LOGICAL)
    }

    pub(super) fn open_notebook_menu(&mut self) -> Option<SettingsOverlayAction> {
        let snapshot = &self.input.sync;
        if !snapshot.connected || snapshot.busy || self.notebook_menu_anchor().is_none() {
            return None;
        }
        let current = match snapshot.mappings.as_slice() {
            [] => None,
            [mapping] if mapping.directory.as_os_str().is_empty() => {
                Some(mapping.notebook_id.as_str())
            }
            _ => return None,
        };
        let options = notebook_menu_options(snapshot, current);
        if options.is_empty() {
            return None;
        }
        self.notebook_menu = Some(NotebookMenu::new(options));
        Some(SettingsOverlayAction::ViewChanged)
    }

    fn selected_notebook_row(&mut self, snapshot: &SyncView, mapping: &Mapping) -> FormRow {
        let title = mapped_notebook_title(snapshot, &mapping.notebook_id);
        let availability = if !snapshot.connected {
            "等待登录"
        } else if !snapshot.notebook_is_available(&mapping.notebook_id) {
            "笔记本当前不可访问"
        } else {
            "现有目录映射"
        };
        self.sync_action_row(
            SyncAction::RemoveNotebook(mapping.notebook_id.clone()),
            &title,
            &format!("{availability} · {}", mapping_directory_title(&mapping.directory)),
            "解除同步",
        )
    }

    fn mapping_writeback_row(&mut self, mapping: &Mapping) -> FormRow {
        let snapshot = &self.input.sync;
        let setting = snapshot.mapping_write_setting(mapping);
        let can_enable = snapshot.connected && setting.is_some_and(|setting| setting.can_enable);
        let editable = snapshot.editable_notebooks.contains(&mapping.notebook_id);
        let multipart = setting.is_some_and(|setting| setting.can_create_with_attachments);
        let (description, label, enabled) = match setting.map(|setting| setting.preference) {
            _ if snapshot.write_review_required => {
                ("本机写入检查点待复核，原有待发送记录保留。", "启用写入", None)
            }
            Some(WritebackPreference::Enabled) if can_enable => {
                let description = if editable {
                    "新建及修改会排队发送。版本冲突时可覆盖或另存副本。"
                } else if multipart {
                    "带附件的新笔记会排队发送。已有笔记的修改保留在本机。"
                } else {
                    "纯正文新建会排队发送。已有笔记的修改保留在本机。"
                };
                (description, "暂停写入", Some(false))
            }
            Some(WritebackPreference::Enabled) => {
                ("写入已锁定，此映射仍保留先前的启用选择。", "暂停写入", Some(false))
            }
            Some(WritebackPreference::Paused) => {
                ("写回已暂停，待发送记录保留在本机。", "继续写入", can_enable.then_some(true))
            }
            _ if can_enable && editable => (
                "启用后可新建及修改笔记。提交期间被移到其他笔记本的原件仍可能被修改。",
                "启用写入",
                Some(true),
            ),
            _ if can_enable && multipart => {
                ("启用后可确认要发送的新笔记及其附件。", "启用写入", Some(true))
            }
            _ if can_enable => ("启用后可确认要发送的本地纯正文新笔记。", "启用写入", Some(true)),
            _ => ("写入已锁定，需要在专用笔记本完成验证。", "启用写入", None),
        };
        let action = setting.zip(enabled).filter(|_| !snapshot.busy).map(|(setting, enabled)| {
            SyncAction::SetWritebackEnabled {
                source_id: setting.source_id,
                mapping: setting.mapping.clone(),
                enabled,
            }
        });
        let enabled = action.is_some();
        let id = self.add_result_action(action);
        let title = if mapping.directory.as_os_str().is_empty() {
            "上传到群晖".to_owned()
        } else {
            format!("写入 · {}", mapping_directory_title(&mapping.directory))
        };
        self.sync_button(id, &title, description, label, enabled)
    }

    fn legacy_section(&mut self) -> FormSection {
        let candidates = self.input.sync.legacy_candidates.clone();
        let mut rows = Vec::new();
        for (index, candidate) in candidates.iter().enumerate() {
            match &candidate.preview {
                LegacyPreview::Exact { path, .. } => {
                    let id = self.add_legacy_action(SyncAction::Adopt(candidate.clone()));
                    rows.push(self.sync_button(
                        id,
                        &candidate.listing.title,
                        &path.display().to_string(),
                        "接管",
                        true,
                    ));
                }
                LegacyPreview::Review { reason, paths } => {
                    let mut description = legacy_reason(*reason).to_owned();
                    if !paths.is_empty() {
                        let locations = paths
                            .iter()
                            .map(|path| path.display().to_string())
                            .collect::<Vec<_>>()
                            .join("、");
                        description.push_str(&format!(" · {locations}"));
                    }
                    let id = self.add_legacy_action(SyncAction::SetLegacyDecision {
                        object_id: candidate.listing.object_id.clone(),
                        decision: LegacyDecision::ImportSeparately,
                    });
                    rows.push(self.sync_button(
                        id,
                        &candidate.listing.title,
                        &description,
                        "单独导入",
                        true,
                    ));
                    let path_id = WidgetId(LEGACY_PATH_ID_START + index as u64);
                    self.sync_draft
                        .legacy_paths
                        .insert(path_id, candidate.listing.object_id.clone());
                    let path = paths.first().and_then(|path| path.to_str()).unwrap_or("");
                    rows.push(self.text_row(
                        path_id,
                        "手动关联本地笔记",
                        "输入工作区相对路径，按回车检查。",
                        path,
                        "目录/已有笔记.md",
                    ));
                    if let Some(selection) = self.input.sync.manual_legacy_selection.clone()
                        && selection.candidate == *candidate
                    {
                        let path = selection.local.path.display().to_string();
                        let action =
                            self.add_legacy_action(SyncAction::AdoptManual(Box::new(selection)));
                        rows.push(self.sync_button(
                            action,
                            "保留本地正文",
                            &path,
                            "确认关联",
                            true,
                        ));
                    }
                }
                LegacyPreview::NoLedgerMatch => continue,
            }
            let id = self.add_legacy_action(SyncAction::SetLegacyDecision {
                object_id: candidate.listing.object_id.clone(),
                decision: LegacyDecision::Ignore,
            });
            rows.push(self.sync_button(
                id,
                &candidate.listing.title,
                "保留旧文件并跳过远端对象。",
                "忽略",
                true,
            ));
        }
        self.schema().section("接管原型导入", "核对路径后确认接管。旧文件和账本会保留。", rows)
    }

    fn add_legacy_action(&mut self, action: SyncAction) -> WidgetId {
        let id = WidgetId(LEGACY_ID_START + self.sync_draft.legacy_actions.len() as u64);
        self.sync_draft.legacy_actions.insert(id, action);
        id
    }

    fn conflict_section(&mut self, review: ConflictReview) -> FormSection {
        self.sync_draft.result_actions.clear();
        self.sync_draft.next_result_index = 0;
        let version = review.latest.clone();
        let mut rows = vec![
            self.sync_action_row(SyncAction::DismissConflict, "同步中心", "", "返回"),
            self.sync_action_row(
                SyncAction::OpenConflictDocument {
                    version: version.clone(),
                    document: ConflictDocumentKind::Remote,
                },
                "远端快照",
                &format!("远端版本 {}", version.remote_version),
                "打开远端版",
            ),
        ];
        if let Some(local_title) = review.local_title.as_deref() {
            rows.push(self.sync_action_row(
                SyncAction::OpenConflictDocument {
                    version: version.clone(),
                    document: ConflictDocumentKind::Local,
                },
                "本地快照",
                local_title,
                "打开本地版",
            ));
            if review.state.is_current() {
                rows.push(self.sync_action_row(
                    SyncAction::PreserveConflictCopy(version.clone()),
                    "保留本地版本",
                    "保存为独立的本地笔记。之后仍可处理当前冲突。",
                    "保存副本",
                ));
            }
        }
        rows.push(self.sync_action_row(
            SyncAction::OpenConflictDocument {
                version: version.clone(),
                document: ConflictDocumentKind::Draft,
            },
            "人工合并稿",
            "编辑后先保存文件，再回到这里记录合并稿。",
            "打开合并稿",
        ));
        if review.state.is_current() && review.working_file.is_some() {
            rows.push(self.sync_action_row(
                SyncAction::SaveMergeDraft {
                    version: version.clone(),
                    expected: review.draft_revision,
                },
                "保存合并稿",
                "保存在当前冲突对应的历史记录中。",
                "记录已保存稿",
            ));
        }
        if review.state.is_current() && self.input.sync.connected {
            rows.push(self.sync_action_row(
                SyncAction::Retry(version.object_id.clone()),
                "核对远端",
                "重新读取远端正文和附件。",
                "重新核对",
            ));
        }
        if let Some(block) = review.local_resolution_block {
            rows.push(self.sync_detail_row("本机状态", &block.to_string()));
        }
        if review.state
            == crate::note_station::ConflictReviewState::Current(ConflictRemoteState::Active)
            && self.input.sync.connected
            && review.local_resolution_block.is_none()
        {
            rows.push(self.sync_action_row(
                SyncAction::ResolveConflict {
                    version: version.clone(),
                    choice: notora_sync::engine::ConflictResolution::AdoptRemote,
                },
                "采用远端",
                "替换当前笔记的本地正文，冲突快照仍可导出。",
                "采用远端版",
            ));
            let sync = &self.input.sync;
            if review.local_title.is_some()
                && let Some(base) =
                    sync.baselines.iter().find(|base| base.object_id == version.object_id)
                && sync.mappings.iter().any(|mapping| {
                    mapping.notebook_id == base.notebook_id && sync.can_queue_copy(mapping)
                })
            {
                use notora_sync::writeback_review::ConflictWrite;
                let editable = sync.editable_notebooks.contains(&base.notebook_id);
                rows.push(self.sync_action_row(
                    SyncAction::QueueConflictWrite {
                        version: version.clone(),
                        choice: ConflictWrite::SaveCopy,
                    },
                    "保留双方",
                    "将本地版作为新笔记排队发送，NAS 原件不变。",
                    "另存为 NAS 副本",
                ));
                if editable {
                    rows.push(self.sync_action_row(
                        SyncAction::QueueConflictWrite {
                            version: version.clone(),
                            choice: ConflictWrite::Overwrite,
                        },
                        "使用本地版",
                        &format!(
                            "覆盖远端版本 {}。版本再变时停止，提交期间移走的笔记仍可能被修改。",
                            version.remote_version
                        ),
                        "覆盖 NAS 原件",
                    ));
                }
            }
            if let Some(revision) = review.draft_revision {
                rows.push(self.sync_action_row(
                    SyncAction::ResolveConflict {
                        version: version.clone(),
                        choice: notora_sync::engine::ConflictResolution::UseMergeDraft(revision),
                    },
                    "使用合并稿",
                    "将已记录的合并稿应用到本地笔记。",
                    "应用合并稿",
                ));
            }
        }
        for earlier in review.history.into_iter().filter(|earlier| earlier != &version) {
            let name = format!("历史版本 {}", earlier.remote_version);
            rows.push(self.sync_action_row(
                SyncAction::OpenConflictDocument {
                    version: earlier.clone(),
                    document: ConflictDocumentKind::Local,
                },
                &name,
                "",
                "打开本地快照",
            ));
            rows.push(self.sync_action_row(
                SyncAction::OpenConflictDocument {
                    version: earlier.clone(),
                    document: ConflictDocumentKind::Remote,
                },
                &name,
                "",
                "打开远端快照",
            ));
            rows.push(self.sync_action_row(
                SyncAction::OpenConflictDocument {
                    version: earlier,
                    document: ConflictDocumentKind::Draft,
                },
                &name,
                "打开当时的合并工作文件。",
                "打开历史稿",
            ));
        }
        let mut message = self.input.sync.message.clone();
        if review.state.remote() == ConflictRemoteState::Recycled {
            message.push_str(" 远端笔记已回收，保留了最后可用的正文。");
        }
        self.schema().section(&review.title, message.trim_start(), rows)
    }

    fn detach_section(&mut self, preview: DetachIntent) -> FormSection {
        self.sync_draft.result_actions.clear();
        self.sync_draft.next_result_index = 0;
        let path = preview.local_path.display().to_string();
        let rows = vec![
            self.sync_action_row(SyncAction::DismissDetach, "同步中心", "", "返回"),
            self.sync_action_row(
                SyncAction::ConfirmDetach(Box::new(preview)),
                "本地位置",
                &path,
                "确认解除",
            ),
        ];
        let message = &self.input.sync.message;
        let description = if message.is_empty() {
            "解除后保留本地文件和 NAS 副本。已确认及尚未发送的写入记录归档在本机，待核对的提交需先处理。"
        } else {
            message
        };
        self.schema().section("解除同步绑定", description, rows)
    }

    fn move_section(&mut self, review: MoveReview) -> FormSection {
        self.sync_draft.result_actions.clear();
        self.sync_draft.next_result_index = 0;
        let snapshot = &self.input.sync;
        let notebook_name = |id: &str| mapped_notebook_title(snapshot, id);
        let scope = format!(
            "{}（{}）→ {}（{}）",
            notebook_name(&review.intent.origin.notebook_id),
            review.previous_path.display(),
            notebook_name(&review.intent.destination.notebook_id),
            review.intent.local_path.display(),
        );
        let can_confirm = snapshot.can_confirm_move(&review);
        let confirm = self
            .add_result_action(can_confirm.then_some(SyncAction::ConfirmMove(Box::new(review))));
        let rows = vec![
            self.sync_action_row(SyncAction::DismissMove, "同步中心", "", "返回"),
            self.sync_button(confirm, "移动范围", &scope, "确认入队", can_confirm),
        ];
        let summary = if !self.input.sync.message.is_empty() {
            &self.input.sync.message
        } else {
            "下次同步仅更改远端笔记所属的笔记本，保留标题、正文和附件。"
        };
        let description = format!("{summary}{MOVE_LOCAL_CHANGES_REVIEW}");
        self.schema().section("移动到另一笔记本", &description, rows)
    }

    fn local_changes_section(&mut self, review: Arc<WritebackReview>) -> FormSection {
        self.sync_draft.result_actions.clear();
        self.sync_draft.local_selection_controls.clear();
        self.sync_draft.next_result_index = 0;
        let workspace = review.mapping().directory.as_os_str().is_empty();
        let may_queue = if workspace {
            self.input.sync.can_write_workspace(review.mapping())
        } else {
            self.input.sync.can_queue(&review.mapping().notebook_id)
        };
        let mut rows = if workspace && may_queue {
            vec![self.sync_action_row(
                SyncAction::DismissLocalChanges,
                "已有笔记留在本机",
                "以后可从「已有笔记」重新打开预览。",
                "暂不上传",
            )]
        } else {
            vec![self.sync_action_row(SyncAction::DismissLocalChanges, "同步中心", "", "返回")]
        };
        let batch = workspace.then(|| self.input.sync.existing_notes(&review));
        if let Some(batch) = &batch
            && self.sync_draft.existing_note_mode == ExistingNoteMode::Summary
            && !batch.candidates.is_empty()
            && self.input.sync.can_queue_existing_notes(review.mapping())
        {
            return self.existing_batch_section(&review, batch, rows);
        }
        let may_queue_copy = may_queue && self.input.sync.can_queue_copy(review.mapping());
        let may_queue_copy_attachments = self
            .input
            .sync
            .mapping_write_setting(review.mapping())
            .is_some_and(|setting| setting.can_create_with_attachments);
        let selected = self.selected_local_notes(&review);
        if let Some(batch) = &batch
            && !may_queue
        {
            rows.push(self.sync_detail_row(
                "已有笔记",
                &format!(
                    "纯正文候选 {} 篇 · 另有 {} 篇需核对",
                    batch.candidates.len(),
                    batch.separate
                ),
            ));
        }
        let can_confirm = may_queue && !selected.is_empty() && !self.input.sync.busy;
        if can_confirm {
            self.sync_draft.result_actions.insert(
                QUEUE_LOCAL_ID,
                SyncAction::QueueLocalChanges {
                    review: review.clone(),
                    selected: selected.clone(),
                },
            );
        }
        if may_queue && (!workspace || !selected.is_empty()) {
            rows.push(self.sync_button(
                QUEUE_LOCAL_ID,
                "待发送队列",
                &format!("已勾选 {} 篇，确认后按同步设置发送。", selected.len()),
                "加入待发送",
                can_confirm,
            ));
        }
        let limit = (self.sync_draft.result_pages + 1).saturating_mul(RESULTS_PAGE_SIZE);
        let entries = review
            .entries()
            .iter()
            .filter(|entry| entry.state != ReviewState::Unchanged)
            .collect::<Vec<_>>();
        for entry in entries.iter().take(limit) {
            let duplicate =
                batch.as_ref().is_some_and(|batch| batch.duplicate_titles.contains(&entry.note_id));
            rows.push(self.local_change_row(entry, review.mapping(), duplicate));
            if may_queue_copy && entry.can_save_as_new_note() {
                let row = if review.copy_requires_attachments(entry.note_id)
                    && !may_queue_copy_attachments
                {
                    self.sync_detail_row(
                        &entry.title,
                        &notora_sync::writeback_review::Error::CopyAttachmentsUnavailable
                            .to_string(),
                    )
                } else {
                    self.sync_action_row(
                        SyncAction::QueueReviewedCopy {
                            review: review.clone(),
                            note_id: entry.note_id,
                        },
                        &entry.title,
                        "按 Markdown 创建独立副本，并加入待发送队列。原笔记保留。",
                        "另存为 NAS 新笔记",
                    )
                };
                rows.push(row);
            }
            if matches!(entry.state, ReviewState::Skipped(SkipReason::FormatOverlap(_))) {
                let enabled = !self.input.sync.busy;
                let id =
                    self.add_result_action(enabled.then(|| SyncAction::PreserveSimplifiedCopy {
                        review: review.clone(),
                        note_id: entry.note_id,
                    }));
                rows.push(self.sync_button(
                    id,
                    &entry.title,
                    "将已保存的正文复制为独立的本地 Markdown 笔记。",
                    "另存简化副本",
                    enabled,
                ));
            }
        }
        if entries.len() > limit {
            rows.push(self.sync_button(MORE_ID, "本地变更", "", "加载更多", true));
        }
        let snapshot = &self.input.sync;
        let description = if !snapshot.message.is_empty() {
            snapshot.message.clone()
        } else if entries.is_empty() {
            "此映射没有待核对的本地变更。".to_owned()
        } else if workspace {
            self.existing_notes_description(review.mapping(), may_queue)
        } else if !may_queue {
            "可以预览，加入队列需要确认此笔记本的写入权限。".to_owned()
        } else {
            let writeback_allowed = snapshot.connected
                && snapshot.mapping_write_setting(review.mapping()).is_some_and(|setting| {
                    setting.can_enable && setting.preference == WritebackPreference::Enabled
                });
            let mode = if writeback_allowed {
                "此映射已启用写入"
            } else {
                "此映射仅拉取远端笔记"
            };
            format!("{} 条需核对 · {mode}", entries.len())
        };
        self.schema().section("本地变更预览", &description, rows)
    }

    fn recycle_preview_section(&mut self, entries: &[RecycleReviewEntry]) -> FormSection {
        self.sync_draft.result_actions.clear();
        self.sync_draft.next_result_index = 0;
        let mut rows =
            vec![self.sync_action_row(SyncAction::DismissRecycleBatch, "同步中心", "", "返回")];
        let limit = (self.sync_draft.result_pages + 1).saturating_mul(RESULTS_PAGE_SIZE);
        for entry in entries.iter().take(limit) {
            let notebook = result_notebook_title(&self.input.sync, &entry.remote.notebook_id);
            let details = format!(
                "{} · {} · {} · 远端对象 {} · 上次确认版本 {}",
                recycle_preview_status(entry.state),
                entry.local_path.display(),
                notebook,
                entry.remote.object_id,
                entry.remote.version,
            );
            rows.push(self.sync_detail_row(&entry.title, &details));
        }
        if entries.len() > limit {
            rows.push(self.sync_button(MORE_ID, "回收笔记", "", "加载更多", true));
        }
        let description = if entries.is_empty() {
            "本机回收站中没有已绑定的笔记。".to_owned()
        } else {
            format!(
                "{} 篇已绑定笔记在本机回收站。当前 DSM 部署的远端回收缺少已验证的版本保护，回收仅在本机生效。",
                entries.len()
            )
        };
        self.schema().section("回收同步预览", &description, rows)
    }

    fn selected_local_notes(&self, review: &WritebackReview) -> Vec<NoteId> {
        review
            .entries()
            .iter()
            .filter_map(|entry| {
                (self.sync_draft.selected_local_notes.contains(&entry.note_id)
                    && self.input.sync.can_queue_review_entry(review.mapping(), entry))
                .then_some(entry.note_id)
            })
            .collect()
    }

    fn local_change_row(
        &mut self,
        entry: &ReviewEntry,
        mapping: &Mapping,
        duplicate_title: bool,
    ) -> FormRow {
        let may_queue = self.input.sync.can_queue_review_entry(mapping, entry);
        let status = if duplicate_title {
            "发现同名笔记，未纳入批量新增".to_owned()
        } else if entry.is_copy_reapproval()
            && self.input.sync.can_queue_copy(mapping)
            && !may_queue
        {
            "带附件的新建尚未通过验证".to_owned()
        } else if entry.is_unqueued_copy() {
            "副本已保存，待加入队列".to_owned()
        } else if entry.is_copy_reapproval() {
            "副本待重新审批".to_owned()
        } else {
            local_change_status(&entry.state)
        };
        let description = format!("{status} · {}", entry.relative_path.display());
        if may_queue {
            let enabled = !self.input.sync.busy;
            let id = self.add_result_action(None);
            if enabled {
                self.sync_draft.local_selection_controls.insert(id, entry.note_id);
            }
            let mut selection = ui::switch::Switch::new(
                id,
                self.sync_draft.selected_local_notes.contains(&entry.note_id),
            );
            selection.set_enabled(enabled);
            return settings_form_row(
                &entry.title,
                Some(&description),
                Box::new(selection),
                self.schema().row_style(),
            );
        }
        let id = self.add_result_action(Some(SyncAction::OpenNote(entry.note_id)));
        self.sync_button(id, &entry.title, &description, "打开笔记", true)
    }

    fn outbox_section(&mut self, view: OutboxView) -> Option<FormSection> {
        let OutboxView::Ready(operations) = view else {
            return Some(self.schema().section("待发送队列", "无法读取本地发送队列。", vec![]));
        };
        if operations.is_empty() {
            return None;
        }
        let snapshot = self.input.sync.clone();
        let mut rows = Vec::new();
        let limit = (self.sync_draft.outbox_pages + 1).saturating_mul(RESULTS_PAGE_SIZE);
        for operation in operations.iter().take(limit) {
            let notebook_name = mapped_notebook_title(&snapshot, &operation.notebook_id);
            let status = queued_note_status(&operation.state);
            let (action, label) = match queued_readback_action(&snapshot, operation) {
                Some(action) => (action, "回读此项"),
                None => (SyncAction::OpenNote(operation.note_id), "打开笔记"),
            };
            let id = self.add_result_action(Some(action));
            rows.push(self.sync_button(
                id,
                &operation.title,
                &format!("{notebook_name} · {status}"),
                label,
                true,
            ));
        }
        if operations.len() > limit {
            rows.push(self.sync_button(MORE_OUTBOX_ID, "待发送队列", "", "加载更多", true));
        }
        let description = if snapshot.has_enabled_writeback() {
            "同步时核对并发送已启用写入的映射所对应的记录。"
        } else {
            "当前连接以只读方式运行，队列保存在本机。"
        };
        Some(self.schema().section("待发送队列", description, rows))
    }

    fn sync_action_row(
        &mut self,
        action: SyncAction,
        title: &str,
        description: &str,
        label: &str,
    ) -> FormRow {
        let enabled = !self.input.sync.busy;
        let id = self.add_result_action(enabled.then_some(action));
        self.sync_button(id, title, description, label, enabled)
    }

    fn results_sections(&mut self) -> Vec<FormSection> {
        let snapshot = self.input.sync.clone();
        let limit = (self.sync_draft.result_pages + 1).saturating_mul(RESULTS_PAGE_SIZE);
        let mut items = snapshot.items.iter().collect::<Vec<_>>();
        items.sort_by_key(|item| matches!(item.state, ItemState::Applied | ItemState::Unchanged));

        let mut groups: Vec<(&str, Vec<FormRow>)> = Vec::new();
        for item in items.into_iter().take(limit) {
            let rows = self.note_result_rows(&snapshot, item);
            let notebook_id = item.notebook_id.as_str();
            if let Some((_, notebook_rows)) = groups.iter_mut().find(|(id, _)| *id == notebook_id) {
                notebook_rows.extend(rows);
            } else {
                groups.push((notebook_id, rows));
            }
        }
        let mut progress_rows = Vec::new();
        let failed_count = snapshot.failed_pull_ids().count();
        if failed_count > 0 {
            progress_rows.push(self.sync_button(
                RETRY_FAILED_ID,
                "失败项",
                &format!("重新读取 {failed_count} 篇失败的笔记。"),
                "重试失败项",
                snapshot.connected
                    && !snapshot.busy
                    && (snapshot.preview.is_some() || snapshot.mappings_reviewed),
            ));
        }
        if let SyncPhase::Note { notebook_id, title, activity } = &snapshot.phase {
            let notebook = result_notebook_title(&snapshot, notebook_id);
            progress_rows
                .push(self.sync_detail_row(&format!("{notebook} · {title}"), &activity.label()));
        }
        let message =
            if snapshot.message.is_empty() && snapshot.items.is_empty() && progress_rows.is_empty()
            {
                "还没有同步记录。"
            } else {
                &snapshot.message
            };
        let mut sections = vec![self.schema().section("同步记录", message, progress_rows)];
        sections.extend(groups.into_iter().map(|(notebook_id, rows)| {
            FormSection::new(
                Label::new(
                    result_notebook_title(&snapshot, notebook_id),
                    LabelStyle::form_section_title(),
                ),
                None,
                rows,
                SettingsSectionSpec::standard_style(self.row_height_logical()),
            )
        }));
        if let Some(more) = self.additional_results_section(&snapshot, limit) {
            sections.push(more);
        }
        sections
    }

    fn note_result_rows(&mut self, snapshot: &SyncView, item: &Item) -> Vec<FormRow> {
        let mut rows = Vec::new();
        let mut text = item_status(snapshot, item);
        let active_conflict = snapshot.has_active_conflict(item);
        let baseline = snapshot.baselines.iter().find(|base| Some(base.note_id) == item.note_id);
        if let Some(base) = baseline {
            if !base.resources.is_empty() {
                text.push_str(&format!(" · 附件 {}", attachment_availability(snapshot, base)));
            }
            text.push_str(&format!(" · 远端版本 {}", base.version));
            if base.format_limitations > 0 {
                text.push_str(&format!(" · {} 处格式保留在原文中", base.format_limitations));
            }
        }
        let retry = matches!(
            item.state,
            ItemState::Failed(_) | ItemState::Deferred | ItemState::MissingRemote
        );
        let readback_hint = if retry {
            snapshot.move_readback_mappings(&item.object_id).map(move_mapping_hint).or_else(|| {
                snapshot
                    .create_readback_needs_mapping(&item.object_id)
                    .then(|| "恢复原映射目录后可回读".to_owned())
            })
        } else {
            None
        };
        if let Some(hint) = &readback_hint {
            text.push_str(" · ");
            text.push_str(hint);
        }
        let retry = retry && readback_hint.is_none();
        let (action, label, enabled) = if retry {
            (Some(SyncAction::Retry(item.object_id.clone())), "重试此项", snapshot.connected)
        } else {
            (item.note_id.map(SyncAction::OpenNote), "打开笔记", item.note_id.is_some())
        };
        let id = self.add_result_action(action);
        rows.push(self.sync_button(id, &item.title, &text, label, enabled));
        if retry
            && active_conflict
            && let Some(note_id) = item.note_id
        {
            rows.push(self.sync_action_row(
                SyncAction::OpenNote(note_id),
                "本地笔记",
                "",
                "打开笔记",
            ));
        }
        let review_move =
            matches!(item.state, ItemState::LocalOnly | ItemState::Applied | ItemState::Unchanged)
                && snapshot.can_review_move(&item.object_id);
        if review_move {
            rows.push(self.sync_action_row(
                SyncAction::ReviewMove(item.object_id.clone()),
                "跨笔记本移动",
                "核对本地位置及 NAS 来源和目标笔记本。",
                "核对移动",
            ));
        }
        if !review_move
            && baseline.is_some()
            && (active_conflict
                || matches!(item.state, ItemState::LocalOnly | ItemState::MissingRemote)
                || !snapshot.mappings.iter().any(|mapping| mapping.notebook_id == item.notebook_id))
        {
            rows.push(self.sync_action_row(
                SyncAction::ReviewDetach(item.object_id.clone()),
                "同步绑定",
                "检查笔记是否已移出同步目录。",
                "核对位置",
            ));
        }
        self.append_conflict_rows(snapshot, item, &mut rows);
        if let Some(baseline) = baseline {
            rows.extend(self.attachment_rows(
                snapshot,
                Some(item),
                snapshot.note_attachments(baseline),
            ));
        }
        rows
    }

    fn attachment_rows<'a>(
        &mut self,
        snapshot: &SyncView,
        item: Option<&Item>,
        resources: impl IntoIterator<Item = &'a Resource>,
    ) -> Vec<FormRow> {
        let mut same_name_counts = HashMap::<&str, (usize, usize)>::new();
        let resources: Vec<_> = resources.into_iter().collect();
        for resource in &resources {
            same_name_counts.entry(&resource.name).or_default().1 += 1;
        }
        resources
            .into_iter()
            .map(|resource| {
                let (index, total) = same_name_counts
                    .get_mut(resource.name.as_str())
                    .expect("附件原名已计入本篇笔记的重名统计");
                *index += 1;
                let ordinal = (*total > 1).then_some((*index, *total));
                self.attachment_row(snapshot, item, resource, ordinal)
            })
            .collect()
    }

    fn attachment_row(
        &mut self,
        snapshot: &SyncView,
        item: Option<&Item>,
        resource: &Resource,
        ordinal: Option<(usize, usize)>,
    ) -> FormRow {
        let issue = snapshot.attachment_issues.get(&resource.relative_path).copied();
        let (action, label) = match issue {
            None => (
                (!snapshot.busy)
                    .then(|| SyncAction::OpenAttachment(resource.relative_path.clone())),
                "打开附件",
            ),
            Some(AttachmentIssue::MissingWithLocalCopy) => (
                (!snapshot.busy)
                    .then(|| SyncAction::RestoreAttachment(resource.relative_path.clone())),
                "从本地恢复",
            ),
            Some(AttachmentIssue::Missing) => match item {
                Some(item) => (attachment_retry(snapshot, item, resource), "重试补取"),
                None => (None, "打开附件"),
            },
            Some(
                AttachmentIssue::SizeMismatch
                | AttachmentIssue::ContentMismatch
                | AttachmentIssue::Unavailable,
            ) => (None, "打开附件"),
        };
        let enabled = action.is_some();
        let id = self.add_result_action(action);
        let status = issue.map_or("本地附件", AttachmentIssue::message);
        let availability = format!("{status} · {} 字节", resource.size);
        let description = match ordinal {
            Some((index, total)) => format!("同名附件 {index}/{total} · {availability}"),
            None => availability,
        };
        self.sync_button(id, &resource.name, &description, label, enabled)
    }

    fn append_conflict_rows(&mut self, snapshot: &SyncView, item: &Item, rows: &mut Vec<FormRow>) {
        if snapshot.has_active_conflict(item) {
            rows.push(self.sync_action_row(
                SyncAction::InspectConflict(item.object_id.clone()),
                "冲突版本",
                "查看两端正文和人工合并稿。",
                "查看冲突",
            ));
            let id =
                self.add_result_action(Some(SyncAction::ExportConflict(item.object_id.clone())));
            rows.push(self.sync_button(
                id,
                "冲突快照",
                "导出共同基线和两端版本。",
                "导出快照",
                !snapshot.busy,
            ));
        } else if snapshot.conflict_history_ids.contains(&item.object_id) {
            rows.push(self.sync_action_row(
                SyncAction::InspectConflict(item.object_id.clone()),
                "冲突历史",
                "",
                "查看历史",
            ));
        }
    }

    fn additional_results_section(
        &mut self,
        snapshot: &SyncView,
        limit: usize,
    ) -> Option<FormSection> {
        let mut rows = Vec::new();
        for object_id in snapshot
            .conflict_history_ids
            .iter()
            .filter(|object_id| !snapshot.items.iter().any(|item| &item.object_id == *object_id))
        {
            rows.push(self.sync_action_row(
                SyncAction::InspectConflict(object_id.clone()),
                "已归档的冲突",
                object_id,
                "查看历史",
            ));
        }
        if snapshot.items.len() > limit {
            rows.push(self.sync_button(MORE_ID, "同步记录", "", "加载更多", true));
        }
        (!rows.is_empty()).then(|| {
            FormSection::new(
                Label::new("更多同步记录", LabelStyle::form_section_title()),
                None,
                rows,
                SettingsSectionSpec::standard_style(self.row_height_logical()),
            )
        })
    }

    fn add_result_action(&mut self, action: Option<SyncAction>) -> WidgetId {
        let id = WidgetId(RESULT_ID_START + self.sync_draft.next_result_index);
        self.sync_draft.next_result_index += 1;
        if let Some(action) = action {
            self.sync_draft.result_actions.insert(id, action);
        }
        id
    }

    fn text_row(
        &self,
        id: WidgetId,
        title: &str,
        description: &str,
        value: &str,
        placeholder: &str,
    ) -> FormRow {
        let value = self.text_drafts.get(&id).map(String::as_str).unwrap_or(value);
        self.schema().field(SettingsFieldSpec::text(id, title, description, value, placeholder))
    }

    fn switch_row(&self, id: WidgetId, title: &str, description: &str, checked: bool) -> FormRow {
        self.schema().field(SettingsFieldSpec::toggle(id, title, description, checked))
    }

    fn secret_row(&self, id: WidgetId, title: &str, secret: Option<&SensitiveText>) -> FormRow {
        let mut input = settings_text_box(id, TEXT_BOX_WIDTH_LOGICAL);
        input.set_password_mode(true);
        if let Some(secret) = secret {
            input.set_text(secret.expose());
        }
        settings_form_row(title, None, Box::new(input), self.schema().row_style())
            .with_column_control_width_logical(TEXT_BOX_WIDTH_LOGICAL)
    }

    fn sync_button(
        &self,
        id: WidgetId,
        title: &str,
        description: &str,
        label: &str,
        enabled: bool,
    ) -> FormRow {
        let button =
            SettingsActionButton::new(id, label, enabled).build(self.settings_theme.application);
        let description = (!description.is_empty()).then_some(description);
        settings_form_row(title, description, Box::new(button), self.schema().row_style())
            .with_column_control_width_logical(TEXT_BOX_WIDTH_LOGICAL)
    }

    pub(super) fn sync_control(&mut self, action: ControlAction) -> Option<SettingsOverlayAction> {
        if self.center.as_ref().is_some_and(|center| center.page == center::CenterPage::Issues)
            && let Some(result) = self.issue_event(&action)
        {
            return Some(result);
        }
        let sync_action = match action {
            ControlAction::Activated { id } => return self.activate_sync_control(id),
            ControlAction::Toggled { id: REMEMBER_ID, checked } => {
                self.sync_draft.remember = Some(RememberDraft::Edited(checked));
                return Some(SettingsOverlayAction::ViewChanged);
            }
            ControlAction::Toggled { id: AUTOMATIC_ID, checked } => {
                SyncAction::SetAutomatic(checked)
            }
            ControlAction::Toggled { id, checked } => {
                let note_id = *self.sync_draft.local_selection_controls.get(&id)?;
                if checked {
                    self.sync_draft.selected_local_notes.insert(note_id);
                } else {
                    self.sync_draft.selected_local_notes.remove(&note_id);
                }
                self.form_needs_layout = true;
                return Some(SettingsOverlayAction::ViewChanged);
            }
            ControlAction::TextEdited { id, value } => return self.edit_sync_control(id, value),
            ControlAction::TextCommitted { id: PASSWORD_ID | OTP_ID, .. } => {
                return self.activate_sync_control(CONNECT_ID);
            }
            ControlAction::TextCommitted { id, value: TextPayload::Plain(value) } => {
                if let Some(object_id) = self.sync_draft.legacy_paths.get(&id) {
                    SyncAction::InspectLegacy {
                        object_id: object_id.clone(),
                        path: PathBuf::from(value.trim()),
                    }
                } else {
                    return self.edit_sync_control(id, TextPayload::Plain(value));
                }
            }
            _ => return None,
        };
        Some(SettingsOverlayAction::NoteStation(sync_action))
    }

    fn edit_sync_control(
        &mut self,
        id: WidgetId,
        value: TextPayload,
    ) -> Option<SettingsOverlayAction> {
        match (id, value) {
            (PASSWORD_ID, TextPayload::Sensitive(password)) => {
                self.sync_draft.password = Some(password)
            }
            (OTP_ID, TextPayload::Sensitive(otp)) => self.sync_draft.otp = Some(otp),
            (id, TextPayload::Plain(value)) if id != PASSWORD_ID && id != OTP_ID => {
                if matches!(id, SERVER_ID | ACCOUNT_ID)
                    && matches!(self.sync_draft.remember, Some(RememberDraft::Submitted(_)))
                {
                    self.sync_draft.remember = None;
                }
                self.text_drafts.insert(id, value);
            }
            _ => return None,
        }
        Some(SettingsOverlayAction::ViewChanged)
    }

    fn activate_sync_control(&mut self, id: WidgetId) -> Option<SettingsOverlayAction> {
        if let Some(action) = self.center_control(id) {
            return Some(action);
        }
        let action = match id {
            MANAGE_CONNECTION_ID => {
                return self.open_configuration_page(configuration::ConfigurationPage::Connection);
            }
            MAINTENANCE_ID => {
                return self.open_configuration_page(configuration::ConfigurationPage::Maintenance);
            }
            SETTINGS_BACK_ID => return self.settings_back(),
            OPEN_CENTER_ID => SyncAction::OpenCenter,
            CHOOSE_INDIVIDUALLY_ID => {
                self.sync_draft.existing_note_mode = ExistingNoteMode::Individual;
                self.form_needs_layout = true;
                self.form.reset_scroll();
                return Some(SettingsOverlayAction::ViewChanged);
            }
            NOTEBOOK_PICKER_ID => return self.open_notebook_menu(),
            CONNECT_ID => {
                let snapshot = &self.input.sync;
                let server = self.text_drafts.get(&SERVER_ID).unwrap_or(&snapshot.server).clone();
                let account =
                    self.text_drafts.get(&ACCOUNT_ID).unwrap_or(&snapshot.account).clone();
                let password = self.sync_draft.password.take().unwrap_or_else(empty_secret);
                let otp = self.sync_draft.otp.take().unwrap_or_else(empty_secret);
                self.sync_draft.configuration_page = configuration::ConfigurationPage::Overview;
                self.form.reset_scroll();
                let remember = self.submit_remember_login();
                self.sync_draft.submitted_login = Some(SubmittedLogin {
                    server: server.clone(),
                    account: account.clone(),
                    remember: self.sync_draft.remember,
                });
                self.form_needs_layout = true;
                SyncAction::Connect { server, account, password, otp, remember }
            }
            DISCONNECT_ID => {
                self.clear_sync_credentials();
                SyncAction::Disconnect
            }
            FIRST_DOWNLOAD_ID | FIRST_UPLOAD_ID | FIRST_MERGE_ID => {
                self.sync_draft.first_choice = match id {
                    FIRST_UPLOAD_ID => FirstSyncChoice::Transfer(FirstTransfer::Upload),
                    FIRST_MERGE_ID => FirstSyncChoice::Transfer(FirstTransfer::Merge),
                    _ => FirstSyncChoice::Download,
                };
                self.clear_local_selection();
                self.form_needs_layout = true;
                return Some(SettingsOverlayAction::ViewChanged);
            }
            CONFIRM_FIRST_ID => {
                let transfer = self.sync_draft.first_choice.transfer(&self.input.sync)?;
                let preview_id = self.input.sync.first_upload.as_ref()?.id;
                let copies = self.sync_draft.selected_local_notes.iter().copied().collect();
                self.clear_local_selection();
                SyncAction::ConfirmFirst { transfer, preview_id, copies }
            }
            PREVIEW_ID => {
                self.clear_local_selection();
                SyncAction::Preview
            }
            DIAGNOSTICS_ID => SyncAction::ExportDiagnostics,
            PULL_ID => SyncAction::Pull,
            RETRY_FAILED_ID => SyncAction::RetryFailed,
            PAUSE_ID => SyncAction::Pause,
            CHECK_ATTACHMENTS_ID => SyncAction::CheckLocalAttachments,
            MORE_ID => {
                self.sync_draft.result_pages += 1;
                self.form_needs_layout = true;
                return Some(SettingsOverlayAction::ViewChanged);
            }
            MORE_OUTBOX_ID => {
                self.sync_draft.outbox_pages += 1;
                self.form_needs_layout = true;
                return Some(SettingsOverlayAction::ViewChanged);
            }
            _ => self
                .sync_draft
                .result_actions
                .get(&id)
                .or_else(|| self.sync_draft.legacy_actions.get(&id))?
                .clone(),
        };
        if let SyncAction::InspectConflict(id) = &action
            && self.open_active_issue(id)
        {
            return Some(SettingsOverlayAction::NoteStation(action));
        }
        self.track_review(&action);
        if matches!(action, SyncAction::PreviewLocalChanges(_) | SyncAction::PreviewRecycleBatch) {
            self.sync_draft.result_pages = 0;
        }
        Some(SettingsOverlayAction::NoteStation(action))
    }

    fn submit_remember_login(&mut self) -> RememberLogin {
        let Some(RememberDraft::Edited(checked)) = self.sync_draft.remember else {
            return RememberLogin::Unchanged;
        };
        self.sync_draft.remember = Some(RememberDraft::Submitted(checked));
        if checked { RememberLogin::Enable } else { RememberLogin::Disable }
    }

    pub(super) fn clear_submitted_remember_login(&mut self) {
        if self.sync_draft.submitted_login.is_some() || !self.input.sync.connected {
            self.clear_sync_credentials();
        }
    }

    fn remember_login_checked(&self) -> bool {
        let snapshot = &self.input.sync;
        match self.sync_draft.remember {
            Some(RememberDraft::Edited(checked)) => return checked,
            Some(RememberDraft::Submitted(checked))
                if matches!(snapshot.phase, SyncPhase::Authenticating | SyncPhase::WaitingOtp) =>
            {
                return checked;
            }
            _ => {}
        }
        let server = self.text_drafts.get(&SERVER_ID).unwrap_or(&snapshot.server);
        let account = self.text_drafts.get(&ACCOUNT_ID).unwrap_or(&snapshot.account);
        snapshot.remembered
            && server.trim().trim_end_matches('/') == snapshot.server
            && account.trim() == snapshot.account
    }

    pub(crate) fn focus_sync_category(&mut self) {
        self.notebook_menu = None;
        self.active_category = &super::SYNC_CATEGORY;
        self.set_control_focus(Some(CATEGORY_ID));
        self.validation = None;
        self.form_needs_layout = true;
        self.form.reset_scroll();
        self.sync_category_selection();
    }

    pub(super) fn clear_sync_workspace_drafts(&mut self) {
        self.sync_draft = SyncDraft::default();
        self.text_drafts
            .retain(|id, _| !matches!(*id, SERVER_ID | ACCOUNT_ID) && id.0 < LEGACY_PATH_ID_START);
        self.form_needs_layout = true;
    }

    pub(super) fn clear_local_selection(&mut self) {
        self.sync_draft.existing_note_mode = ExistingNoteMode::Summary;
        self.sync_draft.local_selection_controls.clear();
        self.sync_draft.selected_local_notes.clear();
    }

    pub(crate) fn clear_sync_credentials(&mut self) {
        self.sync_draft.password = None;
        self.sync_draft.otp = None;
        self.sync_draft.remember = None;
        self.sync_draft.submitted_login = None;
        self.sync_draft.configuration_page = configuration::ConfigurationPage::Overview;
        self.text_drafts.remove(&SERVER_ID);
        self.text_drafts.remove(&ACCOUNT_ID);
        self.form_needs_layout = true;
    }

    pub(super) fn settings_back(&mut self) -> Option<SettingsOverlayAction> {
        if self.sync_draft.configuration_page == configuration::ConfigurationPage::Overview {
            return None;
        }
        self.open_configuration_page(configuration::ConfigurationPage::Overview)
    }
}

fn empty_secret() -> SensitiveText {
    SensitiveText::new(String::new())
}

fn local_change_status(state: &ReviewState) -> String {
    match state {
        ReviewState::Changed(change) => {
            let label = match change.kind {
                ReviewChange::Create => "新增笔记",
                ReviewChange::Edit => "正文已编辑",
                ReviewChange::Rename => "标题已修改",
            };
            let mut label = label.to_owned();
            if change.format_limitations > 0 {
                label.push_str(&format!(" · 原文含 {} 处需保留的格式", change.format_limitations));
            }
            let images = change.attachments.iter().filter(|asset| asset.is_inline_image()).count();
            let ordinary_files = change.attachments.len() - images;
            if images > 0 {
                label.push_str(&format!(" · 内嵌图 {images} 张"));
            }
            if ordinary_files > 0 {
                label.push_str(&format!(" · 普通附件 {ordinary_files} 个，同步后可从附件列表打开"));
            }
            label
        }
        ReviewState::Skipped(reason) => reason.to_string(),
        ReviewState::Unchanged => "无变更".to_owned(),
    }
}

fn recycle_preview_status(state: RecycleReviewState) -> &'static str {
    match state {
        RecycleReviewState::Ready => "已核对回收条件",
        RecycleReviewState::NotRecycled => "本机回收状态已变化",
        RecycleReviewState::Blocked(reason) => match reason {
            DeferredReason::RecyclingDisabled | DeferredReason::CapabilityUnavailable => {
                "仅本机回收"
            }
            DeferredReason::OriginMappingChanged => "原同步映射已变更",
            DeferredReason::LocalMissing | DeferredReason::UnverifiedTrash => "本机回收原件待核对",
            DeferredReason::LocalPathUnsafe => "本机路径无法安全核对",
            DeferredReason::LocalTransition => "本机操作进行中",
            DeferredReason::UnsupportedLocalNote => "笔记类型不支持回收传播",
            DeferredReason::ExistingConflict => "有待处理的冲突",
            DeferredReason::RemoteUnconfirmed | DeferredReason::RemoteChanged => "远端版本待核对",
            DeferredReason::AccessRevoked | DeferredReason::PermissionDenied => "远端权限不足",
            DeferredReason::RemoteAlreadyRecycled => "远端已回收",
            DeferredReason::WritebackDisabled => "映射写入已关闭",
        },
    }
}

fn mapping_directory_title(directory: &Path) -> String {
    if directory.as_os_str().is_empty() {
        "工作区根目录".to_owned()
    } else {
        directory.display().to_string()
    }
}

fn compact_picker_title(title: &str) -> String {
    let length = title.chars().count();
    if length <= PICKER_TITLE_CHARS {
        return title.to_owned();
    }
    let start = title.chars().take(PICKER_TITLE_CHARS - PICKER_TRAILING_CHARS - 1);
    let end = title.chars().skip(length - PICKER_TRAILING_CHARS);
    start.chain(['…']).chain(end).collect()
}

fn available_notebooks(snapshot: &SyncView) -> impl Iterator<Item = &Notebook> {
    snapshot.notebooks.iter().filter(|book| {
        snapshot.connected
            && book.kind == NotebookKind::Standard
            && snapshot.notebook_is_available(&book.object_id)
    })
}

fn mapped_notebook_title(snapshot: &SyncView, notebook_id: &str) -> String {
    let Some(book) = snapshot.notebooks.iter().find(|book| book.object_id == notebook_id) else {
        return if snapshot.connected {
            "笔记本不可用"
        } else {
            "已关联，登录后显示名称"
        }
        .to_owned();
    };
    notebook_label(snapshot, book)
}

fn notebook_label(snapshot: &SyncView, book: &Notebook) -> String {
    let title = book.title.trim();
    let name = if title.is_empty() { "未命名笔记本" } else { title };
    let mut earlier = 0;
    let mut duplicate = false;
    for other in snapshot.notebooks.iter().filter(|other| other.kind == NotebookKind::Standard) {
        if other.title.trim() == title && other.object_id != book.object_id {
            duplicate = true;
            earlier += usize::from(other.object_id < book.object_id);
        }
    }
    if duplicate { format!("{name}（{}）", earlier + 1) } else { name.to_owned() }
}

fn notebook_menu_options(snapshot: &SyncView, current: Option<&str>) -> Vec<NotebookOption> {
    let mut options = available_notebooks(snapshot)
        .map(|book| {
            let selected = current == Some(book.object_id.as_str());
            let action = match current {
                None => Some(SyncAction::SelectNotebook(book.object_id.clone())),
                Some(_) if selected => None,
                Some(expected) => Some(SyncAction::SwitchNotebook {
                    expected_notebook_id: expected.to_owned(),
                    notebook_id: book.object_id.clone(),
                }),
            };
            NotebookOption { label: notebook_label(snapshot, book), selected, action }
        })
        .collect::<Vec<_>>();
    if let Some(current) = current {
        if options.iter().all(|option| !option.selected) {
            options.insert(
                0,
                NotebookOption {
                    label: mapped_notebook_title(snapshot, current),
                    selected: true,
                    action: None,
                },
            );
        }
        options.push(NotebookOption {
            label: "解除同步（保留本地笔记和附件）".to_owned(),
            selected: false,
            action: Some(SyncAction::RemoveNotebook(current.to_owned())),
        });
    }
    options
}

fn result_notebook_title(snapshot: &SyncView, notebook_id: &str) -> String {
    let name = snapshot
        .notebooks
        .iter()
        .find(|notebook| notebook.object_id == notebook_id)
        .map(|notebook| notebook.title.as_str());
    let directory = snapshot
        .mappings
        .iter()
        .find(|mapping| mapping.notebook_id == notebook_id)
        .map(|mapping| mapping_directory_title(&mapping.directory));
    match (name, directory) {
        (Some(name), Some(directory)) => format!("{name} · {directory}"),
        (None, Some(directory)) => directory,
        (Some(name), None) => name.to_owned(),
        (None, None) => mapped_notebook_title(snapshot, notebook_id),
    }
}

fn attachment_availability(snapshot: &SyncView, baseline: &Baseline) -> String {
    let (available, total) =
        snapshot.note_attachments(baseline).fold((0, 0), |(available, total), resource| {
            let present = !snapshot.attachment_issues.contains_key(&resource.relative_path);
            (available + usize::from(present), total + 1)
        });
    format!("{available}/{total} 可用")
}

fn attachment_retry(snapshot: &SyncView, item: &Item, resource: &Resource) -> Option<SyncAction> {
    let archived = item
        .note_id
        .and_then(|id| snapshot.merge_attachments.get(&id))
        .is_some_and(|archived| archived.contains(resource));
    (!archived
        && snapshot.connected
        && !snapshot.busy
        && !snapshot.has_active_conflict(item)
        && snapshot.move_readback_mappings(&item.object_id).is_none()
        && snapshot.mappings.iter().any(|mapping| mapping.notebook_id == item.notebook_id)
        && !matches!(item.state, ItemState::MissingRemote | ItemState::Skipped(_)))
    .then(|| SyncAction::Retry(item.object_id.clone()))
}

fn queued_readback_action(snapshot: &SyncView, operation: &QueuedNote) -> Option<SyncAction> {
    let object_id = operation.state.readback_object_id()?;
    (snapshot.connected
        && !snapshot.busy
        && snapshot.notebook_is_available(&operation.notebook_id)
        && snapshot.mappings.iter().any(|mapping| mapping.notebook_id == operation.notebook_id))
    .then(|| SyncAction::Retry(object_id.to_owned()))
}

fn queued_note_status(state: &QueuedNoteState) -> String {
    match state {
        QueuedNoteState::Waiting => "待发送",
        QueuedNoteState::Blocked(blocker) => return blocker.to_string(),
        QueuedNoteState::NeedsRecoveryApproval => "恢复前的记录，需在本地变更中重新确认",
        QueuedNoteState::NeedsReview => "待核对提交结果",
        QueuedNoteState::UnverifiedCreate => "新建结果待核对，缺少可信回执",
        QueuedNoteState::AwaitingCreateReadback(CreateReadback::Ready(_)) => {
            "已收到新建回执，待回读确认"
        }
        QueuedNoteState::AwaitingCreateBinding(CreateReadback::Ready(_)) => {
            "远端新建已确认，待绑定本地笔记"
        }
        QueuedNoteState::AwaitingCreateReadback(CreateReadback::NeedsOriginalMapping(_)) => {
            "已收到新建回执，恢复原映射目录后可回读"
        }
        QueuedNoteState::AwaitingCreateBinding(CreateReadback::NeedsOriginalMapping(_)) => {
            "远端新建已确认，恢复原映射目录后可绑定"
        }
        QueuedNoteState::AwaitingEditReadback(_) => "提交结果待回读确认",
        QueuedNoteState::AwaitingEditBinding(Some(_)) => "远端已确认，待更新本地基线",
        QueuedNoteState::AwaitingEditBinding(None) => {
            "远端已确认，恢复原笔记本映射后可更新本地基线"
        }
        QueuedNoteState::AwaitingMoveReadback(MoveReadback::NeedsOriginalMappings(mappings)) => {
            return format!("移动结果待核对 · {}", move_mapping_hint(mappings));
        }
        QueuedNoteState::AwaitingMoveBinding(Some(MoveReadback::NeedsOriginalMappings(
            mappings,
        ))) => {
            return format!("远端移动已确认 · {}", move_mapping_hint(mappings));
        }
        QueuedNoteState::AwaitingMoveReadback(MoveReadback::Ready(_)) => "移动结果待回读确认",
        QueuedNoteState::AwaitingMoveBinding(_) => "远端移动已确认，待更新本地绑定",
        QueuedNoteState::RemoteChanged => "远端版本已变化",
    }
    .to_owned()
}

fn move_mapping_hint(mappings: &MoveReadbackMappings) -> String {
    format!(
        "恢复原映射「{}」和目标映射「{}」后可回读",
        mapping_directory_title(&mappings.origin_directory),
        mapping_directory_title(&mappings.destination_directory),
    )
}

fn current_note_status(snapshot: &SyncView, item: &Item, saved_locally_modified: bool) -> String {
    if saved_locally_modified
        && matches!(item.state, ItemState::Applied | ItemState::Unchanged | ItemState::LocalOnly)
    {
        return result_text(&ItemState::LocalOnly);
    }
    let mut status = item_status(snapshot, item);
    if saved_locally_modified && item.state != ItemState::Conflict {
        status.push_str(" · 有本地修改");
    }
    status
}

fn item_status(snapshot: &SyncView, item: &Item) -> String {
    let mut status = result_text(&item.state);
    if matches!(item.state, ItemState::Failed(_)) && snapshot.has_active_conflict(item) {
        status.push_str(" · 已保留冲突快照");
    }
    status
}

fn result_text(state: &ItemState) -> String {
    match state {
        ItemState::Applied => "已同步",
        ItemState::Unchanged => "版本一致",
        ItemState::LocalOnly => "仅本地修改",
        ItemState::Deferred => "暂缓拉取，等待正在处理的笔记或同步记录",
        ItemState::Conflict => "两端均有修改，已保留各版本",
        ItemState::LegacyReview => "旧文件等待接管选择，可重新预览",
        ItemState::LegacyIgnored => "已忽略原型导入对象",
        ItemState::MissingRemote => "当前远端列表中未看到此笔记，本地文件已保留",
        ItemState::NotebookUnavailable => "笔记本当前不可访问，本地文件已保留",
        ItemState::Skipped(Disposition::Encrypted) => "跳过加密笔记",
        ItemState::Skipped(Disposition::Recycled) => "远端已回收，本地文件已保留",
        ItemState::Skipped(Disposition::Active) => "跳过",
        ItemState::Failed(message) => return format!("失败 · {message}"),
    }
    .to_owned()
}

fn legacy_reason(reason: ReviewReason) -> &'static str {
    match reason {
        ReviewReason::MultipleCandidates => "存在多个候选文件",
        ReviewReason::EditedOrUnrecognized => "旧文件内容存在差异",
        ReviewReason::HistoricalVersion => "候选文件对应旧版远端笔记",
        ReviewReason::Moved => "候选文件已移动",
        ReviewReason::Missing => "旧文件已丢失",
        ReviewReason::UnsupportedFormat => "无法可靠重放原型转换",
        ReviewReason::UnverifiedFileIdentity => "无法确认候选文件身份",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings_overlay::{CurrentSyncNote, SettingsOverlayInput};
    use notora_sync::conflict::ConflictVersion;

    #[test]
    fn connected_sync_configuration_keeps_credentials_and_daily_activity_off_the_main_page() {
        let mut input = SettingsOverlayInput::default();
        input.sync.workspace_open = true;
        input.sync.server = "https://nas.example".into();
        input.sync.account = "reader".into();
        input.sync.connected = true;
        input.sync.phase = SyncPhase::WaitingOtp;
        input.sync.mappings_reviewed = true;
        input.sync.diagnostics_available = true;
        input.sync.items = Arc::new(vec![Item {
            object_id: "remote-record".into(),
            notebook_id: "book".into(),
            note_id: None,
            title: "运行记录中的笔记".into(),
            state: ItemState::Unchanged,
        }]);
        let mut view = NotoraSettingsView::new(input);
        let labels = sync_settings_labels(&mut view);
        assert!(labels.iter().any(|label| label == "管理"), "{labels:?}");
        assert!(labels.iter().any(|label| label == "打开同步中心"), "{labels:?}");
        for hidden in
            ["密码", "验证码", "服务地址", "待发送队列", "运行记录中的笔记", "导出诊断", "首次预览"]
        {
            assert!(labels.iter().all(|label| label != hidden), "{labels:?}");
        }
    }

    #[test]
    fn configuration_subpages_keep_maintenance_separate_and_clear_login_drafts_on_return() {
        let mut input = SettingsOverlayInput::default();
        input.sync.workspace_open = true;
        input.sync.server = "https://nas.example".into();
        input.sync.account = "reader".into();
        input.sync.connected = true;
        input.sync.diagnostics_available = true;
        let mut view = NotoraSettingsView::new(input);
        view.focus_sync_category();

        assert_eq!(
            view.activate_sync_control(MANAGE_CONNECTION_ID),
            Some(SettingsOverlayAction::ViewChanged)
        );
        let labels = painted_sync_form_labels(&mut view);
        assert!(labels.iter().any(|label| label == "密码"));
        assert!(labels.iter().any(|label| label == "断开"));
        assert!(labels.iter().all(|label| label != "导出诊断"));
        view.edit_sync_control(
            PASSWORD_ID,
            TextPayload::Sensitive(SensitiveText::new("draft".into())),
        );
        view.edit_sync_control(SERVER_ID, TextPayload::Plain("https://other.example".into()));
        assert_eq!(view.settings_back(), Some(SettingsOverlayAction::ViewChanged));
        assert!(view.sync_draft.password.is_none());
        assert!(!view.text_drafts.contains_key(&SERVER_ID));

        assert_eq!(
            view.activate_sync_control(MAINTENANCE_ID),
            Some(SettingsOverlayAction::ViewChanged)
        );
        let labels = painted_sync_form_labels(&mut view);
        assert!(labels.iter().any(|label| label == "导出诊断"));
        assert!(labels.iter().all(|label| label != "密码"));
        assert_eq!(
            view.activate_sync_control(DIAGNOSTICS_ID),
            Some(SettingsOverlayAction::NoteStation(SyncAction::ExportDiagnostics))
        );
        assert_eq!(
            view.activate_sync_control(SETTINGS_BACK_ID),
            Some(SettingsOverlayAction::ViewChanged)
        );
        assert_eq!(
            view.activate_sync_control(OPEN_CENTER_ID),
            Some(SettingsOverlayAction::NoteStation(SyncAction::OpenCenter))
        );
    }

    #[test]
    fn management_returns_to_configuration_after_login_and_disconnect() {
        let mut input = SettingsOverlayInput::default();
        input.sync.workspace_open = true;
        input.sync.server = "https://nas.example".into();
        input.sync.account = "reader".into();
        input.sync.connected = true;
        let mut view = NotoraSettingsView::new(input.clone());
        view.focus_sync_category();
        view.activate_sync_control(MANAGE_CONNECTION_ID);
        view.edit_sync_control(
            PASSWORD_ID,
            TextPayload::Sensitive(SensitiveText::new("draft".into())),
        );
        assert!(matches!(
            view.activate_sync_control(CONNECT_ID),
            Some(SettingsOverlayAction::NoteStation(SyncAction::Connect { .. }))
        ));
        let mut authorizing = input.clone();
        authorizing.sync.connected = false;
        authorizing.sync.busy = true;
        view.set_input(authorizing);
        view.set_input(input);
        assert!(view.sync_draft.password.is_none());
        assert_eq!(view.settings_back(), None);
        let labels = painted_sync_form_labels(&mut view);
        assert!(labels.iter().any(|label| label == "管理"));
        assert!(labels.iter().all(|label| label != "密码"));

        view.activate_sync_control(MANAGE_CONNECTION_ID);
        view.edit_sync_control(
            PASSWORD_ID,
            TextPayload::Sensitive(SensitiveText::new("draft".into())),
        );
        assert_eq!(
            view.activate_sync_control(DISCONNECT_ID),
            Some(SettingsOverlayAction::NoteStation(SyncAction::Disconnect))
        );
        assert!(view.sync_draft.password.is_none());
        assert_eq!(view.settings_back(), None);
    }

    #[test]
    fn settings_link_to_the_center_without_rendering_preview_or_pull_controls() {
        let mut input = SettingsOverlayInput::default();
        input.sync.workspace_open = true;
        input.sync.server = "https://nas.example".into();
        input.sync.connected = true;
        input.sync.notebooks = Arc::new(vec![Notebook {
            object_id: "book".into(),
            title: "项目".into(),
            kind: NotebookKind::Standard,
            access: NotebookAccess::ReadOnly,
        }]);
        input.sync.mappings =
            Arc::new(vec![Mapping { notebook_id: "book".into(), directory: PathBuf::new() }]);
        let mut view = NotoraSettingsView::new(input.clone());
        let labels = sync_settings_labels(&mut view);
        assert!(labels.iter().any(|label| label == "前往首次同步"));
        assert!(labels.iter().all(|label| label != "首次预览"));
        assert_eq!(
            view.activate_sync_control(OPEN_CENTER_ID),
            Some(SettingsOverlayAction::NoteStation(SyncAction::OpenCenter))
        );
        assert!(labels.iter().all(|label| label != "开始首次同步"));

        input.sync.preview = Some(2);
        view.set_input(input.clone());
        let labels = painted_sync_form_labels(&mut view);
        assert!(labels.iter().all(|label| label != "开始首次同步"));

        input.sync.mappings_reviewed = true;
        view.set_input(input);
        let labels = painted_sync_form_labels(&mut view);
        assert!(labels.iter().all(|label| !matches!(label.as_str(), "首次预览" | "开始首次同步")));
        assert!(labels.iter().all(|label| label != "已有笔记"));
        assert!(labels.iter().any(|label| label == "自动同步"));
    }

    #[test]
    fn remembered_login_is_not_inherited_by_a_different_account() {
        let mut input = SettingsOverlayInput::default();
        input.sync.server = "https://nas.example".into();
        input.sync.account = "original".into();
        input.sync.remembered = true;
        let mut view = NotoraSettingsView::new(input);
        let _ = view.sync_control(ControlAction::TextEdited {
            id: ACCOUNT_ID,
            value: TextPayload::Plain("second".into()),
        });
        let Some(SettingsOverlayAction::NoteStation(SyncAction::Connect { remember, .. })) =
            view.activate_sync_control(CONNECT_ID)
        else {
            panic!("设置应发出连接动作");
        };
        assert_eq!(remember, RememberLogin::Unchanged, "新账号需要单独同意保存密码");
        assert!(!view.remember_login_checked());
    }

    #[test]
    fn current_note_details_show_the_confirmed_revision_and_saved_local_status_offline() {
        use notora_sync::engine::Baseline;

        let note_id = NoteId::generate();
        let presentation = CurrentSyncNote { note_id, saved_locally_modified: true };
        let mut input =
            SettingsOverlayInput { current_sync_note: Some(presentation), ..Default::default() };
        let object_id = "weekly-minutes";
        let notebook_id = "team-notes";
        let attachment = Resource {
            name: "会议资料.pdf".into(),
            relative_path: "资源/会议资料.pdf".into(),
            digest: "b".repeat(64),
            size: 128,
        };
        let digest = "a".repeat(64);
        input.sync.workspace_open = true;
        input.sync.server = "https://nas.example".into();
        input.sync.mappings = Arc::new(vec![Mapping {
            notebook_id: notebook_id.into(),
            directory: "团队笔记".into(),
        }]);
        input.sync.baselines = Arc::new(vec![Baseline {
            object_id: object_id.into(),
            notebook_id: notebook_id.into(),
            note_id,
            relative_path: "团队笔记/周会.md".into(),
            version: "nas-r19".into(),
            title: "周会".into(),
            html: digest.clone(),
            markdown: digest.clone(),
            local_markdown: None,
            local_title: None,
            metadata: digest.clone(),
            projection: digest,
            converter_version: 1,
            format_limitations: 2,
            resources: vec![attachment.clone()],
            local_attachment_aliases: Vec::new(),
        }]);
        input.sync.items = Arc::new(vec![Item {
            object_id: object_id.into(),
            notebook_id: notebook_id.into(),
            note_id: Some(note_id),
            title: "周会".into(),
            state: ItemState::Unchanged,
        }]);

        let mut view = NotoraSettingsView::new(input.clone());
        view.set_center_target(Some(crate::state::SyncCenterTarget::CurrentNote));
        let labels = painted_sync_form_labels(&mut view);
        for expected in [
            "当前笔记",
            "团队笔记",
            notebook_id,
            "仅本地修改",
            "nas-r19",
            "1/1 可用",
            "会议资料.pdf",
            "本地附件 · 128 字节",
            "2 处格式保留在原文中",
        ] {
            assert!(labels.iter().any(|label| label == expected), "当前笔记详情缺少「{expected}」");
        }
        assert!(view.sync_draft.result_actions.values().any(|action| {
            matches!(action, SyncAction::OpenAttachment(path) if path == &attachment.relative_path)
        }));

        let operation = |note_id, state| crate::note_station::QueuedNote {
            operation_id: uuid::Uuid::new_v4(),
            note_id,
            notebook_id: notebook_id.into(),
            move_origin_notebook_id: None,
            title: "周会".into(),
            state,
        };
        input.sync.outbox = OutboxView::Ready(Arc::new(vec![
            operation(NoteId::generate(), QueuedNoteState::NeedsRecoveryApproval),
            operation(note_id, QueuedNoteState::AwaitingEditReadback(object_id.into())),
            operation(note_id, QueuedNoteState::Waiting),
        ]));
        view.set_input(input.clone());
        let labels = painted_sync_form_labels(&mut view);
        assert!(labels.iter().any(|label| label == "写回状态"));
        assert!(labels.iter().any(|label| label == "提交结果待回读确认"));
        assert!(!labels.iter().any(|label| label == "恢复前的记录，需在本地变更中重新确认"));
        assert!(!labels.iter().any(|label| label == "待发送"));

        input.current_sync_note =
            Some(CurrentSyncNote { saved_locally_modified: false, ..presentation });
        view.set_input(input.clone());
        let labels = painted_sync_form_labels(&mut view);
        assert!(!labels.iter().any(|label| label == "仅本地修改"));

        Arc::make_mut(&mut input.sync.attachment_issues)
            .insert(attachment.relative_path.clone(), AttachmentIssue::ContentMismatch);
        view.set_input(input.clone());
        let labels = painted_sync_form_labels(&mut view);
        assert!(labels.iter().any(|label| label == "本地附件内容与原件不符 · 128 字节"));
        assert!(!view.sync_draft.result_actions.values().any(|action| {
            matches!(action, SyncAction::OpenAttachment(path) if path == &attachment.relative_path)
        }));

        input.current_sync_note = None;
        view.set_input(input);
        let labels = painted_sync_form_labels(&mut view);
        assert!(labels.iter().any(|label| label == "这篇笔记没有同步记录。"));
        assert!(!labels.iter().any(|label| label == "会议资料.pdf" || label == "周会"));
    }

    #[test]
    fn attachment_rows_only_open_available_originals_and_offer_retry_for_missing_files() {
        let mut view = NotoraSettingsView::new(SettingsOverlayInput::default());
        let note = Item {
            object_id: "minutes".into(),
            notebook_id: "meetings".into(),
            note_id: Some(NoteId::generate()),
            title: "周会".into(),
            state: ItemState::Unchanged,
        };
        let resource = Resource {
            name: "会议材料.pdf".into(),
            relative_path: "原件/会议材料.pdf".into(),
            digest: "a".repeat(64),
            size: 128,
        };
        let mut snapshot = SyncView {
            connected: true,
            mappings: Arc::new(vec![Mapping {
                notebook_id: note.notebook_id.clone(),
                directory: "会议".into(),
            }]),
            ..SyncView::default()
        };

        let mut actions = |snapshot: &SyncView| {
            view.sync_draft.result_actions.clear();
            view.attachment_rows(snapshot, Some(&note), std::slice::from_ref(&resource));
            view.sync_draft.result_actions.values().cloned().collect::<Vec<_>>()
        };
        assert_eq!(
            actions(&snapshot),
            [SyncAction::OpenAttachment(resource.relative_path.clone())]
        );
        Arc::make_mut(&mut snapshot.attachment_issues)
            .insert(resource.relative_path.clone(), AttachmentIssue::Missing);
        assert_eq!(actions(&snapshot), [SyncAction::Retry(note.object_id.clone())]);

        snapshot.connected = false;
        assert!(actions(&snapshot).is_empty());
        snapshot.connected = true;
        Arc::make_mut(&mut snapshot.attachment_issues)
            .insert(resource.relative_path.clone(), AttachmentIssue::SizeMismatch);
        assert!(actions(&snapshot).is_empty());
    }

    #[test]
    fn sync_center_shows_attachment_progress_during_the_first_pull() {
        use notora_sync::engine::{NoteStage, Progress};
        use notora_sync::synology::Notebook;

        const RECEIVED: u64 = 16_384;
        const TOTAL: u64 = 65_536;
        let mut input = SettingsOverlayInput::default();
        input.sync.workspace_open = true;
        input.sync.server = "https://nas.example".into();
        input.sync.connected = true;
        input.sync.busy = true;
        for (notebook_id, directory) in [("north", "北区"), ("south", "南区")] {
            Arc::make_mut(&mut input.sync.notebooks).push(Notebook {
                object_id: notebook_id.into(),
                title: "周会".into(),
                kind: NotebookKind::Standard,
                access: NotebookAccess::ReadOnly,
            });
            Arc::make_mut(&mut input.sync.mappings)
                .push(Mapping { notebook_id: notebook_id.into(), directory: directory.into() });
        }
        input.sync.phase = SyncPhase::from_pull_progress(Progress::Note {
            notebook_id: "north",
            title: "会议记录",
            stage: NoteStage::Attachment { received: RECEIVED, size: Some(TOTAL) },
        })
        .expect("下载进度应成为界面状态");

        let mut view = NotoraSettingsView::new(input.clone());
        view.set_center_target(Some(crate::state::SyncCenterTarget::Workspace));
        let labels = painted_sync_form_labels(&mut view);

        assert!(labels.iter().any(|label| label == "暂停"));
        assert!(labels.iter().any(|label| label == "周会 · 北区 · 会议记录"));
        assert!(labels.iter().any(|label| label == "下载附件 16384/65536 字节"));
        input.sync.phase = SyncPhase::Idle;
        view.set_input(input);
        view.set_center_target(Some(crate::state::SyncCenterTarget::Workspace));
        let labels = painted_sync_form_labels(&mut view);
        assert!(!labels.iter().any(|label| label == "周会 · 北区 · 会议记录"));
    }

    #[test]
    fn sync_center_shows_write_stages_and_attachment_byte_progress() {
        use notora_sync::outbox::ChangeKind;
        use notora_sync::write_dispatch::{WriteProgress, WriteStage};

        let mut input = SettingsOverlayInput::default();
        input.sync.workspace_open = true;
        input.sync.server = "https://nas.example".into();
        input.sync.connected = true;
        input.sync.busy = true;
        input.sync.mappings = Arc::new(vec![Mapping {
            notebook_id: "target".into(),
            directory: "目标目录".into(),
        }]);
        let mut view = NotoraSettingsView::new(input.clone());
        for (kind, stage, expected) in [
            (ChangeKind::Move, WriteStage::Submitting, "正在提交跨笔记本移动"),
            (
                ChangeKind::Edit,
                WriteStage::UploadingAttachments { sent: 16_384, size: 65_536 },
                "上传附件 16384/65536 字节",
            ),
            (ChangeKind::Edit, WriteStage::ReadingBack, "正在回读写入结果"),
        ] {
            input.sync.phase =
                WriteProgress { notebook_id: "target", title: "周会记录", kind, stage }.into();
            view.set_input(input.clone());
            view.set_center_target(Some(crate::state::SyncCenterTarget::Workspace));
            let labels = painted_sync_form_labels(&mut view);
            assert!(labels.iter().any(|label| label == "暂停"));
            assert!(labels.iter().any(|label| label == "目标目录 · 周会记录"));
            assert!(labels.iter().any(|label| label == expected));
        }
    }

    #[test]
    fn sync_center_distinguishes_notes_from_same_named_notebooks() {
        use notora_sync::engine::Item;
        use notora_sync::synology::Notebook;

        let mut input = SettingsOverlayInput::default();
        input.sync.workspace_open = true;
        input.sync.connected = true;
        for (id, directory, title, state) in [
            ("north", "北区", "北区记录", ItemState::Unchanged),
            ("south", "南区", "南区记录", ItemState::Failed("连接中断".into())),
        ] {
            Arc::make_mut(&mut input.sync.notebooks).push(Notebook {
                object_id: id.into(),
                title: "周会".into(),
                kind: NotebookKind::Standard,
                access: NotebookAccess::ReadOnly,
            });
            Arc::make_mut(&mut input.sync.mappings)
                .push(Mapping { notebook_id: id.into(), directory: directory.into() });
            Arc::make_mut(&mut input.sync.items).push(Item {
                object_id: format!("{id}-note"),
                notebook_id: id.into(),
                note_id: Some(NoteId::generate()),
                title: title.into(),
                state,
            });
        }

        let mut view = NotoraSettingsView::new(input.clone());
        view.set_center_target(Some(crate::state::SyncCenterTarget::Workspace));
        view.activate_sync_control(center::RECORDS_ID);
        let labels = painted_sync_form_labels(&mut view);
        let select = |expected| {
            labels
                .iter()
                .position(|label| label == expected)
                .unwrap_or_else(|| panic!("同步中心缺少「{expected}」，实际绘制了 {labels:?}"))
        };
        assert!(select("周会 · 南区") < select("南区记录"));
        assert!(select("南区记录") < select("周会 · 北区"));
        assert!(select("周会 · 北区") < select("北区记录"));
        assert!(
            view.sync_draft
                .result_actions
                .values()
                .any(|action| matches!(action, SyncAction::Retry(id) if id == "south-note"))
        );

        input.sync.connected = false;
        input.sync.notebooks = Arc::default();
        view.set_input(input);
        view.set_center_target(Some(crate::state::SyncCenterTarget::Workspace));
        view.activate_sync_control(center::RECORDS_ID);
        let labels = painted_sync_form_labels(&mut view);
        assert!(labels.iter().any(|label| label == "南区"));
        assert!(labels.iter().any(|label| label == "北区"));
    }

    fn sync_settings_labels(view: &mut NotoraSettingsView) -> Vec<String> {
        view.focus_sync_category();
        painted_sync_form_labels(view)
    }

    pub(super) fn painted_sync_form_labels(view: &mut NotoraSettingsView) -> Vec<String> {
        use ui::{DrawCmd, DrawList, LayoutCtx, NoopMeasure, PaintCtx, Rect, Widget};

        let theme = ui::theme::test_theme();
        let mut measure = NoopMeasure;
        view.set_rect(
            Rect::new(0.0, 0.0, 1200.0, 2400.0),
            &mut LayoutCtx { measure: &mut measure, ui_measure: None, theme: &theme, dpi: 1.0 },
        );
        let mut drawing = DrawList::new();
        let mut shaper = shaping::Shaper::new().expect("初始化测试文本排版");
        let mut paint = PaintCtx::new(&mut drawing, &theme, 1.0);
        paint.shaper = Some(&mut shaper);
        view.form.paint(&mut paint);
        drawing
            .cmds
            .into_iter()
            .filter_map(|command| match command {
                DrawCmd::TextLayout { layout, .. } => Some(layout.text.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn ordinary_file_preview_explains_where_the_attachment_can_be_opened() {
        use notora_core::{Catalog, Workspace, scan_workspace};
        use notora_sync::store::Store;

        let directory = tempfile::tempdir().expect("创建测试工作区");
        let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
        let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
            .expect("打开目录");
        let store = Store::open(&workspace).expect("打开同步库");
        let source = store.select_source("https://nas.example", "fixture").expect("保存来源");
        let mapping = Mapping { notebook_id: "book".into(), directory: "资料".into() };
        store.save_mapping(&source, &mapping).expect("保存映射");
        let notes = workspace.root().join(&mapping.directory);
        std::fs::create_dir(&notes).expect("创建映射目录");
        std::fs::write(notes.join("笔记.md"), "[材料](材料.pdf)").expect("写入笔记");
        std::fs::write(notes.join("材料.pdf"), "普通附件").expect("写入附件");
        scan_workspace(&workspace, &catalog).expect("索引笔记");
        let review =
            notora_sync::writeback_review::preview(&store, &catalog, &source, &mapping.notebook_id)
                .expect("预览本地变更");
        let [entry] = review.entries() else { panic!("只有 Markdown 笔记进入预览") };
        let status = local_change_status(&entry.state);
        assert!(status.contains("普通附件 1 个"));
        assert!(status.contains("附件列表"));
    }

    #[test]
    fn move_check_is_generated_only_for_a_current_eligible_result() {
        use notora_sync::engine::Item;

        let mut input = SettingsOverlayInput::default();
        input.sync.workspace_open = true;
        input.sync.connected = true;
        input.sync.mappings_reviewed = true;
        input.sync.items = Arc::new(vec![
            Item {
                object_id: "moved-note".into(),
                notebook_id: "origin".into(),
                note_id: Some(NoteId::generate()),
                title: "已移动".into(),
                state: ItemState::LocalOnly,
            },
            Item {
                object_id: "edited-note".into(),
                notebook_id: "origin".into(),
                note_id: Some(NoteId::generate()),
                title: "只编辑正文".into(),
                state: ItemState::LocalOnly,
            },
        ]);
        input.sync.move_candidates = Arc::new(HashSet::from(["moved-note".to_owned()]));
        let mut view = NotoraSettingsView::new(input.clone());
        view.set_center_target(Some(crate::state::SyncCenterTarget::Workspace));
        view.activate_sync_control(center::RECORDS_ID);
        view.sync_sections();
        let ids = view
            .sync_draft
            .result_actions
            .iter()
            .filter_map(|(id, action)| matches!(action, SyncAction::ReviewMove(_)).then_some(*id))
            .collect::<Vec<_>>();
        assert_eq!(ids.len(), 1);
        assert!(matches!(
            view.activate_sync_control(ids[0]),
            Some(SettingsOverlayAction::NoteStation(SyncAction::ReviewMove(object_id)))
                if object_id == "moved-note"
        ));

        input.sync.write_review_required = true;
        view.set_input(input);
        view.sync_sections();
        assert!(
            !view
                .sync_draft
                .result_actions
                .values()
                .any(|action| matches!(action, SyncAction::ReviewMove(_)))
        );
    }

    #[test]
    fn move_confirmation_carries_the_displayed_origin_target_and_saved_revision() {
        use crate::note_station::{MappingWriteSetting, MoveReview};
        use notora_sync::outbox::RemoteRevision;
        use notora_sync::store::Source;
        use notora_sync::synology::Notebook;
        use notora_sync::writeback_lifecycle::MoveIntent;

        let source = Source {
            id: uuid::Uuid::new_v4(),
            server: "https://nas.example".into(),
            account: "fixture".into(),
        };
        let origin = Mapping { notebook_id: "origin".into(), directory: "收件".into() };
        let destination = Mapping { notebook_id: "destination".into(), directory: "归档".into() };
        let review = MoveReview {
            intent: MoveIntent {
                source: source.clone(),
                note_id: NoteId::generate(),
                expected: RemoteRevision {
                    object_id: "moved-note".into(),
                    notebook_id: origin.notebook_id.clone(),
                    version: "6".into(),
                },
                local_path: destination.directory.join("周会.md"),
                destination_notebook_id: destination.notebook_id.clone(),
                origin: origin.clone(),
                destination: destination.clone(),
                approval_epoch: Some(uuid::Uuid::new_v4()),
            },
            previous_path: origin.directory.join("周会.md"),
            markdown_digest: "a".repeat(64),
        };
        let mut input = SettingsOverlayInput::default();
        input.sync.workspace_open = true;
        input.sync.connected = true;
        input.sync.move_candidates = Arc::new(HashSet::from(["moved-note".to_owned()]));
        input.sync.mappings_reviewed = true;
        input.sync.move_preview = Some(review.clone());
        input.sync.mapping_writeback = Arc::new(
            [origin, destination]
                .into_iter()
                .map(|mapping| MappingWriteSetting {
                    source_id: source.id,
                    mapping,
                    preference: WritebackPreference::Enabled,
                    can_enable: true,
                    can_create: false,
                    can_create_with_attachments: false,
                })
                .collect(),
        );
        input.sync.notebooks = Arc::new(
            input
                .sync
                .mapping_writeback
                .iter()
                .map(|setting| Notebook {
                    object_id: setting.mapping.notebook_id.clone(),
                    title: setting.mapping.directory.display().to_string(),
                    kind: NotebookKind::Standard,
                    access: NotebookAccess::ReadWrite,
                })
                .collect(),
        );
        let mut view = NotoraSettingsView::new(input.clone());
        view.track_review(&SyncAction::ReviewMove("moved-note".into()));
        view.sync_sections();
        let id = view
            .sync_draft
            .result_actions
            .iter()
            .find_map(|(id, action)| matches!(action, SyncAction::ConfirmMove(_)).then_some(*id))
            .expect("确认按钮已绑定当前移动预览");
        assert!(matches!(
            view.activate_sync_control(id),
            Some(SettingsOverlayAction::NoteStation(SyncAction::ConfirmMove(actual)))
                if *actual == review
        ));

        Arc::make_mut(&mut input.sync.notebooks)[1].access = NotebookAccess::ReadOnly;
        view.set_input(input);
        view.sync_sections();
        assert!(
            !view
                .sync_draft
                .result_actions
                .values()
                .any(|action| matches!(action, SyncAction::ConfirmMove(_)))
        );
    }

    #[test]
    fn conflict_history_opens_offline_and_only_current_snapshots_can_be_applied() {
        let version = ConflictVersion {
            object_id: "周会".into(),
            remote_version: "7".into(),
            snapshot_digest: "a".repeat(64),
        };
        let mut input = SettingsOverlayInput::default();
        input.sync.workspace_open = true;
        input.sync.conflict_review = Some(ConflictReview {
            comparison: None,
            title: "周会".into(),
            latest: version,
            state: crate::note_station::ConflictReviewState::Current(ConflictRemoteState::Active),
            history: vec![],
            local_title: Some("本地快照".into()),
            local_resolution_block: None,
            draft_revision: Some(uuid::Uuid::new_v4()),
            working_file: Some(PathBuf::from("合并稿.md")),
        });
        let mut view = NotoraSettingsView::new(input.clone());
        view.track_review(&SyncAction::InspectConflict("周会".into()));
        view.sync_sections();
        assert!(view.sync_draft.result_actions.values().any(|action| matches!(
            action,
            SyncAction::OpenConflictDocument { document: ConflictDocumentKind::Draft, .. }
        )));
        assert!(view.sync_draft.result_actions.values().any(|action| matches!(
            action,
            SyncAction::PreserveConflictCopy(version) if version.object_id == "周会"
        )));
        assert!(
            !view
                .sync_draft
                .result_actions
                .values()
                .any(|action| matches!(action, SyncAction::ResolveConflict { .. }))
        );

        input.sync.connected = true;
        view.set_input(input.clone());
        view.sync_sections();
        assert!(
            view.sync_draft
                .result_actions
                .values()
                .any(|action| matches!(action, SyncAction::ResolveConflict { .. }))
        );
        assert!(
            view.sync_draft.result_actions.values().any(
                |action| matches!(action, SyncAction::Retry(object_id) if object_id == "周会")
            )
        );
        let mut occupied = input.clone();
        occupied.sync.conflict_review.as_mut().expect("测试包含冲突记录").local_resolution_block =
            Some(notora_sync::conflict::ConflictResolutionBlock::PathOccupied);
        view.set_input(occupied);
        view.sync_sections();
        assert!(
            !view
                .sync_draft
                .result_actions
                .values()
                .any(|action| matches!(action, SyncAction::ResolveConflict { .. }))
        );
        assert!(view.sync_draft.result_actions.values().any(|action| matches!(
            action,
            SyncAction::OpenConflictDocument { document: ConflictDocumentKind::Remote, .. }
        )));
        input.sync.busy = true;
        view.set_input(input.clone());
        view.sync_sections();
        assert!(view.sync_draft.result_actions.is_empty());

        input.sync.busy = false;
        input.sync.conflict_review.as_mut().expect("测试包含冲突记录").state =
            crate::note_station::ConflictReviewState::Historical(ConflictRemoteState::Active);
        view.set_input(input);
        view.sync_sections();
        assert!(!view.sync_draft.result_actions.values().any(|action| matches!(
            action,
            SyncAction::ResolveConflict { .. }
                | SyncAction::SaveMergeDraft { .. }
                | SyncAction::PreserveConflictCopy(_)
        )));
    }

    #[test]
    fn workspace_notebook_selector_is_visible_before_login_above_credentials() {
        let mut input = SettingsOverlayInput::default();
        input.sync.workspace_open = true;
        let labels = sync_settings_labels(&mut NotoraSettingsView::new(input));
        let picker = labels.iter().position(|label| label == "群晖笔记本").expect("显示同步目标");
        let server = labels.iter().position(|label| label == "服务地址").expect("可填写连接");
        assert!(picker < server);
        assert!(labels.iter().any(|label| label.contains("当前工作区")));
        assert!(labels.iter().any(|label| label.contains("连接后选择")));
    }

    #[test]
    fn notebook_picker_replaces_path_input_and_preserves_each_legacy_mapping() {
        use notora_sync::synology::Notebook;

        let mut input = SettingsOverlayInput::default();
        input.sync.workspace_open = true;
        input.sync.connected = true;
        input.sync.server = "https://nas.example".into();
        input.sync.notebooks = Arc::new(
            ["selected", "available"]
                .into_iter()
                .map(|id| Notebook {
                    object_id: id.into(),
                    title: id.into(),
                    kind: NotebookKind::Standard,
                    access: NotebookAccess::ReadWrite,
                })
                .collect(),
        );
        let mut view = NotoraSettingsView::new(input.clone());
        let labels = sync_settings_labels(&mut view);
        assert_eq!(labels.iter().filter(|label| label.starts_with('▾')).count(), 1);
        let first_choice =
            labels.iter().position(|label| label.starts_with('▾')).expect("笔记本下拉");
        let credentials = labels.iter().position(|label| label == "DSM 账号").expect("连接区");
        assert!(first_choice < credentials);
        assert!(!labels.iter().any(|label| label.contains("输入相对目录")));
        assert!(!labels.iter().any(|label| label == "available · available"));

        input.sync.mappings = Arc::new(vec![
            Mapping { notebook_id: "selected".into(), directory: "旧目录".into() },
            Mapping { notebook_id: "unavailable".into(), directory: "离线目录".into() },
        ]);
        view.set_input(input.clone());
        let labels = sync_settings_labels(&mut view);
        assert!(labels.iter().any(|label| label.contains("旧目录")));
        assert!(labels.iter().any(|label| label.contains("离线目录")));
        assert!(!labels.iter().any(|label| label.starts_with('▾')));
        for notebook_id in ["selected", "unavailable"] {
            assert!(view.sync_draft.result_actions.values().any(|action| {
                matches!(action, SyncAction::RemoveNotebook(id) if id == notebook_id)
            }));
        }

        input.sync.mappings =
            Arc::new(vec![Mapping { notebook_id: "selected".into(), directory: PathBuf::new() }]);
        view.set_input(input);
        let labels = sync_settings_labels(&mut view);
        assert!(labels.iter().all(|label| label != "上传到群晖"));
        assert!(labels.iter().any(|label| label.starts_with('▾') && label.contains("selected")));
        assert!(matches!(
            view.activate_sync_control(NOTEBOOK_PICKER_ID),
            Some(SettingsOverlayAction::ViewChanged)
        ));
        let theme = ui::theme::test_theme();
        let mut event_context = ui::core::EventCtx::new(&theme, 1.0);
        for key in [ui::KeyCode::Down, ui::KeyCode::Enter] {
            let action = view.route_event(
                &ui::core::Event::KeyDown(key, ui::core::Modifiers::NONE),
                &mut event_context,
            );
            if key == ui::KeyCode::Enter {
                assert!(matches!(action,
                    Some(SettingsOverlayAction::NoteStation(SyncAction::SwitchNotebook {
                        expected_notebook_id, notebook_id
                    })) if expected_notebook_id == "selected" && notebook_id == "available"
                ));
            }
        }
    }

    #[test]
    fn an_offline_mapping_opens_local_change_preview_from_sync_center() {
        let mut input = SettingsOverlayInput::default();
        input.sync.workspace_open = true;
        input.sync.server = "https://nas.example".to_owned();
        input.sync.mappings = std::sync::Arc::new(vec![notora_sync::store::Mapping {
            notebook_id: "notebook-1".to_owned(),
            directory: PathBuf::from("会议"),
        }]);
        let mut view = NotoraSettingsView::new(input);
        view.set_center_target(Some(crate::state::SyncCenterTarget::Workspace));
        view.sync_sections();
        let id = view
            .sync_draft
            .result_actions
            .iter()
            .find_map(|(id, action)| {
                matches!(action, SyncAction::PreviewLocalChanges(_)).then_some(*id)
            })
            .expect("离线时仍可预览本地变更");
        assert!(matches!(
            view.activate_sync_control(id),
            Some(SettingsOverlayAction::NoteStation(SyncAction::PreviewLocalChanges(notebook_id)))
                if notebook_id == "notebook-1"
        ));
    }

    #[test]
    fn mapping_settings_show_plain_and_multipart_creation_scopes() {
        use crate::note_station::MappingWriteSetting;
        use notora_sync::synology::Notebook;
        use std::sync::Arc;

        let mapping = Mapping { notebook_id: "book".into(), directory: "会议".into() };
        let mut input = SettingsOverlayInput::default();
        input.sync.workspace_open = true;
        input.sync.connected = true;
        input.sync.mappings_reviewed = true;
        input.sync.server = "https://nas.example".into();
        input.sync.mappings = Arc::new(vec![mapping.clone()]);
        input.sync.notebooks = Arc::new(vec![Notebook {
            object_id: mapping.notebook_id.clone(),
            title: "会议".into(),
            kind: NotebookKind::Standard,
            access: NotebookAccess::ReadWrite,
        }]);
        input.sync.mapping_writeback = Arc::new(vec![MappingWriteSetting {
            source_id: uuid::Uuid::new_v4(),
            mapping,
            preference: WritebackPreference::Enabled,
            can_enable: true,
            can_create: true,
            can_create_with_attachments: false,
        }]);
        let mut view = NotoraSettingsView::new(input.clone());
        let labels = sync_settings_labels(&mut view);
        assert!(labels.iter().any(|label| label.contains("纯正文新建会排队发送")), "{labels:?}");
        Arc::make_mut(&mut input.sync.mapping_writeback)[0].can_create_with_attachments = true;
        view.set_input(input);
        let labels = sync_settings_labels(&mut view);
        assert!(
            labels.iter().any(|label| label.contains("带附件的新笔记会排队发送")),
            "{labels:?}"
        );
    }

    #[test]
    fn editable_notebook_still_locks_unverified_writeback_and_can_pause_an_existing_preference() {
        use crate::note_station::MappingWriteSetting;
        use notora_sync::store::Mapping;
        use notora_sync::synology::Notebook;
        use notora_sync::write_settings::WritebackPreference;
        use std::sync::Arc;

        let mut input = SettingsOverlayInput::default();
        let source_id = uuid::Uuid::new_v4();
        let mapping = Mapping { notebook_id: "book".into(), directory: "会议".into() };
        input.sync.workspace_open = true;
        input.sync.connected = true;
        input.sync.mappings_reviewed = true;
        input.sync.server = "https://nas.example".into();
        input.sync.notebooks = Arc::new(vec![Notebook {
            object_id: mapping.notebook_id.clone(),
            title: "会议".into(),
            kind: NotebookKind::Standard,
            access: NotebookAccess::ReadWrite,
        }]);
        input.sync.mappings = Arc::new(vec![mapping.clone()]);
        input.sync.mapping_writeback = Arc::new(vec![MappingWriteSetting {
            source_id,
            mapping: mapping.clone(),
            preference: WritebackPreference::ReadOnly,
            can_enable: false,
            can_create: false,
            can_create_with_attachments: false,
        }]);
        let mut view = NotoraSettingsView::new(input.clone());
        view.sync_sections();
        assert!(
            !view
                .sync_draft
                .result_actions
                .values()
                .any(|action| matches!(action, SyncAction::SetWritebackEnabled { .. }))
        );

        Arc::make_mut(&mut input.sync.mapping_writeback)[0].preference =
            WritebackPreference::Enabled;
        input.sync.connected = false;
        view.set_input(input);
        view.activate_sync_control(MAINTENANCE_ID);
        view.sync_sections();
        assert!(view.sync_draft.result_actions.values().any(|action| action
            == &SyncAction::SetWritebackEnabled {
                source_id,
                mapping: mapping.clone(),
                enabled: false
            }));
    }

    #[test]
    fn queue_confirmation_contains_only_the_selected_note_from_the_current_preview() {
        use notora_core::{Catalog, Workspace, scan::scan_workspace};
        use notora_sync::store::{Mapping, Store};

        let directory = tempfile::tempdir().expect("临时工作区可用");
        let workspace = Workspace::open_or_initialize(directory.path()).expect("工作区可用");
        let catalog = Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3"))
            .expect("目录可用");
        let store = Store::open(&workspace).expect("同步存储可用");
        let source = store.select_source("https://nas.example", "reader").expect("保存连接");
        let mapping = Mapping { notebook_id: "notebook-1".into(), directory: "会议".into() };
        store.save_mapping(&source, &mapping).expect("保存映射");
        std::fs::create_dir(workspace.root().join(&mapping.directory)).expect("创建映射目录");
        std::fs::write(workspace.root().join("会议/一.md"), "第一篇").expect("创建本地笔记");
        std::fs::write(workspace.root().join("会议/二.md"), "第二篇").expect("创建本地笔记");
        scan_workspace(&workspace, &catalog).expect("将两篇笔记加到目录");
        let review = std::sync::Arc::new(
            notora_sync::writeback_review::preview(&store, &catalog, &source, &mapping.notebook_id)
                .expect("预览两个本地保存"),
        );
        let chosen = review.entries()[0].note_id;
        let mut input = SettingsOverlayInput::default();
        input.sync.workspace_open = true;
        input.sync.local_changes = Some(review.clone());
        input.sync.connected = true;
        input.sync.notebooks = std::sync::Arc::new(vec![notora_sync::synology::Notebook {
            object_id: mapping.notebook_id,
            title: "会议".to_owned(),
            kind: NotebookKind::Standard,
            access: NotebookAccess::ReadWrite,
        }]);
        let mut view = NotoraSettingsView::new(input.clone());
        view.track_review(&SyncAction::PreviewLocalChanges("notebook-1".into()));
        view.sync_sections();
        assert!(!view.sync_draft.result_actions.contains_key(&QUEUE_LOCAL_ID));
        let id = view
            .sync_draft
            .local_selection_controls
            .iter()
            .find_map(|(id, note_id)| (*note_id == chosen).then_some(*id))
            .expect("本地变更可逐项勾选");
        view.sync_control(ControlAction::Toggled { id, checked: true });
        view.sync_sections();
        assert_eq!(
            view.sync_draft.result_actions.get(&QUEUE_LOCAL_ID),
            Some(&SyncAction::QueueLocalChanges { review, selected: vec![chosen] })
        );

        std::sync::Arc::make_mut(&mut input.sync.notebooks)[0].access = NotebookAccess::ReadOnly;
        view.set_input(input);
        view.sync_sections();
        assert!(!view.sync_draft.result_actions.contains_key(&QUEUE_LOCAL_ID));
        assert!(view.sync_draft.local_selection_controls.is_empty());
    }
}
