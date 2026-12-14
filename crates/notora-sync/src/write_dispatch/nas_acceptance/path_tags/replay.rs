use std::sync::Mutex;

use serde_json::{Value, json};

use super::{Failure, RUN_DIRECTORY, Source, Uuid, verify_path_tags};
use crate::synology::LoginOutcome;
use crate::synology::write_fixture::{HttpsFixture, Reply, Request};

const BOOK: &str = "dedicated";
const OBJECT: &str = "synthetic";
const ACCOUNT: &str = "tester";

fn replay(initial_tags: Value, journal: &std::path::Path) -> Result<(), Failure> {
    let note = Mutex::new(Value::Null);
    let fixture = HttpsFixture::start(move |request| {
        serve(request, &mut note.lock().expect("读取模拟笔记"), &initial_tags)
    });
    let LoginOutcome::Authenticated(session) = fixture.client().login(ACCOUNT, "fixture", None)?
    else {
        panic!("回环认证无需验证码")
    };
    let source = Source { id: Uuid::new_v4(), server: fixture.url(), account: ACCOUNT.into() };
    verify_path_tags(&session, &source, BOOK, journal)
}

fn serve(request: Request, note: &mut Value, initial_tags: &Value) -> Reply {
    let fields = request.fields();
    match (fields["api"].as_str(), fields["method"].as_str()) {
        ("SYNO.Entry.Request", "request") => Reply::json(json!({"success":true, "data":{
            "result":[{"api":"SYNO.NoteStation.Notebook","success":true,"data":{
                "total":1,"notebooks":[{"object_id":BOOK,"title":"专用测试","perm":"rw"}]
            }}]
        }})),
        ("SYNO.NoteStation.Note", "create") => {
            assert!(note.is_null());
            assert_eq!(fields["parent_id"], json!(BOOK).to_string());
            assert!(!fields.contains_key("tag"));
            *note = json!({
                "object_id":OBJECT,"parent_id":BOOK,"ver":1,"attachment":[],"tag":initial_tags,
                "title":serde_json::from_str::<Value>(&fields["title"]).expect("读取合成标题"),
                "content":serde_json::from_str::<Value>(&fields["content"]).expect("读取合成正文")
            });
            Reply::json(json!({"success":true,"data":{"object_id":OBJECT,"ver":1}}))
        }
        ("SYNO.NoteStation.Note", "get") => {
            assert_eq!(fields["object_id"], json!(OBJECT).to_string());
            Reply::json(json!({"success":true,"data":note}))
        }
        ("SYNO.NoteStation.Note", "set") => {
            assert_eq!(initial_tags, &json!([]));
            assert_eq!(fields["object_id"], json!(OBJECT).to_string());
            assert_eq!(fields["check_conflict"], "true");
            assert_eq!(fields["ver"], note["ver"].to_string());
            for key in ["title", "content", "attachment", "parent_id"] {
                assert!(!fields.contains_key(key));
            }
            let tags: Vec<String> = serde_json::from_str(&fields["tag"]).expect("读取标签");
            match note["ver"].as_u64() {
                Some(1) => assert_eq!(tags[1], "Notora:path/项目/会议"),
                Some(2) => assert_eq!(json!(tags), json!([note["tag"][0]])),
                _ => panic!("多余的标签更新"),
            }
            note["tag"] = json!(tags);
            note["ver"] = json!(note["ver"].as_u64().expect("数字版本") + 1);
            Reply::json(json!({"success":true}))
        }
        unexpected => panic!("意外操作 {unexpected:?}"),
    }
}

#[test]
fn preserves_ordinary_tag_and_blocks_repeated_creation() -> Result<(), Failure> {
    let journal = tempfile::tempdir()?;
    replay(json!([]), journal.path())?;
    let run = journal.path().join(RUN_DIRECTORY);
    for receipt in ["created.json", "tagged.json", "path-removed.json"] {
        assert!(run.join(receipt).is_file());
    }
    let repeated = replay(json!([]), journal.path()).expect_err("同一验收目录不能重复创建");
    assert!(repeated.to_string().contains("验收记录已存在"));
    Ok(())
}

#[test]
fn stops_before_edit_if_empty_tags_are_unconfirmed() -> Result<(), Failure> {
    let journal = tempfile::tempdir()?;
    let failure = replay(Value::Null, journal.path()).expect_err("未知标签不能修改");
    assert!(failure.to_string().contains("未报告空标签数组"));
    let run = journal.path().join(RUN_DIRECTORY);
    assert!(run.join("created.json").is_file());
    assert!(!run.join("tagged.json").exists());
    Ok(())
}
