use std::sync::{Arc, Mutex};
use std::time::Instant;

use reqwest::blocking::Response;
use reqwest::header::HeaderValue;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::{
    AUTH_CGI, Call, Client, DiagnosticCount, DiagnosticOperation, DiagnosticSnapshot, ENTRY_CGI,
    Error, ErrorKind, JSON_QUERY_PATH, decode_envelope, decode_json, required_string,
};

#[path = "release_probe.rs"]
mod release_probe;
pub(crate) use release_probe::ReleaseEvidence;
#[path = "write_exchange.rs"]
pub(super) mod write_exchange;

const AUTH_API: &str = "SYNO.API.Auth";
const DISCOVERY_API: &str = "SYNO.API.Info";
const ENTRY_API: &str = "SYNO.Entry.Request";
const APP_API: &str = "SYNO.NoteStation.Info";
pub(super) const NOTEBOOK_API: &str = "SYNO.NoteStation.Notebook";
pub(super) const NOTE_API: &str = "SYNO.NoteStation.Note";

const DISCOVER: Call = Call::new(DISCOVERY_API, 1, "query", "DSM API discovery");
const LOGIN_OPERATION: &str = "DSM login";
const DISCOVERY_NAMES: &str = "SYNO.API.Auth,SYNO.Entry.Request,SYNO.NoteStation.Info,SYNO.NoteStation.Notebook,SYNO.NoteStation.Note";
const SESSION_NAME: &str = "notestation";
const MIN_AUTH_VERSION: u16 = 3;
const PREFERRED_AUTH_VERSION: u16 = 6;
const MAX_AUTH_VERSION: u16 = 7;
const TOKEN_AUTH_VERSION: u16 = 6;
const OTP_REQUIRED: i64 = 403;
const OTP_INVALID: i64 = 404;
const OTP_ENFORCED: i64 = 406;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiCapability {
    pub path: String,
    pub minimum_version: u16,
    pub maximum_version: u16,
    pub selected_version: u16,
    pub advertised: bool,
}

impl ApiCapability {
    fn read(
        registry: &Value,
        api: &str,
        supported: std::ops::RangeInclusive<u16>,
        preferred: u16,
        established_path: &str,
    ) -> Result<Self, Error> {
        let Some(record) = registry.get(api) else {
            return Ok(Self {
                path: established_path.into(),
                minimum_version: *supported.start(),
                maximum_version: *supported.end(),
                selected_version: preferred,
                advertised: false,
            });
        };
        let invalid = || Error::protocol(DISCOVER.operation, "invalid advertised API version");
        let minimum_version = record
            .get("minVersion")
            .map_or(Ok(1), |value| version_number(value).ok_or_else(invalid))?;
        let maximum_version =
            record.get("maxVersion").and_then(version_number).ok_or_else(invalid)?;
        let first = minimum_version.max(*supported.start());
        let last = maximum_version.min(*supported.end());
        if last < first {
            return Err(Error::new(
                ErrorKind::ApiUnavailable,
                DISCOVER.operation,
                "no compatible API version",
            ));
        }
        Ok(Self {
            path: safe_api_path(&required_string(record, "path", DISCOVER.operation)?)?,
            minimum_version,
            maximum_version,
            selected_version: preferred.clamp(first, last),
            advertised: true,
        })
    }

    pub(super) fn routed_path(&self, api: &'static str) -> String {
        if self.path == ENTRY_CGI { format!("{ENTRY_CGI}/{api}") } else { self.path.clone() }
    }
}

fn version_number(value: &Value) -> Option<u16> {
    u16::try_from(value.as_u64()?).ok().filter(|version| *version > 0)
}

fn safe_api_path(path: &str) -> Result<String, Error> {
    let path =
        path.strip_prefix("/webapi/").or_else(|| path.strip_prefix("webapi/")).unwrap_or(path);
    if path.split('/').any(|component| {
        component.is_empty()
            || component == "."
            || component == ".."
            || !component.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    }) {
        return Err(Error::protocol(
            DISCOVER.operation,
            "API path must stay under the DSM Web API",
        ));
    }
    Ok(path.to_owned())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capabilities {
    pub auth: ApiCapability,
    pub compound: ApiCapability,
    pub app: ApiCapability,
    pub notebook: ApiCapability,
    pub note: ApiCapability,
}

impl Capabilities {
    fn read(registry: &Value) -> Result<Self, Error> {
        let auth = ApiCapability::read(
            registry,
            AUTH_API,
            MIN_AUTH_VERSION..=MAX_AUTH_VERSION,
            PREFERRED_AUTH_VERSION,
            AUTH_CGI,
        )?;
        if !auth.advertised {
            return Err(Error::new(
                ErrorKind::ApiUnavailable,
                DISCOVER.operation,
                "DSM login API was not advertised",
            ));
        }
        Ok(Self {
            auth,
            compound: ApiCapability::read(registry, ENTRY_API, 1..=1, 1, ENTRY_CGI)?,
            app: ApiCapability::read(registry, APP_API, 1..=1, 1, ENTRY_CGI)?,
            notebook: ApiCapability::read(registry, NOTEBOOK_API, 2..=2, 2, ENTRY_CGI)?,
            note: ApiCapability::read(registry, NOTE_API, 2..=3, 2, ENTRY_CGI)?,
        })
    }
}

#[derive(Debug)]
pub enum LoginOutcome {
    Authenticated(Session),
    NeedsOtp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessDiagnostics {
    pub application: Result<(), Error>,
    pub notebooks: Result<(), Error>,
}

pub struct Session {
    client: Client,
    capabilities: Box<Capabilities>,
    login_path: String,
    authenticated_account: String,
    sid: Zeroizing<String>,
    token: Option<Zeroizing<String>>,
    release_evidence: Box<Mutex<Option<Result<ReleaseEvidence, Error>>>>,
    pub(super) identity: Arc<()>,
    #[cfg(test)]
    pub(super) discard_create_reply: std::sync::atomic::AtomicBool,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Session").finish_non_exhaustive()
    }
}

impl Client {
    pub fn login(
        &self,
        account: &str,
        password: &str,
        otp: Option<&str>,
    ) -> Result<LoginOutcome, Error> {
        let discovery = self.observe(DiagnosticOperation::Discovery, || self.discover(), |_| None);
        self.diagnostics.set_capabilities(discovery.as_ref().ok());
        let capabilities = discovery?;
        let call =
            Call::new(AUTH_API, capabilities.auth.selected_version, "login", LOGIN_OPERATION);
        let mut fields = vec![
            ("account", account),
            ("passwd", password),
            ("session", SESSION_NAME),
            ("format", "sid"),
        ];
        let otp = otp.filter(|otp| !otp.is_empty());
        if let Some(otp) = otp {
            fields.push(("otp_code", otp));
        }
        if call.version >= TOKEN_AUTH_VERSION {
            fields.push(("enable_syno_token", "yes"));
        }

        let mut path = AUTH_CGI;
        let mut result = self.login_at(path, call, &fields, &capabilities, account);
        if capabilities.auth.path != path && result.as_ref().is_err_and(auth_endpoint_unavailable) {
            path = &capabilities.auth.path;
            result = self.login_at(path, call, &fields, &capabilities, account);
        }
        match result {
            Ok(session) => Ok(LoginOutcome::Authenticated(session)),
            Err(error)
                if otp.is_none()
                    && error.is_verification_code_rejected()
                    && matches!(error.code(), Some(OTP_REQUIRED | OTP_ENFORCED)) =>
            {
                Ok(LoginOutcome::NeedsOtp)
            }
            Err(error) if error.is_verification_code_rejected() => {
                Err(Error { reason: "DSM did not accept the verification code", ..error })
            }
            Err(error) => Err(error),
        }
    }

    fn discover(&self) -> Result<Capabilities, Error> {
        let response = self.send(JSON_QUERY_PATH, DISCOVER, &[("query", DISCOVERY_NAMES)], None)?;
        Capabilities::read(&decode_envelope(decode_json(response, DISCOVER)?, DISCOVER)?)
    }

    fn login_at(
        &self,
        path: &str,
        call: Call,
        fields: &[(&str, &str)],
        capabilities: &Capabilities,
        account: &str,
    ) -> Result<Session, Error> {
        self.observe(
            DiagnosticOperation::Login,
            || {
                let response = self.send(path, call, fields, None)?;
                let auth = decode_envelope(decode_json(response, call)?, call)?;
                Session::new(self.clone(), path.into(), capabilities.clone(), account.into(), auth)
            },
            |_| None,
        )
    }
}

fn auth_endpoint_unavailable(error: &Error) -> bool {
    error.kind() == ErrorKind::ApiUnavailable
        || (error.kind() == ErrorKind::Http && error.code() == Some(404))
}

impl Error {
    pub fn is_verification_code_rejected(&self) -> bool {
        self.kind() == ErrorKind::CredentialsRejected
            && self.operation() == LOGIN_OPERATION
            && matches!(self.code(), Some(OTP_REQUIRED | OTP_INVALID | OTP_ENFORCED))
    }
}

impl Session {
    fn new(
        client: Client,
        login_path: String,
        capabilities: Capabilities,
        authenticated_account: String,
        auth: Value,
    ) -> Result<Self, Error> {
        let sid = Zeroizing::new(required_string(&auth, "sid", LOGIN_OPERATION)?);
        let token = auth
            .get("synotoken")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(|value| Zeroizing::new(value.to_owned()));
        if token.as_ref().is_some_and(|value| HeaderValue::from_str(value).is_err()) {
            return Err(Error::protocol(LOGIN_OPERATION, "DSM returned an invalid session token"));
        }
        Ok(Self {
            client,
            capabilities: Box::new(capabilities),
            login_path,
            authenticated_account,
            sid,
            token,
            release_evidence: Box::new(Mutex::new(None)),
            identity: Arc::new(()),
            #[cfg(test)]
            discard_create_reply: std::sync::atomic::AtomicBool::new(false),
        })
    }

    pub fn capabilities(&self) -> &Capabilities {
        &self.capabilities
    }

    pub fn diagnostic_snapshot(&self) -> DiagnosticSnapshot {
        self.client.diagnostic_snapshot()
    }

    pub(super) fn observe<T>(
        &self,
        operation: DiagnosticOperation,
        request: impl FnOnce() -> Result<T, Error>,
        count: impl FnOnce(&T) -> Option<DiagnosticCount>,
    ) -> Result<T, Error> {
        self.client.observe(operation, request, count)
    }

    pub fn diagnostics(&self) -> Result<AccessDiagnostics, Error> {
        let started = Instant::now();
        let result = self.probe_access();
        let diagnostics = &self.client.diagnostics;
        if let Ok(access) = &result {
            diagnostics.record(
                DiagnosticOperation::ApplicationAccess,
                started,
                &access.application,
                |_| None,
            );
            diagnostics.record(
                DiagnosticOperation::NotebookAccess,
                started,
                &access.notebooks,
                |_| None,
            );
        } else {
            diagnostics.record(DiagnosticOperation::AccessProbes, started, &result, |_| None);
        }
        result
    }

    fn probe_access(&self) -> Result<AccessDiagnostics, Error> {
        let app = Call::new(
            APP_API,
            self.capabilities.app.selected_version,
            "get",
            "Note Station application access",
        );
        let notebook = Call::new(
            NOTEBOOK_API,
            self.capabilities.notebook.selected_version,
            "list",
            "Note Station notebook access",
        );
        let probes = [
            json!({"api": app.api, "version": app.version, "method": app.method}),
            json!({"api": notebook.api, "version": notebook.version, "method": notebook.method}),
        ];
        let result =
            self.compound(&[app, notebook], &Value::from(probes.to_vec()), CompoundRoute::Startup)?;
        let mut result = result.into_iter();
        Ok(AccessDiagnostics {
            application: result
                .next()
                .ok_or_else(|| Error::protocol(app.operation, "missing application probe"))?
                .map(|_| ()),
            notebooks: result
                .next()
                .ok_or_else(|| Error::protocol(notebook.operation, "missing notebook probe"))?
                .map(|_| ()),
        })
    }

    pub fn logout(self) -> Result<(), Error> {
        let call =
            Call::new(AUTH_API, self.capabilities.auth.selected_version, "logout", "DSM logout");
        self.observe(
            DiagnosticOperation::Logout,
            || {
                self.json_request(
                    &self.login_path,
                    call,
                    &[("session", SESSION_NAME)],
                    SidFormat::Plain,
                )
                .map(|_| ())
            },
            |_| None,
        )
    }

    pub(super) fn send(
        &self,
        path: &str,
        call: Call,
        extra_fields: &[(&str, &str)],
        sid_format: SidFormat,
    ) -> Result<Response, Error> {
        self.with_session_fields(call, extra_fields, sid_format, |fields, token| {
            self.client.send(path, call, fields, token)
        })
    }

    fn with_session_fields<T>(
        &self,
        call: Call,
        extra_fields: &[(&str, &str)],
        sid_format: SidFormat,
        submit: impl FnOnce(&[(&str, &str)], Option<&HeaderValue>) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let encoded_sid = match sid_format {
            SidFormat::Plain => None,
            SidFormat::Quoted => Some(Zeroizing::new(json!(self.sid.as_str()).to_string())),
        };
        let sid = encoded_sid.as_ref().map_or(self.sid.as_str(), |value| value.as_str());
        let mut fields = vec![("_sid", sid)];
        let mut header = None;
        if let Some(token) = &self.token {
            fields.push(("SynoToken", token.as_str()));
            let mut value = HeaderValue::from_str(token)
                .map_err(|_| Error::protocol(call.operation, "invalid session token"))?;
            value.set_sensitive(true);
            header = Some(value);
        }
        fields.extend_from_slice(extra_fields);
        submit(&fields, header.as_ref())
    }

    pub(super) fn json_request(
        &self,
        path: &str,
        call: Call,
        fields: &[(&str, &str)],
        sid_format: SidFormat,
    ) -> Result<Value, Error> {
        let response = self.send(path, call, fields, sid_format)?;
        decode_envelope(decode_json(response, call)?, call)
    }

    pub(super) fn list_page(
        &self,
        call: Call,
        offset: usize,
        limit: usize,
    ) -> Result<Value, Error> {
        let operations = json!([{
            "api": call.api, "version": call.version, "method": call.method, "offset": offset, "limit": limit,
        }]);
        self.compound(&[call], &operations, CompoundRoute::Page)?
            .pop()
            .ok_or_else(|| Error::protocol(call.operation, "missing list page"))?
    }

    fn compound(
        &self,
        calls: &[Call],
        operations: &Value,
        route: CompoundRoute,
    ) -> Result<Vec<Result<Value, Error>>, Error> {
        let capability = &self.capabilities.compound;
        let call = Call::new(
            ENTRY_API,
            capability.selected_version,
            "request",
            "Note Station compound request",
        );
        let (path, stop_field, sid_format) = match route {
            CompoundRoute::Page => {
                (capability.routed_path(ENTRY_API), "stopwhenerror", SidFormat::Plain)
            }
            CompoundRoute::Startup => {
                (capability.path.clone(), "stop_when_error", SidFormat::Quoted)
            }
        };
        let encoded = operations.to_string();
        let result = self.json_request(
            &path,
            call,
            &[("compound", &encoded), (stop_field, "false")],
            sid_format,
        )?;
        let rows = result
            .get("result")
            .and_then(Value::as_array)
            .filter(|rows| rows.len() == calls.len())
            .ok_or_else(|| Error::protocol(call.operation, "incomplete compound response"))?;
        rows.iter()
            .zip(calls)
            .map(|(row, subcall)| {
                if row.get("api").and_then(Value::as_str) != Some(subcall.api)
                    || row
                        .get("method")
                        .is_some_and(|method| method.as_str() != Some(subcall.method))
                {
                    return Err(Error::protocol(
                        subcall.operation,
                        "unexpected compound response item",
                    ));
                }
                Ok(decode_envelope(row.clone(), *subcall))
            })
            .collect()
    }
}

pub(super) enum SidFormat {
    Plain,
    Quoted,
}

enum CompoundRoute {
    Page,
    Startup,
}
