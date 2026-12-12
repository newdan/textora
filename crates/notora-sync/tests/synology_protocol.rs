#[path = "synology_protocol/mock.rs"]
mod mock;
#[path = "synology_protocol/pull_retry.rs"]
mod pull_retry;

use std::collections::BTreeSet;
use std::io::{self, Write};

use mock::{MockDsm, Request, Response};
use notora_sync::synology::{
    AttachmentTransfer, Client, Error, ErrorKind, LoginOutcome, NotebookAccess, RetryHint, Session,
};
use serde_json::{Value, json};

const AUTH: &str = "SYNO.API.Auth";
const QUERY: &str = "SYNO.API.Info";
const COMPOUND: &str = "SYNO.Entry.Request";
const APP_INFO: &str = "SYNO.NoteStation.Info";
const NOTEBOOK: &str = "SYNO.NoteStation.Notebook";
const NOTE: &str = "SYNO.NoteStation.Note";
const SID: &str = "fixture-session";
const TOKEN: &str = "fixture-token";
const SMALL_PDF: &[u8] = b"%PDF-1.7\noriginal bytes\n%%EOF";
const SMALL_PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 4, 0,
    0, 0, 181, 28, 12, 2, 0, 0, 0, 11, 73, 68, 65, 84, 120, 218, 99, 252, 255, 31, 0, 3, 3, 2, 0,
    239, 191, 107, 153, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

fn discovery() -> Response {
    Response::success(json!({
        AUTH: {"path": "entry.cgi", "minVersion": 3, "maxVersion": 7},
        COMPOUND: {"path": "entry.cgi", "minVersion": 1, "maxVersion": 1},
        NOTE: {"path": "entry.cgi", "minVersion": 1, "maxVersion": 3}
    }))
}

fn session(client: &Client, otp: Option<&str>) -> Session {
    match client.login("alice", "fixture-password", otp).expect("fixture login request") {
        LoginOutcome::Authenticated(session) => session,
        LoginOutcome::NeedsOtp => panic!("fixture should authenticate"),
    }
}

fn common_response(request: &Request) -> Option<Response> {
    match (request.field("api"), request.field("method")) {
        (QUERY, "query") => Some(discovery()),
        (AUTH, "login") => {
            assert_eq!(request.path, "/webapi/auth.cgi?enable_syno_token=yes");
            assert_eq!(request.field("account"), "alice");
            assert_eq!(request.field("passwd"), "fixture-password");
            assert_eq!(request.field("version"), "6");
            assert_eq!(request.field("format"), "sid");
            Some(Response::success(json!({"sid": SID, "synotoken": TOKEN})))
        }
        (AUTH, "logout") => {
            assert_eq!(request.field("_sid"), SID);
            Some(Response::success(json!({})))
        }
        _ => None,
    }
}

fn authenticated_dsm(respond: impl Fn(&Request) -> Response + Send + 'static) -> MockDsm {
    MockDsm::start(move |request| common_response(request).unwrap_or_else(|| respond(request)))
}

fn note_row() -> Value {
    json!({
        "object_id": "n1", "parent_id": "b1", "title": "周会",
        "ver": 8, "encrypt": false, "recycle": false,
    })
}

fn page(api: &str, collection: &str, total: u64, rows: Vec<Value>) -> Response {
    Response::success(json!({
        "result": [{"api": api, "success": true, "data": {"total": total, collection: rows}}]
    }))
}

#[test]
fn an_http_forbidden_response_is_not_an_otp_challenge() {
    let dsm = MockDsm::start(|request| match (request.field("api"), request.field("method")) {
        (QUERY, "query") => discovery(),
        (AUTH, "login") => Response::status("403 Forbidden"),
        unexpected => panic!("unexpected fixture operation: {unexpected:?}"),
    });

    let result = dsm.client().login("alice", "fixture-password", None);
    let Err(error) = result else { panic!("HTTP 403 is an HTTP error, not a DSM OTP challenge") };
    assert_eq!(error.kind(), ErrorKind::Http);
    assert_eq!(error.code(), Some(403));
    assert!(!error.is_verification_code_rejected());
}

#[test]
fn detects_otp_and_sends_token_header_to_both_access_checks() {
    let dsm = MockDsm::start(|request| {
        if request.field("api") == AUTH && request.field("method") == "login" {
            if request.field("otp_code").is_empty() {
                return Response::failure(403);
            }
            assert_eq!(request.field("otp_code"), "123456");
        }
        if let Some(response) = common_response(request) {
            return response;
        }
        assert_eq!(request.field("api"), COMPOUND);
        let operations = request.operations();
        let header_present = request.header("x-syno-token") == TOKEN;
        let results = operations
            .iter()
            .map(|operation| {
                let api = operation["api"].as_str().expect("fixture operation API");
                if !header_present {
                    let code = if api == APP_INFO { 119 } else { 105 };
                    return json!({"api": api, "success": false, "error": {"code": code}});
                }
                json!({"api": api, "success": true, "data": {}})
            })
            .collect::<Vec<_>>();
        Response::success(json!({"result": results}))
    });
    let client = dsm.client();
    assert!(matches!(
        client.login("alice", "fixture-password", None).expect("OTP challenge"),
        LoginOutcome::NeedsOtp
    ));
    let session = session(&client, Some("123456"));
    let diagnostics = session.diagnostics().expect("independent application and listing probes");
    assert!(diagnostics.application.is_ok());
    assert!(diagnostics.notebooks.is_ok());
    session.logout().expect("logout succeeds");
}

#[test]
fn diagnostic_export_uses_counts_and_removes_session_and_document_values() {
    const ACCOUNT: &str = "fixture-private-account";
    const PASSWORD: &str = "fixture-private-password";
    const OTP: &str = "938472";
    const API_PATH: &str = "fixture-private-auth.cgi";
    const NOTE_ID: &str = "fixture-private-note-id";
    const NOTEBOOK_ID: &str = "fixture-private-notebook-id";
    const TITLE: &str = "fixture-private-title";
    const BODY: &str = "fixture-private-html";
    const ATTACHMENT: &str = "fixture-private-attachment.pdf";
    const FILE_ID: &str = "fixture-private-file-id";
    let dsm = MockDsm::start(|request| match (request.field("api"), request.field("method")) {
        (QUERY, "query") => Response::success(json!({
            AUTH: {"path": API_PATH, "minVersion": 3, "maxVersion": 7},
        })),
        (AUTH, "login") if request.field("otp_code").is_empty() => Response::failure(403),
        (AUTH, "login") => {
            assert_eq!(request.field("account"), ACCOUNT);
            assert_eq!(request.field("passwd"), PASSWORD);
            assert_eq!(request.field("otp_code"), OTP);
            Response::success(json!({"sid": SID, "synotoken": TOKEN}))
        }
        (AUTH, "logout") => Response::success(json!({})),
        (COMPOUND, "request") if request.operations().len() == 2 => Response::success(json!({
            "result": [
                {"api": APP_INFO, "success": false, "error": {"code": 119, "description": BODY}},
                {"api": NOTEBOOK, "success": true, "data": {}}
            ],
        })),
        (COMPOUND, "request") => page(
            NOTEBOOK,
            "notebooks",
            1,
            vec![json!({
                "object_id": NOTEBOOK_ID, "title": TITLE, "perm": "ro",
            })],
        ),
        (NOTE, "get") => Response::success(json!({
            "object_id": NOTE_ID, "parent_id": NOTEBOOK_ID, "ver": 3,
            "title": TITLE, "content": BODY,
            "attachment": [{"file_id": FILE_ID, "ref": "fixture-private-reference", "name": ATTACHMENT, "size": SMALL_PDF.len(), "type": "application/pdf"}],
        })),
        (NOTE, "download") => Response::bytes("application/pdf", SMALL_PDF.to_vec()),
        unexpected => panic!("unexpected fixture operation: {unexpected:?}"),
    });
    let client = dsm.client();
    assert!(matches!(
        client.login(ACCOUNT, PASSWORD, None).expect("OTP challenge"),
        LoginOutcome::NeedsOtp
    ));
    let LoginOutcome::Authenticated(session) =
        client.login(ACCOUNT, PASSWORD, Some(OTP)).expect("login")
    else {
        panic!("fixture authenticates")
    };
    let access = session.diagnostics().expect("access probes");
    assert_eq!(access.application.expect_err("fixture denies application").code(), Some(119));
    assert_eq!(session.notebooks().expect("read notebooks").len(), 1);
    let note = session.note(NOTE_ID, NOTEBOOK_ID).expect("read note");
    assert_eq!(note.attachments[0].name, ATTACHMENT);
    session
        .download_attachment(&note, &note.attachments[0], &mut Vec::new())
        .expect("read attachment");
    session.confirm_detail(&note).expect("confirm attachment version");
    let snapshot = session.diagnostic_snapshot();
    session.logout().expect("logout");
    let encoded = snapshot.to_json().expect("serialize snapshot");
    for secret in [
        "127.0.0.1",
        ACCOUNT,
        PASSWORD,
        OTP,
        API_PATH,
        NOTE_ID,
        NOTEBOOK_ID,
        TITLE,
        BODY,
        ATTACHMENT,
        FILE_ID,
        SID,
        TOKEN,
        "fixture-private-reference",
        "reqwest",
    ] {
        assert!(!encoded.contains(secret), "diagnostic payload must omit {secret}");
    }
    let report: Value = serde_json::from_str(&encoded).expect("diagnostic JSON");
    let operations = report["operations"].as_array().expect("operations array");
    let operation = |name: &str| {
        operations.iter().find(|entry| entry["operation"] == name).expect("operation recorded")
    };
    assert_eq!(report["capabilities"]["auth"]["selected_version"], 6);
    assert_eq!(operation("login")["error_code"], 403);
    assert_eq!(operation("application_access")["error_code"], 119);
    assert_eq!(operation("notebook_list")["count"]["value"]["read_only"], 1);
    assert_eq!(operation("attachment_download")["count"]["value"], SMALL_PDF.len());
    assert_eq!(operation("attachment_version_check")["status"], "success");
    assert!(operations.iter().all(|entry| entry["elapsed_ms"].is_u64()));
    let with_logout = client.diagnostic_snapshot().to_json().expect("shared logout log");
    assert!(with_logout.contains("\"logout\""));
    assert!(!encoded.contains("\"logout\""));

    drop(dsm);
    let failure =
        client.login(ACCOUNT, PASSWORD, None).expect_err("stopped fixture is unreachable");
    assert_eq!(failure.kind(), ErrorKind::Network);
    let unreachable = client.diagnostic_snapshot().to_json().expect("network failure report");
    let report: Value = serde_json::from_str(&unreachable).expect("diagnostic JSON");
    let failure = report["operations"]
        .as_array()
        .and_then(|entries| entries.last())
        .expect("network failure logged");
    assert_eq!(failure["operation"], "discovery");
    assert_eq!(failure["error_kind"], "network");
    assert_eq!(failure.as_object().map(serde_json::Map::len), Some(4));
    assert!(!unreachable.contains("127.0.0.1"));
}

#[test]
fn strictly_pages_opaque_ids_without_issuing_content_writes() {
    let dsm = authenticated_dsm(|request| {
        if request.field("method") == "get" {
            assert_eq!(request.field("api"), NOTE);
            assert_eq!(request.field("object_id"), r#""n1""#);
            let mut detail = note_row();
            detail["content"] = json!("<p>候选原文</p>");
            return Response::success(detail);
        }
        assert_eq!(request.field("api"), COMPOUND);
        let operations = request.operations();
        let operation = &operations[0];
        assert_eq!(operation["method"], "list");
        match operation["api"].as_str().expect("API name") {
            NOTEBOOK => {
                let id = if operation["offset"] == 0 { "b1" } else { "b2" };
                page(
                    NOTEBOOK,
                    "notebooks",
                    2,
                    vec![json!({"object_id": id, "title": "同名", "perm": "ro"})],
                )
            }
            NOTE => page(NOTE, "notes", 1, vec![note_row()]),
            unexpected => panic!("unexpected read API: {unexpected}"),
        }
    });
    let session = session(&dsm.client(), None);
    let notebooks = session.notebooks().expect("all notebook pages");
    assert_eq!(
        notebooks.iter().map(|row| row.object_id.as_str()).collect::<BTreeSet<_>>(),
        BTreeSet::from(["b1", "b2"])
    );
    assert_eq!(notebooks[0].access, NotebookAccess::ReadOnly);
    let listed = session.notes().expect("one listed note");
    assert_eq!(listed[0].version, "8");
    let detail = session.note("n1", "b1").expect("confirmed note detail");
    assert_eq!(detail.html, "<p>候选原文</p>");
    let methods = dsm.methods();
    assert_eq!(
        methods,
        BTreeSet::from(["get".into(), "login".into(), "query".into(), "request".into()])
    );
}

#[test]
fn rejects_repeat_empty_and_unstable_pages_and_subrequest_errors() {
    for mode in ["repeat", "empty", "unstable", "denied"] {
        let dsm = authenticated_dsm(move |request| {
            if mode == "denied" {
                return Response::success(json!({
                    "result": [{"api": NOTE, "success": false, "error": {"code": 105}}]
                }));
            }
            let row = note_row();
            if request.operations()[0]["offset"] == 0 {
                return page(NOTE, "notes", 2, vec![row]);
            }
            match mode {
                "repeat" => page(NOTE, "notes", 2, vec![row]),
                "empty" => page(NOTE, "notes", 2, vec![]),
                "unstable" => page(NOTE, "notes", 1, vec![]),
                _ => unreachable!("mode already handled"),
            }
        });
        let result = session(&dsm.client(), None).notes().expect_err("incomplete listing");
        assert_eq!(
            result.kind(),
            if mode == "denied" { ErrorKind::AccessDenied } else { ErrorKind::InvalidResponse }
        );
    }
}

#[test]
fn rejects_cross_notebook_detail_and_reports_expired_session() {
    for mode in ["moved", "expired"] {
        let dsm = MockDsm::start(move |request| {
            common_response(request).unwrap_or_else(|| {
                if mode == "expired" {
                    return Response::failure(119);
                }
                let mut row = note_row();
                row["parent_id"] = json!("other");
                Response::success(row)
            })
        });
        let error = session(&dsm.client(), None)
            .note("n1", "b1")
            .expect_err("detail must be within selected notebook");
        assert_eq!(
            error.kind(),
            if mode == "expired" {
                ErrorKind::AuthenticationRequired
            } else {
                ErrorKind::RemoteChanged
            }
        );
    }
}

#[test]
fn rejects_non_https_and_cross_origin_redirects_without_replaying_login() {
    for server in [
        "http://192.0.2.1:5000",
        "https://alice:password@nas.example",
        "https://nas.example/?password=hidden",
        "https://nas.example/#fragment",
    ] {
        let error = Client::new(server).err().expect("invalid URL must be rejected");
        assert_eq!(error.kind(), ErrorKind::InvalidServer);
        assert!(!error.to_string().contains("password"));
    }

    let destination = MockDsm::start(|_| Response::success(json!({"sid": "should-not-be-used"})));
    let other_origin = format!("{}/webapi/auth.cgi", destination.url());
    let dsm = MockDsm::start(move |request| {
        if request.field("api") == QUERY {
            return discovery();
        }
        Response::redirect(&other_origin)
    });
    let error =
        dsm.client().login("alice", "fixture-password", None).expect_err("redirect must fail");
    assert_eq!(error.kind(), ErrorKind::Http);
    assert!(destination.methods().is_empty());
}

fn attachment_detail(bytes: &[u8], mime: &str) -> Value {
    use sha2::{Digest, Sha256};

    let mut detail = note_row();
    detail["content"] = json!("<p><img ref=\"fixture-ref\"></p>");
    detail["attachment"] = json!([{
        "name": "原件", "file_id": "file-1", "ref": "fixture-ref",
        "type": mime, "size": bytes.len(), "sha256": format!("{:x}", Sha256::digest(bytes))
    }]);
    detail
}

#[test]
fn streams_original_bytes_and_reports_digest() {
    for (bytes, mime) in [(SMALL_PDF, "application/pdf"), (SMALL_PNG, "image/png")] {
        let dsm = authenticated_dsm(move |request| {
            if request.field("method") == "get" {
                return Response::success(attachment_detail(bytes, mime));
            }
            assert_eq!(request.field("api"), NOTE);
            assert_eq!(request.field("method"), "download");
            assert_eq!(request.field("object_id"), r#""n1""#);
            assert_eq!(request.field("file_id"), r#""file-1""#);
            assert_eq!(request.field("ver"), "8");
            assert_eq!(request.field("thumb"), "");
            assert_eq!(request.field("version"), "3");
            assert_eq!(request.field("format"), r#""raw""#);
            assert_eq!(request.field("mode"), r#""download""#);
            assert_eq!(request.header("x-syno-token"), TOKEN);
            Response::bytes(mime, bytes.to_vec())
        });
        let mut received = Vec::new();
        let transfer = download_original(&dsm, &mut received).expect("complete original");
        assert_eq!(received, bytes);
        assert_eq!(transfer.bytes, bytes.len() as u64);
        assert_eq!(transfer.digest, blake3::hash(bytes).to_hex().as_str());
    }
}

#[test]
fn attachment_write_exhaustion_is_reported_without_leaking_local_destinations() {
    struct ShortWriter(Vec<u8>);
    const WRITABLE_BYTES: usize = 7;
    const PRIVATE_PATH: &str = "private-local-attachment-path";
    impl Write for ShortWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.0.len() == WRITABLE_BYTES {
                return Err(io::Error::new(io::ErrorKind::StorageFull, PRIVATE_PATH));
            }
            let accepted = bytes.len().min(WRITABLE_BYTES - self.0.len());
            self.0.extend_from_slice(&bytes[..accepted]);
            Ok(accepted)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let dsm = authenticated_dsm(|request| {
        if request.field("method") == "get" {
            return Response::success(attachment_detail(SMALL_PDF, "application/pdf"));
        }
        assert_eq!(request.field("method"), "download");
        Response::bytes("application/pdf", SMALL_PDF.to_vec())
    });
    let session = session(&dsm.client(), None);
    let detail = session.note("n1", "b1").expect("读取附件清单");
    let mut received = ShortWriter(Vec::new());
    let error = session
        .download_attachment(&detail, &detail.attachments[0], &mut received)
        .expect_err("磁盘写满不能得到完整传输回执");
    assert_eq!(received.0, SMALL_PDF[..WRITABLE_BYTES]);
    assert!(!error.to_string().contains(PRIVATE_PATH));
    let report = session.diagnostic_snapshot().to_json().expect("导出失败诊断");
    let encoded: Value = serde_json::from_str(&report).expect("诊断为 JSON");
    let transfer =
        encoded["operations"].as_array().expect("诊断操作列表").last().expect("保留失败原因");
    assert_eq!(transfer["operation"], "attachment_download");
    assert_eq!(transfer["error_kind"], "storage_full");
    assert!(!report.contains(PRIVATE_PATH));
}

#[test]
fn rejects_error_payload_truncation_and_bad_digest() {
    for mode in ["json", "html", "short", "short-clean", "digest"] {
        let dsm = authenticated_dsm(move |request| {
            if request.field("method") == "get" {
                return Response::success(attachment_detail(SMALL_PDF, "application/pdf"));
            }
            match mode {
                "json" => Response::failure(119),
                "html" => Response::bytes(
                    "application/octet-stream",
                    b"<!DOCTYPE html><title>DSM</title>".to_vec(),
                ),
                "short" => Response::bytes("application/pdf", SMALL_PDF[..12].to_vec())
                    .declared_length(SMALL_PDF.len()),
                "short-clean" => Response::bytes("application/pdf", SMALL_PDF[..12].to_vec()),
                "digest" => Response::bytes(
                    "application/pdf",
                    format!("%PDF-{}", "x".repeat(SMALL_PDF.len() - 5)).into_bytes(),
                ),
                _ => unreachable!("test case"),
            }
        });
        let mut received = Vec::new();
        let failure = download_original(&dsm, &mut received)
            .expect_err("invalid or incomplete original must not be published");
        assert_eq!(failure.retry_hint(), (mode == "short").then_some(RetryHint::Network), "{mode}");
    }
}

#[test]
fn a_long_dsm_error_disguised_as_an_original_is_rejected_before_staging() {
    let error_body = format!(
        r#"{{"description":"{}","error":{{"code":119}},"success":false}}"#,
        "private-fixture-details".repeat(5000)
    );
    let dsm = attachment_without_integrity_metadata(error_body.into_bytes());
    let mut received = Vec::new();
    let error = download_original(&dsm, &mut received).expect_err("长 DSM 错误响应不能成为附件");
    assert_eq!(error.kind(), ErrorKind::AuthenticationRequired);
    assert_eq!(error.code(), Some(119));
    assert!(received.is_empty(), "错误正文不能进入工作区暂存");
    assert!(!error.to_string().contains("private-fixture-details"));
}

#[test]
fn a_long_json_original_without_integrity_metadata_keeps_its_exact_bytes() {
    let original = format!("\u{feff} \n{{\"document\":\"{}\"}}\n", "fixture document".repeat(6000));
    let dsm = attachment_without_integrity_metadata(original.as_bytes().to_vec());
    let mut received = Vec::new();
    let transfer = download_original(&dsm, &mut received).expect("非 DSM 错误的原始 JSON 可以下载");
    assert_eq!(received, original.as_bytes());
    assert_eq!(transfer.bytes, original.len() as u64);
    assert_eq!(transfer.digest, blake3::hash(original.as_bytes()).to_hex().as_str());
}

#[test]
fn an_original_with_a_verified_digest_can_contain_a_dsm_error_envelope() {
    let original = format!(
        r#"{{"description":"{}","error":{{"code":119}},"success":false}}"#,
        "archived diagnostic".repeat(5000)
    );
    let detail = attachment_detail(original.as_bytes(), "application/json");
    let dsm = attachment_response(original.as_bytes().to_vec(), detail);
    let mut received = Vec::new();
    download_original(&dsm, &mut received).expect("摘要相符时保留原件，即使原件包含错误结构");
    assert_eq!(received, original.as_bytes());
}

#[test]
fn a_binary_labeled_html_login_with_a_comment_preamble_is_rejected_before_staging() {
    let long_comment = "proxy annotation ".repeat(5000);
    for introduction in [
        "".to_owned(),
        "<!-- short annotation -->\n".to_owned(),
        format!("<!-- {long_comment} -->\n<!-- second comment -->\n"),
    ] {
        let login_page = format!("\u{feff}\n{introduction}<BoDy><form>fixture login</form></BoDy>");
        let dsm = attachment_without_integrity_metadata(login_page.into_bytes());
        let mut received = Vec::new();
        let failure = download_original(&dsm, &mut received).expect_err("登录页不能进入附件暂存");
        assert_eq!(failure.kind(), ErrorKind::Transfer);
        assert!(received.is_empty());
        assert!(!failure.to_string().contains("fixture login"));
    }
}

#[test]
fn an_untyped_original_with_a_comment_and_a_similarly_named_xml_element_is_preserved() {
    let original = format!(
        "<!-- {} -->\n<bodyguard><title>fixture</title></bodyguard>",
        "original comment with <html> inside ".repeat(3000)
    );
    let dsm = attachment_without_integrity_metadata(original.as_bytes().to_vec());
    let mut received = Vec::new();
    download_original(&dsm, &mut received).expect("带注释的非 HTML 原件仍可下载");
    assert_eq!(received, original.as_bytes());
}

#[test]
fn a_verified_html_original_with_a_comment_preamble_is_preserved() {
    let original =
        format!("<!-- {} -->\n<body>archived fixture</body>", "original annotation ".repeat(5000));
    let detail = attachment_detail(original.as_bytes(), "text/html");
    let dsm = attachment_response(original.as_bytes().to_vec(), detail);
    let mut received = Vec::new();
    download_original(&dsm, &mut received).expect("摘要匹配的 HTML 原件应保留");
    assert_eq!(received, original.as_bytes());
}

fn download_original(dsm: &MockDsm, received: &mut Vec<u8>) -> Result<AttachmentTransfer, Error> {
    let session = session(&dsm.client(), None);
    let detail = session.note("n1", "b1").expect("读取测试笔记的附件清单");
    session.download_attachment(&detail, &detail.attachments[0], received)
}

fn attachment_without_integrity_metadata(download: Vec<u8>) -> MockDsm {
    let mut detail = note_row();
    detail["content"] = json!("<p>正文含普通附件</p>");
    detail["attachment"] = json!([{"name":"原件", "file_id":"file-1"}]);
    attachment_response(download, detail)
}

fn attachment_response(download: Vec<u8>, detail: Value) -> MockDsm {
    authenticated_dsm(move |request| {
        if request.field("method") == "get" {
            return Response::success(detail.clone());
        }
        assert_eq!(request.field("method"), "download");
        Response::bytes("application/octet-stream", download.clone())
    })
}

#[test]
fn rechecks_note_version_after_streaming() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let did_download = AtomicBool::new(false);
    let dsm = authenticated_dsm(move |request| {
        if request.field("method") == "get" {
            let mut detail = attachment_detail(SMALL_PDF, "application/pdf");
            if did_download.load(Ordering::Relaxed) {
                detail["ver"] = json!("nonnumeric-revision");
            }
            return Response::success(detail);
        }
        did_download.store(true, Ordering::Relaxed);
        Response::bytes("application/pdf", SMALL_PDF.to_vec())
    });
    let session = session(&dsm.client(), None);
    let detail = session.note("n1", "b1").expect("version before transfer");
    let mut staged = Vec::new();
    session
        .download_attachment(&detail, &detail.attachments[0], &mut staged)
        .expect("stream stages bytes");
    let error = session.confirm_detail(&detail).expect_err("version changed while downloading");
    assert_eq!(error.kind(), ErrorKind::RemoteChanged);
}

#[test]
fn reads_official_keyed_attachment_manifest_and_checks_its_md5() {
    let dsm = authenticated_dsm(|request| {
        if request.field("method") == "get" {
            let mut detail = note_row();
            detail["content"] = json!("<p><img ref=\"actual-ref\"></p>");
            detail["attachment"] = json!({
                "actual-file-id": {
                    "name": "周会.pdf", "size": SMALL_PDF.len(), "type": "application/pdf",
                    "ref": "actual-ref", "md5": "413cacafaba725071475b3f4cf2947b2"
                }
            });
            return Response::success(detail);
        }
        assert_eq!(request.field("file_id"), r#""actual-file-id""#);
        let mut corrupted = SMALL_PDF.to_vec();
        corrupted[9] = b'X';
        Response::bytes("application/pdf", corrupted)
    });
    let session = session(&dsm.client(), None);
    let detail = session.note("n1", "b1").expect("official keyed attachment object");
    let attachment = &detail.attachments[0];
    assert_eq!(attachment.file_id, "actual-file-id");
    assert_eq!(attachment.reference, "actual-ref");
    assert_eq!(attachment.name, "周会.pdf");
    let error = session
        .download_attachment(&detail, attachment, &mut Vec::new())
        .expect_err("server MD5 prevents publishing corrupted bytes");
    assert_eq!(error.kind(), ErrorKind::AttachmentDigestMismatch);
    assert!(error.to_string().contains("MD5"));
}

#[test]
fn reading_retryable_http_statuses_preserves_redacted_status_and_retry_after() {
    use std::time::Duration;

    for (status, code, header, retry_after) in [
        ("429 Too Many Requests", 429, Some("12"), Some(Duration::from_secs(12))),
        ("502 Bad Gateway", 502, None, None),
        ("503 Service Unavailable", 503, Some("malformed-secret"), None),
        ("504 Gateway Timeout", 504, Some("0"), Some(Duration::ZERO)),
    ] {
        let dsm = MockDsm::start(move |request| {
            common_response(request).unwrap_or_else(|| {
                let response = Response::status(status);
                match header {
                    Some(value) => response.header("Retry-After", value),
                    None => response,
                }
            })
        });
        let error = session(&dsm.client(), None).note("n1", "b1").expect_err("busy HTTP response");
        assert_eq!(error.kind(), ErrorKind::Http);
        assert_eq!(error.code(), Some(code));
        assert_eq!(error.retry_hint(), Some(RetryHint::ServerBusy { retry_after }));
        for private in ["hidden server details", "malformed-secret", SID, TOKEN] {
            assert!(!error.to_string().contains(private));
            assert!(!format!("{error:?}").contains(private));
        }
    }
}

#[test]
fn dsm_busy_reply_is_distinct_from_authentication_and_permission_failures() {
    for (code, kind, hint) in [
        (109, ErrorKind::ServerBusy, Some(RetryHint::ServerBusy { retry_after: None })),
        (110, ErrorKind::ServerBusy, Some(RetryHint::ServerBusy { retry_after: None })),
        (111, ErrorKind::ServerBusy, Some(RetryHint::ServerBusy { retry_after: None })),
        (117, ErrorKind::ServerBusy, Some(RetryHint::ServerBusy { retry_after: None })),
        (118, ErrorKind::ServerBusy, Some(RetryHint::ServerBusy { retry_after: None })),
        (105, ErrorKind::AccessDenied, None),
        (106, ErrorKind::AuthenticationRequired, None),
        (102, ErrorKind::ApiUnavailable, None),
    ] {
        let dsm = MockDsm::start(move |request| {
            common_response(request).unwrap_or_else(|| Response::failure(code))
        });
        let error = session(&dsm.client(), None).note("n1", "b1").expect_err("DSM rejected detail");
        assert_eq!(error.code(), Some(i64::try_from(code).expect("fixture code is small")));
        assert_eq!(error.kind(), kind);
        assert_eq!(error.retry_hint(), hint);
    }
}

#[test]
fn permanent_http_replies_and_invalid_server_addresses_have_no_retry_hint() {
    for status in ["401 Unauthorized", "403 Forbidden", "404 Not Found", "501 Not Implemented"] {
        let dsm = MockDsm::start(move |request| {
            common_response(request)
                .unwrap_or_else(|| Response::status(status).header("Retry-After", "30"))
        });
        let error = session(&dsm.client(), None).note("n1", "b1").expect_err("HTTP failure");
        assert_eq!(error.kind(), ErrorKind::Http);
        assert_eq!(error.retry_hint(), None);
    }
    let invalid = Client::new("http://example.invalid").err().expect("reject non-loopback HTTP");
    assert_eq!(invalid.retry_hint(), None);
}

#[test]
fn connection_refused_is_reported_as_a_network_failure() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("reserve loopback port");
    let url = format!("http://{}", listener.local_addr().expect("read loopback address"));
    drop(listener);
    let client = Client::new(&url).expect("valid local address");
    let error = client.login("alice", "fixture-password", None).expect_err("connection is refused");
    assert_eq!(error.kind(), ErrorKind::Network);
    assert_eq!(error.retry_hint(), Some(RetryHint::Network));
    assert_eq!(error.code(), None);
}

#[test]
fn a_tls_handshake_failure_has_no_retry_hint() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("reserve loopback port");
    let url = format!("https://{}", listener.local_addr().expect("read loopback address"));
    let server = std::thread::spawn(move || {
        let (mut connection, _) = listener.accept().expect("accept TLS client");
        connection
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
            .expect("respond with plaintext instead of TLS");
    });
    let client = Client::new(&url).expect("valid local HTTPS address");
    let error = client
        .login("alice", "fixture-password", None)
        .expect_err("plain HTTP cannot be used as TLS");
    server.join().expect("fixture response is sent");
    assert_eq!(error.kind(), ErrorKind::Tls);
    assert_eq!(error.retry_hint(), None);
}
