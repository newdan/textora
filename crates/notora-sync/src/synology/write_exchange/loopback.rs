use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rustls::{ServerConfig, ServerConnection, StreamOwned};
use serde_json::{Value, json};

use super::super::super::{Client, LoginOutcome, REQUEST_TIMEOUT, Session, is_https_loopback};
use crate::store::Source;

#[path = "../../../tests/synology_protocol/tls.rs"]
mod tls;

const ASSERTION_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) const SID: &str = "fixture-write-session";
pub(crate) const TOKEN: &str = "fixture-write-csrf";

pub(super) struct WriteFixture {
    pub(super) endpoint: HttpsFixture,
    pub(super) session: Session,
    pub(super) source: Source,
}

impl WriteFixture {
    pub(super) fn start(
        account: &str,
        respond: impl Fn(Request) -> Reply + Send + 'static,
    ) -> Self {
        let endpoint = HttpsFixture::start(respond);
        let source =
            Source { id: uuid::Uuid::new_v4(), server: endpoint.url(), account: account.into() };
        let session = endpoint.login(account);
        Self { endpoint, session, source }
    }
}

pub(crate) struct HttpsFixture {
    address: SocketAddr,
    ca: reqwest::Certificate,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl HttpsFixture {
    pub(super) fn login(&self, account: &str) -> Session {
        let LoginOutcome::Authenticated(session) =
            self.client().login(account, "fixture password", None).expect("fixture login")
        else {
            panic!("fixture login should not require a challenge");
        };
        session
    }

    pub(crate) fn start(handle: impl Fn(Request) -> Reply + Send + 'static) -> Self {
        Self::start_with_registry(
            json!({
                "SYNO.API.Auth": {"path": "entry.cgi", "minVersion": 3, "maxVersion": 7},
                "SYNO.NoteStation.Note": {"path": "entry.cgi", "minVersion": 2, "maxVersion": 3}
            }),
            handle,
        )
    }

    pub(crate) fn start_with_registry(
        registry: Value,
        handle: impl Fn(Request) -> Reply + Send + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind numeric loopback");
        let address = listener.local_addr().expect("fixture listener has an address");
        let (config, root_der) = tls::issue_ephemeral_identity(address.ip());
        let ca = reqwest::Certificate::from_der(&root_der).expect("fixture trust root");
        let stop = Arc::new(AtomicBool::new(false));
        let dropped = stop.clone();
        let worker = thread::spawn(move || {
            for stream in listener.incoming() {
                if dropped.load(Ordering::Acquire) {
                    break;
                }
                handle_connection(
                    &config,
                    &registry,
                    &handle,
                    stream.expect("loopback socket connection"),
                );
            }
        });
        Self { address, ca, stop, worker: Some(worker) }
    }

    pub(crate) fn url(&self) -> String {
        format!("https://{}", self.address)
    }

    pub(crate) fn client(&self) -> Client {
        Client::with_loopback_test_root(
            &self.url(),
            self.ca.clone(),
            reqwest::blocking::ClientBuilder::use_native_tls,
            true,
        )
        .expect("trust this fixture's CA")
    }
}

impl Session {
    pub(crate) fn is_write_fixture(&self) -> bool {
        let connection = &self.client.connection;
        connection.fixture_ca_pinned && is_https_loopback(&connection.base)
    }
}

fn handle_connection(
    config: &Arc<ServerConfig>,
    registry: &Value,
    handle: &impl Fn(Request) -> Reply,
    stream: TcpStream,
) {
    // Native TLS can still be evaluating certificate trust before the request can be read.
    stream.set_read_timeout(Some(REQUEST_TIMEOUT)).expect("fixture socket read timeout");
    stream.set_write_timeout(Some(ASSERTION_TIMEOUT)).expect("fixture socket write timeout");
    let connection = ServerConnection::new(config.clone()).expect("begin fixture TLS handshake");
    let mut tls = StreamOwned::new(connection, stream);
    let Some(request) = Request::read(&mut tls) else { return };
    let reply = match request.fields().get("api").map(String::as_str) {
        Some("SYNO.API.Info") => Reply::json(json!({"success": true, "data": registry})),
        Some("SYNO.API.Auth") => Reply::json(json!({
            "success": true, "data": {"sid": SID, "synotoken": TOKEN}
        })),
        _ => handle(request),
    };
    reply.send(&mut tls);
}

impl Drop for HttpsFixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        drop(TcpStream::connect(self.address));
        if let Some(worker) = self.worker.take() {
            let result = worker.join();
            if !thread::panicking() {
                result.expect("loopback server finished cleanly");
            }
        }
    }
}

pub(crate) struct Request {
    pub(crate) path: String,
    pub(crate) headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

impl Request {
    fn read(stream: &mut impl Read) -> Option<Self> {
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let mut request_line = line.split_whitespace();
        assert_eq!(request_line.next(), Some("POST"));
        let path = request_line.next().expect("request target").to_owned();
        let mut headers = BTreeMap::new();
        loop {
            line.clear();
            reader.read_line(&mut line).ok()?;
            if line.trim().is_empty() {
                break;
            }
            let (name, value) = line.split_once(':').expect("HTTP header colon");
            headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
        }
        let count = headers
            .get("content-length")
            .expect("request has a known body length")
            .parse()
            .expect("body length is an integer");
        let mut body = vec![0; count];
        reader.read_exact(&mut body).expect("request body is complete");
        Some(Self { path, headers, body })
    }

    pub(crate) fn fields(&self) -> BTreeMap<String, String> {
        if self.headers["content-type"].starts_with("multipart/form-data") {
            let params = self.path.split_once('?').map_or("", |(_, query)| query);
            let body =
                self.parts().into_iter().filter(|part| part.filename.is_none()).map(|part| {
                    (part.name, String::from_utf8(part.bytes).expect("form field is UTF-8"))
                });
            return url::form_urlencoded::parse(params.as_bytes())
                .into_owned()
                .chain(body)
                .collect();
        }
        url::form_urlencoded::parse(&self.body).into_owned().collect()
    }

    pub(crate) fn parts(&self) -> Vec<Part> {
        let boundary =
            self.headers["content-type"].split_once("boundary=").expect("multipart boundary").1;
        let opening = format!("--{boundary}\r\n");
        let separator = format!("\r\n--{boundary}");
        let mut remainder =
            self.body.strip_prefix(opening.as_bytes()).expect("first opening boundary");
        let mut parts = Vec::new();
        loop {
            let header_end = find(remainder, b"\r\n\r\n");
            let headers = std::str::from_utf8(&remainder[..header_end]).expect("multipart headers");
            let payload = &remainder[header_end + 4..];
            let boundary_start = find(payload, separator.as_bytes());
            parts.push(Part::new(headers, &payload[..boundary_start]));
            let after = &payload[boundary_start + separator.len()..];
            if after.starts_with(b"--\r\n") {
                return parts;
            }
            remainder = after.strip_prefix(b"\r\n").expect("separator terminates with CRLF");
        }
    }
}

fn find(bytes: &[u8], pattern: &[u8]) -> usize {
    bytes.windows(pattern.len()).position(|window| window == pattern).expect("multipart delimiter")
}

pub(crate) struct Part {
    pub(crate) name: String,
    pub(crate) filename: Option<String>,
    pub(crate) bytes: Vec<u8>,
}

impl Part {
    fn new(headers: &str, bytes: &[u8]) -> Self {
        let disposition = headers
            .lines()
            .find_map(|header| header.strip_prefix("Content-Disposition: form-data;"))
            .expect("multipart content disposition header");
        let field = |name: &str| {
            disposition.split(';').find_map(|parameter| {
                let (key, value) = parameter.trim().split_once('=')?;
                (key == name).then(|| value.trim_matches('"').to_owned())
            })
        };
        Self {
            name: field("name").expect("name parameter"),
            filename: field("filename"),
            bytes: bytes.to_vec(),
        }
    }
}

pub(crate) enum Reply {
    Json(Value),
    Binary { media_type: &'static str, bytes: Vec<u8> },
    Redirect(String),
    Status { line: &'static str, retry_after: &'static str },
    Disconnect,
}

impl Reply {
    pub(crate) fn json(value: Value) -> Self {
        Self::Json(value)
    }

    fn send(self, socket: &mut impl Write) {
        match self {
            Self::Json(payload) => {
                let bytes = payload.to_string();
                write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{bytes}", bytes.len())
                    .expect("send fixture response");
            }
            Self::Redirect(target) => {
                write!(socket, "HTTP/1.1 307 Temporary Redirect\r\nLocation: {target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .expect("send fixture redirect");
            }
            Self::Binary { media_type, bytes } => {
                write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: {media_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len())
                    .expect("send attachment response headers");
                socket.write_all(&bytes).expect("send original binary attachment");
            }
            Self::Status { line, retry_after } => {
                write!(socket, "HTTP/1.1 {line}\r\nRetry-After: {retry_after}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .expect("send unacknowledged status");
            }
            Self::Disconnect => return,
        }
        socket.flush().expect("flush fixture response");
    }
}
