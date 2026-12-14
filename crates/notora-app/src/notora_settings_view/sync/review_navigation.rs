//! 后台可以保留多项核对快照，只有本次打开的对象可以接管页面。
use super::*;

pub(super) enum ReviewPage {
    Conflict(String),
    Detach(String),
    Move(String),
    LocalChanges(String),
    Recycle,
}

impl NotoraSettingsView {
    pub(crate) fn leave_sync_page(&mut self) {
        self.clear_sync_credentials();
        self.clear_local_selection();
        self.sync_draft.review = None;
    }

    pub(super) fn track_review(&mut self, action: &SyncAction) {
        self.sync_draft.review = Some(match action {
            SyncAction::InspectConflict(id) => ReviewPage::Conflict(id.clone()),
            SyncAction::ReviewDetach(id) => ReviewPage::Detach(id.clone()),
            SyncAction::ReviewMove(id) => ReviewPage::Move(id.clone()),
            SyncAction::PreviewLocalChanges(id) => ReviewPage::LocalChanges(id.clone()),
            SyncAction::PreviewRecycleBatch => ReviewPage::Recycle,
            _ => return,
        });
    }

    fn visible_review(&self) -> Option<&ReviewPage> {
        let snapshot = &self.input.sync;
        let review = self.sync_draft.review.as_ref()?;
        let matches_target = match review {
            ReviewPage::Conflict(id) => snapshot.conflict_review.as_ref()?.latest.object_id == *id,
            ReviewPage::Detach(id) => snapshot.detach_preview.as_ref()?.expected.object_id == *id,
            ReviewPage::Move(id) => {
                snapshot.move_preview.as_ref()?.intent.expected.object_id == *id
            }
            ReviewPage::LocalChanges(id) => {
                snapshot.local_changes.as_ref()?.mapping().notebook_id == *id
            }
            ReviewPage::Recycle => snapshot.recycle_preview.is_some(),
        };
        matches_target.then_some(review)
    }

    pub(super) fn review_section(&mut self, snapshot: &SyncView) -> Option<FormSection> {
        Some(match self.visible_review()? {
            ReviewPage::Conflict(_) => self.conflict_section(snapshot.conflict_review.clone()?),
            ReviewPage::Detach(_) => self.detach_section(snapshot.detach_preview.clone()?),
            ReviewPage::Move(_) => self.move_section(snapshot.move_preview.clone()?),
            ReviewPage::LocalChanges(_) => {
                self.local_changes_section(snapshot.local_changes.clone()?)
            }
            ReviewPage::Recycle => self.recycle_preview_section(snapshot.recycle_preview.as_ref()?),
        })
    }

    pub(super) fn dismiss_visible_review(&self) -> Option<SyncAction> {
        Some(match self.visible_review()? {
            ReviewPage::Conflict(_) => SyncAction::DismissConflict,
            ReviewPage::Detach(_) => SyncAction::DismissDetach,
            ReviewPage::Move(_) => SyncAction::DismissMove,
            ReviewPage::LocalChanges(_) => SyncAction::DismissLocalChanges,
            ReviewPage::Recycle => SyncAction::DismissRecycleBatch,
        })
    }
}
