use super::*;
use LibraryCommand::*;
use SyncRequest::Library;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Instant;
use textora_sync::{DeviceId, StaticSyncAddress};

const TIMEOUT: Duration = Duration::from_secs(5);
const REMOTE: &str = "HIJKLMN-HIJKLMN-HIJKLMN-HIJKLMN-HIJKLMN-HIJKLMN-HIJKLMN-HIJKLMN";

struct Loopback {
    listener: TcpListener,
    stored: HashMap<String, String>,
    writes: Vec<String>,
}

impl Loopback {
    fn bind() -> (Self, LoopbackEndpoint) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind isolated Syncthing fixture");
        listener.set_nonblocking(true).expect("poll alongside the controller");
        let address = listener.local_addr().expect("bound listener");
        let endpoint = LoopbackEndpoint::parse(&format!("http://{address}")).expect("loopback");
        (Self { listener, stored: HashMap::new(), writes: vec![] }, endpoint)
    }

    fn start(controller: &mut SyncController) -> Self {
        let (mut server, endpoint) = Self::bind();
        controller
            .submit(SyncRequest::Configure { endpoint, api_key: "fixture-key".into() })
            .expect("configure");
        server.until(controller, |c| !c.snapshot().pending_folders.is_empty());
        server
    }

    fn until(&mut self, controller: &mut SyncController, done: impl Fn(&SyncController) -> bool) {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            controller.drain_background();
            if done(controller) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timeout: {:?} {:?}",
                controller.snapshot(),
                controller.notices
            );
            match self.listener.accept() {
                Ok((stream, _)) => self.respond(stream),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(1))
                }
                Err(e) => panic!("fixture accept: {e}"),
            }
        }
    }

    fn respond(&mut self, mut stream: TcpStream) {
        stream.set_nonblocking(false).expect("read request");
        stream.set_read_timeout(Some(TIMEOUT)).expect("bound request read");
        let mut reader = BufReader::new(&stream);
        let mut headers = reader.by_ref().lines().map(|line| line.expect("HTTP header"));
        let line = headers.next().expect("request line");
        let mut words = line.split_whitespace();
        let method = words.next().expect("method");
        let path = words.next().expect("path");
        let mut length = 0;
        for header in headers.take_while(|line| !line.is_empty()) {
            if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                length = value.trim().parse().expect("body length");
            }
        }
        if method != "GET" {
            self.writes.push(format!("{method} {path}"));
            let mut body = vec![0; length];
            reader.read_exact(&mut body).expect("read JSON");
            if method == "DELETE" {
                self.stored.remove(path);
            } else {
                self.stored.insert(path.to_owned(), String::from_utf8(body).expect("JSON"));
            }
        }
        let mut status = "200 OK";
        let response = match (method, path) {
            ("GET", "/rest/system/version") => r#"{"version":"v2.1.1"}"#.into(),
            ("GET", "/rest/system/status") => {
                format!(r#"{{"myID":"{}"}}"#, ["ABCDEFG"; 8].join("-"))
            }
            ("GET", "/rest/cluster/pending/folders") => {
                format!(r#"{{"notes":{{"offeredBy":{{"{REMOTE}":{{"label":"Notes"}}}}}}}}"#)
            }
            ("GET", key) if self.stored.contains_key(key) => self.stored[key].clone(),
            ("GET", key)
                if key.starts_with("/rest/config/devices/")
                    || key.starts_with("/rest/config/folders/") =>
            {
                status = "404 Not Found";
                "{}".into()
            }
            _ => "{}".into(),
        };
        write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
            response.len()
        )
        .expect("respond");
    }
}

fn remote() -> RemoteDeviceSpec {
    RemoteDeviceSpec {
        device_id: DeviceId::parse(REMOTE.into()).expect("valid device"),
        name: "Remote".into(),
        addresses: vec![StaticSyncAddress::parse("tcp://localhost:22000".into()).expect("address")],
    }
}

#[test]
fn probing_does_not_save_credentials_or_enter_the_configuring_state() {
    use SyncConnectionState::{Connected, Connecting, NotConfigured};
    let directory = tempfile::tempdir().expect("config");
    let mut controller = SyncController::for_test(&directory);
    let (mut server, endpoint) = Loopback::bind();
    server.until(&mut controller, |c| c.snapshot().connection == NotConfigured);

    let probe = controller
        .submit(SyncRequest::TestConnection {
            endpoint: endpoint.clone(),
            api_key: "probe-key".into(),
        })
        .expect("submit probe");
    assert_eq!(controller.snapshot().connection, NotConfigured);
    server.until(&mut controller, |c| matches!(c.snapshot().connection, Connected { .. }));
    assert_eq!(controller.snapshot().last_request_id, Some(probe));
    assert_eq!(controller.snapshot().endpoint, None);
    assert!(!controller.snapshot().has_api_key);
    assert!(controller.snapshot().pending_folders.is_empty());
    let store = SyncConnectionStore::new(directory.path().into());
    assert!(store.load().expect("read after probe").is_none());

    let configure = controller
        .submit(SyncRequest::Configure { endpoint: endpoint.clone(), api_key: "saved-key".into() })
        .expect("submit configuration");
    assert_ne!(configure, probe);
    assert_eq!(controller.snapshot().connection, Connecting);
    server.until(&mut controller, |c| !c.snapshot().pending_folders.is_empty());
    assert_eq!(controller.snapshot().last_request_id, Some(configure));
    assert!(controller.snapshot().has_api_key);
    assert_eq!(
        store.load().expect("read configuration").expect("saved").endpoint.as_str(),
        endpoint.as_str()
    );
    controller.shutdown();
}

#[test]
fn publish_repair_pause_scan_and_unregister_persist_each_transition() {
    use LibraryRegistrationState::{Active, Paused, Provisioning};
    let directory = tempfile::tempdir().expect("config");
    let root = tempfile::tempdir().expect("root");
    let mut controller = SyncController::for_test(&directory);
    let mut server = Loopback::start(&mut controller);
    let published = Provisioning { stage: ProvisioningStage::AwaitingRemoteAcceptance };
    let request = controller
        .submit(Library(Publish { root: root.path().into(), remote: remote() }))
        .expect("publish");
    server.until(&mut controller, |c| c.snapshot().libraries.iter().any(|r| r.state == published));
    let record = controller.snapshot().libraries[0].clone();
    assert!(record.device_created_by_textora && record.folder_created_by_textora);
    assert_eq!(record.origin, LibraryOrigin::Published);
    assert_eq!(controller.snapshot().last_request_id, Some(request));
    let id = record.library_id;
    let folder = record.folder_id.as_str();
    let device_write = format!("PUT /rest/config/devices/{REMOTE}");
    let folder_write = format!("PUT /rest/config/folders/{folder}");
    let ignores = format!("POST /rest/db/ignores?folder={folder}");
    let scan = format!("POST /rest/db/scan?folder={folder}");
    assert_eq!(server.writes, [&device_write, &folder_write, &ignores, &scan].map(String::as_str));
    server.writes.clear();
    controller.submit(Library(Pause { library_id: id.clone(), paused: true })).expect("pause");
    server.until(&mut controller, |c| c.snapshot().libraries[0].state == Paused);
    controller.submit(Library(Scan(id.clone()))).expect("scan");
    server.until(&mut controller, |c| c.snapshot().libraries[0].state == Active);
    controller.submit(Library(Repair(id.clone()))).expect("repair");
    server.until(&mut controller, |c| c.snapshot().libraries[0].state == published);
    assert_eq!(
        server.writes,
        [&folder_write, &scan, &device_write, &folder_write, &ignores, &scan].map(String::as_str)
    );
    let registry = LibraryRegistry::load(directory.path().into()).expect("saved mapping");
    assert_eq!(registry.get(&id), controller.snapshot().libraries.first());
    controller.submit(Library(Unregister(id))).expect("unregister");
    server.until(&mut controller, |c| c.snapshot().libraries.is_empty());
    assert_eq!(server.writes.last(), Some(&format!("DELETE /rest/config/folders/{folder}")));
    assert!(controller.drain_notices().is_empty());
    controller.shutdown();
}

#[test]
fn existing_device_blocks_publication_but_acceptance_inherits_its_addresses() {
    let directory = tempfile::tempdir().expect("config");
    let root = tempfile::tempdir().expect("root");
    let mut controller = SyncController::for_test(&directory);
    let mut server = Loopback::start(&mut controller);
    let address = "tcp://localhost:23000";
    server.stored.insert(
        format!("/rest/config/devices/{REMOTE}"),
        format!(r#"{{"deviceID":"{REMOTE}","addresses":["{address}"]}}"#),
    );
    let request = controller
        .submit(Library(Publish { root: root.path().into(), remote: remote() }))
        .expect("publish");
    server.until(&mut controller, |c| !c.notices.is_empty());
    let notices = controller.drain_notices();
    let [SyncNotice::LibraryError { request_id, message }] = notices.as_slice() else {
        panic!("expected a single device conflict: {notices:?}");
    };
    assert_eq!(*request_id, request);
    assert!(message.contains("remote device already exists"));
    assert!(server.writes.is_empty());
    let failed = &controller.snapshot().libraries[0];
    assert!(matches!(failed.state, LibraryRegistrationState::Error { .. }));
    controller.submit(Library(RemoveMapping(failed.library_id.clone()))).expect("remove mapping");
    server.until(&mut controller, |c| c.snapshot().libraries.is_empty());
    let offer = controller.snapshot().pending_folders[0].clone();
    controller
        .submit(Library(Accept { invitation: offer, empty_root: root.path().into() }))
        .expect("accept");
    server.until(&mut controller, |c| {
        c.snapshot().libraries.iter().any(|r| r.state == LibraryRegistrationState::Active)
    });
    let accepted = &controller.snapshot().libraries[0];
    assert_eq!(accepted.origin, LibraryOrigin::AcceptedRemote);
    assert_eq!(accepted.remote.addresses, [address]);
    assert!(!accepted.device_created_by_textora && !accepted.folder_created_by_textora);
    assert_eq!(
        server.writes,
        [
            "PUT /rest/config/folders/notes",
            "POST /rest/db/ignores?folder=notes",
            "POST /rest/db/scan?folder=notes"
        ]
    );
    controller.shutdown();
}

#[test]
fn folder_conflict_keeps_the_created_device_checkpoint_until_offline_removal() {
    let directory = tempfile::tempdir().expect("config");
    let root = tempfile::tempdir().expect("root");
    let mut online = SyncController::for_test(&directory);
    let mut server = Loopback::start(&mut online);
    server.stored.insert("/rest/config/folders/notes".into(), r#"{"id":"notes"}"#.into());
    let offer = online.snapshot().pending_folders[0].clone();
    let request = online
        .submit(Library(Accept { invitation: offer, empty_root: root.path().into() }))
        .expect("accept");
    server.until(&mut online, |c| !c.notices.is_empty());
    let failed = online.snapshot().libraries[0].clone();
    let LibraryRegistrationState::Error { message } = &failed.state else {
        panic!("conflicting folder must stop acceptance");
    };
    assert!(message.contains("folder already exists locally"));
    assert_eq!(
        online.drain_notices(),
        [SyncNotice::LibraryError { request_id: request, message: message.clone() }]
    );
    assert_eq!(failed.remote.addresses, [SYNCTHING_DYNAMIC_ADDRESS]);
    assert!(failed.device_created_by_textora);
    assert!(!failed.folder_created_by_textora);
    online.shutdown();

    let mut offline = SyncController::for_test(&directory);
    server.until(&mut offline, |c| {
        c.snapshot().connection == SyncConnectionState::AuthenticationRequired
    });
    assert_eq!(offline.snapshot().libraries, std::slice::from_ref(&failed));
    offline.submit(Library(RemoveMapping(failed.library_id))).expect("local removal");
    server.until(&mut offline, |c| c.snapshot().libraries.is_empty());
    offline.shutdown();
    let registry = LibraryRegistry::load(directory.path().into()).expect("saved removal");
    assert_eq!(registry.records().count(), 0);
    assert_eq!(server.writes, [format!("PUT /rest/config/devices/{REMOTE}")]);
}
