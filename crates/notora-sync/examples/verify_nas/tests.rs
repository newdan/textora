use notora_sync::synology::{NoteDisposition, NoteSummary};

use super::{NoteSelection, Settings, match_selection, select_note};

#[cfg(feature = "test-support")]
#[allow(dead_code)]
#[path = "../../tests/synology_protocol/mock.rs"]
mod mock;

#[test]
fn invalid_input_redacts_the_field_and_value() {
    let error =
        Settings::read(br#"{"password":"fixture-private","unexpected":"hidden-value"}"#.as_slice())
            .err()
            .expect("unknown fields are rejected");
    assert_eq!(error.to_string(), "本机验收参数不是有效的 JSON 配置");
}

#[test]
fn rejects_unencrypted_or_misconfigured_settings_before_login() {
    let settings = Settings::read(
        br#"{"server":"http://127.0.0.1","account":"fixture","password":"fixture-private","notebook":"fixture"}"#.as_slice(),
    )
    .expect("fixture JSON is well formed");
    assert!(settings.client().is_err());
}

#[test]
fn selects_ids_before_titles_and_rejects_ambiguous_titles() {
    let candidates = [("first", "title"), ("second", "title"), ("third", "second")];
    assert_eq!(
        match_selection("second", candidates.iter(), |entry| entry.0, |entry| entry.1),
        Some(&candidates[1]),
    );
    assert_eq!(match_selection("title", candidates.iter(), |entry| entry.0, |entry| entry.1), None);
}

#[test]
fn sole_note_selection_requires_exactly_one_candidate() {
    let note = |object_id: &str| NoteSummary {
        object_id: object_id.into(),
        parent_id: "test-notebook".into(),
        version: "1".into(),
        title: "fixture note".into(),
        disposition: NoteDisposition::Active,
    };
    let notes = [note("first"), note("second")];
    assert!(select_note(NoteSelection::Sole, &[]).is_err());
    assert!(select_note(NoteSelection::Sole, &notes).is_err());
    assert_eq!(
        select_note(NoteSelection::Sole, &notes[..1]).expect("exactly one note"),
        Some(&notes[0]),
    );
}

#[test]
fn official_cache_requires_matching_revision_and_an_attachment_inside_the_cache() {
    use sha2::{Digest, Sha256};
    use std::fs;

    let directory = tempfile::tempdir().expect("official cache fixture");
    let attachments = directory.path().join("attachment");
    fs::create_dir(&attachments).expect("attachment cache directory");
    let original = b"original attachment bytes";
    fs::write(attachments.join("local-file"), original).expect("cached original");
    let database = rusqlite::Connection::open(directory.path().join("cache.sqlite3"))
        .expect("official cache index");
    database
        .execute_batch(
            "CREATE TABLE note(object_id TEXT, remote_object_id TEXT, ver TEXT);
         CREATE TABLE file(parent_id TEXT, remote_file_id TEXT, file_id TEXT);
         INSERT INTO note VALUES ('local-note', 'remote-note', '8');
         INSERT INTO file VALUES ('local-note', 'remote-file', 'local-file');
         INSERT INTO file VALUES ('local-note', 'unsafe-file', '../cache.sqlite3');",
        )
        .expect("populate minimal official cache schema");
    drop(database);

    let cache = super::official_cache::OfficialCache::open(directory.path())
        .expect("open official cache read-only");
    assert_eq!(
        cache.digest("remote-note", "8", "remote-file").expect("the same revision and attachment"),
        format!("{:x}", Sha256::digest(original)),
    );
    assert!(cache.digest("remote-note", "7", "remote-file").is_err());
    assert!(cache.digest("other-note", "8", "remote-file").is_err());
    assert!(cache.digest("remote-note", "8", "unsafe-file").is_err());
}

#[cfg(feature = "test-support")]
#[test]
fn verifies_the_selected_note_and_original_attachment_over_https() {
    use notora_sync::synology::{Client, NotebookAccess};
    use serde_json::json;
    use sha2::{Digest, Sha256};

    const PDF: &[u8] = b"%PDF-1.7\nfixture original\n%%EOF";
    const PASSWORD: &str = "fixture\"$&'password";
    const NOTEBOOK: &str = "SYNO.NoteStation.Notebook";
    const NOTE: &str = "SYNO.NoteStation.Note";
    let dsm =
        mock::MockDsm::start_https(|request| {
            use mock::Response;
            match (request.field("api"), request.field("method")) {
                ("SYNO.API.Info", "query") => Response::success(json!({
                    "SYNO.API.Auth": {"path": "auth.cgi", "minVersion": 3, "maxVersion": 7},
                })),
                ("SYNO.API.Auth", "login") => {
                    assert_eq!(request.field("passwd"), PASSWORD);
                    assert_eq!(request.field("otp_code"), "123456");
                    assert_eq!(request.field("expected_attachment_sha256"), "");
                    Response::success(json!({"sid": "session", "synotoken": "token"}))
                }
                ("SYNO.API.Auth", "logout") => Response::success(json!({})),
                ("SYNO.Entry.Request", "request") => {
                    let replies = request.operations().iter().map(|call| {
                    let payload = match call["api"].as_str() {
                        Some(NOTEBOOK) => json!({"total": 1, "notebooks": [
                            {"object_id": "b1", "title": "验收用", "perm": "ro"},
                        ]}),
                        Some(NOTE) => json!({"total": 2, "notes": [
                            {"object_id": "n1", "parent_id": "b1", "title": "周会", "ver": 8},
                            {"object_id": "n2", "parent_id": "b2", "title": "周会", "ver": 2},
                        ]}),
                        Some("SYNO.NoteStation.Info") => json!({}),
                        _ => panic!("unexpected compound operation"),
                    };
                    json!({"api": call["api"], "success": true, "data": payload})
                }).collect::<Vec<_>>();
                    Response::success(json!({"result": replies}))
                }
                (NOTE, "get") => {
                    assert_eq!(request.field("object_id"), "\"n1\"");
                    Response::success(json!({
                        "object_id": "n1", "parent_id": "b1", "title": "周会", "ver": 8,
                        "content": "<p>原始正文</p>", "attachment": [
                            {"file_id": "pdf", "ref": "pdf-ref", "name": "原件.pdf",
                             "size": PDF.len(), "type": "application/pdf"},
                        ],
                    }))
                }
                (NOTE, "download") => Response::bytes("application/pdf", PDF.to_vec()),
                _ => panic!("unexpected NAS operation"),
            }
        });
    let client = Client::from_loopback_test_root(&dsm.url(), dsm.root_der())
        .expect("trust the HTTPS fixture only");
    let mut settings = Settings::read(
        json!({"server": dsm.url(), "account": "fixture", "password": PASSWORD, "otp": "123456",
            "notebook": "验收用", "note": "周会",
            "expected_attachment_sha256": [format!("{:X}", Sha256::digest(PDF))],
        })
        .to_string()
        .as_bytes(),
    )
    .expect("read fake settings");
    let result = super::verify_on_nas(&client, &settings, NoteSelection::Sole, None)
        .expect("verify read-only content in the sole active note of the target notebook");
    assert_eq!(result.access, NotebookAccess::ReadOnly);
    assert_eq!(result.active_notes, 1);
    assert_eq!(result.attachments, Some(1));
    settings.expected_attachment_sha256 = vec!["0".repeat(super::SHA256_HEX_LENGTH)];
    let failure =
        super::verify_on_nas(&client, &settings, NoteSelection::Named(&settings.note), None)
            .err()
            .expect("reject wrong reference");
    assert_eq!(failure.to_string(), "附件数量或 SHA-256 与官方客户端原件不一致");
    assert_eq!(
        dsm.methods(),
        ["query", "login", "request", "get", "download", "logout"].map(str::to_owned).into()
    );
}
