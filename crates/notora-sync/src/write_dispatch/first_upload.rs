//! One confirmation covers only new, unbound root notes in this inventory.
use super::*;
use crate::engine::{Disposition, Inventory, Listing};
use crate::outbox::MappingApproval;
use crate::writeback_review::{self, ReviewEntry, WritebackReview};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirstUpload {
    activation: store::SourceActivation,
    review: WritebackReview,
    remote: Vec<Listing>,
    creates: Vec<NoteId>,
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

    pub fn skipped_count(&self) -> usize {
        self.review.entries().len() - self.creates.len() - self.conflicts.len()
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
        let review =
            writeback_review::preview(self.store, self.catalog, self.source, &mapping.notebook_id)?;
        let mut remote = inventory
            .listings
            .iter()
            .filter(|note| note.notebook_id == mapping.notebook_id)
            .cloned()
            .collect::<Vec<_>>();
        remote.sort_by(|left, right| left.object_id.cmp(&right.object_id));
        let mut titles = std::collections::HashMap::new();
        let mut queued = HashSet::new();
        for operation in Outbox::open(self.store)?.operations(self.source)? {
            queued.insert(operation.note_id);
            if operation.change.notebook_id == mapping.notebook_id {
                titles.insert(operation.change.revision.title.trim().to_lowercase(), 1usize);
            }
        }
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
        let mut creates = Vec::new();
        let mut conflicts = Vec::new();
        for entry in review.entries().iter().filter(|entry| {
            entry.is_plain_create()
                && !entry.title.trim().is_empty()
                && entry.relative_path.components().count() == 1
                && !queued.contains(&entry.note_id)
        }) {
            if titles[&entry.title.trim().to_lowercase()] > 1 {
                conflicts.push(entry.clone());
            } else {
                creates.push(entry.note_id);
            }
        }
        Ok(FirstUpload { activation, review, remote, creates, conflicts })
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

    pub fn first_upload_locked(
        &self,
        plan: &FirstUpload,
        copies: &[NoteId],
        lease: &WriterLease,
    ) -> Result<(), Error> {
        self.store.require_writer_lease(lease)?;
        self.store.require_activation(&plan.activation)?;
        let selected = plan.selected(copies)?;
        let inventory = SessionReader::new(self.session).inventory()?;
        if &self.preview_first_upload(&inventory)? != plan {
            return Err(writeback_review::Error::StaleReview.into());
        }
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
        for (note_id, change) in changes {
            if self.control.is_paused() {
                return Err(Error::FirstUploadInterrupted);
            }
            let operation = queue.enqueue_approved(
                self.source,
                note_id,
                change,
                Some(MappingApproval::FirstCreate(plan.mapping())),
                None,
            )?;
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
            if dispatch.dispatch_with_grant(&queue, &allowed, &baselines, &operation)?
                != WriteDispatchOutcome::Advanced(operation.id)
            {
                return Err(Error::FirstUploadInterrupted);
            }
        }
        Ok(())
    }
}
