use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use appkit_shell::editor_runtime::EditorDocumentSummary;
use notora_core::{DocumentIdentity, NoteId};
use notora_sync::engine::Baseline;
use notora_sync::writeback_review::SavedObservation;

use crate::action::NotoraAction;
use crate::editor_adapter::LoadedDocument;
use crate::note_station::{AttachmentIssue, PublishedDetachedNote, SyncAction};
use crate::product::{
    DocumentCompletion, NotoraProductEvent, SynchronizedNoteReload, WorkspaceEventScope,
};

use super::NotoraRuntime;

struct SynchronizedNoteRead {
    note_id: NoteId,
    previous: EditorDocumentSummary,
    path: PathBuf,
    expected_digest: String,
}

impl NotoraRuntime {
    pub(super) fn observe_note_station_editor_save(
        &mut self,
        note_id: NoteId,
        absolute_path: &Path,
        digest: String,
    ) {
        let Some(workspace) = self.workspace_controller.active_workspace() else { return };
        let Ok(path) = absolute_path.strip_prefix(&workspace.descriptor.root) else { return };
        self.note_station.observe_saved_changes(
            &workspace,
            vec![SavedObservation::Editor { note_id, relative_path: path.to_path_buf(), digest }],
        );
    }

    pub(super) fn observe_note_station_title_save(
        &mut self,
        note_id: NoteId,
        absolute_path: &Path,
        title_revision: u64,
    ) {
        let Some(workspace) = self.workspace_controller.active_workspace() else { return };
        let Ok(path) = absolute_path.strip_prefix(&workspace.descriptor.root) else { return };
        self.note_station.observe_saved_changes(
            &workspace,
            vec![SavedObservation::Title {
                note_id,
                relative_path: path.to_path_buf(),
                title_revision,
            }],
        );
    }

    pub(super) fn observe_note_station_workspace_changes(&mut self, changed_paths: Vec<PathBuf>) {
        let Some(workspace) = self.workspace_controller.active_workspace() else { return };
        self.note_station.observe_saved_changes(
            &workspace,
            changed_paths.into_iter().map(SavedObservation::Watcher).collect(),
        );
    }

    pub(super) fn synchronize_note_station_scope(&mut self) {
        self.note_station.set_workspace(
            self.workspace_controller.active_workspace(),
            self.product.event_sender(),
            &self.paths.config_directory,
        );
        let input_guard = self.synchronized_note_input_guard();
        let title_commit = self
            .action_runtime
            .state()
            .library
            .pending_title_commit
            .as_ref()
            .map(|pending| pending.identity);
        let protected = self
            .document_runtime
            .editor()
            .document_summaries()
            .into_iter()
            .filter(|summary| self.document_runtime.blocks_synchronized_update(summary))
            .filter_map(|summary| self.document_runtime.identity_for(summary.tab_id))
            .chain(input_guard)
            .chain(title_commit)
            .filter_map(|identity| match identity {
                DocumentIdentity::Note(note) => Some(note),
                DocumentIdentity::ExternalFile(_) => None,
            });
        self.note_station.protect(protected);
        self.apply_synchronized_note_reloads();
    }

    fn synchronized_note_input_guard(&self) -> Option<DocumentIdentity> {
        let state = self.action_runtime.state();
        let selected = state.library.selected_card?;
        let editing_title = state.layout.focus_target == crate::FocusTarget::EditorTitle;
        let composing_body = self.active_editor_matches_selection()
            && !self.document_runtime.editor().preedit().0.is_empty();
        let opening_note = self.document_runtime.tab_for(selected).is_none();
        (editing_title || composing_body || opening_note).then_some(selected)
    }

    pub(super) fn drain_note_station_updates(&mut self) {
        self.synchronize_note_station_scope();
        let previous = Arc::clone(&self.note_station.view().baselines);
        let previous_issues = Arc::clone(&self.note_station.view().attachment_issues);
        let previous_detached = Arc::clone(&self.note_station.view().detached_note_publications);
        let updates = self.note_station.drain(Instant::now());
        self.refresh_open_attachment_views(&previous_issues, updates.published_attachment_notes);
        let current = Arc::clone(&self.note_station.view().baselines);
        let detached = Arc::clone(&self.note_station.view().detached_note_publications);
        if !Arc::ptr_eq(&previous, &current) || !Arc::ptr_eq(&previous_detached, &detached) {
            self.refresh_open_synchronized_notes(
                &previous,
                &current,
                detached
                    .values()
                    .filter(|note| previous_detached.get(&note.note_id) != Some(*note)),
            );
        }
        if !updates.opened_documents.is_empty() {
            self.dispatch_action(NotoraAction::OverlayDismissed);
            self.dispatch_action(NotoraAction::ExternalPathsReceived(updates.opened_documents));
        }
    }

    fn refresh_open_attachment_views(
        &mut self,
        previous: &HashMap<PathBuf, AttachmentIssue>,
        mut changed_notes: HashSet<NoteId>,
    ) {
        let view = self.note_station.view();
        let current = view.attachment_issues.as_ref();
        if current != previous {
            let changed = |path: &Path| previous.get(path) != current.get(path);
            changed_notes.extend(view.baselines.iter().filter_map(|baseline| {
                view.note_attachments(baseline)
                    .any(|resource| changed(&resource.relative_path))
                    .then_some(baseline.note_id)
            }));
            changed_notes.extend(view.detached_attachments.iter().filter_map(|(note_id, note)| {
                note.resources
                    .iter()
                    .any(|resource| changed(&resource.relative_path))
                    .then_some(*note_id)
            }));
        }
        for note_id in changed_notes {
            let identity = DocumentIdentity::Note(note_id);
            let Some(tab_id) = self.document_runtime.tab_for(identity) else { continue };
            if let Some(tab) = self.document_runtime.editor_mut().tab_runtime_mut(tab_id) {
                tab.clear_view_image_resources();
            }
        }
    }

    fn refresh_open_synchronized_notes<'a>(
        &mut self,
        previous: &[Baseline],
        current: &[Baseline],
        detached: impl Iterator<Item = &'a PublishedDetachedNote>,
    ) {
        let Some(workspace) = self.workspace_controller.active_workspace() else { return };
        let previous: HashMap<_, _> = previous.iter().map(|base| (base.note_id, base)).collect();
        let changed = current
            .iter()
            .filter(|base| {
                previous.get(&base.note_id).is_none_or(|prior| {
                    base.expected_local_markdown() != prior.expected_local_markdown()
                        || base.expected_local_title() != prior.expected_local_title()
                        || base.relative_path != prior.relative_path
                })
            })
            .collect::<Vec<_>>();
        let mut detached = detached.peekable();
        if changed.is_empty() && detached.peek().is_none() {
            return;
        }
        self.dispatch_action(NotoraAction::CatalogReindexed);
        let candidates = changed
            .into_iter()
            .map(|base| {
                (base.note_id, base.relative_path.as_path(), base.expected_local_markdown())
            })
            .chain(detached.map(|note| {
                (note.note_id, note.relative_path.as_path(), note.markdown_digest.as_str())
            }))
            .filter_map(|(note_id, path, digest)| {
                self.synchronized_note_read(note_id, path, digest, &workspace.descriptor.root)
            })
            .collect::<Vec<_>>();
        if candidates.is_empty() {
            return;
        }
        let scope = WorkspaceEventScope {
            workspace_id: workspace.descriptor.workspace_id,
            generation: workspace.generation,
        };
        let sender = self.product.event_sender();
        if std::thread::Builder::new()
            .name("notora-sync-reload".into())
            .spawn(move || {
                let notes = candidates
                    .into_iter()
                    .filter_map(SynchronizedNoteRead::load)
                    .collect::<Vec<_>>();
                if !notes.is_empty() {
                    let _ = sender.send(NotoraProductEvent::Document(
                        DocumentCompletion::SynchronizedNotesLoaded { scope, notes },
                    ));
                }
            })
            .is_err()
        {
            self.dispatch_action(NotoraAction::NoteCommandFailed(
                "无法启动同步笔记刷新".to_owned(),
            ));
        }
    }

    fn synchronized_note_read(
        &self,
        note_id: NoteId,
        relative_path: &Path,
        digest: &str,
        root: &Path,
    ) -> Option<SynchronizedNoteRead> {
        let tab_id = self.document_runtime.tab_for(DocumentIdentity::Note(note_id))?;
        let previous = self.document_runtime.editor().document_summary(tab_id)?;
        let path = root.join(relative_path);
        if self.document_runtime.blocks_synchronized_update(&previous)
            || previous.path.as_ref() != Some(&path)
            || previous
                .disk_revision
                .as_ref()
                .is_some_and(|revision| revision.content_hash.to_hex().as_str() == digest)
        {
            return None;
        }
        Some(SynchronizedNoteRead { note_id, previous, path, expected_digest: digest.to_owned() })
    }

    pub(super) fn queue_synchronized_note_reloads(
        &mut self,
        scope: WorkspaceEventScope,
        notes: Vec<SynchronizedNoteReload>,
    ) {
        for note in notes {
            self.document_runtime.defer_synchronized_reload(scope.clone(), note);
        }
        self.apply_synchronized_note_reloads();
    }

    fn apply_synchronized_note_reloads(&mut self) {
        let pending = self.document_runtime.take_synchronized_reloads();
        if pending.is_empty() {
            return;
        }
        let Some(workspace) = self.workspace_controller.active_workspace() else { return };
        let input_guard = self.synchronized_note_input_guard();
        let title_commit = self
            .action_runtime
            .state()
            .library
            .pending_title_commit
            .as_ref()
            .map(|pending| pending.identity);
        let mut replaced = false;
        for (scope, note) in pending {
            if scope.workspace_id != workspace.descriptor.workspace_id
                || scope.generation != workspace.generation
                || !self.is_current_note_publication(&workspace.descriptor.root, &note)
            {
                continue;
            }
            let identity = DocumentIdentity::Note(note.note_id);
            if Some(identity) == input_guard || Some(identity) == title_commit {
                self.document_runtime.defer_synchronized_reload(scope, note);
                continue;
            }
            replaced |= self.document_runtime.install_synchronized_document(
                note.note_id,
                &note.previous,
                note.document,
            );
        }
        if replaced {
            self.window_runtime.request_redraw(self.document_runtime.editor_mut());
        }
    }

    fn is_current_note_publication(&self, root: &Path, note: &SynchronizedNoteReload) -> bool {
        let Some(revision) = &note.document.disk_revision else { return false };
        let digest = revision.content_hash.to_hex();
        let matches = |relative: &Path, expected: &str| {
            expected == digest.as_str() && root.join(relative) == note.document.path
        };
        let view = self.note_station.view();
        if let Some(base) = view.baselines.iter().find(|base| base.note_id == note.note_id) {
            return matches(&base.relative_path, base.expected_local_markdown());
        }
        view.detached_note_publications
            .get(&note.note_id)
            .is_some_and(|published| matches(&published.relative_path, &published.markdown_digest))
    }

    pub(super) fn run_note_station_action(&mut self, action: SyncAction) {
        if let SyncAction::OpenCenter = action {
            self.frame_runtime.focus_note_station_settings();
            self.action_runtime.enqueue(NotoraAction::OpenSettings);
            self.synchronize_note_station_scope();
            self.note_station.send(SyncAction::OpenCenter);
            return;
        }
        if let SyncAction::OpenNote(note_id) = action {
            let identity = DocumentIdentity::Note(note_id);
            self.action_runtime.enqueue(NotoraAction::OverlayDismissed);
            self.action_runtime.enqueue(NotoraAction::NavigationSelected(
                notora_core::NavigationScope::WorkspaceRoot,
            ));
            self.action_runtime.enqueue(NotoraAction::CardSelected(identity));
            self.action_runtime.enqueue(NotoraAction::CardActivated(identity));
            return;
        }
        self.synchronize_note_station_scope();
        self.note_station.send(action);
    }
}

impl SynchronizedNoteRead {
    fn load(self) -> Option<SynchronizedNoteReload> {
        if std::fs::canonicalize(&self.path).ok()? != self.path {
            return None;
        }
        let (contents, revision) =
            textora_core::disk_revision::read_file_with_revision(&self.path).ok()?;
        if revision.content_hash.to_hex().as_str() != self.expected_digest
            || std::fs::canonicalize(&self.path).ok()? != self.path
        {
            return None;
        }
        let contents = String::from_utf8(contents).ok()?;
        Some(SynchronizedNoteReload {
            note_id: self.note_id,
            previous: self.previous,
            document: LoadedDocument { path: self.path, contents, disk_revision: Some(revision) },
        })
    }
}
