use crate::action::{DocumentLoadRequest, MetadataMutation, MetadataMutationOutcome, NotoraAction};
use crate::product::{
    EncryptedDocumentUnlockOrigin, UnlockedWorkspaceDocument, WorkspaceCompletion,
    WorkspaceCompletionEnvelope, WorkspaceTitleSave,
};
use crate::workspace_controller::ActiveWorkspace;
use notora_core::{DocumentIdentity, NoteEditorMetadata, NoteId, TagSummary};

use super::NotoraRuntime;
use super::metadata_mutation_note_id;

fn observes_note_path(result: &notora_core::note_command::NoteCommandResult) -> bool {
    use notora_core::{CreatedNoteAccess, DocumentKind, NoteCommandOutcome};
    match result.outcome {
        NoteCommandOutcome::Created => {
            result.note.kind == DocumentKind::Markdown
                && matches!(result.created_access, Some(CreatedNoteAccess::Unencrypted))
        }
        NoteCommandOutcome::Moved => result.previous_relative_path.is_some(),
        NoteCommandOutcome::TitleUpdated => false,
    }
}

impl NotoraRuntime {
    pub(super) fn apply_workspace_completion(&mut self, event: WorkspaceCompletionEnvelope) {
        let Some(workspace) = self.workspace_controller.active_workspace() else { return };
        if event.scope.workspace_id != workspace.descriptor.workspace_id
            || event.scope.generation != workspace.generation
        {
            return;
        }
        match event.completion {
            WorkspaceCompletion::ConflictCopyCompleted { identity, result } => match result {
                Ok(()) => self.dispatch_action(NotoraAction::SaveConflictResolved { identity }),
                Err(message) => self.dispatch_action(NotoraAction::NoteCommandFailed(message)),
            },
            WorkspaceCompletion::NoteCommandCompleted { result, title_save } => {
                self.synchronize_open_note_path(&result);
                if observes_note_path(&result)
                    && self
                        .note_station
                        .view()
                        .mappings
                        .iter()
                        .any(|mapping| mapping.directory.as_os_str().is_empty())
                {
                    self.observe_note_station_workspace_changes(vec![
                        result.note.relative_path.clone(),
                    ]);
                }
                self.forward_workspace_title_save(&workspace, title_save);
                self.complete_pending_title_seed(&result);
                self.dispatch_action(NotoraAction::NoteCommandCompleted(result.clone()));
                self.install_created_encrypted_note(&result);
            }
            WorkspaceCompletion::NoteCommandFailed { message } => {
                self.dispatch_action(NotoraAction::NoteCommandFailed(message));
            }
            WorkspaceCompletion::DirectoryCommandCompleted { result } => {
                self.dispatch_action(NotoraAction::DirectoryCreationCompleted {
                    relative_path: result.relative_path,
                });
            }
            WorkspaceCompletion::DirectoryCommandFailed { message } => {
                self.dispatch_action(NotoraAction::DirectoryCreationFailed(message));
            }
            WorkspaceCompletion::MetadataMutationCompleted {
                mutation,
                note_id,
                metadata,
                tags,
                outcome,
                title_save,
            } => {
                self.forward_workspace_title_save(&workspace, title_save);
                self.apply_metadata_completion(mutation, note_id, metadata, tags, outcome);
            }
            WorkspaceCompletion::MetadataMutationFailed { mutation, message } => {
                self.document_runtime
                    .complete_metadata_mutation(&mutation, metadata_mutation_note_id(&mutation));
                self.dispatch_action(NotoraAction::MetadataMutationFailed(message));
            }
            WorkspaceCompletion::CatalogBackupCompleted { .. } => {}
            WorkspaceCompletion::CatalogBackupFailed { message } => {
                self.dispatch_action(NotoraAction::MetadataMutationFailed(format!(
                    "元数据已保存，但目录索引备份失败：{message}"
                )));
            }
            WorkspaceCompletion::CatalogRecoveryNotified { message } => {
                self.dispatch_action(NotoraAction::CatalogRecoveryNotified(message));
            }
            WorkspaceCompletion::TrashOperationCompleted { operation } => {
                self.complete_trash_operation(operation);
                self.schedule_catalog_backup();
                self.request_navigation_tree();
                self.dispatch_action(NotoraAction::TrashOperationCompleted);
            }
            WorkspaceCompletion::TrashOperationFailed { failure } => {
                self.dispatch_action(NotoraAction::TrashOperationFailed(failure));
            }
            WorkspaceCompletion::DocumentLoaded { request, document, metadata, tags } => {
                self.install_loaded_preview(request, document);
                self.dispatch_action(NotoraAction::ActiveEditorMetadataLoaded {
                    request,
                    metadata,
                    tags,
                });
            }
            WorkspaceCompletion::EncryptedDocumentUnlockRequired {
                request,
                title,
                metadata,
                tags,
            } if self.selection_matches(request) => {
                if let DocumentIdentity::Note(note_id) = request.identity {
                    self.document_runtime.discard_cached_unlocked_workspace_note_session(note_id);
                }
                self.dispatch_action(NotoraAction::EncryptedNoteUnlockRequired {
                    request,
                    title,
                    metadata,
                    tags,
                });
            }
            WorkspaceCompletion::EncryptedDocumentUnlockRequired { .. } => {}
            WorkspaceCompletion::EncryptedDocumentUnlocked { unlocked } => {
                self.apply_unlocked_workspace_document(unlocked);
            }
            WorkspaceCompletion::EncryptedDocumentUnlockFailed { request, generation, message }
                if self.selection_matches(request)
                    && self.action_runtime.has_pending_unlock(request, generation) =>
            {
                self.dispatch_action(NotoraAction::NoteCommandFailed(if message.is_empty() {
                    "密码错误".to_owned()
                } else {
                    message
                }));
            }
            WorkspaceCompletion::EncryptedDocumentUnlockFailed { .. } => {}
            WorkspaceCompletion::DocumentLoadFailed { request, message }
                if self.selection_matches(request) =>
            {
                self.dispatch_action(NotoraAction::NoteCommandFailed(message));
            }
            WorkspaceCompletion::DocumentLoadFailed { .. } => {}
            WorkspaceCompletion::WorkspaceScanCompleted { .. } => {
                self.document_runtime.record_catalog_reconciliation(false);
                self.request_navigation_tree();
                self.dispatch_action(NotoraAction::CatalogReindexed);
            }
            WorkspaceCompletion::WorkspaceIndexFailed { message } => {
                self.document_runtime.record_catalog_reconciliation(true);
                self.dispatch_action(NotoraAction::NavigationTreeFailed(message));
            }
            WorkspaceCompletion::CardQueryCompleted { query, page }
                if query
                    .search_generation
                    .is_none_or(|generation| self.accepts_search_generation(generation)) =>
            {
                self.dispatch_action(NotoraAction::CardQueryCompleted { query, page });
            }
            WorkspaceCompletion::CardQueryCompleted { .. } => {}
            WorkspaceCompletion::CardQueryFailed { query, message }
                if query
                    .search_generation
                    .is_none_or(|generation| self.accepts_search_generation(generation)) =>
            {
                self.dispatch_action(NotoraAction::CardQueryFailed { query, message });
            }
            WorkspaceCompletion::CardQueryFailed { .. } => {}
            WorkspaceCompletion::NavigationTreeLoaded { tree } => {
                self.dispatch_action(NotoraAction::NavigationTreeLoaded(tree));
            }
            WorkspaceCompletion::NavigationTreeFailed { message } => {
                self.dispatch_action(NotoraAction::NavigationTreeFailed(message));
            }
            WorkspaceCompletion::WorkspaceChanged { changed_paths, note_relocations } => {
                self.synchronize_external_note_relocations(note_relocations);
                if self.workspace_controller.active_workspace().as_ref() == Some(&workspace) {
                    self.synchronize_note_station_scope();
                    self.observe_note_station_workspace_changes(changed_paths);
                }
            }
        }
    }

    fn forward_workspace_title_save(
        &mut self,
        workspace: &ActiveWorkspace,
        title_save: Option<WorkspaceTitleSave>,
    ) {
        let Some(saved) = title_save else { return };
        if self.workspace_controller.active_workspace().as_ref() != Some(workspace) {
            return;
        }
        self.synchronize_note_station_scope();
        self.observe_note_station_title_save(
            saved.note_id,
            &saved.absolute_path,
            saved.title_revision,
        );
    }

    fn apply_metadata_completion(
        &mut self,
        mutation: MetadataMutation,
        note_id: NoteId,
        metadata: NoteEditorMetadata,
        tags: Vec<TagSummary>,
        outcome: MetadataMutationOutcome,
    ) {
        let Some(selection_generation) =
            self.document_runtime.complete_metadata_mutation(&mutation, note_id)
        else {
            return;
        };
        self.apply_title_initialization_outcome(
            &mutation,
            outcome,
            note_id,
            metadata.title_revision,
        );
        let request =
            DocumentLoadRequest { identity: DocumentIdentity::Note(note_id), selection_generation };
        if !self.selection_matches(request) {
            return;
        }
        self.schedule_catalog_backup();
        self.request_navigation_tree();
        self.dispatch_action(NotoraAction::ActiveEditorMetadataLoaded {
            request,
            metadata: metadata.clone(),
            tags,
        });
        self.dispatch_action(NotoraAction::MetadataMutationCompleted {
            note_id,
            metadata,
            selection_generation,
        });
    }

    fn apply_unlocked_workspace_document(&mut self, unlocked: UnlockedWorkspaceDocument) {
        let UnlockedWorkspaceDocument { request, document, metadata, tags, session, origin } =
            unlocked;
        let selection = self.document_selection();
        let password_unlock = match origin {
            EncryptedDocumentUnlockOrigin::Password { generation } => {
                if !self.action_runtime.has_pending_unlock(request, generation) {
                    return;
                }
                true
            }
            EncryptedDocumentUnlockOrigin::CachedSession => false,
        };
        if !super::document_runtime::DocumentRuntime::selection_matches(request, selection) {
            return;
        }
        let outcome = self
            .document_runtime
            .install_created_encrypted_note(request, document, session, selection);
        self.apply_document_outcome(outcome);
        self.dispatch_action(NotoraAction::ActiveEditorMetadataLoaded { request, metadata, tags });
        if password_unlock {
            self.dispatch_action(NotoraAction::EncryptedNoteUnlockCompleted);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::time::SystemTime;

    use notora_core::{NoteEncryption, NoteFileNameBinding, TitleInitialization};

    use super::*;
    use crate::WorkspaceCommand;
    use crate::product::{
        WorkspaceCompletionEnvelope, WorkspaceEventScope, WorkspaceNoteRelocation,
    };
    use crate::runtime::tests::{app, install_registered_note};

    #[test]
    fn new_markdown_is_observed_without_waiting_for_a_file_notification() {
        use notora_core::{
            Catalog, ConfiguredCreateNoteRequest, CreateNoteStorage, DocumentKind, NoteCommand,
            Workspace, execute_note_command,
        };

        let directory = tempfile::tempdir().expect("创建测试目录");
        let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
        let catalog =
            Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3")).expect("索引");
        for kind in [DocumentKind::Markdown, DocumentKind::Text] {
            let command = NoteCommand::CreateConfigured(ConfiguredCreateNoteRequest {
                kind,
                target_directory: None,
                storage: CreateNoteStorage::Unencrypted,
            });
            let result = execute_note_command(&workspace, &catalog, command).expect("应用内新建");
            assert_eq!(observes_note_path(&result), kind == DocumentKind::Markdown);
        }
    }

    #[test]
    fn watcher_completion_rechecks_the_workspace_scope_before_relocating_a_note() {
        let mut app = app();
        let directory = tempfile::tempdir().expect("创建监视器夹具");
        app.execute_workspace_command(WorkspaceCommand::OpenExisting {
            root: directory.path().into(),
        })
        .expect("打开测试工作区");
        let workspace = app.workspace_controller.active_workspace().expect("当前工作区");
        let root = workspace.descriptor.root;
        let old_path = root.join("旧名.md");
        let new_path = root.join("新名.md");
        fs::write(&old_path, "原内容").expect("创建旧名文件");
        let (identity, tab_id) = install_registered_note(
            &mut app,
            old_path.to_str().expect("测试路径为 UTF-8"),
            "原内容",
        );
        let DocumentIdentity::Note(note_id) = identity else { panic!("夹具是工作区笔记") };
        fs::rename(&old_path, &new_path).expect("模拟 Finder 移动");
        let relocated = observer_relocation(note_id);
        let event = |generation| WorkspaceCompletionEnvelope {
            scope: WorkspaceEventScope {
                workspace_id: workspace.descriptor.workspace_id,
                generation,
            },
            completion: WorkspaceCompletion::WorkspaceChanged {
                changed_paths: vec![relocated.to.clone()],
                note_relocations: vec![relocated.clone()],
            },
        };
        app.apply_workspace_completion(event(workspace.generation.wrapping_add(1)));
        let path = |app: &NotoraRuntime| {
            app.document_runtime
                .editor()
                .document_summary(tab_id)
                .expect("笔记仍在编辑器")
                .path
                .expect("编辑器仍有路径")
        };
        assert_eq!(path(&app), old_path);
        app.apply_workspace_completion(event(workspace.generation));
        assert_eq!(path(&app), new_path);
    }

    fn observer_relocation(note_id: NoteId) -> WorkspaceNoteRelocation {
        WorkspaceNoteRelocation {
            note_id,
            from: PathBuf::from("旧名.md"),
            to: PathBuf::from("新名.md"),
            tags: Vec::new(),
            metadata: NoteEditorMetadata {
                note_id,
                starred: false,
                created_at: SystemTime::UNIX_EPOCH,
                modified_at: SystemTime::UNIX_EPOCH,
                encryption: NoteEncryption::Unencrypted,
                title_initialization: TitleInitialization::Independent,
                file_name_binding: NoteFileNameBinding::LegacyUnmanaged,
                title_revision: 0,
            },
        }
    }
}
