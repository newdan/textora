use std::collections::{HashMap, HashSet};
use std::io::{self, Write};

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{Attachment, attachment_rows, read_attachments, reported_name};

/// Optional Note Station list metadata used only to decide when to read fresh detail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentManifestHint(Vec<AttachmentHint>);

#[derive(Debug, Clone, PartialEq, Eq)]
struct AttachmentHint {
    attachment: Attachment,
    has_name: bool,
    has_reference: bool,
}

pub(crate) struct ArchiveEvidence<'a> {
    size: Option<u64>,
    sha256: Option<&'a str>,
    md5: Option<&'a str>,
}

pub(crate) struct ArchiveDigests {
    sha256: Option<Sha256>,
    md5: Option<md5::Context>,
}

impl ArchiveEvidence<'_> {
    fn is_empty(&self) -> bool {
        self.size.is_none() && self.sha256.is_none() && self.md5.is_none()
    }

    pub(crate) fn matches(
        self,
        archived_size: u64,
        copy: impl FnOnce(&mut ArchiveDigests) -> bool,
    ) -> bool {
        if self.size.is_some_and(|expected| expected != archived_size) {
            return false;
        }
        if self.sha256.is_none() && self.md5.is_none() {
            return true;
        }
        let mut actual = ArchiveDigests {
            sha256: self.sha256.map(|_| Sha256::new()),
            md5: self.md5.map(|_| md5::Context::new()),
        };
        copy(&mut actual)
            && self
                .sha256
                .zip(actual.sha256)
                .is_none_or(|(expected, digest)| expected == format!("{:x}", digest.finalize()))
            && self
                .md5
                .zip(actual.md5)
                .is_none_or(|(expected, digest)| expected == format!("{:x}", digest.finalize()))
    }
}

impl Write for ArchiveDigests {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if let Some(digest) = &mut self.sha256 {
            digest.update(bytes);
        }
        if let Some(digest) = &mut self.md5 {
            digest.consume(bytes);
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl AttachmentManifestHint {
    pub(super) fn from_listing(row: &Value) -> Option<Self> {
        let primary = row.get("attachment").filter(|value| !value.is_null());
        let alternate = row.get("attachments").filter(|value| !value.is_null());
        let manifest = Self::read(primary.or(alternate)?)?;
        if primary.is_some()
            && alternate.is_some_and(|alternate| Self::read(alternate).as_ref() != Some(&manifest))
        {
            return None;
        }
        Some(manifest)
    }

    fn read(manifest: &Value) -> Option<Self> {
        if !manifest.is_array() && !manifest.is_object() {
            return None;
        }
        let mut entries = attachment_rows(Some(manifest))
            .ok()?
            .into_iter()
            .map(|(file_id, row)| {
                Some(AttachmentHint {
                    attachment: Attachment::read(file_id, row).ok()?,
                    has_name: reported_name(row).is_some(),
                    has_reference: row.get("ref").is_some_and(Value::is_string),
                })
            })
            .collect::<Option<Vec<_>>>()?;
        entries.sort_unstable_by(|left, right| {
            (&left.attachment.file_id, &left.attachment.reference)
                .cmp(&(&right.attachment.file_id, &right.attachment.reference))
        });
        if entries.windows(2).any(|entries| {
            let [left, right] = entries else { return false };
            left.attachment.file_id == right.attachment.file_id
                && (!left.has_reference
                    || !right.has_reference
                    || left.attachment.reference == right.attachment.reference)
        }) {
            return None;
        }
        Some(Self(entries))
    }

    pub(crate) fn matches_confirmed(
        &self,
        confirmed: &Value,
        mut verify_archive: impl FnMut(usize, ArchiveEvidence<'_>) -> bool,
    ) -> bool {
        let Ok(confirmed) = read_attachments(confirmed) else { return false };
        if self.0.len() != confirmed.len() {
            return false;
        }
        let by_file = attachments_by_file(&confirmed);
        let mut matched = HashSet::new();
        self.0.iter().all(|hint| {
            by_file.get(hint.attachment.file_id.as_str()).is_some_and(|(resource, candidates)| {
                candidates.iter().any(|attachment| {
                    hint.matches(attachment, |evidence| verify_archive(*resource, evidence))
                        && matched
                            .insert((attachment.file_id.as_str(), attachment.reference.as_str()))
                })
            })
        })
    }

    pub(crate) fn matches_new_archive(
        &self,
        confirmed: &Value,
        mut verify_archive: impl FnMut(usize, ArchiveEvidence<'_>) -> bool,
    ) -> bool {
        if !self.0.iter().any(|row| row.attachment.sha256.is_some() || row.attachment.md5.is_some())
        {
            return true;
        }
        let Ok(confirmed) = read_attachments(confirmed) else { return false };
        let by_file = attachments_by_file(&confirmed);
        self.0.iter().all(|hint| {
            let Some((resource, candidates)) = by_file.get(hint.attachment.file_id.as_str()) else {
                return true;
            };
            candidates.iter().filter(|actual| hint.matches_identity(actual)).all(|actual| {
                let mut evidence = hint.missing_evidence(actual);
                evidence.size = None;
                evidence.is_empty() || verify_archive(*resource, evidence)
            })
        })
    }
}

fn attachments_by_file(attachments: &[Attachment]) -> HashMap<&str, (usize, Vec<&Attachment>)> {
    let mut indexed = HashMap::new();
    for attachment in attachments {
        let next_resource = indexed.len();
        let (_, candidates) = indexed
            .entry(attachment.file_id.as_str())
            .or_insert_with(|| (next_resource, Vec::new()));
        candidates.push(attachment);
    }
    indexed
}

impl AttachmentHint {
    fn matches(
        &self,
        actual: &Attachment,
        verify_archive: impl FnOnce(ArchiveEvidence<'_>) -> bool,
    ) -> bool {
        let listed = &self.attachment;
        let matched = self.matches_identity(actual)
            && listed.size.zip(actual.size).is_none_or(|(listed, actual)| listed == actual)
            && listed
                .sha256
                .as_ref()
                .zip(actual.sha256.as_ref())
                .is_none_or(|(listed, actual)| listed == actual)
            && listed
                .md5
                .as_ref()
                .zip(actual.md5.as_ref())
                .is_none_or(|(listed, actual)| listed == actual);
        let evidence = self.missing_evidence(actual);
        matched && (evidence.is_empty() || verify_archive(evidence))
    }

    fn matches_identity(&self, actual: &Attachment) -> bool {
        (!self.has_name || self.attachment.name == actual.name)
            && (!self.has_reference || self.attachment.reference == actual.reference)
    }

    fn missing_evidence(&self, actual: &Attachment) -> ArchiveEvidence<'_> {
        let listed = &self.attachment;
        ArchiveEvidence {
            size: listed.size.filter(|_| actual.size.is_none()),
            sha256: listed.sha256.as_deref().filter(|_| actual.sha256.is_none()),
            md5: listed.md5.as_deref().filter(|_| actual.md5.is_none()),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::AttachmentManifestHint;

    #[test]
    fn optional_list_hints_preserve_absence_and_read_either_manifest_field() {
        for listing in [
            json!({}),
            json!({"attachment": null}),
            json!({"attachment": true}),
            json!({"attachment": [], "attachments": [{"file_id": "file"}]}),
            json!({"attachment": [{"file_id": "file"}, {"file_id": "file"}]}),
        ] {
            assert!(AttachmentManifestHint::from_listing(&listing).is_none());
        }
        let empty =
            AttachmentManifestHint::from_listing(&json!({"attachments": []})).expect("明确为空");
        assert!(empty.matches_confirmed(&json!({}), |_, _| panic!("空清单无须读归档")));
        assert!(
            !empty.matches_confirmed(&json!({"attachment": [{"file_id": "file"}]}), |_, _| panic!(
                "附件清单变化无须读归档"
            ))
        );
    }

    #[test]
    fn a_list_manifest_compares_reported_fields_without_requiring_the_same_order() {
        let hint = AttachmentManifestHint::from_listing(&json!({
            "attachments": [
                {"file_id": "second"},
                {"file_id": "first", "size": "12", "ref": "image"}
            ]
        }))
        .expect("列表字段可解码");
        assert!(hint.matches_confirmed(
            &json!({"attachment": {
                "first": {"name": "图.png", "size": 12, "ref": "image"},
                "second": {"name": "报告.pdf", "size": 50}
            }}),
            |_, _| panic!("详情已提供用于比较的字段")
        ));
        assert!(!hint.matches_confirmed(
            &json!({"attachment": [{"file_id": "first", "size": 12, "ref": "other"},
                                  {"file_id": "second"}]}),
            |_, _| panic!("引用不同无须读归档")
        ));
    }
}
