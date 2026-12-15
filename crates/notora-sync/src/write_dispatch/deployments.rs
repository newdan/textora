//! Build or device-local release evidence for a verified NAS deployment and notebook.

use std::collections::HashSet;
use std::path::Path;
use std::sync::OnceLock;

use serde::Deserialize;

use super::{AttachmentCapability, Source, WRITE_API_VERSION, WriteGrant};
use crate::synology::{Error, ReleaseEvidence, Session};

pub(super) const FORMAT: u8 = 2;
const FINGERPRINT_CONTEXT: &str = "Textora Notora Note Station write deployment v1";
const LOCAL_MANIFEST: &str = "local-verified-write-deployments.json";
const MANIFEST: Option<&str> = option_env!("NOTORA_VERIFIED_WRITE_DEPLOYMENTS");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeploymentManifest {
    format: u8,
    deployments: Vec<VerifiedDeployment>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct VerifiedDeployment {
    notebook_id: String,
    fingerprint: String,
    release: ReleaseEvidence,
    scope: VerifiedScope,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum VerifiedScope {
    AcknowledgedPlainCreate,
    AcknowledgedMultipartCreate,
    #[serde(rename = "version_checked_edits_and_multipart_create")]
    VersionCheckedEdits,
}

pub(super) fn release_deployments() -> &'static [VerifiedDeployment] {
    static DEPLOYMENTS: OnceLock<Vec<VerifiedDeployment>> = OnceLock::new();
    DEPLOYMENTS.get_or_init(|| {
        let Some(home) = std::env::home_dir().filter(|home| home.is_absolute()) else {
            return parse_deployments(MANIFEST);
        };
        load_deployments(MANIFEST, &home.join(".config/notora"))
    })
}

pub(super) fn load_deployments(encoded: Option<&str>, profile: &Path) -> Vec<VerifiedDeployment> {
    // An explicit build restriction always takes precedence, even if malformed.
    if encoded.is_some() {
        return parse_deployments(encoded);
    }
    let path = profile.join(LOCAL_MANIFEST);
    if !path.symlink_metadata().is_ok_and(|metadata| metadata.is_file()) {
        return Vec::new();
    }
    parse_deployments(std::fs::read_to_string(path).ok().as_deref())
}

pub(super) fn parse_deployments(encoded: Option<&str>) -> Vec<VerifiedDeployment> {
    let Some(manifest) =
        encoded.and_then(|json| serde_json::from_str::<DeploymentManifest>(json).ok())
    else {
        return Vec::new();
    };
    if manifest.format != FORMAT {
        return Vec::new();
    }
    let mut fingerprints = HashSet::new();
    for entry in &manifest.deployments {
        if entry.notebook_id.trim().is_empty()
            || entry.notebook_id.chars().any(char::is_control)
            || entry.release.dsm_version.trim().is_empty()
            || entry.release.note_station_build == 0
            || !blake3::Hash::from_hex(&entry.fingerprint)
                .is_ok_and(|digest| fingerprints.insert(digest))
        {
            return Vec::new();
        }
    }
    manifest.deployments
}

pub(super) fn deployment_fingerprint(
    source: &Source,
    session: &Session,
    notebook: &str,
) -> blake3::Hash {
    let mut hash = blake3::Hasher::new_derive_key(FINGERPRINT_CONTEXT);
    let path = session.note_write_path();
    for field in [&source.server, &source.account, notebook, path.as_str()] {
        hash.update(&(field.len() as u64).to_be_bytes());
        hash.update(field.as_bytes());
    }
    let api = &session.capabilities().note;
    for version in
        [api.minimum_version, api.maximum_version, api.selected_version, WRITE_API_VERSION]
    {
        hash.update(&version.to_be_bytes());
    }
    hash.finalize()
}

pub(super) fn grants_for_deployments(
    source: &Source,
    session: &Session,
    deployments: &[VerifiedDeployment],
    read_release: impl FnOnce() -> Result<ReleaseEvidence, Error>,
) -> Vec<WriteGrant> {
    let api = &session.capabilities().note;
    if !session.matches_write_source(source)
        || !api.advertised
        || !(api.minimum_version..=api.maximum_version).contains(&WRITE_API_VERSION)
    {
        return Vec::new();
    }
    let mut matching = deployments
        .iter()
        .filter(|entry| {
            blake3::Hash::from_hex(&entry.fingerprint).is_ok_and(|expected| {
                expected == deployment_fingerprint(source, session, &entry.notebook_id)
            })
        })
        .peekable();
    if matching.peek().is_none() {
        return Vec::new();
    }
    let Ok(release) = read_release() else {
        return Vec::new();
    };
    let path = session.note_write_path();
    matching
        .filter(|entry| entry.release == release)
        .map(|entry| {
            let creation = match entry.scope {
                VerifiedScope::AcknowledgedPlainCreate => AttachmentCapability::Unavailable,
                VerifiedScope::AcknowledgedMultipartCreate | VerifiedScope::VersionCheckedEdits => {
                    AttachmentCapability::Atomic
                }
            };
            WriteGrant {
                source: source.clone(),
                session: session.write_session_identity().clone(),
                notebook_id: entry.notebook_id.clone(),
                api_path: path.clone(),
                conditional_edit: matches!(entry.scope, VerifiedScope::VersionCheckedEdits)
                    .then_some(AttachmentCapability::Atomic),
                standalone_attachments: matches!(entry.scope, VerifiedScope::VersionCheckedEdits),
                acknowledged_create: Some(creation),
                conditional_move: false,
            }
        })
        .collect()
}
