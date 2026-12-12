use notora_sync::synology::write_contract::{
    AttachmentPart, EditAttachmentPart, NoteEdit, NoteRevision, create, edit,
    edit_with_attachments, recycle, restore,
};
use serde_json::json;

#[test]
fn preserves_wire_revision_and_requires_the_server_conflict_check() {
    let note = NoteRevision::new("remote-1", json!(73)).expect("revision is valid");
    let request = edit(&note, NoteEdit { title: Some("周会"), ..NoteEdit::default() }, &[])
        .expect("title-only change has a candidate request");
    assert_eq!(request.api(), "SYNO.NoteStation.Note");
    assert_eq!(request.version(), 3);
    assert_eq!(request.method(), "set");
    assert_eq!(request.parameters()["object_id"], "remote-1");
    assert_eq!(request.parameters()["ver"], 73);
    assert_eq!(request.parameters()["check_conflict"], true);
    assert_eq!(request.parameters()["title"], "周会");
    assert!(request.parameters().get("content").is_none());
    assert!(request.parameters().get("attachment").is_none());
}

#[test]
fn moves_and_raw_attachments_share_the_version_checked_set_request() {
    let note = NoteRevision::new("remote-1", json!("opaque-73")).expect("revision is valid");
    let request = edit(
        &note,
        NoteEdit { html: Some("<p>正文</p>"), parent_id: Some("destination"), title: None },
        &[AttachmentPart { filename: "截图.png", reference: "image-1" }],
    )
    .expect("body and raw attachment form a candidate request");
    assert_eq!(request.parameters()["ver"], "opaque-73");
    assert_eq!(request.parameters()["parent_id"], "destination");
    assert_eq!(request.parameters()["content"], "<p>正文</p>");
    assert_eq!(request.parameters()["attachment"][0]["ref"], "image-1");
    assert_eq!(request.parameters()["attachment"][0]["format"], "raw");
    assert_eq!(request.files()[0].field, request.parameters()["attachment"][0]["name"]);
    assert_eq!(request.files()[0].filename, "截图.png");
}

#[test]
fn ordinary_files_share_one_version_checked_request_with_inline_images() {
    let note = NoteRevision::new("remote-1", json!(73)).expect("revision is valid");
    let html = r#"<p>正文<img src="syno://inline-screenshot"></p>"#;
    let request = edit_with_attachments(
        &note,
        NoteEdit { html: Some(html), ..NoteEdit::default() },
        &[
            EditAttachmentPart { filename: "会议记录.pdf", reference: None },
            EditAttachmentPart { filename: "截图.png", reference: Some("inline-screenshot") },
            EditAttachmentPart { filename: "会议记录.pdf", reference: None },
        ],
    )
    .expect("ordinary files and an inline image can be attached together");

    assert_eq!(request.method(), "set");
    assert_eq!(request.parameters()["ver"], 73);
    assert_eq!(request.parameters()["check_conflict"], true);
    assert_eq!(request.parameters()["content"], html);
    assert_eq!(
        request.parameters()["attachment"],
        json!([
            {"action":"create", "format":"raw", "name":"attachment_0"},
            {"action":"create", "format":"raw", "name":"attachment_1", "ref":"inline-screenshot"},
            {"action":"create", "format":"raw", "name":"attachment_2"}
        ])
    );
    assert_eq!(request.files()[0].filename, request.files()[2].filename);
    for (index, part) in request.files().iter().enumerate() {
        assert_eq!(part.field, request.parameters()["attachment"][index]["name"]);
    }
}

#[test]
fn ordinary_files_do_not_make_empty_or_duplicate_inline_references_valid() {
    let note = NoteRevision::new("remote-1", json!(73)).expect("revision is valid");
    let ordinary = EditAttachmentPart { filename: "ordinary.pdf", reference: None };
    for invalid_reference in ["", "  ", "line\nbreak"] {
        assert!(
            edit_with_attachments(
                &note,
                NoteEdit::default(),
                &[
                    ordinary,
                    EditAttachmentPart {
                        filename: "image.png",
                        reference: Some(invalid_reference)
                    },
                ],
            )
            .is_err()
        );
    }
    assert!(
        edit_with_attachments(
            &note,
            NoteEdit::default(),
            &[
                EditAttachmentPart { filename: "image.png", reference: Some("duplicate") },
                ordinary,
                EditAttachmentPart { filename: "another.png", reference: Some("duplicate") },
            ],
        )
        .is_err()
    );
}

#[test]
fn prepares_creation_and_reversible_recycle_operations() {
    let request = create("notebook-1", "周会", "<p>正文</p>").expect("creation request is valid");
    assert_eq!(request.method(), "create");
    assert_eq!(request.parameters()["parent_id"], "notebook-1");
    assert_eq!(request.parameters()["encrypt"], false);
    assert_eq!(request.parameters()["commit_msg"]["listable"], false);
    assert_eq!(request.parameters()["commit_msg"]["first_version"], false);
    let trash = recycle("remote-1").expect("recycle request is valid");
    assert_eq!(trash.method(), "delete");
    assert_eq!(trash.parameters()["recycle"], true);
    assert_eq!(restore("remote-1").expect("restore request is valid").method(), "restore");
}

#[test]
fn rejects_missing_revision_blank_identity_and_duplicate_attachment_refs() {
    assert!(NoteRevision::new("remote-1", json!(null)).is_err());
    assert!(create("", "周会", "").is_err());
    let note = NoteRevision::new("remote-1", json!(123)).expect("revision is valid");
    assert!(edit(&note, NoteEdit::default(), &[]).is_err());
    let attachments = [
        AttachmentPart { filename: "first.png", reference: "same" },
        AttachmentPart { filename: "second.png", reference: "same" },
    ];
    assert!(edit(&note, NoteEdit::default(), &attachments).is_err());
}

#[test]
fn conditional_writes_reject_blank_or_control_bearing_versions() {
    for version in ["   ", "\u{3000}", "12\n", "v\0x"] {
        assert!(NoteRevision::new("remote-1", json!(version)).is_err(), "{version:?}");
    }
}
