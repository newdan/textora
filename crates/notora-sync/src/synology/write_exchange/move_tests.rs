use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Value, json};
use uuid::Uuid;

use crate::send_engine::AttachmentCapability;
use crate::store::Source;
use crate::synology::write_contract::{
    AttachmentPart, CandidateRequest, NoteEdit, NoteRevision, edit,
};
use crate::synology::write_fixture::{HttpsFixture, Reply, Request, SID, TOKEN};
use crate::synology::{ErrorKind, LoginOutcome, Session};
use crate::write_dispatch::WriteGrant;

const ACCOUNT: &str = "fixture-move";
const ORIGIN: &str = "source-notebook";
const DESTINATION: &str = "destination-notebook";
const OBJECT: &str = "existing-note";
const VERSION: &str = "rev-007";

struct Fixture {
    endpoint: HttpsFixture,
    session: Session,
    source: Source,
}

impl Fixture {
    fn new(respond: impl Fn(Request) -> Reply + Send + 'static) -> Self {
        let endpoint = HttpsFixture::start(respond);
        let source = Source { id: Uuid::new_v4(), server: endpoint.url(), account: ACCOUNT.into() };
        let session = login(&endpoint);
        Self { endpoint, session, source }
    }

    fn grant(&self, notebook: &str) -> WriteGrant {
        WriteGrant::move_fixture(&self.session, &self.source, notebook)
    }
}

fn login(endpoint: &HttpsFixture) -> Session {
    let LoginOutcome::Authenticated(session) =
        endpoint.client().login(ACCOUNT, "fixture password", None).expect("fixture login")
    else {
        panic!("fixture login should not require a challenge");
    };
    session
}

fn candidate(notebook: &str, version: Value) -> CandidateRequest<'static> {
    edit(
        &NoteRevision::new(OBJECT, version).expect("fixture baseline"),
        NoteEdit { parent_id: Some(notebook), ..NoteEdit::default() },
        &[],
    )
    .expect("a conditionally changed parent")
}

#[test]
fn dedicated_target_notebook_uses_the_official_v2_create_contract() {
    const TITLE: &str = "Notora 移动验收 fixture";
    let fixture = Fixture::new(|request| {
        assert_eq!(request.path, "/webapi/entry.cgi/SYNO.NoteStation.Notebook");
        let fields = request.fields();
        assert_eq!(fields["api"], "SYNO.NoteStation.Notebook");
        assert_eq!(fields["method"], "create");
        assert_eq!(fields["version"], "2");
        assert_eq!(fields["title"], json!(TITLE).to_string());
        assert_eq!(fields["commit_msg"], json!({"device": "desktop"}).to_string());
        Reply::json(json!({"success": true, "data": {"object_id": DESTINATION}}))
    });
    assert!(fixture.session.create_acceptance_notebook(&fixture.source, "用户笔记本").is_err());
    assert_eq!(
        fixture
            .session
            .create_acceptance_notebook(&fixture.source, TITLE)
            .expect("创建合成测试目标"),
        DESTINATION,
    );
}

#[test]
fn the_synthetic_recycle_probe_can_only_submit_a_recoverable_delete_then_restore() {
    use crate::synology::write_contract::{recycle, restore};
    const TITLE: &str = "Notora 写入往返验收 fixture";
    let recycled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let state = Arc::clone(&recycled);
    let fixture = Fixture::new(move |request| {
        let fields = request.fields();
        assert_eq!(fields["object_id"], json!(OBJECT).to_string());
        match fields["method"].as_str() {
            "get" => Reply::json(json!({"success":true,"data":{
                "object_id":OBJECT,"parent_id": if state.load(Ordering::Acquire) { "fixture-trash" } else { ORIGIN },"ver":VERSION,"title":TITLE,
                "content":"<p>fixture</p>","recycle":state.load(Ordering::Acquire)
            }})),
            "delete" => {
                assert_eq!(fields["version"], "3");
                assert_eq!(fields["recycle"], "true");
                assert!(!fields.contains_key("ver"));
                assert!(!state.swap(true, Ordering::AcqRel));
                Reply::json(json!({"success":true,"data":{}}))
            }
            "restore" => {
                assert_eq!(fields["version"], "3");
                assert!(!fields.contains_key("ver"));
                assert!(!fields.contains_key("recycle"));
                assert!(state.swap(false, Ordering::AcqRel));
                Reply::json(json!({"success":true,"data":{}}))
            }
            _ => panic!("unexpected operation"),
        }
    });
    let grant = fixture.grant(ORIGIN);
    let active = fixture.session.note(OBJECT, ORIGIN).expect("active synthetic note");
    let recycle = recycle(OBJECT).expect("recoverable delete");
    let restore = restore(OBJECT).expect("restore contract");
    assert!(
        fixture
            .session
            .submit_acceptance_trash_change(&grant, &fixture.source, ORIGIN, &active, &restore)
            .is_err()
    );
    fixture
        .session
        .submit_acceptance_trash_change(&grant, &fixture.source, ORIGIN, &active, &recycle)
        .expect("recoverable delete through HTTPS");
    let trashed = fixture
        .session
        .read_acceptance_recycled_note(OBJECT, TITLE)
        .expect("recycled synthetic note");
    assert!(
        fixture
            .session
            .submit_acceptance_trash_change(
                &grant,
                &fixture.source,
                DESTINATION,
                &trashed,
                &restore
            )
            .is_err()
    );
    fixture
        .session
        .submit_acceptance_trash_change(&grant, &fixture.source, ORIGIN, &trashed, &restore)
        .expect("restored through HTTPS");
    assert!(!recycled.load(Ordering::Acquire));
}

#[test]
fn moves_the_exact_object_and_version_with_a_parent_only_https_form() {
    let fixture = Fixture::new(|request| {
        assert_eq!(request.path, "/webapi/entry.cgi/SYNO.NoteStation.Note");
        assert_eq!(request.headers["x-syno-token"], TOKEN);
        assert!(request.headers["content-type"].starts_with("application/x-www-form-urlencoded"));
        let fields = request.fields();
        assert_eq!(fields.len(), 10);
        assert_eq!(fields["api"], "SYNO.NoteStation.Note");
        assert_eq!(fields["method"], "set");
        assert_eq!(fields["version"], "3");
        assert_eq!(fields["object_id"], json!(OBJECT).to_string());
        assert_eq!(fields["ver"], json!(VERSION).to_string());
        assert_eq!(fields["check_conflict"], "true");
        assert_eq!(fields["parent_id"], json!(DESTINATION).to_string());
        assert_eq!(fields["commit_msg"], json!({"device":"desktop"}).to_string());
        assert_eq!(fields["_sid"], SID);
        assert_eq!(fields["SynoToken"], TOKEN);
        Reply::json(json!({"success": true}))
    });
    let origin = fixture.grant(ORIGIN);
    let destination = fixture.grant(DESTINATION);
    assert!(
        fixture
            .session
            .submit_conditional_move_with_gate(
                (&origin, ORIGIN),
                (&destination, DESTINATION),
                &fixture.source,
                &candidate(DESTINATION, json!(VERSION)),
                || true,
            )
            .expect("HTTPS acknowledges the move and leaves read-back to the caller")
    );
}

#[test]
fn each_notebook_needs_an_independent_move_grant_for_the_same_session() {
    let fixture = Fixture::new(|_| panic!("an unauthorized move reached the fixture"));
    let origin = fixture.grant(ORIGIN);
    let destination = fixture.grant(DESTINATION);
    let edit_only = WriteGrant::fixture(
        &fixture.session,
        &fixture.source,
        DESTINATION,
        AttachmentCapability::Unavailable,
    );
    let other_session = login(&fixture.endpoint);
    let other_destination = WriteGrant::move_fixture(&other_session, &fixture.source, DESTINATION);
    for (from, to) in
        [(&origin, &edit_only), (&origin, &other_destination), (&destination, &origin)]
    {
        let error = fixture
            .session
            .submit_conditional_move_with_gate(
                (from, ORIGIN),
                (to, DESTINATION),
                &fixture.source,
                &candidate(DESTINATION, json!(VERSION)),
                || panic!("scope is checked before the gate"),
            )
            .expect_err("both notebook roles need current grants");
        assert_eq!(error.kind(), ErrorKind::AccessDenied);
    }
}

#[test]
fn a_move_grant_does_not_allow_editing_title_content_or_attachments() {
    let fixture = Fixture::new(|_| panic!("unexpected note mutation reached the fixture"));
    let origin = fixture.grant(ORIGIN);
    let destination = fixture.grant(DESTINATION);
    let revision = NoteRevision::new(OBJECT, json!(3)).expect("fixture baseline");
    let wrong_parent = candidate("another-notebook", json!(3));
    let content = edit(
        &revision,
        NoteEdit {
            parent_id: Some(DESTINATION), html: Some("<p>edit</p>"), title: Some("重命名")
        },
        &[],
    )
    .expect("an ordinary multi-field candidate");
    let attachment = edit(
        &revision,
        NoteEdit { parent_id: Some(DESTINATION), ..NoteEdit::default() },
        &[AttachmentPart { filename: "file.png", reference: "fixture" }],
    )
    .expect("an ordinary multipart candidate");
    for invalid in [&wrong_parent, &content, &attachment] {
        let error = fixture
            .session
            .submit_conditional_move_with_gate(
                (&origin, ORIGIN),
                (&destination, DESTINATION),
                &fixture.source,
                invalid,
                || panic!("shape is checked before the gate"),
            )
            .expect_err("moving changes only a checked parent");
        assert_eq!(error.kind(), ErrorKind::InvalidResponse);
    }
}

#[test]
fn cancelling_the_move_keeps_the_http_client_from_sending() {
    let fixture = Fixture::new(|_| panic!("cancelled move must not send"));
    let origin = fixture.grant(ORIGIN);
    let destination = fixture.grant(DESTINATION);
    assert!(
        !fixture
            .session
            .submit_conditional_move_with_gate(
                (&origin, ORIGIN),
                (&destination, DESTINATION),
                &fixture.source,
                &candidate(DESTINATION, json!(7)),
                || false,
            )
            .expect("a paused move conclusively stopped before send")
    );
}

#[test]
fn a_lost_move_response_does_not_repeat_the_post() {
    let requests = Arc::new(AtomicUsize::new(0));
    let seen = requests.clone();
    let fixture = Fixture::new(move |request| {
        assert_eq!(request.fields()["ver"], "8");
        seen.fetch_add(1, Ordering::Relaxed);
        Reply::Disconnect
    });
    let origin = fixture.grant(ORIGIN);
    let destination = fixture.grant(DESTINATION);
    let error = fixture
        .session
        .submit_conditional_move_with_gate(
            (&origin, ORIGIN),
            (&destination, DESTINATION),
            &fixture.source,
            &candidate(DESTINATION, json!(8)),
            || true,
        )
        .expect_err("a dropped response cannot establish a committed move");
    assert_eq!(error.kind(), ErrorKind::Network);
    assert_eq!(requests.load(Ordering::Relaxed), 1);
}
