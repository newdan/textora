use std::collections::{HashMap, HashSet};

use notora_core::NoteId;
use notora_sync::store::Mapping;
use notora_sync::write_settings::WritebackPreference;
use notora_sync::writeback_review::{ReviewState, WritebackReview};

use super::{OutboxView, SyncView};

#[derive(Default)]
pub(crate) struct ExistingNotes {
    pub candidates: Vec<NoteId>,
    pub separate: usize,
    pub duplicate_titles: HashSet<NoteId>,
}

pub(super) fn title_key(title: &str) -> String {
    title.trim().to_lowercase()
}

impl SyncView {
    pub(crate) fn can_write_workspace(&self, mapping: &Mapping) -> bool {
        self.mappings.as_slice() == std::slice::from_ref(mapping)
            && self.mappings_reviewed
            && self.can_queue(&mapping.notebook_id)
            && self.mapping_write_setting(mapping).is_some_and(|setting| {
                setting.can_enable && setting.preference == WritebackPreference::Enabled
            })
    }

    pub(crate) fn can_queue_existing_notes(&self, mapping: &Mapping) -> bool {
        mapping.directory.as_os_str().is_empty()
            && self.can_write_workspace(mapping)
            && self.can_queue_copy(mapping)
            && self.full_pull_failure.is_none()
            && self.failed_pull_ids().next().is_none()
    }

    pub(crate) fn existing_notes(&self, review: &WritebackReview) -> ExistingNotes {
        let mut batch = ExistingNotes::default();
        let notebook = &review.mapping().notebook_id;
        let mut titles = HashMap::<String, usize>::new();
        for entry in review.entries() {
            *titles.entry(title_key(&entry.title)).or_default() += 1;
        }
        let mut reserved = HashSet::new();
        for baseline in self.baselines.iter().filter(|base| base.notebook_id == *notebook) {
            reserved.insert(title_key(&baseline.title));
        }
        for item in self.items.iter().filter(|item| item.notebook_id == *notebook) {
            reserved.insert(title_key(&item.title));
        }
        let mut queued = HashSet::new();
        if let OutboxView::Ready(operations) = &self.outbox {
            for operation in operations.iter() {
                queued.insert(operation.note_id);
                if operation.notebook_id == *notebook {
                    reserved.insert(title_key(&operation.title));
                }
            }
        }
        for entry in review.entries() {
            if entry.state == ReviewState::Unchanged {
                continue;
            }
            let key = title_key(&entry.title);
            let duplicate = reserved.contains(&key) || titles.get(&key) != Some(&1);
            if duplicate && entry.is_plain_create() {
                batch.duplicate_titles.insert(entry.note_id);
            }
            if entry.is_plain_create()
                && !key.is_empty()
                && !duplicate
                && !queued.contains(&entry.note_id)
                && (entry.relative_path.components().count() == 1
                    || self.editable_notebooks.contains(notebook))
            {
                batch.candidates.push(entry.note_id);
            } else {
                batch.separate += 1;
            }
        }
        batch
    }
}
