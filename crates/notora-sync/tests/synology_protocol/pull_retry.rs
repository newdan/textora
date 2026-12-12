use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use notora_core::{Catalog, Workspace};
use notora_sync::engine::{ItemState, PullControl, PullJob, SessionReader};
use notora_sync::store::{Mapping, Store};
use notora_sync::synology::RetryHint;

use super::{
    COMPOUND, MockDsm, NOTE, NOTEBOOK, Request, Response, common_response, json, page, session,
};

const FIRST: &str = "note-first";
const LIMITED: &str = "note-limited";
const LAST: &str = "note-last";
const BOOK: &str = "book";
const SERVER_DELAY: u64 = 37;

fn note(object_id: &str) -> serde_json::Value {
    json!({ "object_id": object_id, "parent_id": BOOK, "title": object_id,
        "content": "<p>本机回放</p>", "ver": 1, "recycle": false, "encrypt": false })
}

fn reply(
    request: &Request,
    interruption: Option<fn() -> Response>,
    details: &Mutex<Vec<String>>,
) -> Response {
    if let Some(response) = common_response(request) {
        return response;
    }
    match (request.field("api"), request.field("method")) {
        (COMPOUND, _) => {
            let operations = request.operations();
            match operations[0]["api"].as_str().expect("列举 API") {
                NOTEBOOK => page(
                    NOTEBOOK,
                    "notebooks",
                    1,
                    vec![json!({"object_id":BOOK,"title":"测试目录","perm":"ro"})],
                ),
                NOTE => {
                    page(NOTE, "notes", 3, [FIRST, LIMITED, LAST].into_iter().map(note).collect())
                }
                _ => panic!("未知列举请求"),
            }
        }
        (NOTE, "get") => {
            let id: String =
                serde_json::from_str(request.field("object_id")).expect("笔记 ID 为 JSON");
            details.lock().expect("请求记录锁").push(id.clone());
            if id == LIMITED
                && let Some(interruption) = interruption
            {
                return interruption();
            }
            Response::success(note(&id))
        }
        _ => panic!("夹具只允许读请求"),
    }
}

#[test]
fn server_backpressure_stops_detail_requests_and_the_next_pull_resumes() {
    check_pull_interruption(
        || {
            Response::status("429 Too Many Requests")
                .header("Retry-After", &SERVER_DELAY.to_string())
        },
        RetryHint::ServerBusy { retry_after: Some(Duration::from_secs(SERVER_DELAY)) },
    );
}

#[test]
fn a_lost_connection_stops_detail_requests_and_the_next_pull_resumes() {
    check_pull_interruption(
        || Response::bytes("application/json", Vec::new()).declared_length(1),
        RetryHint::Network,
    );
}

fn check_pull_interruption(interruption: fn() -> Response, retry: RetryHint) {
    let interrupted = Arc::new(AtomicBool::new(true));
    let details = Arc::new(Mutex::<Vec<String>>::default());
    let remote = MockDsm::start({
        let interrupted = Arc::clone(&interrupted);
        let details = Arc::clone(&details);
        move |request| {
            let failure = interrupted.load(Ordering::Relaxed).then_some(interruption);
            reply(request, failure, &details)
        }
    });
    let session = session(&remote.client(), None);
    let directory = tempfile::tempdir().expect("打开本地回放目录");
    let workspace = Workspace::open_or_initialize(directory.path()).expect("创建工作区");
    let catalog =
        Catalog::open(&workspace.metadata_directory().join("catalog.sqlite3")).expect("打开目录");
    let store = Store::open(&workspace).expect("打开同步库");
    let source = store.select_source("https://nas.example", "alice").expect("建立工作区来源");
    store
        .save_mapping(&source, &Mapping { notebook_id: BOOK.into(), directory: "会议".into() })
        .expect("确认笔记本映射");
    let job = PullJob {
        workspace: &workspace,
        catalog: &catalog,
        store: &store,
        source: &source,
        reader: &SessionReader::new(&session),
        control: &PullControl::default(),
    };

    let first = job.run(|_| {}).expect("回报已完成的笔记和暂时失败的条目");
    assert_eq!(first.items[0].state, ItemState::Applied);
    assert!(matches!(first.items[1].state, ItemState::Failed(_)));
    assert_eq!(first.retry, Some(retry));
    assert_eq!(details.lock().expect("检查请求边界").as_slice(), [FIRST, LIMITED]);

    interrupted.store(false, Ordering::Relaxed);
    let next = job.run(|_| {}).expect("服务可用后继续同步");
    assert_eq!(next.retry, None);
    assert_eq!(next.items[0].state, ItemState::Unchanged);
    assert!(next.items[1..].iter().all(|item| item.state == ItemState::Applied));
    assert_eq!(details.lock().expect("检查增量请求").as_slice(), [FIRST, LIMITED, LIMITED, LAST]);
    assert_eq!(catalog.active_notes().expect("每篇只落盘一次").len(), 3);
}
