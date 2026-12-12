use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use super::{
    Change, ChangeKind, Error, ExpectedReadBack, Observation, Operation, Phase, Reconciliation,
    ReconciliationReason, RemoteDisposition, RemoteRevision, SubmissionExpectation,
    UploadedAttachment,
};

pub(super) fn normalize_new_change(
    previous: Option<&Operation>,
    change: &mut Change,
) -> Result<(), Error> {
    let Some(previous) = previous else { return Ok(()) };
    if change.kind != ChangeKind::Create {
        return Ok(());
    }
    let base = match &previous.phase {
        Phase::Confirmed { remote, content }
            if content.disposition == RemoteDisposition::Active =>
        {
            Some(remote)
        }
        Phase::Confirmed { .. } => None,
        _ if previous.change.kind == ChangeKind::Create
            && previous.change.notebook_id == change.notebook_id =>
        {
            return Ok(());
        }
        _ if snapshot_save(previous.change.kind) => previous.change.base.as_ref(),
        _ => None,
    }
    .filter(|base| base.notebook_id == change.notebook_id)
    .ok_or(Error::InvalidChange)?;
    change.kind = ChangeKind::Edit;
    change.base = Some(base.clone());
    Ok(())
}

pub(super) fn can_merge(
    previous: &Operation,
    change: &Change,
    create_directory: Option<&Path>,
) -> bool {
    let approved_unsent_create = previous.phase == Phase::Preparing
        && previous.change.kind == ChangeKind::Create
        && change.kind == ChangeKind::Create
        && create_directory.is_some()
        && previous.uploaded_attachments.is_empty();
    (previous.phase == Phase::Queued || approved_unsent_create)
        && previous.change.notebook_id == change.notebook_id
        && previous.change.base == change.base
        && snapshot_save(previous.change.kind)
        && snapshot_save(change.kind)
}

pub(super) fn snapshot_save(kind: ChangeKind) -> bool {
    matches!(kind, ChangeKind::Create | ChangeKind::Edit | ChangeKind::Rename)
}

pub(super) fn merge(
    operation: &mut Operation,
    mut newer: Change,
    create_directory: Option<PathBuf>,
) {
    if operation.change.kind == ChangeKind::Edit && newer.kind == ChangeKind::Rename {
        newer.kind = ChangeKind::Edit;
    }
    operation.change = newer;
    operation.create_directory = create_directory;
    operation.phase = Phase::Queued;
}

pub(super) fn begin_attachment(operation: &mut Operation) -> Result<(), Error> {
    let index = operation.uploaded_attachments.len();
    if operation.phase != Phase::Preparing || index >= operation.change.revision.attachments.len() {
        return Err(Error::Transition);
    }
    operation.phase = Phase::UploadingAttachment { index };
    Ok(())
}

pub(super) fn record_attachment(
    operation: &mut Operation,
    index: usize,
    uploaded: UploadedAttachment,
) -> Result<(), Error> {
    let expected = operation.change.revision.attachments.get(index).ok_or(Error::Transition)?;
    if !uploaded.is_valid()
        || uploaded.digest != expected.digest
        || index != operation.uploaded_attachments.len()
    {
        return Err(Error::InvalidChange);
    }
    operation.uploaded_attachments.push(uploaded);
    operation.phase = Phase::Preparing;
    Ok(())
}

pub(super) enum SubmissionMode {
    Separate,
    Atomic,
    ReceiptCreate,
    ReceiptCreateWithAttachments,
}

pub(super) fn begin_submission(
    operation: &mut Operation,
    observed_base: Option<&RemoteRevision>,
    mut expected: ExpectedReadBack,
    mode: SubmissionMode,
) -> Result<(), Error> {
    if operation.phase != Phase::Preparing {
        return Err(Error::Transition);
    }
    expected.canonicalize()?;
    let disposition = if operation.change.kind == ChangeKind::Recycle {
        RemoteDisposition::Recycled
    } else {
        RemoteDisposition::Active
    };
    if expected.notebook_id != operation.change.notebook_id
        || (operation.change.kind != ChangeKind::Move
            && expected.title != operation.change.revision.title)
        || expected.disposition != disposition
        || operation.uploaded_attachments.iter().any(|asset| !expected.attachments.contains(asset))
    {
        return Err(Error::InvalidChange);
    }
    let expected = submission_expectation(operation, expected, mode)?;

    operation.phase = if operation.change.base.as_ref() == observed_base {
        Phase::Submitting { expected }
    } else {
        Phase::BaseChanged
    };
    Ok(())
}

fn submission_expectation(
    operation: &Operation,
    expected: ExpectedReadBack,
    mode: SubmissionMode,
) -> Result<SubmissionExpectation, Error> {
    let requested = &operation.change.revision.attachments;
    let uploaded = &operation.uploaded_attachments;
    match mode {
        SubmissionMode::ReceiptCreate => {
            if operation.change.kind != ChangeKind::Create
                || !requested.is_empty()
                || !uploaded.is_empty()
                || !expected.attachments.is_empty()
            {
                return Err(Error::InvalidChange);
            }
            Ok(SubmissionExpectation::ReceiptCreate(expected))
        }
        SubmissionMode::Separate if requested.len() == uploaded.len() => {
            Ok(SubmissionExpectation::Exact(expected))
        }
        SubmissionMode::ReceiptCreateWithAttachments => {
            if operation.change.kind != ChangeKind::Create
                || requested.is_empty()
                || !uploaded.is_empty()
                || !expected.attachments.is_empty()
            {
                return Err(Error::InvalidChange);
            }
            Ok(SubmissionExpectation::ReceiptCreateWithAttachments {
                retained: expected,
                new_attachment_digests: attachment_digests(requested),
            })
        }
        SubmissionMode::Atomic if uploaded.is_empty() => {
            Ok(SubmissionExpectation::WithAttachments {
                retained: expected,
                new_attachment_digests: attachment_digests(requested),
            })
        }
        _ => Err(Error::Transition),
    }
}

fn attachment_digests(requested: &[super::AttachmentIntent]) -> Vec<String> {
    let mut digests = requested.iter().map(|asset| asset.digest.clone()).collect::<Vec<_>>();
    digests.sort();
    digests
}

pub(super) fn record_response(
    operation: &mut Operation,
    remote: RemoteRevision,
) -> Result<(), Error> {
    let expected = match &operation.phase {
        Phase::Submitting { expected }
        | Phase::NeedsReconciliation {
            pending: Reconciliation::Submission { expected, response: None },
            ..
        } => expected,
        _ => return Err(Error::Transition),
    };
    if !remote.is_valid() || !same_target(operation, expected, &remote) {
        return Err(Error::InvalidChange);
    }
    operation.phase = Phase::AwaitingReadBack { expected: expected.clone(), response: remote };
    Ok(())
}

pub(super) fn interrupt(operation: &mut Operation) -> bool {
    let pending = match &operation.phase {
        Phase::UploadingAttachment { index } => Reconciliation::Attachment { index: *index },
        Phase::Submitting { expected } => {
            Reconciliation::Submission { expected: expected.clone(), response: None }
        }
        Phase::AwaitingReadBack { expected, response } => Reconciliation::Submission {
            expected: expected.clone(),
            response: Some(response.clone()),
        },
        _ => return false,
    };
    let reason = match &pending {
        Reconciliation::Submission { expected, response: None }
            if expected.requires_create_receipt() =>
        {
            ReconciliationReason::UnverifiedCreate
        }
        _ => ReconciliationReason::Interrupted,
    };
    operation.phase = Phase::NeedsReconciliation { pending, reason };
    true
}

pub(super) fn confirm(operation: &mut Operation, mut observed: Observation) -> Result<(), Error> {
    let (expected, response) = pending_submission(&operation.phase).ok_or(Error::Transition)?;
    let uploads = match_readback_content(
        operation,
        expected,
        &mut observed.content,
        &observed.attachment_names,
    )?;
    if !observed.remote.is_valid() {
        return Err(Error::InvalidChange);
    }
    let confirmation = verify_readback_target(operation, expected, response, &observed)
        .and_then(|()| uploads.ok_or(ReconciliationReason::ReadBackMismatch));
    operation.phase = match confirmation {
        Err(reason) => Phase::NeedsReconciliation {
            pending: Reconciliation::Submission {
                expected: expected.clone(),
                response: response.cloned(),
            },
            reason,
        },
        Ok(uploads) => {
            operation.confirmed_atomic_uploads = uploads;
            Phase::Confirmed { remote: observed.remote, content: observed.content }
        }
    };
    Ok(())
}

pub(crate) fn pending_submission(
    phase: &Phase,
) -> Option<(&SubmissionExpectation, Option<&RemoteRevision>)> {
    match phase {
        Phase::AwaitingReadBack { expected, response } => Some((expected, Some(response))),
        Phase::NeedsReconciliation {
            pending: Reconciliation::Submission { expected, response },
            ..
        } => Some((expected, response.as_ref())),
        _ => None,
    }
}

pub(crate) fn verifies_pending_atomic_readback(
    operation: &Operation,
    observed: &Observation,
) -> bool {
    let Some((expected, response)) = pending_submission(&operation.phase) else {
        return false;
    };
    let Some(retained) = expected.retained_attachments() else {
        return false;
    };
    observed.remote.is_valid()
        && verify_readback_target(operation, expected, response, observed).is_ok()
        && matching_submission_uploads(
            operation,
            expected,
            retained,
            &observed.content,
            &observed.attachment_names,
        )
        .is_some()
}

fn match_readback_content(
    operation: &Operation,
    expected: &SubmissionExpectation,
    observed: &mut ExpectedReadBack,
    attachment_names: &BTreeMap<String, String>,
) -> Result<Option<Vec<UploadedAttachment>>, Error> {
    if let Some(retained) = expected.retained_attachments() {
        // Check the raw manifest before canonicalization removes repeated rows.
        let uploads =
            matching_submission_uploads(operation, expected, retained, observed, attachment_names);
        observed.canonicalize()?;
        return Ok(uploads);
    }
    observed.canonicalize()?;
    Ok((expected.snapshot() == observed).then(Vec::new))
}

fn matching_submission_uploads(
    operation: &Operation,
    expected: &SubmissionExpectation,
    retained: &ExpectedReadBack,
    observed: &ExpectedReadBack,
    attachment_names: &BTreeMap<String, String>,
) -> Option<Vec<UploadedAttachment>> {
    let uploads = match_named_atomic_uploads(operation, retained, observed, attachment_names)?;
    if expected.requires_create_receipt()
        && operation.change.revision.attachments.iter().zip(&uploads).any(|(part, uploaded)| {
            part.markdown_targets.is_empty()
                && attachment_names.get(&uploaded.file_id) != Some(&part.name)
        })
    {
        return None;
    }
    Some(uploads)
}

fn verify_readback_target(
    operation: &Operation,
    expected: &SubmissionExpectation,
    response: Option<&RemoteRevision>,
    observed: &Observation,
) -> Result<(), ReconciliationReason> {
    if operation.change.kind == ChangeKind::Create
        && response.is_none()
        && (expected.requires_create_receipt()
            || observed.located_by_operation != Some(operation.id))
    {
        return Err(ReconciliationReason::UnverifiedCreate);
    }
    if !same_target(operation, expected, &observed.remote)
        || response.is_some_and(|response| *response != observed.remote)
        || (response.is_none() && operation.change.base.as_ref() == Some(&observed.remote))
    {
        return Err(ReconciliationReason::ReadBackMismatch);
    }
    Ok(())
}

fn same_target(
    operation: &Operation,
    expected: &SubmissionExpectation,
    revision: &RemoteRevision,
) -> bool {
    revision.notebook_id == expected.snapshot().notebook_id
        && operation.change.base.as_ref().is_none_or(|base| base.object_id == revision.object_id)
}

impl SubmissionExpectation {
    pub(crate) fn requires_create_receipt(&self) -> bool {
        matches!(self, Self::ReceiptCreate(_) | Self::ReceiptCreateWithAttachments { .. })
    }

    fn retained_attachments(&self) -> Option<&ExpectedReadBack> {
        match self {
            Self::WithAttachments { retained, .. }
            | Self::ReceiptCreateWithAttachments { retained, .. } => Some(retained),
            Self::Exact(_) | Self::ReceiptCreate(_) => None,
        }
    }

    fn snapshot(&self) -> &ExpectedReadBack {
        match self {
            Self::Exact(snapshot)
            | Self::ReceiptCreate(snapshot)
            | Self::WithAttachments { retained: snapshot, .. }
            | Self::ReceiptCreateWithAttachments { retained: snapshot, .. } => snapshot,
        }
    }
}

pub(crate) fn matches_atomic_readback(
    operation: &Operation,
    retained: &ExpectedReadBack,
    observed: &ExpectedReadBack,
) -> bool {
    verify_atomic_manifest(operation, retained, observed).is_some()
}

pub(crate) fn matches_named_atomic_readback(
    operation: &Operation,
    retained: &ExpectedReadBack,
    observed: &ExpectedReadBack,
    attachment_names: &BTreeMap<String, String>,
) -> bool {
    match_named_atomic_uploads(operation, retained, observed, attachment_names).is_some()
}

fn match_named_atomic_uploads(
    operation: &Operation,
    retained: &ExpectedReadBack,
    observed: &ExpectedReadBack,
    attachment_names: &BTreeMap<String, String>,
) -> Option<Vec<UploadedAttachment>> {
    verify_atomic_manifest(operation, retained, observed)?.pair_request_parts(attachment_names)
}

struct OrdinaryUploadGroup<'request, 'observation> {
    requests: Vec<(usize, &'request str)>,
    candidates: Vec<&'observation UploadedAttachment>,
}

struct VerifiedAtomicManifest<'request, 'observation> {
    parts: Vec<Option<&'observation UploadedAttachment>>,
    ordinary: Vec<OrdinaryUploadGroup<'request, 'observation>>,
}

impl VerifiedAtomicManifest<'_, '_> {
    fn pair_request_parts(
        mut self,
        attachment_names: &BTreeMap<String, String>,
    ) -> Option<Vec<UploadedAttachment>> {
        for group in self.ordinary {
            group.pair_by_name(attachment_names, &mut self.parts)?;
        }
        self.parts.into_iter().map(|attachment| attachment.cloned()).collect()
    }
}

fn verify_atomic_manifest<'request, 'observation>(
    operation: &'request Operation,
    retained: &ExpectedReadBack,
    observed: &'observation ExpectedReadBack,
) -> Option<VerifiedAtomicManifest<'request, 'observation>> {
    let requested = &operation.change.revision.attachments;
    let candidates = atomic_upload_candidates(retained, observed, requested.len())?;
    let mut inline = HashMap::new();
    let mut ordinary = HashMap::<_, Vec<_>>::new();
    for candidate in candidates {
        if candidate.reference.is_empty() {
            ordinary.entry(candidate.digest.as_str()).or_default().push(candidate);
        } else {
            inline.insert(candidate.reference.as_str(), candidate);
        }
    }
    let mut parts = vec![None; requested.len()];
    let mut ordinary_requests = HashMap::<_, Vec<_>>::new();
    for (index, asset) in requested.iter().enumerate() {
        if asset.markdown_targets.is_empty() {
            ordinary_requests
                .entry(asset.digest.as_str())
                .or_default()
                .push((index, asset.name.as_str()));
            continue;
        }
        let reference = super::inline_attachment_reference(operation.id, index);
        let uploaded = inline.remove(reference.as_str())?;
        if uploaded.digest != asset.digest {
            return None;
        }
        parts[index] = Some(uploaded);
    }
    let ordinary = ordinary_requests
        .into_iter()
        .map(|(digest, requests)| {
            let candidates = ordinary.remove(digest)?;
            (requests.len() == candidates.len())
                .then_some(OrdinaryUploadGroup { requests, candidates })
        })
        .collect::<Option<_>>()?;
    Some(VerifiedAtomicManifest { parts, ordinary })
}

impl<'observation> OrdinaryUploadGroup<'_, 'observation> {
    fn pair_by_name(
        self,
        attachment_names: &BTreeMap<String, String>,
        parts: &mut [Option<&'observation UploadedAttachment>],
    ) -> Option<()> {
        let mut named = HashMap::<_, VecDeque<_>>::new();
        let mut unnamed = Vec::new();
        for candidate in self.candidates {
            if let Some(name) = attachment_names.get(&candidate.file_id) {
                named.entry(name.as_str()).or_default().push_back(candidate);
            } else {
                unnamed.push(candidate);
            }
        }
        let mut remaining = Vec::new();
        for (index, name) in self.requests {
            if let Some(candidate) = named.get_mut(name).and_then(VecDeque::pop_front) {
                parts[index] = Some(candidate);
            } else {
                remaining.push((index, name));
            }
        }
        if remaining.len() != unnamed.len()
            || remaining.windows(2).any(|pair| pair[0].1 != pair[1].1)
        {
            return None;
        }
        for ((index, _), candidate) in remaining.into_iter().zip(unnamed) {
            parts[index] = Some(candidate);
        }
        Some(())
    }
}

fn atomic_upload_candidates<'a>(
    retained: &ExpectedReadBack,
    observed: &'a ExpectedReadBack,
    requested_count: usize,
) -> Option<Vec<&'a UploadedAttachment>> {
    if retained.notebook_id != observed.notebook_id
        || retained.title != observed.title
        || retained.body_digest != observed.body_digest
        || retained.disposition != observed.disposition
    {
        return None;
    }
    let required = retained.attachments.iter().collect::<BTreeSet<_>>();
    let received = observed.attachments.iter().collect::<BTreeSet<_>>();
    if !required.is_subset(&received) {
        return None;
    }
    let mut new_uploads =
        observed.attachments.iter().filter(|asset| !required.contains(asset)).collect::<Vec<_>>();
    if new_uploads.len() != requested_count {
        return None;
    }
    let mut occupied_ids =
        required.iter().map(|asset| asset.file_id.as_str()).collect::<HashSet<_>>();
    let mut occupied_refs =
        required.iter().map(|asset| asset.reference.as_str()).collect::<HashSet<_>>();
    if new_uploads.iter().any(|asset| {
        !occupied_ids.insert(&asset.file_id)
            || (!asset.reference.is_empty() && !occupied_refs.insert(&asset.reference))
    }) {
        return None;
    }
    // File IDs break ties only within equivalent digest and name groups.
    new_uploads.sort_unstable();
    Some(new_uploads)
}

pub(super) fn advance_successor(
    confirmed: &Operation,
    remote: &RemoteRevision,
    successor: &mut Operation,
) {
    if successor.change.base != confirmed.change.base {
        return;
    }
    if confirmed.change.kind == ChangeKind::Recycle
        || (successor.change.kind != ChangeKind::Move
            && successor.change.notebook_id != remote.notebook_id)
    {
        successor.phase = Phase::BaseChanged;
        return;
    }

    successor.change.base = Some(remote.clone());
    if successor.change.kind == ChangeKind::Create {
        successor.change.kind = ChangeKind::Edit;
        successor.create_directory = None;
    }
}
