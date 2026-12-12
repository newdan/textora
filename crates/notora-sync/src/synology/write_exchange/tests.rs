use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Value, json};
use uuid::Uuid;

use crate::send_engine::AttachmentCapability;
use crate::store::Source;
use crate::synology::{WriteAttachment, write_fixture};
use crate::write_dispatch::{WriteGrant, verified_write_notebooks};

use super::super::super::write_contract::{
    AttachmentPart, CandidateRequest, NoteEdit, NoteRevision, create, edit,
};
use super::super::super::{Client, ErrorKind, LoginOutcome, RetryHint, Session};
use write_fixture::{HttpsFixture, Reply, SID, TOKEN};

const ACCOUNT: &str = "fixture-reader";
const NOTEBOOK: &str = "book";

fn source(fixture: &HttpsFixture) -> Source {
    Source { id: Uuid::new_v4(), server: fixture.url(), account: ACCOUNT.into() }
}

fn grant(session: &Session, source: &Source) -> WriteGrant {
    WriteGrant::fixture(session, source, NOTEBOOK, AttachmentCapability::Atomic)
}

fn attachment(bytes: &'static [u8]) -> WriteAttachment {
    WriteAttachment { reader: Box::new(Cursor::new(bytes)), length: bytes.len() as u64 }
}

fn login(fixture: &HttpsFixture) -> Session {
    match fixture
        .client()
        .login(ACCOUNT, "local-fixture-password", None)
        .expect("fixture login succeeds")
    {
        LoginOutcome::Authenticated(session) => session,
        LoginOutcome::NeedsOtp => panic!("fixture credentials need no challenge"),
    }
}

fn checked_edit() -> CandidateRequest<'static> {
    edit(
        &NoteRevision::new("existing", json!("opaque-ver")).expect("fixture revision"),
        NoteEdit { title: Some("周会"), ..NoteEdit::default() },
        &[],
    )
    .expect("candidate describes a conditional title edit")
}

#[test]
fn authenticates_against_the_pinned_ca_and_sends_the_opaque_version_as_a_form_field() {
    let fixture = HttpsFixture::start(|request| {
        assert_eq!(request.path, "/webapi/entry.cgi/SYNO.NoteStation.Note");
        assert_eq!(request.headers["x-syno-token"], TOKEN);
        let fields = request.fields();
        assert_eq!(fields["api"], "SYNO.NoteStation.Note");
        assert_eq!(fields["method"], "set");
        assert_eq!(fields["version"], "3");
        assert_eq!(fields["ver"], r#""opaque-ver""#);
        assert_eq!(fields["object_id"], r#""existing""#);
        assert_eq!(fields["check_conflict"], "true");
        assert_eq!(fields["title"], r#""周会""#);
        assert_eq!(fields["_sid"], SID);
        assert_eq!(fields["SynoToken"], TOKEN);
        // Only the response acknowledgement is consumed. Its alleged version is ignored.
        Reply::json(json!({"success": true, "data": {"object_id": "existing", "ver": 8}}))
    });
    let untrusted = Client::new(&fixture.url()).expect("valid HTTPS endpoint");
    let error = untrusted
        .login(ACCOUNT, "local-fixture-password", None)
        .expect_err("unknown root is rejected");
    assert_eq!(error.kind(), ErrorKind::Tls);
    assert_eq!(error.retry_hint(), None);

    let session = login(&fixture);
    let source = source(&fixture);
    assert!(verified_write_notebooks(&source, &session).is_empty());
    let grant = grant(&session, &source);
    let request = checked_edit();
    session
        .submit_conditional_edit(&grant, &source, NOTEBOOK, &request, vec![])
        .expect("the authorized conditional edit is acknowledged");
}

#[test]
fn a_cancelled_request_gate_never_hands_a_candidate_to_the_http_client() {
    let fixture = HttpsFixture::start(|_| panic!("cancelled write must not reach the server"));
    let session = login(&fixture);
    let source = source(&fixture);
    let grant = grant(&session, &source);
    let sent = session
        .submit_conditional_edit_with_gate(
            &grant,
            &source,
            NOTEBOOK,
            &checked_edit(),
            vec![],
            || false,
        )
        .expect("stopping before the network write has a known outcome");
    assert!(!sent);
}

#[test]
fn write_diagnostics_record_transmitted_results_without_exporting_document_values() {
    const PRIVATE_BODY: &str = "<p>diagnostic-private-body</p>";
    const PRIVATE_TITLE: &str = "diagnostic-private-title";
    const PRIVATE_NOTE: &str = "diagnostic-private-note";
    const PRIVATE_VERSION: &str = "diagnostic-private-version";
    let submissions = Arc::new(AtomicUsize::new(0));
    let observed = submissions.clone();
    let fixture = HttpsFixture::start(move |request| {
        assert_eq!(request.fields()["method"], "set");
        if observed.fetch_add(1, Ordering::Relaxed) == 0 {
            Reply::json(json!({
                "success": false,
                "error": {"code": 1064, "message": "diagnostic-private-server-error"}
            }))
        } else {
            Reply::json(json!({"success": true, "data": {"object_id": PRIVATE_NOTE}}))
        }
    });
    let session = login(&fixture);
    let source = source(&fixture);
    let grant = grant(&session, &source);
    let request = edit(
        &NoteRevision::new(PRIVATE_NOTE, json!(PRIVATE_VERSION)).expect("创建合成笔记修订"),
        NoteEdit { title: Some(PRIVATE_TITLE), html: Some(PRIVATE_BODY), ..NoteEdit::default() },
        &[],
    )
    .expect("创建条件编辑请求");
    assert!(
        !session
            .submit_conditional_edit_with_gate(&grant, &source, NOTEBOOK, &request, vec![], || {
                false
            })
            .expect("在网络提交前暂停")
    );
    let error = session
        .submit_conditional_edit(&grant, &source, NOTEBOOK, &request, vec![])
        .expect_err("远端拒绝本次提交");
    assert_eq!(error.code(), Some(1064));
    assert!(error.is_conditional_edit_conflict());
    session
        .submit_conditional_edit(&grant, &source, NOTEBOOK, &request, vec![])
        .expect("独立合成提交得到确认");

    let snapshot = session.diagnostic_snapshot().to_json().expect("导出脱敏诊断");
    let json: Value = serde_json::from_str(&snapshot).expect("读取诊断 JSON");
    let writes = json["operations"]
        .as_array()
        .expect("诊断包含操作列表")
        .iter()
        .filter(|entry| entry["operation"] == "note_edit")
        .collect::<Vec<_>>();
    let [rejected, acknowledged] = writes.as_slice() else {
        panic!("只记录实际尝试提交的两次调用");
    };
    assert_eq!(submissions.load(Ordering::Relaxed), 2);
    assert_eq!(rejected["status"], "failure");
    assert_eq!(rejected["error_code"], 1064);
    assert_eq!(acknowledged["status"], "success");
    assert_eq!(acknowledged["count"], json!({"unit": "attachments", "value": 0}));
    assert!(writes.iter().all(|entry| entry["elapsed_ms"].is_u64()));
    for secret in [
        PRIVATE_BODY,
        PRIVATE_TITLE,
        PRIVATE_NOTE,
        PRIVATE_VERSION,
        "diagnostic-private-server-error",
        SID,
        TOKEN,
        ACCOUNT,
        "local-fixture-password",
    ] {
        assert!(!snapshot.contains(secret), "导出只包含允许公开的诊断字段");
    }
}

#[test]
fn passes_the_matching_multipart_fields_and_binary_attachments_to_reqwest() {
    const SCREENSHOT: &[u8] = b"\x89PNG\r\n\0image\xff";
    const DOCUMENT: &[u8] = b"%PDF-1.7\r\n\0pdf\x81";
    let fixture = HttpsFixture::start(|request| {
        let Some((path, query)) = request.path.split_once('?') else {
            return Reply::json(json!({"success": false, "error": {"code": 105}}));
        };
        assert_eq!(path, "/webapi/entry.cgi/SYNO.NoteStation.Note");
        let routing = url::form_urlencoded::parse(query.as_bytes())
            .into_owned()
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(routing["api"], "SYNO.NoteStation.Note");
        assert_eq!(routing["method"], "set");
        assert_eq!(routing["version"], "3");
        assert_eq!(routing["_sid"], SID);
        assert_eq!(routing.len(), 4);
        let fields = request.fields();
        assert_eq!(request.headers["x-syno-token"], TOKEN);
        let body_keys = request
            .parts()
            .into_iter()
            .filter(|part| part.filename.is_none())
            .map(|part| part.name)
            .collect::<Vec<_>>();
        assert!(body_keys.iter().all(|key| !routing.contains_key(key) && key != "SynoToken"));
        assert_eq!(fields["ver"], "77");
        assert_eq!(fields["check_conflict"], "true");
        assert_eq!(fields["content"], r#""<p>正文</p>""#);
        let resources =
            serde_json::from_str::<Value>(&fields["attachment"]).expect("attachment manifest JSON");
        assert_eq!(resources[0]["ref"], "inline-screenshot");
        assert_eq!(resources[1]["ref"], "document");
        let files =
            request.parts().into_iter().filter(|part| part.filename.is_some()).collect::<Vec<_>>();
        assert_eq!(files.len(), 2);
        for (index, (filename, bytes)) in
            [("capture.png", SCREENSHOT), ("minutes.pdf", DOCUMENT)].into_iter().enumerate()
        {
            assert_eq!(resources[index]["name"], files[index].name);
            assert_eq!(resources[index]["format"], "raw");
            assert_eq!(files[index].filename.as_deref(), Some(filename));
            assert_eq!(files[index].bytes, bytes);
        }
        Reply::json(json!({"success": true}))
    });
    let session = login(&fixture);
    let source = source(&fixture);
    let grant = grant(&session, &source);
    let request = edit(
        &NoteRevision::new("existing", json!(77)).expect("fixture revision"),
        NoteEdit { html: Some("<p>正文</p>"), ..NoteEdit::default() },
        &[
            AttachmentPart { filename: "capture.png", reference: "inline-screenshot" },
            AttachmentPart { filename: "minutes.pdf", reference: "document" },
        ],
    )
    .expect("candidate has two matching multipart files");
    session
        .submit_conditional_edit(
            &grant,
            &source,
            NOTEBOOK,
            &request,
            vec![attachment(SCREENSHOT), attachment(DOCUMENT)],
        )
        .expect("the authorized multipart edit is acknowledged");
}

#[test]
fn the_fixture_can_reject_a_stale_version_when_the_candidate_carries_the_version_check() {
    let remote_version = Arc::new(AtomicUsize::new(78));
    let observed = remote_version.clone();
    let fixture = HttpsFixture::start(move |request| {
        let fields = request.fields();
        let version = fields["ver"].parse::<usize>().expect("fixture uses numeric revisions");
        if fields["check_conflict"] == "true" && version != observed.load(Ordering::Relaxed) {
            return Reply::json(json!({"success": false, "error": {"code": 9876}}));
        }
        observed.fetch_add(1, Ordering::Relaxed);
        Reply::json(json!({"success": true}))
    });
    let session = login(&fixture);
    let source = source(&fixture);
    let grant = grant(&session, &source);
    let request = edit(
        &NoteRevision::new("existing", json!(77)).expect("a previous revision"),
        NoteEdit { title: Some("旧版本上的标题"), ..NoteEdit::default() },
        &[],
    )
    .expect("candidate describes a conditional edit");
    let failure = session
        .submit_conditional_edit(&grant, &source, NOTEBOOK, &request, vec![])
        .expect_err("the synthetic stale revision cannot be acknowledged");
    assert_eq!(remote_version.load(Ordering::Relaxed), 78);
    assert_eq!(failure.code(), Some(9876));
}

#[test]
fn attachment_manifest_without_its_parts_never_reaches_the_server() {
    let fixture = HttpsFixture::start(|_| panic!("the fixture must receive no candidate write"));
    let session = login(&fixture);
    let source = source(&fixture);
    let grant = grant(&session, &source);
    let request = edit(
        &NoteRevision::new("existing", json!(77)).expect("fixture revision"),
        NoteEdit { html: Some("<img ref='inline'>"), ..NoteEdit::default() },
        &[AttachmentPart { filename: "capture.png", reference: "inline" }],
    )
    .expect("candidate has an attachment part");
    let error = session
        .submit_conditional_edit(&grant, &source, NOTEBOOK, &request, vec![])
        .expect_err("missing file bytes are rejected locally");
    assert_eq!(error.kind(), ErrorKind::InvalidResponse);
}

#[test]
fn permissions_are_classified_without_returning_sensitive_response_text() {
    let fixture = HttpsFixture::start(|_| {
        Reply::json(json!({
            "success": false, "error": {"code": 105, "message": "untrusted secret fixture-write-session"},
        }))
    });
    let session = login(&fixture);
    let source = source(&fixture);
    let grant = grant(&session, &source);
    let request = checked_edit();
    let error = session
        .submit_conditional_edit(&grant, &source, NOTEBOOK, &request, vec![])
        .expect_err("a documented access denial is returned");
    assert_eq!(error.kind(), ErrorKind::AccessDenied);
    assert_eq!(error.code(), Some(105));
    assert!(!error.to_string().contains(SID));
}

#[test]
fn a_create_candidate_is_rejected_without_sending() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let observed = attempts.clone();
    let fixture = HttpsFixture::start(move |request| {
        assert_eq!(request.fields()["method"], "create");
        observed.fetch_add(1, Ordering::Relaxed);
        Reply::Disconnect
    });
    let session = login(&fixture);
    let source = source(&fixture);
    let grant = grant(&session, &source);
    let request = create("book", "周会", "<p>待核对</p>").expect("valid candidate");
    let error = session
        .submit_conditional_edit(&grant, &source, NOTEBOOK, &request, vec![])
        .expect_err("create cannot be sent");
    assert_eq!(error.kind(), ErrorKind::InvalidResponse);
    assert_eq!(attempts.load(Ordering::Relaxed), 0);
}

#[test]
fn a_grant_cannot_cross_sessions_and_redirects_do_not_forward_credentials_or_writes() {
    let external_writes = Arc::new(AtomicUsize::new(0));
    let observed = external_writes.clone();
    let other = HttpsFixture::start(move |_| {
        observed.fetch_add(1, Ordering::Relaxed);
        Reply::json(json!({"success": true}))
    });
    let other_endpoint = format!("{}/receiver", other.url());
    let origin = HttpsFixture::start(move |_| Reply::Redirect(other_endpoint.clone()));
    let session = login(&origin);
    let fresh_session_same_origin = login(&origin);
    let other_session = login(&other);
    let request = checked_edit();

    let source = source(&origin);
    let grant = grant(&session, &source);
    for target in [&fresh_session_same_origin, &other_session] {
        let error = target
            .submit_conditional_edit(&grant, &source, NOTEBOOK, &request, vec![])
            .expect_err("the grant cannot travel");
        assert_eq!(error.kind(), ErrorKind::AccessDenied);
    }
    let error = session
        .submit_conditional_edit(&grant, &source, NOTEBOOK, &request, vec![])
        .expect_err("a redirect is not an acknowledgement");
    assert_eq!(error.kind(), ErrorKind::Http);
    assert_eq!(error.code(), Some(307));
    assert_eq!(external_writes.load(Ordering::Relaxed), 0);
}

#[test]
fn a_grant_cannot_authorize_a_different_account_base_or_notebook() {
    let fixture = HttpsFixture::start(|_| panic!("unauthorized write reached the fixture"));
    let session = login(&fixture);
    let source = source(&fixture);
    let grant = grant(&session, &source);
    let edit = checked_edit();

    let wrong_account = Source { account: "another-reader".into(), ..source.clone() };
    let wrong_base = Source { server: format!("{}/proxy", source.server), ..source.clone() };
    let different_request_path =
        Source { server: format!("{}//", source.server), ..source.clone() };
    for other in [&wrong_account, &wrong_base, &different_request_path] {
        assert!(!session.matches_write_source(other));
        let error = session
            .submit_conditional_edit(&grant, other, NOTEBOOK, &edit, vec![])
            .expect_err("source must match the authenticated session");
        assert_eq!(error.kind(), ErrorKind::AccessDenied);
    }
    let error = session
        .submit_conditional_edit(&grant, &source, "other-book", &edit, vec![])
        .expect_err("the grant is notebook-specific");
    assert_eq!(error.kind(), ErrorKind::AccessDenied);
}

#[test]
fn a_body_edit_with_move_metadata_or_ungranted_files_never_sends() {
    let fixture = HttpsFixture::start(|_| panic!("unsupported write reached the fixture"));
    let session = login(&fixture);
    let source = source(&fixture);
    let grant = WriteGrant::fixture(&session, &source, NOTEBOOK, AttachmentCapability::Unavailable);
    let revision = NoteRevision::new("existing", json!(77)).expect("fixture revision");
    let movement = edit(
        &revision,
        NoteEdit { title: Some("更新"), parent_id: Some("other-book"), ..NoteEdit::default() },
        &[],
    )
    .expect("pure request candidate");
    let failure = session
        .submit_conditional_edit(&grant, &source, NOTEBOOK, &movement, vec![])
        .expect_err("a body edit grant cannot move a note");
    assert_eq!(failure.kind(), ErrorKind::InvalidResponse);

    let multipart = edit(
        &revision,
        NoteEdit { html: Some("<img ref='inline'>"), ..NoteEdit::default() },
        &[AttachmentPart { filename: "capture.png", reference: "inline" }],
    )
    .expect("pure multipart candidate");
    let failure = session
        .submit_conditional_edit(&grant, &source, NOTEBOOK, &multipart, vec![attachment(b"file")])
        .expect_err("an edit-only grant cannot send attachments");
    assert_eq!(failure.kind(), ErrorKind::AccessDenied);
}

#[test]
fn a_fallback_or_old_note_api_does_not_authorize_a_write() {
    let auth = json!({"path": "entry.cgi", "minVersion": 3, "maxVersion": 7});
    for registry in [
        json!({"SYNO.API.Auth": auth}),
        json!({"SYNO.API.Auth": auth, "SYNO.NoteStation.Note": {"path": "entry.cgi", "minVersion": 2, "maxVersion": 2}}),
    ] {
        let fixture = HttpsFixture::start_with_registry(registry, |_| {
            panic!("unadvertised write reached the fixture")
        });
        let session = login(&fixture);
        let source = source(&fixture);
        let grant = grant(&session, &source);
        let error = session
            .submit_conditional_edit(&grant, &source, NOTEBOOK, &checked_edit(), vec![])
            .expect_err("write capability must be advertised for the checked version");
        assert_eq!(error.kind(), ErrorKind::ApiUnavailable);
    }
}

#[test]
fn losing_a_conditional_edit_response_sends_only_once() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let observed = attempts.clone();
    let fixture = HttpsFixture::start(move |request| {
        assert_eq!(request.fields()["method"], "set");
        observed.fetch_add(1, Ordering::Relaxed);
        Reply::Disconnect
    });
    let session = login(&fixture);
    let source = source(&fixture);
    let grant = grant(&session, &source);
    let error = session
        .submit_conditional_edit(&grant, &source, NOTEBOOK, &checked_edit(), vec![])
        .expect_err("the grant obtains no acknowledgement after a connection drop");
    assert_eq!(error.kind(), ErrorKind::Network);
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
}

#[test]
fn retryable_http_status_does_not_retry_or_acknowledge_a_conditional_write() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let observed = attempts.clone();
    let fixture = HttpsFixture::start(move |request| {
        let fields = request.fields();
        assert_eq!(fields["method"], "set");
        assert_eq!(fields["ver"], r#""opaque-ver""#);
        assert_eq!(fields["check_conflict"], "true");
        observed.fetch_add(1, Ordering::Relaxed);
        Reply::Status { line: "503 Service Unavailable", retry_after: "15" }
    });
    let session = login(&fixture);
    let source = source(&fixture);
    let grant = grant(&session, &source);

    let error = session
        .submit_conditional_edit(&grant, &source, NOTEBOOK, &checked_edit(), vec![])
        .expect_err("a busy server supplies no write acknowledgement");
    assert_eq!(error.kind(), ErrorKind::Http);
    assert_eq!(error.code(), Some(503));
    assert_eq!(
        error.retry_hint(),
        Some(RetryHint::ServerBusy { retry_after: Some(std::time::Duration::from_secs(15)) })
    );
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
}
