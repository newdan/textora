use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::json;
use uuid::Uuid;

use crate::outbox::RemoteRevision;
use crate::send_engine::{AttachmentCapability, Submission};
use crate::store::Source;
use crate::synology::write_contract::{
    AttachmentPart, EditAttachmentPart, NoteEdit, NoteRevision, create, create_with_attachments,
    edit,
};
use crate::synology::write_fixture::{HttpsFixture, Reply, Request, SID, TOKEN};
use crate::synology::{ErrorKind, LoginOutcome, Session, WriteAttachment};
use crate::write_dispatch::WriteGrant;

const ACCOUNT: &str = "fixture-create";
const NOTEBOOK: &str = "fixture-notebook";
const TITLE: &str = "离线草稿";
const HTML: &str = "<p>本地正文</p>";
const ORIGINAL_BYTES: &[u8] = b"%PDF-1.7\0\xff\r\noriginal";

struct Fixture {
    endpoint: HttpsFixture,
    session: Session,
    source: Source,
}

fn creation_original() -> WriteAttachment {
    WriteAttachment {
        reader: Box::new(Cursor::new(ORIGINAL_BYTES)),
        length: ORIGINAL_BYTES.len() as u64,
    }
}

#[test]
fn multipart_create_sends_the_approved_original_and_returns_only_the_receipt() {
    let fixture = Fixture::new(|request| {
        let (path, query) =
            request.path.split_once('?').expect("multipart routing is in the query");
        assert_eq!(path, "/webapi/entry.cgi/SYNO.NoteStation.Note");
        let routing: std::collections::BTreeMap<_, _> =
            url::form_urlencoded::parse(query.as_bytes()).into_owned().collect();
        assert_eq!(routing["api"], "SYNO.NoteStation.Note");
        assert_eq!(routing["method"], "create");
        assert_eq!(routing["version"], "3");
        assert_eq!(routing["_sid"], SID);
        assert_eq!(routing.len(), 4);
        assert_eq!(request.headers["x-syno-token"], TOKEN);
        let fields = request.fields();
        assert_eq!(fields["parent_id"], json!(NOTEBOOK).to_string());
        assert_eq!(fields["content"], json!(HTML).to_string());
        let parts = request.parts();
        assert!(
            parts.iter().all(|part| !routing.contains_key(&part.name) && part.name != "SynoToken")
        );
        let files: Vec<_> = parts.iter().filter(|part| part.filename.is_some()).collect();
        let [file] = files.as_slice() else { panic!("exactly one original is sent") };
        assert_eq!(file.filename.as_deref(), Some("minutes.pdf"));
        assert_eq!(file.bytes, ORIGINAL_BYTES);
        let descriptor: serde_json::Value =
            serde_json::from_str(&fields["attachment"]).expect("attachment descriptor");
        assert_eq!(descriptor, json!([{"name": file.name, "action": "create", "format": "raw"}]));
        Reply::json(json!({"success": true, "data": {"object_id": "new-note", "ver": 42}}))
    });
    let grant = WriteGrant::multipart_create_fixture(&fixture.session, &fixture.source, NOTEBOOK);
    let candidate = create_with_attachments(
        NOTEBOOK,
        TITLE,
        HTML,
        &[EditAttachmentPart { filename: "minutes.pdf", reference: None }],
    )
    .expect("构建 multipart 新建");
    let result = fixture
        .session
        .submit_multipart_create_with_gate(
            &grant,
            &fixture.source,
            NOTEBOOK,
            &candidate,
            vec![creation_original()],
            || true,
        )
        .expect("读取新建回执");
    assert_eq!(
        result,
        Submission::Revision(RemoteRevision {
            notebook_id: NOTEBOOK.into(),
            object_id: "new-note".into(),
            version: "42".into(),
        })
    );
}

#[test]
fn multipart_create_requires_its_own_grant_and_respects_the_final_gate() {
    let fixture = Fixture::new(|_| panic!("blocked request must never reach the NAS"));
    let grant = WriteGrant::multipart_create_fixture(&fixture.session, &fixture.source, NOTEBOOK);
    let candidate = create_with_attachments(
        NOTEBOOK,
        TITLE,
        HTML,
        &[EditAttachmentPart { filename: "minutes.pdf", reference: None }],
    )
    .expect("构建 multipart 新建");
    let denied = fixture
        .session
        .submit_multipart_create_with_gate(
            &fixture.grant(),
            &fixture.source,
            NOTEBOOK,
            &candidate,
            vec![creation_original()],
            || true,
        )
        .expect_err("只有纯正文权限时阻止上传");
    assert_eq!(denied.kind(), ErrorKind::AccessDenied);
    let incomplete = fixture
        .session
        .submit_multipart_create_with_gate(
            &grant,
            &fixture.source,
            NOTEBOOK,
            &candidate,
            vec![],
            || true,
        )
        .expect_err("缺少原件时阻止发送");
    assert_eq!(incomplete.kind(), ErrorKind::InvalidResponse);
    let paused = fixture
        .session
        .submit_multipart_create_with_gate(
            &grant,
            &fixture.source,
            NOTEBOOK,
            &candidate,
            vec![creation_original()],
            || false,
        )
        .expect("最后一刻暂停应当停止发送");
    assert_eq!(paused, Submission::NotSent);
}

impl Fixture {
    fn new(respond: impl Fn(Request) -> Reply + Send + 'static) -> Self {
        let endpoint = HttpsFixture::start(respond);
        let source = Source { id: Uuid::new_v4(), server: endpoint.url(), account: ACCOUNT.into() };
        let LoginOutcome::Authenticated(session) =
            endpoint.client().login(ACCOUNT, "fixture password", None).expect("fixture login")
        else {
            panic!("fixture login should not require a challenge");
        };
        Self { endpoint, session, source }
    }

    fn grant(&self) -> WriteGrant {
        WriteGrant::create_fixture(&self.session, &self.source, NOTEBOOK)
    }
}

#[test]
fn sends_only_the_expected_create_fields_and_returns_the_new_revision() {
    let fixture = Fixture::new(|request| {
        assert_eq!(request.path, "/webapi/entry.cgi/SYNO.NoteStation.Note");
        assert_eq!(request.headers["x-syno-token"], TOKEN);
        let fields = request.fields();
        assert_eq!(fields.len(), 10);
        assert_eq!(fields["api"], "SYNO.NoteStation.Note");
        assert_eq!(fields["method"], "create");
        assert_eq!(fields["version"], "3");
        assert_eq!(fields["parent_id"], json!(NOTEBOOK).to_string());
        assert_eq!(fields["title"], json!(TITLE).to_string());
        assert_eq!(fields["content"], json!(HTML).to_string());
        assert_eq!(fields["encrypt"], "false");
        assert_eq!(
            fields["commit_msg"],
            json!({"device": "desktop", "listable": false, "first_version": false}).to_string()
        );
        assert_eq!(fields["_sid"], SID);
        assert_eq!(fields["SynoToken"], TOKEN);
        Reply::json(
            json!({"success": true, "data": {"object_id": "created", "ver": "opaque", "parent_id": NOTEBOOK}}),
        )
    });
    let candidate = create(NOTEBOOK, TITLE, HTML).expect("build the create request");
    let result = fixture
        .session
        .submit_create_with_gate(&fixture.grant(), &fixture.source, NOTEBOOK, &candidate, || true)
        .expect("create response can identify the target for independent read-back");
    assert_eq!(
        result,
        Submission::Revision(RemoteRevision {
            notebook_id: NOTEBOOK.into(),
            object_id: "created".into(),
            version: "opaque".into(),
        })
    );
}

#[test]
fn only_complete_create_identity_can_be_used_for_read_back() {
    for (response, expected) in [
        (json!({"success": true}), Submission::Acknowledged),
        (json!({"success": true, "data": null}), Submission::Acknowledged),
        (json!({"success": true, "data": {"object_id": "created"}}), Submission::Acknowledged),
        (json!({"success": true, "data": {"ver": 42}}), Submission::Acknowledged),
        (json!({"success": true, "data": {"object_id": "", "ver": 42}}), Submission::Acknowledged),
        (
            json!({"success": true, "data": {"object_id": "created", "ver": 3.25}}),
            Submission::Acknowledged,
        ),
        (
            json!({"success": true, "data": {"object_id": "created", "ver": 42, "parent_id": "different"}}),
            Submission::Acknowledged,
        ),
        (
            json!({"success": true, "data": {"object_id": "created", "ver": 42}}),
            Submission::Revision(RemoteRevision {
                notebook_id: NOTEBOOK.into(),
                object_id: "created".into(),
                version: "42".into(),
            }),
        ),
    ] {
        let fixture = Fixture::new(move |_| Reply::json(response.clone()));
        let candidate = create(NOTEBOOK, TITLE, HTML).expect("build the create request");
        let result = fixture
            .session
            .submit_create_with_gate(
                &fixture.grant(),
                &fixture.source,
                NOTEBOOK,
                &candidate,
                || true,
            )
            .expect("the positive response stays subject to subsequent verification");
        assert_eq!(result, expected);
    }
}

#[test]
fn a_cancelled_create_never_reaches_the_fixture() {
    let fixture = Fixture::new(|_| panic!("cancelled create must never send"));
    let candidate = create(NOTEBOOK, TITLE, HTML).expect("build the create request");
    let result = fixture
        .session
        .submit_create_with_gate(&fixture.grant(), &fixture.source, NOTEBOOK, &candidate, || false)
        .expect("cancelling before HTTP is definitive");
    assert_eq!(result, Submission::NotSent);
}

#[test]
fn create_rejects_edit_only_grants_wrong_parents_and_attachment_candidates() {
    let fixture = Fixture::new(|_| panic!("unapproved create candidate must never send"));
    let edit_grant = WriteGrant::fixture(
        &fixture.session,
        &fixture.source,
        NOTEBOOK,
        AttachmentCapability::Atomic,
    );
    let candidate = create(NOTEBOOK, TITLE, HTML).expect("build a create candidate");
    let failure = fixture
        .session
        .submit_create_with_gate(&edit_grant, &fixture.source, NOTEBOOK, &candidate, || {
            panic!("denied before gate")
        })
        .expect_err("edit permission does not authorize create");
    assert_eq!(failure.kind(), ErrorKind::AccessDenied);

    let wrong_parent =
        create("other-notebook", TITLE, HTML).expect("build a different create candidate");
    let edited = edit(
        &NoteRevision::new("existing", json!(1)).expect("valid fixture revision"),
        NoteEdit { html: Some(HTML), ..NoteEdit::default() },
        &[AttachmentPart { filename: "image.png", reference: "fixture-ref" }],
    )
    .expect("build an attachment edit candidate");
    for candidate in [&wrong_parent, &edited] {
        let failure = fixture
            .session
            .submit_create_with_gate(&fixture.grant(), &fixture.source, NOTEBOOK, candidate, || {
                panic!("invalid before gate")
            })
            .expect_err("only a scoped create without attachments can send");
        assert_eq!(failure.kind(), ErrorKind::InvalidResponse);
    }
}

#[test]
fn the_create_grant_cannot_cross_sessions_or_authorize_another_notebook() {
    let fixture = Fixture::new(|_| panic!("out of scope create must never send"));
    let LoginOutcome::Authenticated(other_session) = fixture
        .endpoint
        .client()
        .login(ACCOUNT, "fixture password", None)
        .expect("a second session can log in")
    else {
        panic!("fixture login should not require a challenge");
    };
    let grant = fixture.grant();
    for (session, notebook) in [(&other_session, NOTEBOOK), (&fixture.session, "another-notebook")]
    {
        let candidate = create(notebook, TITLE, HTML).expect("build the scoped create candidate");
        let failure = session
            .submit_create_with_gate(&grant, &fixture.source, notebook, &candidate, || {
                panic!("scope is checked before the gate")
            })
            .expect_err("the create grant is scoped");
        assert_eq!(failure.kind(), ErrorKind::AccessDenied);
    }
}

#[test]
fn losing_a_create_response_does_not_resend_the_request() {
    let writes = Arc::new(AtomicUsize::new(0));
    let observed = writes.clone();
    let fixture = Fixture::new(move |request| {
        assert_eq!(request.fields()["method"], "create");
        observed.fetch_add(1, Ordering::Relaxed);
        Reply::Disconnect
    });
    let candidate = create(NOTEBOOK, TITLE, HTML).expect("build the create request");
    let failure = fixture
        .session
        .submit_create_with_gate(&fixture.grant(), &fixture.source, NOTEBOOK, &candidate, || true)
        .expect_err("a dropped response does not identify the result");
    assert_eq!(failure.kind(), ErrorKind::Network);
    assert_eq!(writes.load(Ordering::Relaxed), 1);
}
