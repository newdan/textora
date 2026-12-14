mod reduce;
mod title_focus;

use std::collections::BTreeSet;
use std::path::Path;

use notora_core::{
    CatalogCard, CatalogCardCursor, CatalogNavigationTree, DocumentIdentity, DocumentKind,
    NavigationScope, NoteEditorMetadata, TagSummary, TagWithActiveNoteCount,
};
use serde::{Deserialize, Serialize};
use textora_encryption::EncryptionPassword;
use ui::core::widget::SensitiveText;

use crate::action::{
    CardQuery, ConflictResolution, DocumentLoadRequest, EncryptedNoteUnlockRequest,
    NoteCreationTarget, NotoraAction, NotoraEffect, SaveConflictRequest,
    WorkspaceTransitionRequest,
};
use crate::external_files::ExternalFileSessions;

pub(crate) fn normalize_notora_title(title: &str) -> String {
    let trimmed_title = title.trim();
    if trimmed_title.is_empty() {
        return "无标题".to_owned();
    }
    trimmed_title.to_owned()
}

/// 当前键盘输入应交给的唯一目标。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FocusTarget {
    NavigationSearch,
    #[default]
    NavigationTree,
    CardList,
    Editor,
    DocumentSearch,
    EditorTitle,
    EditorTag,
    Overlay,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncCenterTarget {
    Workspace,
    CurrentNote,
}

/// 不可重叠的产品 overlay 状态。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OverlayState {
    #[default]
    None,
    Settings,
    SyncCenter(SyncCenterTarget),
    NewDocumentMenu,
    EncryptedNoteDialog,
    NewWorkspace,
    TrashPermanentDeletionConfirmation {
        operation: crate::action::TrashOperation,
    },
    TrashRestoreConflictConfirmation {
        note_id: notora_core::NoteId,
    },
    SaveConflict,
}

/// 响应式三栏壳的互斥布局模式。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ResponsiveLayoutMode {
    #[default]
    ThreePane,
    NavigationOverlay,
    EditorOverlay,
}

/// 紧凑布局中间栏与编辑器之间的唯一可见内容。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CompactContent {
    #[default]
    CardList,
    Editor,
}

/// 紧凑布局的左侧导航抽屉状态。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CompactNavigation {
    #[default]
    Hidden,
    Visible,
}

/// 宽屏三栏模式下左侧导航栏的可见状态。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NavigationPaneVisibility {
    #[default]
    Expanded,
    Collapsed,
}

/// 分隔条影响的相邻 pane。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pane {
    Navigation,
    CardList,
}

/// 是否已经存在可供笔记读写的工作区根目录。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WorkspaceRootState {
    #[default]
    Missing,
    Active,
}

/// 同一时刻唯一的目录创建草稿或在途命令。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum DirectoryCreationState {
    #[default]
    Inactive,
    Editing {
        parent_relative_path: std::path::PathBuf,
        draft_name: String,
    },
    Submitting {
        parent_relative_path: std::path::PathBuf,
        directory_name: String,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum WorkspaceCreationState {
    #[default]
    Inactive,
    Editing {
        name: String,
        parent_directory: Option<std::path::PathBuf>,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum WorkspaceTransitionState {
    #[default]
    Idle,
    AwaitingDirtySaves {
        request: WorkspaceTransitionRequest,
    },
    Applying {
        request: WorkspaceTransitionRequest,
    },
}

pub type EncryptedNoteCreationState = PasswordFlow<NoteCreationTarget, true>;
pub type EncryptedConflictCopyState = PasswordFlow<ConflictCopyTarget, true>;
pub type EncryptedNoteUnlockState = PasswordFlow<UnlockTarget, false>;

#[derive(Clone, Debug, PartialEq)]
pub struct ConflictCopyTarget {
    identity: DocumentIdentity,
    pub(crate) target_path: std::path::PathBuf,
}

#[derive(Clone, Debug, PartialEq)]
pub struct UnlockTarget {
    pub(crate) request: DocumentLoadRequest,
    pub(crate) title: String,
}

/// 敏感草稿仅在编辑阶段存在。等待后台结果时只保留目标和提交代次。
#[derive(Clone, Debug, Default, PartialEq)]
pub enum PasswordFlow<T, const CONFIRM: bool> {
    #[default]
    Inactive,
    Editing {
        target: T,
        draft: PasswordDraft,
    },
    Submitting {
        target: T,
        generation: u64,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct PasswordDraft {
    pub(crate) password: SensitiveText,
    pub(crate) confirmation: Option<SensitiveText>,
    pub(crate) error_message: Option<String>,
    pub(crate) failure_generation: u64,
}

impl PasswordDraft {
    fn validate(&self) -> Result<EncryptionPassword, String> {
        let minimum = EncryptionPassword::MINIMUM_CHARACTERS;
        if self.password.expose().chars().count() < minimum {
            return Err(format!("密码至少需要 {minimum} 个字符"));
        }
        if self.confirmation.as_ref().is_some_and(|value| value != &self.password) {
            return Err("两次输入的密码不一致".into());
        }
        EncryptionPassword::new(self.password.expose().to_owned())
            .map_err(|error| error.to_string())
    }
}

impl<T, const CONFIRM: bool> PasswordFlow<T, CONFIRM> {
    fn editing(target: T, failure_generation: u64, error_message: Option<String>) -> Self {
        let draft = PasswordDraft {
            password: SensitiveText::new(String::new()),
            confirmation: CONFIRM.then(|| SensitiveText::new(String::new())),
            error_message,
            failure_generation,
        };
        Self::Editing { target, draft }
    }

    fn draft_mut(&mut self) -> Option<&mut PasswordDraft> {
        match self {
            Self::Editing { draft, .. } => Some(draft),
            _ => None,
        }
    }

    fn submit(
        &mut self,
        build: impl FnOnce(&T, EncryptionPassword, u64) -> NotoraEffect,
    ) -> Vec<NotoraEffect> {
        let previous = std::mem::take(self);
        let Self::Editing { target, mut draft } = previous else {
            *self = previous;
            return vec![NotoraEffect::Redraw];
        };
        let password = match draft.validate() {
            Ok(password) => password,
            Err(message) => {
                draft.error_message = Some(message);
                *self = Self::Editing { target, draft };
                return vec![NotoraEffect::Redraw];
            }
        };
        let generation = draft.failure_generation.wrapping_add(1);
        let effect = build(&target, password, generation);
        *self = Self::Submitting { target, generation };
        vec![effect, NotoraEffect::Redraw]
    }

    fn fail(&mut self, message: &str) -> bool {
        let previous = std::mem::take(self);
        let Self::Submitting { target, generation } = previous else {
            *self = previous;
            return false;
        };
        *self = Self::editing(target, generation, Some(message.to_owned()));
        true
    }
}

/// 只包含产品导航、选择和卡片查询状态；编辑会话保留在 EditorRuntime。
#[derive(Clone, Debug, PartialEq)]
pub struct LibraryState {
    pub navigation_scope: NavigationScope,
    pub search_scope_before_search: Option<NavigationScope>,
    pub search_text: String,
    pub card_page: CardPageState,
    pub card_scroll_offset_px: f32,
    pub selected_card: Option<DocumentIdentity>,
    pub title_draft: Option<String>,
    pub pending_title_commit: Option<PendingTitleCommit>,
    pub selected_document_generation: u64,
    pub active_editor_metadata: Option<ActiveEditorMetadata>,
    pub last_command_error: Option<String>,
    pub save_conflict: Option<SaveConflict>,
    pub navigation_tree: NavigationTreeState,
}

impl Default for LibraryState {
    fn default() -> Self {
        Self {
            navigation_scope: NavigationScope::WorkspaceRoot,
            search_scope_before_search: None,
            search_text: String::new(),
            card_page: CardPageState::Idle,
            card_scroll_offset_px: 0.0,
            selected_card: None,
            title_draft: None,
            pending_title_commit: None,
            selected_document_generation: 0,
            active_editor_metadata: None,
            last_command_error: None,
            save_conflict: None,
            navigation_tree: NavigationTreeState::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingTitleCommit {
    pub identity: DocumentIdentity,
    pub title: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveEditorMetadata {
    pub identity: DocumentIdentity,
    pub selection_generation: u64,
    pub metadata: NoteEditorMetadata,
    pub tags: Vec<TagSummary>,
}

/// 左栏的数据快照，由 app 接收 worker DTO 后存入；render 不读 catalog。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NavigationTreeState {
    pub directories: Vec<std::path::PathBuf>,
    pub tags: Vec<TagWithActiveNoteCount>,
    pub workspace_root_expanded: bool,
    pub tag_root_expanded: bool,
    pub expanded_directories: BTreeSet<std::path::PathBuf>,
}

impl Default for NavigationTreeState {
    fn default() -> Self {
        Self {
            directories: Vec::new(),
            tags: Vec::new(),
            workspace_root_expanded: true,
            tag_root_expanded: false,
            expanded_directories: BTreeSet::new(),
        }
    }
}

/// 中栏数据加载状态；任何时刻只表示一种结果，避免 loading/failed bool 组合。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum CardPageState {
    #[default]
    Idle,
    LoadingInitial {
        query: CardQuery,
    },
    LoadingNextPage {
        query: CardQuery,
        cards: Vec<CatalogCard>,
    },
    Refreshing {
        query: CardQuery,
        cards: Vec<CatalogCard>,
        next_cursor: Option<CatalogCardCursor>,
    },
    Empty {
        query: CardQuery,
    },
    Ready {
        query: CardQuery,
        cards: Vec<CatalogCard>,
        next_cursor: Option<CatalogCardCursor>,
    },
    Failed {
        query: CardQuery,
        cards: Vec<CatalogCard>,
        next_cursor: Option<CatalogCardCursor>,
        message: String,
    },
}

/// 供 shell 展示的冲突摘要；tab 映射仍保留在产品层 registry。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SaveConflict {
    pub identity: DocumentIdentity,
    pub content_revision: u64,
}

/// 仅保存窗口壳的纯布局状态。
#[derive(Clone, Debug, PartialEq)]
pub struct LayoutState {
    pub navigation_width_logical: f32,
    pub card_list_width_logical: f32,
    pub navigation_pane_visibility: NavigationPaneVisibility,
    pub responsive_mode: ResponsiveLayoutMode,
    pub compact_content: CompactContent,
    pub compact_navigation: CompactNavigation,
    pub focus_target: FocusTarget,
    pub overlay: OverlayState,
}

impl Default for LayoutState {
    fn default() -> Self {
        Self {
            navigation_width_logical: 220.0,
            card_list_width_logical: 340.0,
            navigation_pane_visibility: NavigationPaneVisibility::Expanded,
            responsive_mode: ResponsiveLayoutMode::ThreePane,
            compact_content: CompactContent::CardList,
            compact_navigation: CompactNavigation::Hidden,
            focus_target: FocusTarget::NavigationTree,
            overlay: OverlayState::None,
        }
    }
}

/// notora 的纯产品状态；不持有 catalog、文件句柄或 editor session。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NotoraState {
    pub library: LibraryState,
    pub workspace_root: WorkspaceRootState,
    pub directory_creation: DirectoryCreationState,
    pub workspace_creation: WorkspaceCreationState,
    pub encrypted_note_creation: EncryptedNoteCreationState,
    pub encrypted_note_unlock: EncryptedNoteUnlockState,
    pub encrypted_conflict_copy: EncryptedConflictCopyState,
    pub workspace_transition: WorkspaceTransitionState,
    pub workspace_root_path: Option<std::path::PathBuf>,
    /// 外部 session 不属于 catalog、搜索、星标、标签或 Trash 的任何一项。
    pub external_files: ExternalFileSessions,
    pub layout: LayoutState,
}

impl NotoraState {
    pub(crate) fn activate_workspace(&mut self) {
        self.library = LibraryState::default();
        self.workspace_root = WorkspaceRootState::Active;
        self.directory_creation = DirectoryCreationState::Inactive;
        self.workspace_creation = WorkspaceCreationState::Inactive;
        self.encrypted_note_creation = EncryptedNoteCreationState::Inactive;
        self.encrypted_note_unlock = EncryptedNoteUnlockState::Inactive;
        self.encrypted_conflict_copy = EncryptedConflictCopyState::Inactive;
        self.layout.overlay = OverlayState::None;
        self.layout.focus_target = FocusTarget::NavigationTree;
        self.layout.compact_navigation = CompactNavigation::Hidden;
        self.layout.compact_content = CompactContent::CardList;
    }

    fn select_navigation_scope(&mut self, scope: NavigationScope) -> Vec<NotoraEffect> {
        if !matches!(scope, NavigationScope::Search { .. }) {
            self.library.search_scope_before_search = None;
            self.library.search_text.clear();
        }
        self.transition_navigation_scope(scope.clone());
        self.layout.focus_target = FocusTarget::NavigationTree;
        self.layout.compact_navigation = CompactNavigation::Hidden;
        self.layout.compact_content = CompactContent::CardList;
        if scope == NavigationScope::ExternalFiles {
            return vec![NotoraEffect::Redraw];
        }
        self.request_card_query(CardQuery::from(scope))
    }

    fn commit_search(
        &mut self,
        query: String,
        search_generation: Option<crate::search_controller::SearchGeneration>,
    ) -> Vec<NotoraEffect> {
        self.library.search_text = query.clone();
        if query.is_empty() {
            let scope = self
                .library
                .search_scope_before_search
                .take()
                .unwrap_or(NavigationScope::WorkspaceRoot);
            self.transition_navigation_scope(scope.clone());
            self.layout.focus_target = FocusTarget::NavigationTree;
            return self.request_card_query(CardQuery::from(scope));
        }

        if self.library.search_scope_before_search.is_none()
            && !matches!(self.library.navigation_scope, NavigationScope::Search { .. })
        {
            self.library.search_scope_before_search = Some(self.library.navigation_scope.clone());
        }
        let scope = NavigationScope::Search { query };
        self.transition_navigation_scope(scope.clone());
        self.layout.focus_target = FocusTarget::NavigationSearch;
        let mut card_query = CardQuery::from(scope);
        card_query.search_generation = search_generation;
        self.request_card_query(card_query)
    }

    fn transition_navigation_scope(&mut self, scope: NavigationScope) {
        if self.library.navigation_scope == scope {
            return;
        }
        self.library.navigation_scope = scope;
        self.invalidate_document_selection();
    }

    pub(crate) fn invalidate_document_selection(&mut self) {
        self.library.selected_card = None;
        self.library.title_draft = None;
        self.library.active_editor_metadata = None;
        self.library.selected_document_generation =
            self.library.selected_document_generation.wrapping_add(1);
    }

    fn can_open_new_document_menu(&self) -> bool {
        self.can_request_note_creation() && self.library.navigation_scope != NavigationScope::Trash
    }

    fn open_new_document_menu(&mut self) -> Vec<NotoraEffect> {
        if !self.can_open_new_document_menu() {
            return vec![NotoraEffect::Redraw];
        }
        self.library.last_command_error = None;
        self.layout.overlay = OverlayState::NewDocumentMenu;
        self.layout.focus_target = FocusTarget::Overlay;
        vec![NotoraEffect::Redraw]
    }

    fn can_request_note_creation(&self) -> bool {
        self.workspace_root != WorkspaceRootState::Missing
            || self.library.navigation_scope == NavigationScope::ExternalFiles
    }

    fn request_note_creation(&mut self, kind: DocumentKind) -> Vec<NotoraEffect> {
        if !self.can_request_note_creation() {
            return vec![NotoraEffect::Redraw];
        }
        if self.layout.overlay == OverlayState::NewDocumentMenu {
            self.layout.overlay = OverlayState::None;
            self.layout.focus_target = FocusTarget::CardList;
        }
        if self.library.navigation_scope == NavigationScope::ExternalFiles {
            return vec![NotoraEffect::CreateUntitledExternal(kind), NotoraEffect::Redraw];
        }
        let Some(target) = creation_target(&self.library.navigation_scope) else {
            return vec![NotoraEffect::Redraw];
        };
        self.library.last_command_error = None;
        vec![NotoraEffect::RequestNoteCreation { kind, target }, NotoraEffect::Redraw]
    }

    fn can_begin_encrypted_note_creation(&self) -> bool {
        self.workspace_root != WorkspaceRootState::Missing
            && !matches!(
                self.library.navigation_scope,
                NavigationScope::ExternalFiles | NavigationScope::Trash
            )
    }

    fn begin_encrypted_note_creation(&mut self) -> Vec<NotoraEffect> {
        if !self.can_begin_encrypted_note_creation() {
            return vec![NotoraEffect::Redraw];
        }
        let Some(target) = creation_target(&self.library.navigation_scope) else {
            return vec![NotoraEffect::Redraw];
        };
        self.library.last_command_error = None;
        self.encrypted_note_creation = EncryptedNoteCreationState::editing(target, 0, None);
        self.layout.overlay = OverlayState::EncryptedNoteDialog;
        self.layout.focus_target = FocusTarget::Overlay;
        vec![NotoraEffect::Redraw]
    }

    fn update_encrypted_note_password(&mut self, password: SensitiveText) -> Vec<NotoraEffect> {
        if let Some(draft) = self
            .encrypted_note_creation
            .draft_mut()
            .or_else(|| self.encrypted_note_unlock.draft_mut())
            .or_else(|| self.encrypted_conflict_copy.draft_mut())
        {
            draft.password = password;
            draft.error_message = None;
        }
        vec![NotoraEffect::Redraw]
    }

    fn update_encrypted_note_confirmation(
        &mut self,
        confirmation: SensitiveText,
    ) -> Vec<NotoraEffect> {
        if let Some(draft) = self
            .encrypted_note_creation
            .draft_mut()
            .or_else(|| self.encrypted_conflict_copy.draft_mut())
        {
            draft.confirmation = Some(confirmation);
            draft.error_message = None;
        }
        vec![NotoraEffect::Redraw]
    }

    fn submit_encrypted_note_dialog(&mut self) -> Vec<NotoraEffect> {
        if matches!(self.encrypted_note_creation, PasswordFlow::Editing { .. }) {
            return self.encrypted_note_creation.submit(|target, password, _| {
                NotoraEffect::ExecuteNoteCommand(notora_core::NoteCommand::CreateConfigured(
                    notora_core::ConfiguredCreateNoteRequest {
                        kind: DocumentKind::Markdown,
                        target_directory: target.directory.clone(),
                        storage: notora_core::CreateNoteStorage::encrypted(password),
                    },
                ))
            });
        }
        if matches!(self.encrypted_conflict_copy, PasswordFlow::Editing { .. }) {
            return self.encrypted_conflict_copy.submit(|target, password, generation| {
                NotoraEffect::SaveEncryptedConflictCopy(
                    crate::action::EncryptedConflictCopyRequest {
                        identity: target.identity,
                        target_path: target.target_path.clone(),
                        password: std::sync::Arc::new(password),
                        generation,
                    },
                )
            });
        }
        self.encrypted_note_unlock.submit(|target, password, generation| {
            NotoraEffect::UnlockEncryptedNote(EncryptedNoteUnlockRequest {
                request: target.request,
                password: std::sync::Arc::new(password),
                generation,
            })
        })
    }

    fn require_encrypted_conflict_copy(
        &mut self,
        identity: DocumentIdentity,
        target_path: std::path::PathBuf,
    ) -> Vec<NotoraEffect> {
        if self.library.save_conflict.map(|conflict| conflict.identity) != Some(identity) {
            return vec![NotoraEffect::Redraw];
        }
        self.encrypted_conflict_copy = EncryptedConflictCopyState::editing(
            ConflictCopyTarget { identity, target_path },
            0,
            None,
        );
        self.layout.overlay = OverlayState::EncryptedNoteDialog;
        self.layout.focus_target = FocusTarget::Overlay;
        vec![NotoraEffect::Redraw]
    }

    fn require_encrypted_note_unlock(
        &mut self,
        request: DocumentLoadRequest,
        title: String,
        metadata: NoteEditorMetadata,
        tags: Vec<TagSummary>,
    ) -> Vec<NotoraEffect> {
        if !self.is_current_document(request) {
            return vec![NotoraEffect::Redraw];
        }
        self.library.active_editor_metadata = Some(ActiveEditorMetadata {
            identity: request.identity,
            selection_generation: request.selection_generation,
            metadata,
            tags,
        });
        self.encrypted_note_unlock =
            EncryptedNoteUnlockState::editing(UnlockTarget { request, title }, 0, None);
        self.layout.overlay = OverlayState::None;
        self.layout.focus_target = FocusTarget::Editor;
        vec![NotoraEffect::Redraw]
    }

    fn request_title_update(&mut self, title: String) -> Vec<NotoraEffect> {
        if self.library.navigation_scope == NavigationScope::ExternalFiles
            || self.library.navigation_scope == NavigationScope::Trash
            || !matches!(self.library.selected_card, Some(DocumentIdentity::Note(_)))
        {
            return vec![NotoraEffect::Redraw];
        }
        let Some(identity) = self.library.selected_card else {
            return vec![NotoraEffect::Redraw];
        };
        self.library.pending_title_commit =
            Some(PendingTitleCommit { identity, title: normalize_notora_title(&title) });
        self.library.title_draft = None;
        self.library.last_command_error = None;
        vec![NotoraEffect::CommitTitle(title), NotoraEffect::Redraw]
    }

    fn request_title_commit(&mut self, title: String) -> Vec<NotoraEffect> {
        let effects = self.request_title_update(title);
        if matches!(effects.first(), Some(NotoraEffect::CommitTitle(_))) {
            self.layout.focus_target = FocusTarget::Editor;
        }
        effects
    }

    fn resolve_save_conflict(&mut self, resolution: ConflictResolution) -> Vec<NotoraEffect> {
        let Some(conflict) = self.library.save_conflict else {
            return vec![NotoraEffect::Redraw];
        };
        if resolution == ConflictResolution::Cancel {
            self.library.save_conflict = None;
            self.layout.overlay = OverlayState::None;
            self.layout.focus_target = FocusTarget::Editor;
            return vec![NotoraEffect::Redraw];
        }
        vec![
            NotoraEffect::ResolveSaveConflict(SaveConflictRequest {
                identity: conflict.identity,
                resolution,
            }),
            NotoraEffect::Redraw,
        ]
    }

    fn apply_note_command_completion(
        &mut self,
        result: notora_core::note_command::NoteCommandResult,
    ) -> Vec<NotoraEffect> {
        let identity = DocumentIdentity::Note(result.note.note_id);
        let created_encrypted_note = result.outcome
            == notora_core::note_command::NoteCommandOutcome::Created
            && matches!(
                result.created_access.as_ref(),
                Some(notora_core::CreatedNoteAccess::Encrypted { .. })
            );
        if result.outcome == notora_core::note_command::NoteCommandOutcome::TitleUpdated {
            if let Some(active_metadata) = self
                .library
                .active_editor_metadata
                .as_mut()
                .filter(|metadata| metadata.identity == identity)
            {
                active_metadata.metadata.title_revision =
                    active_metadata.metadata.title_revision.saturating_add(1);
            }
            self.library.last_command_error = None;
            return self.request_card_query(CardQuery::from(self.library.navigation_scope.clone()));
        }
        let request = self.select_document(identity);
        if created_encrypted_note {
            self.encrypted_note_creation = EncryptedNoteCreationState::Inactive;
            self.layout.overlay = OverlayState::None;
        }
        self.library.last_command_error = None;
        if result.outcome == notora_core::note_command::NoteCommandOutcome::Created {
            self.layout.focus_target = FocusTarget::EditorTitle;
            self.layout.compact_content = CompactContent::Editor;
        } else {
            self.layout.focus_target = FocusTarget::CardList;
        }
        let scope = self.library.navigation_scope.clone();
        let mut effects = self.request_card_query(CardQuery::from(scope));
        if !created_encrypted_note {
            effects.insert(1, NotoraEffect::PrepareDocument(request));
        }
        effects
    }

    fn request_card_query(&mut self, query: CardQuery) -> Vec<NotoraEffect> {
        self.library.card_scroll_offset_px = 0.0;
        self.library.card_page = CardPageState::LoadingInitial { query: query.clone() };
        vec![NotoraEffect::QueryCards(query), NotoraEffect::Redraw]
    }

    fn refresh_card_query(&mut self, query: CardQuery) -> Vec<NotoraEffect> {
        let (cards, next_cursor) = match &self.library.card_page {
            CardPageState::Ready { cards, next_cursor, .. }
            | CardPageState::Refreshing { cards, next_cursor, .. }
            | CardPageState::Failed { cards, next_cursor, .. } => {
                (cards.clone(), next_cursor.clone())
            }
            CardPageState::LoadingNextPage { query, cards } => {
                (cards.clone(), query.cursor.clone())
            }
            CardPageState::Idle
            | CardPageState::LoadingInitial { .. }
            | CardPageState::Empty { .. } => return self.request_card_query(query),
        };
        self.library.card_page =
            CardPageState::Refreshing { query: query.clone(), cards, next_cursor };
        vec![NotoraEffect::QueryCards(query), NotoraEffect::Redraw]
    }

    fn navigation_scope_exists(&self, tree: &CatalogNavigationTree) -> bool {
        match &self.library.navigation_scope {
            NavigationScope::Directory { relative_path } => {
                tree.directories.contains(relative_path)
            }
            NavigationScope::Tag { tag_id } => {
                tree.tags.iter().any(|tag| tag.tag_id == *tag_id && tag.active_note_count > 0)
            }
            _ => true,
        }
    }

    fn apply_navigation_tree(&mut self, tree: CatalogNavigationTree) -> Vec<NotoraEffect> {
        let scope_is_valid = self.navigation_scope_exists(&tree);
        self.library.navigation_tree = NavigationTreeState {
            workspace_root_expanded: self.library.navigation_tree.workspace_root_expanded,
            tag_root_expanded: self.library.navigation_tree.tag_root_expanded,
            expanded_directories: self
                .library
                .navigation_tree
                .expanded_directories
                .iter()
                .filter(|path| tree.directories.contains(path))
                .cloned()
                .collect(),
            directories: tree.directories,
            tags: tree.tags,
        };
        if scope_is_valid {
            return vec![NotoraEffect::Redraw];
        }
        self.select_navigation_scope(NavigationScope::WorkspaceRoot)
    }

    fn toggle_navigation_expansion(
        &mut self,
        relative_path: std::path::PathBuf,
    ) -> Vec<NotoraEffect> {
        if !self.library.navigation_tree.directories.contains(&relative_path) {
            return vec![NotoraEffect::Redraw];
        }
        if !self.library.navigation_tree.expanded_directories.remove(&relative_path) {
            self.library.navigation_tree.expanded_directories.insert(relative_path);
        }
        vec![NotoraEffect::Redraw]
    }

    fn can_begin_directory_creation(&self, parent_relative_path: &Path) -> bool {
        self.workspace_root != WorkspaceRootState::Missing
            && (parent_relative_path.as_os_str().is_empty()
                || self
                    .library
                    .navigation_tree
                    .directories
                    .iter()
                    .any(|path| path == parent_relative_path))
    }

    fn begin_directory_creation(
        &mut self,
        parent_relative_path: std::path::PathBuf,
    ) -> Vec<NotoraEffect> {
        if !self.can_begin_directory_creation(&parent_relative_path) {
            return vec![NotoraEffect::Redraw];
        }
        self.library.last_command_error = None;
        self.library.navigation_tree.workspace_root_expanded = true;
        if !parent_relative_path.as_os_str().is_empty() {
            self.library.navigation_tree.expanded_directories.insert(parent_relative_path.clone());
        }
        self.directory_creation =
            DirectoryCreationState::Editing { parent_relative_path, draft_name: String::new() };
        self.layout.focus_target = FocusTarget::NavigationTree;
        vec![NotoraEffect::Redraw]
    }

    fn update_directory_creation_text(&mut self, draft_name: String) -> Vec<NotoraEffect> {
        let DirectoryCreationState::Editing { parent_relative_path, .. } = &self.directory_creation
        else {
            return vec![NotoraEffect::Redraw];
        };
        self.directory_creation = DirectoryCreationState::Editing {
            parent_relative_path: parent_relative_path.clone(),
            draft_name,
        };
        self.library.last_command_error = None;
        vec![NotoraEffect::Redraw]
    }

    fn commit_directory_creation(&mut self) -> Vec<NotoraEffect> {
        let DirectoryCreationState::Editing { parent_relative_path, draft_name } =
            &self.directory_creation
        else {
            return vec![NotoraEffect::Redraw];
        };
        let directory_name = draft_name.trim().to_owned();
        if directory_name.is_empty() {
            self.directory_creation = DirectoryCreationState::Inactive;
            return vec![NotoraEffect::Redraw];
        }
        let parent_relative_path = parent_relative_path.clone();
        self.directory_creation = DirectoryCreationState::Submitting {
            parent_relative_path: parent_relative_path.clone(),
            directory_name: directory_name.clone(),
        };
        vec![
            NotoraEffect::ExecuteDirectoryCommand(notora_core::WorkspaceDirectoryCommand::Create {
                parent_relative_path,
                name: directory_name,
            }),
            NotoraEffect::Redraw,
        ]
    }

    fn completed_directory_parent(&self, relative_path: &Path) -> Option<&Path> {
        let DirectoryCreationState::Submitting { parent_relative_path, .. } =
            &self.directory_creation
        else {
            return None;
        };
        let completed_parent = relative_path.parent().unwrap_or_else(|| Path::new(""));
        (completed_parent == parent_relative_path).then_some(parent_relative_path)
    }

    fn complete_directory_creation(
        &mut self,
        relative_path: std::path::PathBuf,
    ) -> Vec<NotoraEffect> {
        let Some(parent_relative_path) = self.completed_directory_parent(&relative_path) else {
            return vec![NotoraEffect::Redraw];
        };
        let parent_relative_path = parent_relative_path.to_path_buf();
        self.directory_creation = DirectoryCreationState::Inactive;
        self.library.last_command_error = None;
        self.library.navigation_tree.workspace_root_expanded = true;
        if !parent_relative_path.as_os_str().is_empty() {
            self.library.navigation_tree.expanded_directories.insert(parent_relative_path);
        }
        if !self.library.navigation_tree.directories.contains(&relative_path) {
            self.library.navigation_tree.directories.push(relative_path.clone());
            self.library.navigation_tree.directories.sort();
        }
        self.select_navigation_scope(NavigationScope::Directory { relative_path })
    }

    fn fail_directory_creation(&mut self, message: String) -> Vec<NotoraEffect> {
        let DirectoryCreationState::Submitting { parent_relative_path, directory_name } =
            &self.directory_creation
        else {
            return vec![NotoraEffect::Redraw];
        };
        self.directory_creation = DirectoryCreationState::Editing {
            parent_relative_path: parent_relative_path.clone(),
            draft_name: directory_name.clone(),
        };
        self.library.last_command_error = Some(message);
        self.layout.focus_target = FocusTarget::NavigationTree;
        vec![NotoraEffect::Redraw]
    }

    fn commit_workspace_creation(&mut self) -> Vec<NotoraEffect> {
        let WorkspaceCreationState::Editing { name, parent_directory } = &self.workspace_creation
        else {
            return vec![NotoraEffect::Redraw];
        };
        let workspace_name = match notora_core::validate_workspace_directory_name(name) {
            Ok(workspace_name) => workspace_name,
            Err(error) => {
                self.library.last_command_error = Some(error.to_string());
                return vec![NotoraEffect::Redraw];
            }
        };
        let Some(parent_directory) = parent_directory.clone() else {
            self.library.last_command_error = Some("请先选择工作区保存位置".to_owned());
            return vec![NotoraEffect::Redraw];
        };
        let request =
            WorkspaceTransitionRequest::Create { root: parent_directory.join(workspace_name) };
        self.workspace_creation = WorkspaceCreationState::Inactive;
        self.workspace_transition =
            WorkspaceTransitionState::AwaitingDirtySaves { request: request.clone() };
        self.layout.overlay = OverlayState::None;
        self.layout.focus_target = FocusTarget::NavigationTree;
        self.library.last_command_error = None;
        vec![NotoraEffect::PrepareWorkspaceTransition(request), NotoraEffect::Redraw]
    }

    fn request_next_card_page(&mut self) -> Vec<NotoraEffect> {
        let CardPageState::Ready { query, cards, next_cursor: Some(cursor) } =
            &self.library.card_page
        else {
            return vec![NotoraEffect::Redraw];
        };
        let next_query = query.next_page(cursor.clone());
        self.library.card_page =
            CardPageState::LoadingNextPage { query: next_query.clone(), cards: cards.clone() };
        vec![NotoraEffect::QueryCards(next_query), NotoraEffect::Redraw]
    }

    fn apply_card_page(
        &mut self,
        query: CardQuery,
        page: notora_core::CatalogCardPage,
    ) -> Vec<NotoraEffect> {
        match &self.library.card_page {
            CardPageState::LoadingInitial { query: pending_query } if pending_query == &query => {
                self.library.card_page = if page.cards.is_empty() {
                    CardPageState::Empty { query }
                } else {
                    CardPageState::Ready { query, cards: page.cards, next_cursor: page.next_cursor }
                };
            }
            CardPageState::Refreshing { query: pending_query, .. } if pending_query == &query => {
                self.library.card_page = if page.cards.is_empty() {
                    CardPageState::Empty { query }
                } else {
                    CardPageState::Ready { query, cards: page.cards, next_cursor: page.next_cursor }
                };
            }
            CardPageState::LoadingNextPage { query: pending_query, cards }
                if pending_query == &query =>
            {
                let mut merged_cards = cards.clone();
                for card in page.cards {
                    if !merged_cards.iter().any(|known_card| known_card.note_id == card.note_id) {
                        merged_cards.push(card);
                    }
                }
                self.library.card_page = CardPageState::Ready {
                    query,
                    cards: merged_cards,
                    next_cursor: page.next_cursor,
                };
            }
            _ => return Vec::new(),
        }
        self.clear_confirmed_title_commit();
        vec![NotoraEffect::Redraw]
    }

    fn clear_confirmed_title_commit(&mut self) {
        let Some(pending_title) = self.library.pending_title_commit.as_ref() else {
            return;
        };
        let DocumentIdentity::Note(note_id) = pending_title.identity else {
            return;
        };
        let cards = match &self.library.card_page {
            CardPageState::Ready { cards, .. }
            | CardPageState::LoadingNextPage { cards, .. }
            | CardPageState::Refreshing { cards, .. }
            | CardPageState::Failed { cards, .. } => cards,
            CardPageState::Idle
            | CardPageState::LoadingInitial { .. }
            | CardPageState::Empty { .. } => return,
        };
        if cards.iter().any(|card| card.note_id == note_id && card.title == pending_title.title) {
            self.library.pending_title_commit = None;
        }
    }

    fn apply_card_query_failure(&mut self, query: CardQuery, message: String) -> Vec<NotoraEffect> {
        let (cards, next_cursor) = match &self.library.card_page {
            CardPageState::LoadingInitial { query: pending_query } if pending_query == &query => {
                (Vec::new(), None)
            }
            CardPageState::LoadingNextPage { query: pending_query, cards }
                if pending_query == &query =>
            {
                let cursor = query.cursor.clone();
                (cards.clone(), cursor)
            }
            CardPageState::Refreshing { query: pending_query, cards, next_cursor }
                if pending_query == &query =>
            {
                (cards.clone(), next_cursor.clone())
            }
            _ => return Vec::new(),
        };
        self.library.card_page = CardPageState::Failed { query, cards, next_cursor, message };
        vec![NotoraEffect::Redraw]
    }

    fn set_pane_width(&mut self, pane: Pane, logical_width: f32) {
        match pane {
            Pane::Navigation => self.layout.navigation_width_logical = logical_width,
            Pane::CardList => self.layout.card_list_width_logical = logical_width,
        }
    }

    fn is_current_document(&self, request: DocumentLoadRequest) -> bool {
        self.library.selected_card == Some(request.identity)
            && self.library.selected_document_generation == request.selection_generation
    }

    pub(crate) fn select_opened_external_file(
        &mut self,
        identity: DocumentIdentity,
    ) -> DocumentLoadRequest {
        self.transition_navigation_scope(NavigationScope::ExternalFiles);
        self.library.card_scroll_offset_px = 0.0;
        let request = self.select_document(identity);
        self.layout.focus_target = FocusTarget::CardList;
        request
    }

    fn select_document(&mut self, identity: DocumentIdentity) -> DocumentLoadRequest {
        let encrypted_unlock_was_active =
            !matches!(&self.encrypted_note_unlock, EncryptedNoteUnlockState::Inactive);
        self.encrypted_note_unlock = EncryptedNoteUnlockState::Inactive;
        if encrypted_unlock_was_active && self.layout.overlay == OverlayState::EncryptedNoteDialog {
            self.layout.overlay = OverlayState::None;
        }
        self.library.selected_card = Some(identity);
        self.library.title_draft = None;
        self.library.selected_document_generation =
            self.library.selected_document_generation.wrapping_add(1);
        self.library.active_editor_metadata = None;
        DocumentLoadRequest {
            identity,
            selection_generation: self.library.selected_document_generation,
        }
    }

    fn apply_active_editor_metadata(
        &mut self,
        request: DocumentLoadRequest,
        metadata: NoteEditorMetadata,
        tags: Vec<TagSummary>,
    ) -> Vec<NotoraEffect> {
        let DocumentIdentity::Note(note_id) = request.identity else {
            return vec![NotoraEffect::Redraw];
        };
        if !self.is_current_document(request) || metadata.note_id != note_id {
            return vec![NotoraEffect::Redraw];
        }
        self.library.active_editor_metadata = Some(ActiveEditorMetadata {
            identity: request.identity,
            selection_generation: request.selection_generation,
            metadata,
            tags,
        });
        vec![NotoraEffect::Redraw]
    }

    fn apply_metadata_mutation_completion(
        &mut self,
        note_id: notora_core::NoteId,
        metadata: NoteEditorMetadata,
        selection_generation: u64,
    ) {
        let Some(snapshot) = self.library.active_editor_metadata.as_mut() else {
            return;
        };
        if snapshot.identity == DocumentIdentity::Note(note_id)
            && snapshot.selection_generation == selection_generation
            && metadata.note_id == note_id
        {
            snapshot.metadata = metadata;
        }
    }

    fn apply_active_editor_saved(
        &mut self,
        identity: DocumentIdentity,
        saved_at: std::time::SystemTime,
    ) -> Vec<NotoraEffect> {
        let Some(snapshot) = self.library.active_editor_metadata.as_mut() else {
            return vec![NotoraEffect::Redraw];
        };
        if snapshot.identity == identity && self.library.selected_card == Some(identity) {
            snapshot.metadata.modified_at = saved_at;
        }
        vec![NotoraEffect::Redraw]
    }

    fn dismiss_overlay(&mut self) -> Vec<NotoraEffect> {
        if self.layout.overlay == OverlayState::None {
            return vec![NotoraEffect::Redraw];
        }
        let restore_editor_focus = matches!(
            self.layout.overlay,
            OverlayState::SaveConflict | OverlayState::SyncCenter(SyncCenterTarget::CurrentNote)
        );
        match self.layout.overlay {
            OverlayState::SaveConflict => self.library.save_conflict = None,
            OverlayState::None
            | OverlayState::Settings
            | OverlayState::SyncCenter(_)
            | OverlayState::NewDocumentMenu
            | OverlayState::EncryptedNoteDialog
            | OverlayState::NewWorkspace
            | OverlayState::TrashPermanentDeletionConfirmation { .. }
            | OverlayState::TrashRestoreConflictConfirmation { .. } => {}
        }
        self.layout.overlay = OverlayState::None;
        self.workspace_creation = WorkspaceCreationState::Inactive;
        self.encrypted_note_creation = EncryptedNoteCreationState::Inactive;
        self.encrypted_note_unlock = EncryptedNoteUnlockState::Inactive;
        self.encrypted_conflict_copy = EncryptedConflictCopyState::Inactive;
        self.layout.focus_target =
            if restore_editor_focus { FocusTarget::Editor } else { FocusTarget::NavigationTree };
        vec![NotoraEffect::Redraw]
    }

    fn handle_escape(&mut self) -> Vec<NotoraEffect> {
        if self.layout.overlay != OverlayState::None {
            return self.dismiss_overlay();
        }
        if matches!(self.library.navigation_scope, NavigationScope::Search { .. }) {
            return self.commit_search(String::new(), None);
        }
        if !self.library.search_text.is_empty() {
            self.library.search_text.clear();
            return vec![NotoraEffect::Redraw];
        }
        self.layout.focus_target = FocusTarget::NavigationTree;
        vec![NotoraEffect::Redraw]
    }
}

#[cfg(test)]
mod metadata_actions {
    use std::time::SystemTime;

    use notora_core::{
        CatalogCard, CatalogNavigationTree, DocumentIdentity, DocumentKind, NavigationScope,
        NoteEditorMetadata, NoteEncryption, NoteId, TagId,
    };

    use super::{
        ActiveEditorMetadata, CardPageState, DirectoryCreationState, NotoraState,
        WorkspaceRootState, WorkspaceTransitionState,
    };
    use crate::action::{CardQuery, MetadataMutation, NotoraAction, NotoraEffect};

    #[test]
    fn stale_editor_metadata_cannot_cross_a_selection_generation() {
        let first_note_id = NoteId::generate();
        let second_note_id = NoteId::generate();
        let mut state = NotoraState::default();
        let first_request = crate::action::DocumentLoadRequest {
            identity: DocumentIdentity::Note(first_note_id),
            selection_generation: 1,
        };
        state.library.selected_card = Some(first_request.identity);
        state.library.selected_document_generation = first_request.selection_generation;
        let first_metadata = NoteEditorMetadata {
            note_id: first_note_id,
            starred: false,
            created_at: SystemTime::UNIX_EPOCH,
            modified_at: SystemTime::UNIX_EPOCH,
            encryption: NoteEncryption::Unencrypted,
            title_initialization: notora_core::TitleInitialization::Independent,
            file_name_binding: notora_core::NoteFileNameBinding::TitleBound { disambiguator: 1 },
            title_revision: 0,
        };

        state.reduce(NotoraAction::ActiveEditorMetadataLoaded {
            request: first_request,
            metadata: first_metadata.clone(),
            tags: Vec::new(),
        });
        assert_eq!(
            state.library.active_editor_metadata.as_ref().map(|snapshot| snapshot.metadata.clone()),
            Some(first_metadata.clone())
        );

        state.reduce(NotoraAction::CardSelected(DocumentIdentity::Note(second_note_id)));
        state.reduce(NotoraAction::ActiveEditorMetadataLoaded {
            request: first_request,
            metadata: first_metadata,
            tags: Vec::new(),
        });
        assert_eq!(state.library.active_editor_metadata, None);
    }

    #[test]
    fn metadata_completion_refreshes_the_current_catalog_scope_without_optimistic_mutation() {
        let note_id = NoteId::generate();
        let mut state = NotoraState::default();
        let effects =
            state.reduce(NotoraAction::MetadataMutationRequested(MetadataMutation::ToggleStar {
                note_id,
            }));
        assert_eq!(
            effects,
            vec![
                NotoraEffect::ExecuteMetadataMutation(MetadataMutation::ToggleStar { note_id }),
                NotoraEffect::Redraw
            ]
        );
        assert_eq!(state.library.last_command_error, None);

        let effects = state.reduce(NotoraAction::MetadataMutationCompleted {
            note_id,
            metadata: NoteEditorMetadata {
                note_id,
                starred: false,
                created_at: SystemTime::UNIX_EPOCH,
                modified_at: SystemTime::UNIX_EPOCH,
                encryption: NoteEncryption::Unencrypted,
                title_initialization: notora_core::TitleInitialization::Independent,
                file_name_binding: notora_core::NoteFileNameBinding::TitleBound {
                    disambiguator: 1,
                },
                title_revision: 0,
            },
            selection_generation: state.library.selected_document_generation,
        });
        assert_eq!(
            effects,
            vec![
                NotoraEffect::QueryCards(NavigationScope::WorkspaceRoot.into()),
                NotoraEffect::Redraw
            ]
        );
    }

    #[test]
    fn matching_save_completion_updates_only_the_active_editor_modified_time() {
        let note_id = NoteId::generate();
        let other_note_id = NoteId::generate();
        let mut state = NotoraState::default();
        state.library.selected_card = Some(DocumentIdentity::Note(note_id));
        state.library.selected_document_generation = 3;
        state.library.active_editor_metadata = Some(ActiveEditorMetadata {
            identity: DocumentIdentity::Note(note_id),
            selection_generation: 3,
            metadata: NoteEditorMetadata {
                note_id,
                starred: false,
                created_at: SystemTime::UNIX_EPOCH,
                modified_at: SystemTime::UNIX_EPOCH,
                encryption: NoteEncryption::Unencrypted,
                title_initialization: notora_core::TitleInitialization::Independent,
                file_name_binding: notora_core::NoteFileNameBinding::TitleBound {
                    disambiguator: 1,
                },
                title_revision: 0,
            },
            tags: Vec::new(),
        });
        let saved_at = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(120);

        state.reduce(NotoraAction::ActiveEditorSaved {
            identity: DocumentIdentity::Note(other_note_id),
            saved_at,
        });
        assert_eq!(
            state
                .library
                .active_editor_metadata
                .as_ref()
                .map(|snapshot| snapshot.metadata.modified_at),
            Some(SystemTime::UNIX_EPOCH)
        );

        state.reduce(NotoraAction::ActiveEditorSaved {
            identity: DocumentIdentity::Note(note_id),
            saved_at,
        });
        assert_eq!(
            state
                .library
                .active_editor_metadata
                .as_ref()
                .map(|snapshot| snapshot.metadata.modified_at),
            Some(saved_at)
        );
    }

    #[test]
    fn catalog_reindex_refreshes_the_current_scope_after_content_tags_change() {
        let tag_id = TagId::generate();
        let mut state = NotoraState::default();
        state.library.navigation_scope = NavigationScope::Tag { tag_id };

        let effects = state.reduce(NotoraAction::CatalogReindexed);

        assert!(matches!(
            effects.as_slice(),
            [NotoraEffect::QueryCards(query), NotoraEffect::Redraw]
                if query.scope == NavigationScope::Tag { tag_id }
        ));
    }

    #[test]
    fn catalog_reindex_keeps_middle_and_editor_panes_stable_while_refreshing() {
        let note_id = NoteId::generate();
        let query = CardQuery::from(NavigationScope::WorkspaceRoot);
        let mut state = NotoraState::default();
        state.library.selected_card = Some(DocumentIdentity::Note(note_id));
        state.library.card_scroll_offset_px = 180.0;
        state.library.card_page = CardPageState::Ready {
            query,
            cards: vec![CatalogCard {
                note_id,
                relative_path: "项目路线图.md".into(),
                kind: DocumentKind::Markdown,
                encryption: notora_core::NoteEncryption::Unencrypted,
                title: "项目路线图".to_owned(),
                excerpt: "第三季度计划".to_owned(),
                modified_nanoseconds: 42,
                starred: false,
                tags: Vec::new(),
            }],
            next_cursor: None,
        };

        let effects = state.reduce(NotoraAction::CatalogReindexed);
        let render_model = crate::render::NotoraRenderModel::from_state(&state);

        assert!(matches!(
            effects.as_slice(),
            [NotoraEffect::QueryCards(query), NotoraEffect::Redraw]
                if query.scope == NavigationScope::WorkspaceRoot
        ));
        assert_eq!(render_model.cards.len(), 1, "refresh must retain the visible middle pane");
        assert_eq!(render_model.editor_chrome.header.title, "项目路线图");
        assert_eq!(state.library.card_scroll_offset_px, 180.0);
    }

    #[test]
    fn navigation_tree_preserves_valid_expansion_and_falls_back_after_scope_removal() {
        let mut state = NotoraState::default();
        let plans_directory = std::path::PathBuf::from("plans");
        state.library.navigation_scope =
            NavigationScope::Directory { relative_path: plans_directory.clone() };
        state.library.navigation_tree.expanded_directories.insert(plans_directory.clone());

        assert_eq!(
            state.reduce(NotoraAction::NavigationTreeLoaded(CatalogNavigationTree {
                directories: vec![plans_directory.clone(), "plans/q3".into()],
                tags: Vec::new(),
            })),
            vec![NotoraEffect::Redraw]
        );
        assert!(state.library.navigation_tree.expanded_directories.contains(&plans_directory));

        assert_eq!(
            state.reduce(NotoraAction::NavigationTreeLoaded(CatalogNavigationTree {
                directories: Vec::new(),
                tags: Vec::new(),
            })),
            vec![
                NotoraEffect::QueryCards(NavigationScope::WorkspaceRoot.into()),
                NotoraEffect::Redraw,
            ]
        );
        assert_eq!(state.library.navigation_scope, NavigationScope::WorkspaceRoot);
    }

    #[test]
    fn navigation_falls_back_when_the_selected_tag_has_no_active_notes() {
        let tag_id = TagId::generate();
        let mut state = NotoraState::default();
        state.library.navigation_scope = NavigationScope::Tag { tag_id };

        assert_eq!(
            state.reduce(NotoraAction::NavigationTreeLoaded(CatalogNavigationTree {
                directories: Vec::new(),
                tags: vec![notora_core::TagWithActiveNoteCount {
                    tag_id,
                    display_name: "Unused".to_owned(),
                    active_note_count: 0,
                }],
            })),
            vec![
                NotoraEffect::QueryCards(NavigationScope::WorkspaceRoot.into()),
                NotoraEffect::Redraw,
            ]
        );
        assert_eq!(state.library.navigation_scope, NavigationScope::WorkspaceRoot);
    }

    #[test]
    fn workspace_root_expansion_is_independent_from_directory_paths() {
        let mut state = NotoraState::default();

        assert!(state.library.navigation_tree.workspace_root_expanded);
        assert_eq!(
            state.reduce(NotoraAction::WorkspaceRootExpansionToggled),
            vec![NotoraEffect::Redraw]
        );
        assert!(!state.library.navigation_tree.workspace_root_expanded);
        assert!(state.library.navigation_tree.expanded_directories.is_empty());
    }

    #[test]
    fn tag_root_expansion_is_independent_from_workspace_navigation() {
        let mut state = NotoraState::default();

        assert!(!state.library.navigation_tree.tag_root_expanded);
        assert_eq!(state.reduce(NotoraAction::TagRootExpansionToggled), vec![NotoraEffect::Redraw]);
        assert!(state.library.navigation_tree.tag_root_expanded);
        assert!(state.library.navigation_tree.workspace_root_expanded);
    }

    #[test]
    fn directory_creation_uses_one_typed_state_machine_and_restores_failed_drafts() {
        let mut state =
            NotoraState { workspace_root: WorkspaceRootState::Active, ..NotoraState::default() };
        state.library.navigation_tree.directories = vec!["docs".into()];

        assert_eq!(
            state.reduce(NotoraAction::BeginDirectoryCreation {
                parent_relative_path: "docs".into(),
            }),
            vec![NotoraEffect::Redraw]
        );
        assert_eq!(
            state.directory_creation,
            DirectoryCreationState::Editing {
                parent_relative_path: "docs".into(),
                draft_name: String::new(),
            }
        );
        assert!(
            state
                .library
                .navigation_tree
                .expanded_directories
                .contains(std::path::Path::new("docs"))
        );

        state.reduce(NotoraAction::DirectoryCreationTextChanged(" plans ".to_owned()));
        assert_eq!(
            state.reduce(NotoraAction::DirectoryCreationCommitRequested),
            vec![
                NotoraEffect::ExecuteDirectoryCommand(
                    notora_core::WorkspaceDirectoryCommand::Create {
                        parent_relative_path: "docs".into(),
                        name: "plans".to_owned(),
                    },
                ),
                NotoraEffect::Redraw,
            ]
        );
        assert_eq!(
            state.directory_creation,
            DirectoryCreationState::Submitting {
                parent_relative_path: "docs".into(),
                directory_name: "plans".to_owned(),
            }
        );

        assert_eq!(
            state.reduce(NotoraAction::DirectoryCreationFailed("目标已存在".to_owned())),
            vec![NotoraEffect::Redraw]
        );
        assert_eq!(
            state.directory_creation,
            DirectoryCreationState::Editing {
                parent_relative_path: "docs".into(),
                draft_name: "plans".to_owned(),
            }
        );
        assert_eq!(state.library.last_command_error.as_deref(), Some("目标已存在"));
    }

    #[test]
    fn completed_directory_creation_expands_parent_and_selects_the_new_directory() {
        let mut state =
            NotoraState { workspace_root: WorkspaceRootState::Active, ..NotoraState::default() };
        state.library.navigation_tree.directories = vec!["docs".into()];
        state.reduce(NotoraAction::BeginDirectoryCreation { parent_relative_path: "docs".into() });
        state.reduce(NotoraAction::DirectoryCreationTextChanged("plans".to_owned()));
        state.reduce(NotoraAction::DirectoryCreationCommitRequested);

        let effects = state.reduce(NotoraAction::DirectoryCreationCompleted {
            relative_path: "docs/plans".into(),
        });

        assert_eq!(state.directory_creation, DirectoryCreationState::Inactive);
        assert!(state.library.navigation_tree.directories.contains(&"docs/plans".into()));
        assert_eq!(
            state.library.navigation_scope,
            NavigationScope::Directory { relative_path: "docs/plans".into() }
        );
        assert!(matches!(
            effects.as_slice(),
            [NotoraEffect::QueryCards(query), NotoraEffect::Redraw]
                if query.scope == NavigationScope::Directory {
                    relative_path: "docs/plans".into()
                }
        ));
    }

    #[test]
    fn workspace_transition_state_tracks_save_barrier_apply_and_failure() {
        let mut state = NotoraState::default();
        let request = crate::action::WorkspaceTransitionRequest::OpenExisting {
            root: "/workspace/two".into(),
        };

        assert_eq!(
            state.reduce(NotoraAction::WorkspaceTransitionConfirmed(request.clone())),
            vec![NotoraEffect::PrepareWorkspaceTransition(request.clone()), NotoraEffect::Redraw,]
        );
        assert_eq!(
            state.workspace_transition,
            WorkspaceTransitionState::AwaitingDirtySaves { request: request.clone() }
        );
        assert_eq!(
            state.reduce(NotoraAction::WorkspaceTransitionApplying),
            vec![NotoraEffect::Redraw]
        );
        assert_eq!(state.workspace_transition, WorkspaceTransitionState::Applying { request });
        assert_eq!(
            state.reduce(NotoraAction::WorkspaceTransitionFailed("保存失败".to_owned())),
            vec![NotoraEffect::Redraw]
        );
        assert_eq!(state.workspace_transition, WorkspaceTransitionState::Idle);
        assert_eq!(state.library.last_command_error.as_deref(), Some("保存失败"));
    }
}

#[cfg(test)]
mod trash_actions {
    use crate::action::{NotoraAction, NotoraEffect, TrashOperation};
    use crate::{FocusTarget, NotoraState, OverlayState};

    #[test]
    fn permanent_trash_operations_require_explicit_confirmation() {
        let note_id = notora_core::NoteId::generate();
        let operation = TrashOperation::PermanentlyDelete { note_id };
        let mut state = NotoraState::default();

        assert_eq!(
            state.reduce(NotoraAction::TrashOperationRequested(operation)),
            vec![NotoraEffect::Redraw]
        );
        assert_eq!(
            state.layout.overlay,
            OverlayState::TrashPermanentDeletionConfirmation { operation }
        );
        assert_eq!(state.layout.focus_target, FocusTarget::Overlay);

        assert_eq!(
            state.reduce(NotoraAction::TrashPermanentDeletionConfirmed),
            vec![NotoraEffect::ExecuteTrashOperation(operation), NotoraEffect::Redraw]
        );
        assert_eq!(state.layout.overlay, OverlayState::None);
    }

    #[test]
    fn recoverable_trash_moves_do_not_require_the_permanent_deletion_confirmation() {
        let operation = TrashOperation::MoveToTrash { note_id: notora_core::NoteId::generate() };
        let mut state = NotoraState::default();

        assert_eq!(
            state.reduce(NotoraAction::TrashOperationRequested(operation)),
            vec![NotoraEffect::ExecuteTrashOperation(operation), NotoraEffect::Redraw]
        );
    }

    #[test]
    fn restore_conflict_offers_an_explicit_renamed_restore_or_cancel() {
        let note_id = notora_core::NoteId::generate();
        let mut state = NotoraState::default();

        assert_eq!(
            state.reduce(NotoraAction::TrashOperationFailed(
                crate::action::TrashOperationFailure::RestoreConflict { note_id },
            )),
            vec![NotoraEffect::Redraw]
        );
        assert_eq!(
            state.layout.overlay,
            OverlayState::TrashRestoreConflictConfirmation { note_id }
        );

        assert_eq!(
            state.reduce(NotoraAction::TrashRestoreWithRenamedPathConfirmed),
            vec![
                NotoraEffect::ExecuteTrashOperation(TrashOperation::RestoreWithRenamedPath {
                    note_id,
                }),
                NotoraEffect::Redraw,
            ]
        );
    }
}

fn creation_target(scope: &NavigationScope) -> Option<NoteCreationTarget> {
    match scope {
        NavigationScope::Trash | NavigationScope::ExternalFiles => None,
        NavigationScope::Directory { relative_path } => {
            Some(NoteCreationTarget { directory: Some(relative_path.clone()) })
        }
        NavigationScope::Tag { .. } => Some(NoteCreationTarget { directory: None }),
        NavigationScope::Search { .. }
        | NavigationScope::WorkspaceRoot
        | NavigationScope::Starred => Some(NoteCreationTarget { directory: None }),
    }
}

#[cfg(test)]
mod tests;
