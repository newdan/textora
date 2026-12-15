//! One confirmation covers only new, unbound root notes in this inventory.
use super::*;
use crate::engine::{Disposition, Inventory, Listing};
use crate::outbox::MappingApproval;
use crate::writeback_review::{self, ReviewEntry, WritebackReview};
use std::collections::HashMap;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirstUpload {
    activation: store::SourceActivation,
    review: WritebackReview,
    remote: Vec<Listing>,
    creates: Vec<NoteId>,
    preparing: HashMap<NoteId, Operation>,
    format_issues: Vec<(String, WritebackError)>,
    conflicts: Vec<ReviewEntry>,
}

impl FirstUpload {
    pub fn mapping(&self) -> &Mapping {
        self.review.mapping()
    }

    pub fn upload_count(&self) -> usize {
        self.creates.len()
    }

    pub fn conflicts(&self) -> &[ReviewEntry] {
        &self.conflicts
    }

    pub fn format_issues(&self) -> &[(String, WritebackError)] {
        &self.format_issues
    }

    pub fn skipped_count(&self) -> usize {
        self.review.entries().len() - self.creates.len() - self.conflicts.len()
    }

    fn operation_for(
        &self,
        queue: &Outbox<'_>,
        saved: writeback_review::StagedSave,
    ) -> Result<Operation, Error> {
        if let Some(previous) = self.preparing.get(&saved.note_id) {
            if previous.change != saved.change {
                return Err(writeback_review::Error::StaleReview.into());
            }
            let mut resumed = previous.clone();
            resumed.modified_seconds = resumed.modified_seconds.or(saved.modified_seconds);
            return Ok(resumed);
        }
        Ok(queue.enqueue_approved(
            &self.activation.source,
            saved.note_id,
            saved.change,
            Some(MappingApproval::FirstCreate(self.mapping())),
            None,
            saved.modified_seconds,
        )?)
    }

    fn selected(&self, copies: &[NoteId]) -> Result<Vec<NoteId>, Error> {
        if copies.iter().any(|id| !self.conflicts.iter().any(|entry| entry.note_id == *id)) {
            return Err(writeback_review::Error::StaleReview.into());
        }
        let selected = self.creates.iter().chain(copies).copied().collect::<Vec<_>>();
        if selected.is_empty() {
            return Err(writeback_review::Error::StaleReview.into());
        }
        Ok(selected)
    }
}

#[derive(Default)]
struct FirstQueue {
    queued: HashSet<NoteId>,
    preparing: HashMap<NoteId, Operation>,
    titles: HashMap<String, usize>,
}

impl WriteDispatchJob<'_> {
    pub fn preview_first_upload(&self, inventory: &Inventory) -> Result<FirstUpload, Error> {
        let mappings = self.store.mappings(self.source)?;
        let [mapping] = mappings.as_slice() else { return Err(Error::FirstUploadUnavailable) };
        let api = &self.session.capabilities().note;
        if !mapping.directory.as_os_str().is_empty()
            || self.store.mappings_reviewed(self.source)?
            || !self.session.matches_write_source(self.source)
            || !api.advertised
            || !(api.minimum_version..=api.maximum_version).contains(&WRITE_API_VERSION)
            || !inventory.notebooks.iter().flatten().any(|book| {
                book.object_id == mapping.notebook_id
                    && book.kind == NotebookKind::Standard
                    && book.access == NotebookAccess::ReadWrite
            })
        {
            return Err(Error::FirstUploadUnavailable);
        }
        let activation = self
            .store
            .active_source_activation()?
            .filter(|active| active.source == *self.source)
            .ok_or(Error::FirstUploadUnavailable)?;
        self.collect_first_upload(inventory, mapping, activation)
    }

    fn collect_first_upload(
        &self,
        inventory: &Inventory,
        mapping: &Mapping,
        activation: store::SourceActivation,
    ) -> Result<FirstUpload, Error> {
        let mut blocked = HashMap::new();
        let review = writeback_review::preview_with_saved_text(
            self.store,
            self.catalog,
            self.source,
            &mapping.notebook_id,
            |entry, markdown| {
                if entry.is_plain_create()
                    && entry.relative_path.components().count() == 1
                    && let Err(reason) = outbound_projection::plain_create_html(markdown)
                {
                    blocked.insert(entry.note_id, reason);
                }
            },
        )?;
        let mut remote = inventory
            .listings
            .iter()
            .filter(|note| note.notebook_id == mapping.notebook_id)
            .cloned()
            .collect::<Vec<_>>();
        remote.sort_by(|left, right| left.object_id.cmp(&right.object_id));
        let FirstQueue { queued, preparing, mut titles } = self.first_upload_queue(&review)?;
        for baseline in self.store.baselines(self.source)? {
            if baseline.notebook_id == mapping.notebook_id {
                titles.insert(baseline.title.trim().to_lowercase(), 1usize);
            }
        }
        for note in remote.iter().filter(|note| note.disposition != Disposition::Recycled) {
            titles.insert(note.title.trim().to_lowercase(), 1usize);
        }
        for entry in review.entries() {
            *titles.entry(entry.title.trim().to_lowercase()).or_default() += 1;
        }
        let mut format_issues = Vec::new();
        let mut creates = Vec::new();
        let mut conflicts = Vec::new();
        for entry in review.entries().iter().filter(|entry| {
            entry.is_plain_create()
                && !entry.title.trim().is_empty()
                && entry.relative_path.components().count() == 1
                && !queued.contains(&entry.note_id)
        }) {
            if let Some(reason) = blocked.remove(&entry.note_id) {
                format_issues.push((entry.title.clone(), reason));
            } else if titles[&entry.title.trim().to_lowercase()] > 1 {
                conflicts.push(entry.clone());
            } else {
                creates.push(entry.note_id);
            }
        }
        Ok(FirstUpload { activation, review, remote, creates, conflicts, preparing, format_issues })
    }

    fn first_upload_queue(&self, review: &WritebackReview) -> Result<FirstQueue, Error> {
        let operations = Outbox::open(self.store)?.operations(self.source)?;
        let entries =
            review.entries().iter().map(|entry| (entry.note_id, entry)).collect::<HashMap<_, _>>();
        let mut counts = HashMap::new();
        for operation in &operations {
            *counts.entry(operation.note_id).or_insert(0usize) += 1;
        }
        let mut queue = FirstQueue::default();
        for operation in operations {
            let id = operation.note_id;
            if counts[&id] == 1
                && operation.is_preparing_first_create(review.mapping())
                && entries.get(&id).is_some_and(|entry| entry.matches_plain_create(&operation))
            {
                queue.preparing.insert(id, operation);
                continue;
            }
            queue.queued.insert(id);
            if operation.change.notebook_id == review.mapping().notebook_id {
                queue.titles.insert(operation.change.revision.title.trim().to_lowercase(), 1);
            }
        }
        Ok(queue)
    }

    fn first_create_grant(&self, mapping: &Mapping) -> WriteGrant {
        WriteGrant {
            source: self.source.clone(),
            session: self.session.write_session_identity().clone(),
            notebook_id: mapping.notebook_id.clone(),
            api_path: self.session.note_write_path(),
            conditional_edit: None,
            standalone_attachments: false,
            acknowledged_create: Some(AttachmentCapability::Unavailable),
            conditional_move: false,
        }
    }

    /// Merge remains bidirectional even if the initial preview has nothing to upload.
    pub fn first_merge_locked(
        &self,
        plan: &FirstUpload,
        copies: &[NoteId],
        lease: &WriterLease,
    ) -> Result<(), Error> {
        if plan.creates.is_empty() && copies.is_empty() {
            self.validate_first_plan(plan, lease)?;
        } else {
            self.first_upload_locked(plan, copies, lease)?;
        }
        writeback_review::enable_observed_writeback_locked(
            self.store,
            self.catalog,
            self.source,
            plan.mapping(),
            lease,
        )?;
        Ok(())
    }

    fn validate_first_plan(&self, plan: &FirstUpload, lease: &WriterLease) -> Result<(), Error> {
        self.store.require_writer_lease(lease)?;
        self.store.require_activation(&plan.activation)?;
        let inventory = SessionReader::new(self.session).inventory()?;
        if &self.preview_first_upload(&inventory)? != plan {
            return Err(writeback_review::Error::StaleReview.into());
        }
        Ok(())
    }

    /// Never resume an uncertain submission. The fresh review must match before reusing a
    /// single unsubmitted operation for the exact same saved revision.
    pub fn first_upload_locked(
        &self,
        plan: &FirstUpload,
        copies: &[NoteId],
        lease: &WriterLease,
    ) -> Result<(), Error> {
        let selected = plan.selected(copies)?;
        self.validate_first_plan(plan, lease)?;
        let changes = writeback_review::stage_first_creates(
            self.store,
            self.catalog,
            self.source,
            &plan.review,
            &selected,
        )?;
        let queue = Outbox::open(self.store)?;
        let baselines = self.store.baselines(self.source)?;
        let grant = self.first_create_grant(plan.mapping());
        let allowed = [GrantedMapping {
            mapping: plan.mapping(),
            grant: &grant,
            access: MappingAccess::Writable,
        }];
        for (completed, saved) in changes.into_iter().enumerate() {
            if self.control.is_paused() {
                return Err(Error::FirstUploadInterrupted);
            }
            let operation = plan.operation_for(&queue, saved)?;
            let dispatch = WriteDispatch {
                store: self.store,
                catalog: self.catalog,
                source: self.source,
                session: self.session,
                control: self.control,
                lease,
                observe: self.observe.clone(),
                write_permit: Some(WritePermit::FirstCreate {
                    operation_id: operation.id,
                    activation: &plan.activation,
                    lease,
                }),
            };
            match dispatch.dispatch_with_grant(&queue, &allowed, &baselines, &operation)? {
                WriteDispatchOutcome::Advanced(id) if id == operation.id => {}
                WriteDispatchOutcome::LocalPending { reason, .. } => {
                    return Err(Error::FirstUploadPending {
                        completed,
                        title: operation.change.revision.title,
                        reason,
                    });
                }
                _ => return Err(Error::FirstUploadInterrupted),
            }
        }
        Ok(())
    }
}
