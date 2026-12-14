//! DSM and Note Station Web API adapter with a separate authorization gate for edits.

mod attachments;
mod notes;
mod session;
pub mod write_contract;

use std::error::Error as StdError;
use std::fmt;
use std::io::{self, Read};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use reqwest::StatusCode;
use reqwest::blocking::{Client as HttpClient, ClientBuilder, RequestBuilder, Response};
use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};
use serde_json::Value;
use url::{Host, Url};

use crate::diagnostics::DiagnosticLog;

pub use crate::diagnostics::{
    DiagnosticApi, DiagnosticCapabilities, DiagnosticCount, DiagnosticEntry, DiagnosticOperation,
    DiagnosticOutcome, DiagnosticSnapshot,
};

pub use attachments::AttachmentTransfer;
pub(crate) use notes::{ArchiveEvidence, note_tag_names, read_attachment_names, read_attachments};
pub use notes::{
    Attachment, AttachmentManifestHint, NoteDetail, NoteDisposition, NoteSummary, Notebook,
    NotebookAccess, NotebookKind,
};
pub(crate) use session::ReleaseEvidence;
pub(crate) use session::write_exchange::WriteAttachment;
#[cfg(test)]
pub(crate) use session::write_exchange::loopback as write_fixture;
pub use session::{AccessDiagnostics, ApiCapability, Capabilities, LoginOutcome, Session};

const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
const MAX_JSON_BYTES: u64 = 32 * 1024 * 1024;
const TOKEN_HEADER: &str = "x-syno-token";
const JSON_QUERY_PATH: &str = "query.cgi";
const ENTRY_CGI: &str = "entry.cgi";
const AUTH_CGI: &str = "auth.cgi";

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    InvalidServer,
    Network,
    ServerBusy,
    Tls,
    Http,
    AuthenticationRequired,
    CredentialsRejected,
    AccessDenied,
    ApiUnavailable,
    InvalidResponse,
    InvalidNoteDetail,
    RemoteChanged,
    Transfer,
    AttachmentDigestMismatch,
    LocalWrite,
    StorageFull,
}

/// Scheduling advice. A write error still requires confirmation of any possible submission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryHint {
    Network,
    ServerBusy { retry_after: Option<Duration> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    kind: ErrorKind,
    operation: &'static str,
    reason: &'static str,
    code: Option<i64>,
    retry_hint: Option<RetryHint>,
}

impl Error {
    fn new(kind: ErrorKind, operation: &'static str, reason: &'static str) -> Self {
        Self { kind, operation, reason, code: None, retry_hint: None }
    }

    fn protocol(operation: &'static str, reason: &'static str) -> Self {
        Self::new(ErrorKind::InvalidResponse, operation, reason)
    }

    fn network(operation: &'static str, failure: &reqwest::Error) -> Self {
        let mut sources = failure.source();
        while let Some(cause) = sources {
            if cause.is::<native_tls::Error>() {
                return Self::new(ErrorKind::Tls, operation, "TLS certificate or handshake failed");
            }
            sources = cause.source();
        }
        if is_transient_transport(failure) {
            return Self {
                retry_hint: Some(RetryHint::Network),
                ..Self::new(ErrorKind::Network, operation, "DSM connection interrupted")
            };
        }
        Self::protocol(operation, "could not complete the DSM HTTP exchange")
    }

    fn for_response_read(mut self, failure: &io::Error) -> Self {
        if is_transient_transport(failure) {
            self.kind = ErrorKind::Network;
            self.retry_hint = Some(RetryHint::Network);
        }
        self
    }

    fn http(operation: &'static str, reason: &'static str, response: &Response) -> Self {
        let status = response.status();
        let retry_hint = matches!(
            status,
            StatusCode::TOO_MANY_REQUESTS
                | StatusCode::BAD_GATEWAY
                | StatusCode::SERVICE_UNAVAILABLE
                | StatusCode::GATEWAY_TIMEOUT
        )
        .then(|| RetryHint::ServerBusy {
            retry_after: retry_after(response.headers(), SystemTime::now()),
        });
        Self {
            code: Some(i64::from(status.as_u16())),
            retry_hint,
            ..Self::new(ErrorKind::Http, operation, reason)
        }
    }

    fn api(call: Call, code: i64) -> Self {
        let (kind, reason) = match (call.method, code) {
            ("login", 400..=407) => (ErrorKind::CredentialsRejected, "DSM rejected the login"),
            (_, 106 | 107 | 119) => (ErrorKind::AuthenticationRequired, "DSM session expired"),
            (_, 105 | 160) => (ErrorKind::AccessDenied, "Note Station access denied"),
            (_, 102..=104) => {
                (ErrorKind::ApiUnavailable, "DSM API, method, or version unavailable")
            }
            (_, 109..=111 | 117 | 118) => {
                (ErrorKind::ServerBusy, "DSM is busy or the connection is unstable")
            }
            _ => (ErrorKind::InvalidResponse, "DSM rejected the request"),
        };
        Self {
            code: Some(code),
            retry_hint: (kind == ErrorKind::ServerBusy)
                .then_some(RetryHint::ServerBusy { retry_after: None }),
            ..Self::new(kind, call.operation, reason)
        }
    }

    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    pub fn code(&self) -> Option<i64> {
        self.code
    }

    pub fn retry_hint(&self) -> Option<RetryHint> {
        self.retry_hint
    }

    pub fn operation(&self) -> &'static str {
        self.operation
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.operation, self.reason)?;
        if let Some(code) = self.code {
            write!(formatter, " ({code})")?;
        }
        Ok(())
    }
}

impl StdError for Error {}

fn is_transient_transport(error: &(dyn StdError + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(cause) = current {
        if cause
            .downcast_ref::<reqwest::Error>()
            .is_some_and(|failure| failure.is_connect() || failure.is_timeout())
            || cause.downcast_ref::<hyper::Error>().is_some_and(hyper::Error::is_incomplete_message)
            || cause.downcast_ref::<io::Error>().is_some_and(|failure| {
                matches!(
                    failure.kind(),
                    io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::NotConnected
                        | io::ErrorKind::BrokenPipe
                        | io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::HostUnreachable
                        | io::ErrorKind::NetworkUnreachable
                        | io::ErrorKind::NetworkDown
                )
            })
        {
            return true;
        }
        current = cause.source();
    }
    false
}

fn retry_after(headers: &HeaderMap, received_at: SystemTime) -> Option<Duration> {
    let values = headers.get_all(RETRY_AFTER);
    let mut values = values.iter();
    let value = values.next()?.to_str().ok()?.trim();
    if value.is_empty() || values.next().is_some() {
        return None;
    }
    let delay = if value.bytes().all(|byte| byte.is_ascii_digit()) {
        Duration::from_secs(value.parse().ok()?)
    } else {
        let deadline = httpdate::parse_http_date(value).ok()?;
        deadline.duration_since(received_at).unwrap_or_default()
    };
    Instant::now().checked_add(delay).map(|_| delay)
}

#[derive(Clone)]
pub struct Client {
    connection: Arc<ClientConnection>,
    diagnostics: Arc<DiagnosticLog>,
}

struct ClientConnection {
    base: Url,
    http: HttpClient,
    #[cfg(test)]
    fixture_ca_pinned: bool,
}

impl Client {
    pub fn new(server: &str) -> Result<Self, Error> {
        let base = parse_server(server)?;
        let http = Self::http_builder()
            .use_native_tls()
            .build()
            .map_err(|failure| Error::network("connect", &failure))?;
        Ok(Self {
            connection: Arc::new(ClientConnection {
                base,
                http,
                #[cfg(test)]
                fixture_ca_pinned: false,
            }),
            diagnostics: Arc::default(),
        })
    }

    #[cfg(feature = "test-support")]
    pub fn from_loopback_test_root(server: &str, root_der: &[u8]) -> Result<Self, Error> {
        let root = reqwest::Certificate::from_der(root_der)
            .map_err(|_| Error::protocol("test TLS", "invalid fixture root certificate"))?;
        Self::with_loopback_test_root(
            server,
            root,
            ClientBuilder::use_rustls_tls,
            #[cfg(test)]
            false,
        )
    }

    #[cfg(feature = "test-support")]
    pub fn with_fresh_test_diagnostics(&self) -> Self {
        Self { diagnostics: Arc::default(), connection: Arc::clone(&self.connection) }
    }

    #[cfg(any(test, feature = "test-support"))]
    fn with_loopback_test_root(
        server: &str,
        root: reqwest::Certificate,
        select_backend: fn(ClientBuilder) -> ClientBuilder,
        #[cfg(test)] fixture_ca_pinned: bool,
    ) -> Result<Self, Error> {
        const OPERATION: &str = "test TLS";
        let base = parse_server(server)?;
        if !is_https_loopback(&base) {
            return Err(Error::new(
                ErrorKind::AccessDenied,
                OPERATION,
                "test TLS roots are limited to numeric HTTPS loopback",
            ));
        }
        let http = select_backend(Self::http_builder())
            .https_only(true)
            .tls_built_in_root_certs(false)
            .add_root_certificate(root)
            .build()
            .map_err(|error| Error::network(OPERATION, &error))?;
        Ok(Self {
            connection: Arc::new(ClientConnection {
                base,
                http,
                #[cfg(test)]
                fixture_ca_pinned,
            }),
            diagnostics: Arc::default(),
        })
    }

    pub fn server(&self) -> &str {
        self.connection.base.as_str().trim_end_matches('/')
    }

    pub fn diagnostic_snapshot(&self) -> DiagnosticSnapshot {
        self.diagnostics.snapshot()
    }

    /// Share the diagnostic history across sessions for the same account and server.
    /// The caller must verify account identity. The new HTTP client and session stay independent.
    pub fn continue_diagnostics_from(&mut self, previous: &Self) {
        if self.server() == previous.server() {
            self.diagnostics = Arc::clone(&previous.diagnostics);
        }
    }

    fn observe<T>(
        &self,
        operation: DiagnosticOperation,
        request: impl FnOnce() -> Result<T, Error>,
        count: impl FnOnce(&T) -> Option<DiagnosticCount>,
    ) -> Result<T, Error> {
        let started = Instant::now();
        let result = request();
        self.diagnostics.record(operation, started, &result, count);
        result
    }

    fn send(
        &self,
        location: &str,
        call: Call,
        fields: &[(&str, &str)],
        token: Option<&HeaderValue>,
    ) -> Result<Response, Error> {
        let mut url = self.endpoint(location, call.operation)?;
        if call.method == "login" && fields.contains(&("enable_syno_token", "yes")) {
            url.query_pairs_mut().append_pair("enable_syno_token", "yes");
        }
        let version = call.version.to_string();
        let form = [("api", call.api), ("method", call.method), ("version", version.as_str())];
        let request = self.post(url, token);
        let all_fields = form.into_iter().chain(fields.iter().copied()).collect::<Vec<_>>();
        let response = request
            .form(&all_fields)
            .send()
            .map_err(|failure| Error::network(call.operation, &failure))?;
        if !response.status().is_success() {
            return Err(Error::http(call.operation, "unexpected HTTP status", &response));
        }
        Ok(response)
    }

    fn http_builder() -> ClientBuilder {
        HttpClient::builder()
            .connect_timeout(REQUEST_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .retry(reqwest::retry::never())
    }

    fn endpoint(&self, location: &str, operation: &'static str) -> Result<Url, Error> {
        let mut url = self.connection.base.clone();
        url.path_segments_mut()
            .map_err(|()| Error::protocol(operation, "invalid DSM base path"))?
            .pop_if_empty()
            .push("webapi")
            .extend(location.split('/'));
        if url.origin() != self.connection.base.origin() {
            return Err(Error::protocol(operation, "unexpected DSM endpoint origin"));
        }
        Ok(url)
    }

    fn post(&self, url: Url, token: Option<&HeaderValue>) -> RequestBuilder {
        let mut headers = HeaderMap::new();
        if let Some(token) = token {
            headers.insert(TOKEN_HEADER, token.clone());
        }
        self.connection.http.post(url).headers(headers)
    }
}

fn numeric_loopback(base: &Url) -> bool {
    match base.host() {
        Some(Host::Ipv4(address)) => address.is_loopback(),
        Some(Host::Ipv6(address)) => address.is_loopback(),
        _ => false,
    }
}

#[cfg(any(test, feature = "test-support"))]
fn is_https_loopback(base: &Url) -> bool {
    base.scheme() == "https" && numeric_loopback(base)
}

fn parse_server(server: &str) -> Result<Url, Error> {
    let invalid = || {
        Error::new(
            ErrorKind::InvalidServer,
            "connect",
            "expected an HTTPS DSM address without credentials, query, or fragment",
        )
    };
    let base = Url::parse(server).map_err(|_| invalid())?;
    let has_user_info = server.split_once("://").is_some_and(|(_, remainder)| {
        remainder.split('/').next().is_some_and(|authority| authority.contains('@'))
    });
    if base.host().is_none()
        || !(base.scheme() == "https" || (base.scheme() == "http" && numeric_loopback(&base)))
        || has_user_info
        || !base.username().is_empty()
        || base.password().is_some()
        || base.query().is_some()
        || base.fragment().is_some()
    {
        return Err(invalid());
    }
    Ok(base)
}

#[derive(Clone, Copy)]
struct Call {
    api: &'static str,
    version: u16,
    method: &'static str,
    operation: &'static str,
}

impl Call {
    const fn new(
        api: &'static str,
        version: u16,
        method: &'static str,
        operation: &'static str,
    ) -> Self {
        Self { api, version, method, operation }
    }
}

fn decode_json(response: impl Read, call: Call) -> Result<Value, Error> {
    let mut bytes = Vec::new();
    response.take(MAX_JSON_BYTES + 1).read_to_end(&mut bytes).map_err(|error| {
        Error::protocol(call.operation, "could not read DSM response").for_response_read(&error)
    })?;
    if bytes.len() as u64 > MAX_JSON_BYTES {
        return Err(Error::protocol(call.operation, "DSM response exceeds the JSON size limit"));
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| Error::protocol(call.operation, "invalid DSM JSON response"))
}

fn decode_envelope(response: Value, call: Call) -> Result<Value, Error> {
    match response.get("success").and_then(Value::as_bool) {
        Some(true) => match response.get("data") {
            Some(result) if result.is_object() => Ok(result.clone()),
            None => Ok(Value::Object(Default::default())),
            _ => Err(Error::protocol(call.operation, "invalid DSM response object")),
        },
        Some(false) => match response.pointer("/error/code").and_then(Value::as_i64) {
            Some(code) => Err(Error::api(call, code)),
            None => Err(Error::protocol(call.operation, "invalid DSM error code")),
        },
        None => Err(Error::protocol(call.operation, "missing DSM result indicator")),
    }
}

fn required_string(
    record: &Value,
    name: &'static str,
    operation: &'static str,
) -> Result<String, Error> {
    record
        .get(name)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .ok_or_else(|| Error::protocol(operation, name))
}

#[cfg(test)]
mod retry_tests {
    use super::*;

    #[test]
    fn retry_after_dates_use_the_response_time_and_expired_dates_allow_immediate_retry() {
        let received_at = httpdate::parse_http_date("Wed, 21 Oct 2015 07:28:00 GMT")
            .expect("fixed HTTP test timestamp");
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("Wed, 21 Oct 2015 07:28:15 GMT"));
        assert_eq!(retry_after(&headers, received_at), Some(Duration::from_secs(15)));

        headers.insert(RETRY_AFTER, HeaderValue::from_static("Wed, 21 Oct 2015 07:27:59 GMT"));
        assert_eq!(retry_after(&headers, received_at), Some(Duration::ZERO));

        headers.append(RETRY_AFTER, HeaderValue::from_static("1"));
        assert_eq!(retry_after(&headers, received_at), None);

        headers.insert(RETRY_AFTER, HeaderValue::from_static("18446744073709551615"));
        assert_eq!(retry_after(&headers, received_at), None);
    }
}
