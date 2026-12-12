use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use notora_sync::synology::Client;
use rustls::{ServerConnection, StreamOwned};
use serde_json::{Value, json};

#[path = "tls.rs"]
mod tls;

const HTTP_TIMEOUT: Duration = Duration::from_secs(3);
const TLS_TIMEOUT: Duration = Duration::from_secs(5);

pub struct MockDsm {
    address: SocketAddr,
    methods: Arc<Mutex<BTreeSet<String>>>,
    stop: Arc<AtomicBool>,
    root_der: Option<Vec<u8>>,
    thread: Option<JoinHandle<()>>,
}

impl MockDsm {
    pub fn start(respond: impl Fn(&Request) -> Response + Send + 'static) -> Self {
        Self::start_listener(respond, false)
    }

    #[allow(dead_code)] // Also used by the Notora application replay.
    pub fn start_https(respond: impl Fn(&Request) -> Response + Send + 'static) -> Self {
        Self::start_listener(respond, true)
    }

    fn start_listener(
        respond: impl Fn(&Request) -> Response + Send + 'static,
        https: bool,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind DSM fixture");
        let address = listener.local_addr().expect("fixture address");
        let (config, root_der) = https.then(|| tls::issue_ephemeral_identity(address.ip())).unzip();
        let methods = Arc::new(Mutex::new(BTreeSet::new()));
        let observed_methods = methods.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            for connection in listener.incoming() {
                if stopped.load(Ordering::Acquire) {
                    break;
                }
                let stream = connection.expect("fixture connection");
                let timeout = if config.is_some() { TLS_TIMEOUT } else { HTTP_TIMEOUT };
                stream.set_read_timeout(Some(timeout)).expect("fixture timeout");
                if let Some(config) = &config {
                    let connection = ServerConnection::new(Arc::clone(config))
                        .expect("fixture TLS configuration");
                    serve(StreamOwned::new(connection, stream), &observed_methods, &respond);
                } else {
                    serve(stream, &observed_methods, &respond);
                }
            }
        });
        Self { address, methods, stop, root_der, thread: Some(thread) }
    }

    pub fn url(&self) -> String {
        let scheme = if self.root_der.is_some() { "https" } else { "http" };
        format!("{scheme}://{}", self.address)
    }

    #[allow(dead_code)] // Also used by the Notora application replay.
    pub fn root_der(&self) -> &[u8] {
        self.root_der.as_deref().expect("HTTPS fixture has a test root")
    }

    pub fn client(&self) -> Client {
        Client::new(&self.url()).expect("loopback fixture endpoint")
    }

    pub fn methods(&self) -> BTreeSet<String> {
        self.methods.lock().expect("fixture method log").clone()
    }
}

impl Drop for MockDsm {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        drop(TcpStream::connect(self.address));
        if let Some(thread) = self.thread.take() {
            let result = thread.join();
            if !std::thread::panicking() {
                result.expect("fixture thread");
            }
        }
    }
}

fn serve(
    mut stream: impl Read + Write,
    methods: &Mutex<BTreeSet<String>>,
    respond: &impl Fn(&Request) -> Response,
) {
    let Some(request) = Request::read(&mut stream) else { return };
    methods.lock().expect("fixture method log").insert(request.field("method").into());
    respond(&request).write(&mut stream);
}

pub struct Request {
    pub path: String,
    fields: BTreeMap<String, String>,
    headers: BTreeMap<String, String>,
}

impl Request {
    fn read(stream: &mut impl Read) -> Option<Self> {
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let path = line.split_whitespace().nth(1).expect("request path").to_owned();
        let mut headers = BTreeMap::<String, String>::new();
        loop {
            line.clear();
            reader.read_line(&mut line).expect("request header");
            if line.trim().is_empty() {
                break;
            }
            let (name, value) = line.split_once(':').expect("fixture header");
            headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
        }
        let length =
            headers.get("content-length").map_or(0, |value| value.parse().expect("body length"));
        let mut body = vec![0; length];
        reader.read_exact(&mut body).expect("fixture form body");
        let fields = url::form_urlencoded::parse(&body).into_owned().collect();
        Some(Self { path, fields, headers })
    }

    pub fn field(&self, key: &str) -> &str {
        self.fields.get(key).map_or("", String::as_str)
    }

    pub fn header(&self, key: &str) -> &str {
        self.headers.get(key).map_or("", String::as_str)
    }

    pub fn operations(&self) -> Vec<Value> {
        serde_json::from_str(self.field("compound")).expect("compound operations JSON")
    }
}

pub struct Response {
    status: &'static str,
    mime: String,
    headers: Vec<(String, String)>,
    length: usize,
    body: Vec<u8>,
}

impl Response {
    fn json(payload: Value) -> Self {
        Self::bytes("application/json", payload.to_string().into_bytes())
    }

    pub fn success(payload: Value) -> Self {
        Self::json(json!({"success": true, "data": payload}))
    }

    pub fn failure(code: u64) -> Self {
        Self::json(
            json!({"success": false, "error": {"code": code, "message": "hidden server details"}}),
        )
    }

    pub fn bytes(mime: &str, body: Vec<u8>) -> Self {
        Self { status: "200 OK", mime: mime.into(), headers: Vec::new(), length: body.len(), body }
    }

    pub fn status(status: &'static str) -> Self {
        Self { status, ..Self::bytes("text/plain", b"hidden server details".to_vec()) }
    }

    pub fn redirect(target: &str) -> Self {
        let mut response = Self::bytes("text/plain", Vec::new()).header("Location", target);
        response.status = "307 Temporary Redirect";
        response
    }

    pub fn declared_length(mut self, length: usize) -> Self {
        self.length = length;
        self
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    fn write(self, stream: &mut impl Write) {
        let mut response = format!(
            "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
            self.status, self.mime, self.length
        );
        for (name, value) in self.headers {
            response.push_str(&format!("{name}: {value}\r\n"));
        }
        response.push_str("\r\n");
        let mut bytes = response.into_bytes();
        bytes.extend(self.body);
        stream.write_all(&bytes).expect("fixture response");
    }
}
