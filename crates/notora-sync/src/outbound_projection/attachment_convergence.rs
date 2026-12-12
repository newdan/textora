use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::engine::{AttachmentGuard, Baseline, LocalAttachmentAlias};
use crate::outbox::UploadedAttachment;
use crate::store::Store;
use crate::synology::{read_attachment_names, read_attachments};
use crate::writeback_review::files::allowed_attachment_path;

use super::{Manifest, SavedPaths};

/// Preserve the previously confirmed manifest and bind newly identified originals.
pub(crate) fn equivalent_attachment_aliases(
    store: &Store,
    mapped_directory: &Path,
    base: &Baseline,
    target: &Baseline,
    markdown: &str,
    guards: &[AttachmentGuard],
) -> Option<Vec<LocalAttachmentAlias>> {
    let previous = archived_attachments(store, base)?;
    let current = archived_attachments(store, target)?;
    let mut candidates = matchable_additions(&previous, &current)?;
    let paths = SavedPaths::parse(&target.relative_path, markdown);
    let images: BTreeSet<_> = paths.images.values().map(|path| path.as_path()).collect();
    let files: BTreeSet<_> = paths.links.values().map(|path| path.as_path()).collect();
    let confirmed: BTreeMap<_, _> = target
        .local_attachment_aliases
        .iter()
        .enumerate()
        .map(|(index, alias)| (alias.local_path.as_path(), index))
        .collect();
    let mut aliases = target.local_attachment_aliases.clone();
    for guard in guards {
        let path = guard.relative_path.as_path();
        let existing = confirmed.get(path).copied();
        if existing.is_some_and(|index| {
            guard.digest.as_deref().is_none_or(|digest| digest == aliases[index].digest)
        }) {
            continue;
        }
        if !allowed_attachment_path(mapped_directory, &target.relative_path, path) {
            return None;
        }
        let image = images.contains(path);
        if !image && !files.contains(path) {
            return None;
        }
        let key = (path.file_name()?.to_str()?, guard.digest.as_deref()?, image);
        let matched = candidates.remove(&key)?;
        let alias = LocalAttachmentAlias {
            local_path: guard.relative_path.clone(),
            digest: matched.digest.clone(),
            remote_reference: matched.reference.clone(),
            remote_file_id: matched.file_id.clone(),
        };
        if let Some(index) = existing {
            aliases[index] = alias;
        } else {
            aliases.push(alias);
        }
    }
    candidates.is_empty().then_some(aliases)
}

type AttachmentKey<'a> = (&'a str, &'a str, bool);

fn matchable_additions<'a>(
    previous: &'a BTreeSet<ArchivedAttachment>,
    current: &'a BTreeSet<ArchivedAttachment>,
) -> Option<BTreeMap<AttachmentKey<'a>, &'a UploadedAttachment>> {
    if !previous.is_subset(current) {
        return None;
    }
    let mut accounted_for: BTreeSet<_> =
        previous.iter().map(|entry| &entry.identity.file_id).collect();
    let mut candidates = BTreeMap::new();
    for entry in current.difference(previous) {
        let name = entry.reported_name.as_deref()?;
        let key = (name, entry.identity.digest.as_str(), !entry.identity.reference.is_empty());
        if !accounted_for.insert(&entry.identity.file_id)
            || candidates.insert(key, &entry.identity).is_some()
        {
            return None;
        }
    }
    Some(candidates)
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
struct ArchivedAttachment {
    identity: UploadedAttachment,
    name: String,
    content_type: Option<String>,
    reported_name: Option<String>,
}

fn archived_attachments(
    store: &Store,
    baseline: &Baseline,
) -> Option<BTreeSet<ArchivedAttachment>> {
    if baseline.resources.is_empty() {
        return Some(BTreeSet::new());
    }
    let metadata = serde_json::from_slice(&store.object(&baseline.metadata).ok()?).ok()?;
    let mut attachments = read_attachments(&metadata).ok()?;
    let names = read_attachment_names(&metadata).ok()?;
    let manifest = Manifest::from_attachments(&attachments, baseline).ok()?;
    attachments.sort_unstable_by(|left, right| {
        (&left.file_id, &left.reference).cmp(&(&right.file_id, &right.reference))
    });
    if attachments.len() != manifest.retained.len() {
        return None;
    }
    attachments
        .into_iter()
        .zip(manifest.retained)
        .map(|(attachment, identity)| {
            if attachment.file_id != identity.file_id || attachment.reference != identity.reference
            {
                return None;
            }
            let reported_name = names.get(&identity.file_id).cloned();
            Some(ArchivedAttachment {
                identity,
                name: attachment.name,
                content_type: attachment.content_type,
                reported_name,
            })
        })
        .collect()
}
