use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    APP_API, ApiCapability, Call, CompoundRoute, DISCOVER, ENTRY_CGI, Error, ErrorKind,
    JSON_QUERY_PATH, Session, SidFormat, decode_envelope, decode_json,
};

const NOTE_STATION_RELEASE: &str = "Note Station release probe";
const DSM_RELEASE: &str = "DSM release probe";
const DSM_INFO_API: &str = "SYNO.DSM.Info";
const PREFERRED_INFO_VERSION: u16 = 2;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReleaseEvidence {
    pub(crate) note_station_build: u64,
    pub(crate) dsm_version: String,
}

impl Session {
    pub(crate) fn write_release_evidence(&self, refresh: bool) -> Result<ReleaseEvidence, Error> {
        let mut saved = self.release_evidence.lock().unwrap_or_else(|error| error.into_inner());
        if !refresh && let Some(evidence) = saved.as_ref() {
            return evidence.clone();
        }
        let evidence = self.probe_release_evidence();
        *saved = Some(evidence.clone());
        evidence
    }

    fn probe_release_evidence(&self) -> Result<ReleaseEvidence, Error> {
        parse_releases(&self.note_station_release()?, &self.dsm_release()?)
    }

    fn note_station_release(&self) -> Result<Value, Error> {
        let capability = &self.capabilities.app;
        let supported = capability.minimum_version..=capability.maximum_version;
        let version = if supported.contains(&PREFERRED_INFO_VERSION) {
            PREFERRED_INFO_VERSION
        } else {
            capability.selected_version
        };
        let app = Call::new(APP_API, version, "get", NOTE_STATION_RELEASE);
        let request = json!([{"api": app.api, "version": app.version, "method": app.method}]);
        self.compound(&[app], &request, CompoundRoute::Startup)?
            .pop()
            .ok_or_else(|| Error::protocol(app.operation, "missing release probe"))?
    }

    fn dsm_release(&self) -> Result<Value, Error> {
        let response =
            self.client.send(JSON_QUERY_PATH, DISCOVER, &[("query", DSM_INFO_API)], None)?;
        let registry = decode_envelope(decode_json(response, DISCOVER)?, DISCOVER)?;
        let capability = ApiCapability::read(
            &registry,
            DSM_INFO_API,
            1..=PREFERRED_INFO_VERSION,
            PREFERRED_INFO_VERSION,
            ENTRY_CGI,
        )?;
        if !capability.advertised {
            return Err(Error::new(ErrorKind::ApiUnavailable, DSM_RELEASE, "API not advertised"));
        }
        let call = Call::new(DSM_INFO_API, capability.selected_version, "getinfo", DSM_RELEASE);
        self.json_request(&capability.routed_path(DSM_INFO_API), call, &[], SidFormat::Plain)
    }
}

fn parse_releases(note_station: &Value, dsm: &Value) -> Result<ReleaseEvidence, Error> {
    let note_station_build = note_station
        .pointer("/version/build")
        .and_then(build_number)
        .ok_or_else(|| Error::protocol(NOTE_STATION_RELEASE, "invalid package build"))?;
    let dsm_build = dsm
        .get("version")
        .and_then(build_number)
        .ok_or_else(|| Error::protocol(DSM_RELEASE, "missing DSM build"))?;
    let dsm_version = dsm
        .get("version_string")
        .and_then(Value::as_str)
        .and_then(|version| verified_dsm_version(version, dsm_build))
        .ok_or_else(|| Error::protocol(DSM_RELEASE, "inconsistent DSM version and build"))?;
    Ok(ReleaseEvidence { note_station_build, dsm_version: dsm_version.into() })
}

fn build_number(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok()).filter(|number| *number > 0)
}

fn verified_dsm_version(version: &str, expected_build: u64) -> Option<&str> {
    let version = version.trim();
    let version = version.strip_prefix("DSM ").unwrap_or(version);
    let (release, update) = version
        .split_once(" Update ")
        .map_or((version, None), |(release, update)| (release, Some(update)));
    let (components, build) = release.split_once('-')?;
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    if !digits(build)
        || build.parse::<u64>().ok() != Some(expected_build)
        || !(2..=3).contains(&components.split('.').count())
        || !components.split('.').all(digits)
        || update.is_some_and(|update| !digits(update))
    {
        return None;
    }
    Some(version)
}

#[test]
fn release_evidence_requires_a_consistent_build_and_excludes_other_fields() {
    let note_station =
        json!({"version": {"major": 2, "minor": 6, "build": 3938}, "user": "private"});
    let dsm = json!({"version": 90080, "version_string": "DSM 7.4.1-90080 Update 1", "serial": "private"});
    let release = parse_releases(&note_station, &dsm).expect("版本字段与构建号应相符");
    assert_eq!(release.note_station_build, 3938);
    assert_eq!(release.dsm_version, "7.4.1-90080 Update 1");

    let inconsistent = json!({"version": 90081, "version_string": "DSM 7.4.1-90080"});
    let unexpected_text = json!({"version": 90080, "version_string": "DSM 7.4-90080 (private)"});
    assert!(parse_releases(&note_station, &inconsistent).is_err());
    assert!(parse_releases(&note_station, &unexpected_text).is_err());
    assert!(parse_releases(&json!({"version": {"build": "private"}}), &dsm).is_err());
}
