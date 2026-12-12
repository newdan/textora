use super::{LocalPendingReason, WriteGrant, verified_grants};
use crate::outbox::{ChangeKind, Operation};
use crate::store::Source;
use crate::synology::Session;

/// The operation classes qualified for this authenticated deployment.
pub struct VerifiedWriteCapabilities {
    pub(super) grants: Vec<WriteGrant>,
}

pub fn verified_write_capabilities(
    source: &Source,
    session: &Session,
) -> VerifiedWriteCapabilities {
    VerifiedWriteCapabilities { grants: verified_grants(source, session) }
}

impl VerifiedWriteCapabilities {
    pub fn allows_writeback(&self, notebook_id: &str) -> bool {
        self.grant(notebook_id).is_some()
    }

    pub fn allows_edit(&self, notebook_id: &str) -> bool {
        self.grant(notebook_id).is_some_and(WriteGrant::allows_edit)
    }

    pub fn allows_create(&self, notebook_id: &str) -> bool {
        self.grant(notebook_id).is_some_and(WriteGrant::allows_create)
    }

    pub fn allows_multipart_create(&self, notebook_id: &str) -> bool {
        self.grant(notebook_id).is_some_and(WriteGrant::allows_create_attachments)
    }

    /// Explains capability restrictions separately from permissions, approval, and file checks.
    pub fn blocking_reason(&self, operation: &Operation) -> Option<LocalPendingReason> {
        let change = &operation.change;
        let grant = self.grant(&change.notebook_id);
        match change.kind {
            ChangeKind::Create => {
                let Some(grant) = grant.filter(|grant| grant.allows_create()) else {
                    return Some(LocalPendingReason::CreateCapability);
                };
                (!change.revision.attachments.is_empty() && !grant.allows_create_attachments())
                    .then_some(LocalPendingReason::AttachmentCapability)
            }
            ChangeKind::Edit | ChangeKind::Rename => edit_restriction(grant, operation),
            ChangeKind::Move => {
                let origin = change.base.as_ref().and_then(|base| self.grant(&base.notebook_id));
                (!grant.is_some_and(WriteGrant::allows_move)
                    || !origin.is_some_and(WriteGrant::allows_move))
                .then_some(LocalPendingReason::MoveCapability)
            }
            ChangeKind::Recycle => Some(LocalPendingReason::RecycleCapability),
        }
    }

    fn grant(&self, notebook_id: &str) -> Option<&WriteGrant> {
        self.grants.iter().find(|grant| grant.notebook_id == notebook_id)
    }
}

pub(super) fn edit_restriction(
    grant: Option<&WriteGrant>,
    operation: &Operation,
) -> Option<LocalPendingReason> {
    let Some(grant) = grant.filter(|grant| grant.allows_edit()) else {
        return Some(LocalPendingReason::EditCapability);
    };
    let assets = &operation.change.revision.attachments;
    if !assets.is_empty() && !grant.allows_attachments() {
        return Some(LocalPendingReason::AttachmentCapability);
    }
    (assets.iter().any(|asset| asset.markdown_targets.is_empty())
        && !grant.allows_standalone_attachments())
    .then_some(LocalPendingReason::StandaloneAttachmentCapability)
}
