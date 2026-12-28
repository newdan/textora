//! 同一份待处理清单供逐篇核对和批量操作使用。
mod compare;
mod render;

use super::*;
use crate::note_station::review::{Batch, Decision, Entry, Task};
use uuid::Uuid;

const ISSUE_ID_START: u64 = 0x6e73_796e_0600_0000;

#[derive(Default)]
pub(super) struct IssueDraft {
    step: Step,
    selected: HashMap<NoteId, Entry>,
    pub(super) controls: HashMap<WidgetId, Command>,
    expanded: bool,
    pages: usize,
}

#[derive(Default)]
enum Step {
    #[default]
    List,
    Inspect(Box<Editor>),
    Preview {
        batch: Arc<Batch>,
        approved: bool,
        previous: Option<Box<Editor>>,
    },
    Processing(Uuid),
    History,
}

struct Editor {
    entry: Entry,
    show_base: bool,
    lines: Vec<String>,
    diff_page: usize,
    merge_page: usize,
    base_page: usize,
}

#[derive(Clone, Copy)]
pub(super) enum Pane {
    Differences,
    Merge,
    Base,
}

#[derive(Clone)]
pub(super) enum Command {
    Select(Vec<NoteId>),
    Expand,
    More,
    Inspect(NoteId),
    Decide(Decision),
    Bulk(Decision),
    Base,
    Merge,
    Line(usize),
    Append,
    Page(Pane, usize),
    Advanced(String),
    Original(notora_sync::conflict::ConflictVersion, ConflictDocumentKind),
    Add,
    Single,
    Selected,
    Safe,
    Approve,
    Apply,
    List,
    History,
    Back,
}

impl IssueDraft {
    pub(super) fn show_list(&mut self, snapshot: &SyncView) {
        self.step = if snapshot.review_entries().is_empty() && !snapshot.review.history.is_empty() {
            Step::History
        } else {
            Step::List
        };
    }

    fn back(&mut self) -> bool {
        let previous = std::mem::take(&mut self.step);
        match previous {
            Step::List => return false,
            Step::Preview { previous: Some(editor), .. } => self.step = Step::Inspect(editor),
            _ => {}
        }
        true
    }

    fn register(&mut self, command: Command) -> WidgetId {
        let id = WidgetId(ISSUE_ID_START + self.controls.len() as u64);
        self.controls.insert(id, command);
        id
    }

    fn preview(&mut self, entries: Vec<Entry>, generation: Option<Uuid>) {
        let Some(generation) = generation else { return };
        if entries.is_empty() {
            return;
        }
        let previous = match std::mem::take(&mut self.step) {
            Step::Inspect(editor) => Some(editor),
            _ => None,
        };
        let batch = Arc::new(Batch { id: Uuid::new_v4(), generation, entries });
        self.step = Step::Preview { batch, approved: false, previous };
    }

    fn open(&mut self, entry: &Entry) -> Option<SyncAction> {
        let entry = self
            .selected
            .get(&entry.note_id)
            .filter(|selected| selected.task.same_target(&entry.task))
            .unwrap_or(entry)
            .clone();
        let lines = match &entry.task {
            Task::Conflict(_, Decision::Merge { text, .. }) => {
                text.split('\n').map(str::to_owned).collect()
            }
            _ => Vec::new(),
        };
        let action = match &entry.task {
            Task::Conflict(version, _) => {
                Some(SyncAction::InspectConflict(version.object_id.clone()))
            }
            _ => None,
        };
        self.step = Step::Inspect(Box::new(Editor {
            entry,
            show_base: false,
            lines,
            diff_page: 0,
            merge_page: 0,
            base_page: 0,
        }));
        action
    }

    fn select(&mut self, ids: Vec<NoteId>, entries: &[Entry], checked: bool) {
        let ids: HashSet<_> = ids.into_iter().collect();
        for entry in entries.iter().filter(|e| ids.contains(&e.note_id)) {
            if checked {
                self.selected.entry(entry.note_id).or_insert_with(|| entry.clone());
            } else {
                self.selected.remove(&entry.note_id);
            }
        }
    }

    fn plan(&mut self, command: Command, snapshot: &SyncView) -> Option<SyncAction> {
        match command {
            Command::Single | Command::Add => {
                let Step::Inspect(editor) = &self.step else { return None };
                let entry = editor.finished()?;
                if matches!(command, Command::Single) {
                    self.preview(vec![entry], snapshot.source_generation);
                } else {
                    self.selected.insert(entry.note_id, entry);
                    self.step = Step::List;
                }
            }
            Command::Selected | Command::Safe => {
                let entries = snapshot
                    .review_entries()
                    .into_iter()
                    .filter_map(|entry| {
                        if matches!(command, Command::Safe) {
                            return (!matches!(entry.task, Task::Conflict(..))).then_some(entry);
                        }
                        self.selected
                            .get(&entry.note_id)
                            .filter(|s| s.task.same_target(&entry.task))
                            .cloned()
                    })
                    .collect();
                self.preview(entries, snapshot.source_generation);
            }
            Command::Apply => {
                let Step::Preview { batch, approved, .. } = &self.step else { return None };
                if snapshot.busy
                    || (!approved && batch.entries.iter().any(|entry| entry.task.replaces()))
                {
                    return None;
                }
                let batch = batch.clone();
                self.step = Step::Processing(batch.id);
                return Some(SyncAction::ApplyReview(batch));
            }
            _ => {}
        }
        None
    }

    fn handle(
        &mut self,
        command: Command,
        event: &ControlAction,
        snapshot: &SyncView,
    ) -> Option<SyncAction> {
        let checked = matches!(event, ControlAction::Toggled { checked: true, .. });
        match command {
            Command::Select(ids) => self.select(ids, &snapshot.review_entries(), checked),
            Command::Expand => self.expanded = !self.expanded,
            Command::More => self.pages += 1,
            Command::Original(version, document) => {
                return Some(SyncAction::OpenConflictDocument { version, document });
            }
            Command::Inspect(id) => {
                let entry = snapshot.review_entries().into_iter().find(|e| e.note_id == id)?;
                return self.open(&entry);
            }
            Command::Bulk(decision) => {
                for entry in self.selected.values_mut() {
                    if let Task::Conflict(version, choice) = &mut entry.task
                        && snapshot.choices(&version.object_id).contains(&decision)
                    {
                        *choice = decision.clone()
                    }
                }
            }
            Command::Approve => {
                if let Step::Preview { approved, .. } = &mut self.step {
                    *approved = checked
                }
            }
            Command::History => self.step = Step::History,
            Command::List => self.step = Step::List,
            Command::Back => {
                self.back();
            }
            Command::Single | Command::Add | Command::Selected | Command::Safe | Command::Apply => {
                return self.plan(command, snapshot);
            }
            edit => {
                if let Step::Inspect(editor) = &mut self.step {
                    editor.edit(edit, event, snapshot)
                }
            }
        }
        None
    }
}

impl NotoraSettingsView {
    pub(super) fn open_active_issue(&mut self, id: &str) -> bool {
        let Some(center) = self.center.as_mut() else { return false };
        let Some(entry) = self.input.sync.review_entries().into_iter().find(
            |entry| matches!(&entry.task, Task::Conflict(version, _) if version.object_id == id),
        ) else {
            return false;
        };
        self.sync_draft.review = None;
        self.sync_draft.issues.open(&entry);
        center.page = center::CenterPage::Issues;
        self.reset_page_controls();
        true
    }

    pub(super) fn back_from_issue(&mut self) -> bool {
        if !self.sync_draft.issues.back() {
            return false;
        }
        self.reset_page_controls();
        true
    }

    pub(super) fn issue_event(&mut self, event: &ControlAction) -> Option<SettingsOverlayAction> {
        let command = self.sync_draft.issues.controls.get(&event.id())?.clone();
        if let Command::Advanced(id) = command {
            let action = SyncAction::InspectConflict(id);
            self.track_review(&action);
            self.center.as_mut()?.page = center::CenterPage::Records;
            self.sync_draft.issues.step = Step::List;
            self.reset_page_controls();
            return Some(SettingsOverlayAction::NoteStation(action));
        }
        let reset = !matches!(
            command,
            Command::Select(_)
                | Command::More
                | Command::Expand
                | Command::Approve
                | Command::Line(_)
                | Command::Bulk(_)
                | Command::Base
                | Command::Append
        );
        let action = self.sync_draft.issues.handle(command, event, &self.input.sync);
        if reset {
            self.reset_page_controls();
        } else {
            self.form_needs_layout = true;
        }
        Some(action.map_or(SettingsOverlayAction::ViewChanged, SettingsOverlayAction::NoteStation))
    }

    pub(super) fn issue_sections(&mut self, snapshot: &SyncView) -> Vec<FormSection> {
        let mut draft = std::mem::take(&mut self.sync_draft.issues);
        draft.controls.clear();
        let step = std::mem::take(&mut draft.step);
        let sections = match &step {
            Step::List => draft.list(self, snapshot),
            Step::Inspect(editor) => draft.compare(self, snapshot, editor),
            Step::Preview { batch, approved, .. } => {
                draft.confirm(self, snapshot, batch, *approved)
            }
            Step::Processing(id) => draft.results(self, snapshot, Some(*id)),
            Step::History => draft.results(self, snapshot, None),
        };
        draft.step = step;
        self.sync_draft.issues = draft;
        sections
    }
}
