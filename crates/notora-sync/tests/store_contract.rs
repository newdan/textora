use std::path::{Path, PathBuf};

use notora_core::Workspace;
use notora_sync::store::{Error, Mapping, Store};
use notora_sync::write_settings::WritebackPreference;

#[test]
fn mapping_configuration_is_source_specific_and_round_trips() {
    let directory = tempfile::tempdir().expect("workspace fixture should exist");
    let workspace = Workspace::open_or_initialize(directory.path()).expect("workspace opens");
    let store = Store::open(&workspace).expect("sync store opens");
    let source = store.select_source("https://nas.example:5001", "alice").expect("source selects");
    let mapping = Mapping { notebook_id: "id-1".into(), directory: PathBuf::from("Synced/One") };
    store.save_mapping(&source, &mapping).expect("first mapping saves");
    let overlap = Mapping { notebook_id: "id-2".into(), directory: PathBuf::from("Synced") };
    assert!(store.save_mapping(&source, &overlap).is_err());
    assert_eq!(store.mappings(&source).expect("mappings load"), [mapping]);

    let other = store.select_source("https://nas.example:5001", "bob").expect("source selects");
    assert_ne!(other.id, source.id);
    assert!(store.mappings(&other).expect("other mappings load").is_empty());
    assert_eq!(store.active_source().expect("active source loads"), Some(other.clone()));
    assert!(store.save_mapping(&source, &overlap).is_err());
    assert!(store.disconnect(&source).is_err());
    assert_eq!(store.active_source().expect("active source remains"), Some(other));
}

#[test]
fn reactivating_a_source_invalidates_its_previous_activation() {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
    let first = Store::open(&workspace).expect("打开首个窗口的存储");
    let second = Store::open(&workspace).expect("打开第二个窗口的存储");
    let old = first.select_source_activation("https://nas.example", "reader").expect("启用同步");
    let same = second
        .select_source_activation("https://NAS.EXAMPLE:443", "reader")
        .expect("重认证仍活跃的来源");
    assert_eq!(same, old);
    second.disconnect_activation(&same).expect("停用同步");
    let renewed =
        second.select_source_activation("https://nas.example", "reader").expect("重新启用同步");
    assert_eq!(renewed.source, old.source);
    assert_ne!(renewed.generation, old.generation);
    assert!(matches!(first.require_activation(&old), Err(Error::InactiveSource)));
    assert!(matches!(first.disconnect_activation(&old), Err(Error::InactiveSource)));
    assert_eq!(first.active_source_activation().expect("读取当前连接"), Some(renewed));
}

#[test]
fn workspace_has_one_writer_and_content_objects_are_verified() {
    let directory = tempfile::tempdir().expect("workspace fixture should exist");
    let workspace = Workspace::open_or_initialize(directory.path()).expect("workspace opens");
    let store = Store::open(&workspace).expect("sync store opens");
    let second = Store::open(&workspace).expect("second reader opens");
    let lease = store.acquire_writer().expect("writer lease acquired");
    assert!(second.acquire_writer().is_err());
    let digest = store.put_object(b"<p>original</p>").expect("object stored");
    assert_eq!(store.object(&digest).expect("object verified"), b"<p>original</p>");
    assert!(store.object("../state.sqlite3").is_err());
    assert!(store.validate_mapping_path(Path::new("Note Station 资源/notes")).is_err());
    drop(lease);
    assert!(second.acquire_writer().is_ok());
}

#[test]
fn upgrades_read_only_store_without_losing_its_connection_or_objects() {
    let directory = tempfile::tempdir().expect("测试工作区可用");
    let workspace = Workspace::open_or_initialize(directory.path()).expect("初始化工作区");
    let path = workspace.metadata_directory().join("sync/state.sqlite3");
    let store = Store::open(&workspace).expect("初始化同步存储");
    let source = store.select_source("https://nas.example", "reader").expect("保存来源");
    let mapping = Mapping { notebook_id: "已选笔记本".into(), directory: "会议".into() };
    store.save_mapping(&source, &mapping).expect("在旧工作区中已设置了映射");
    let digest = store.put_object(b"verified original").expect("保存对象");
    drop(store);
    let connection = rusqlite::Connection::open(&path).expect("打开旧数据库样例");
    connection
        .execute_batch(
            "UPDATE sync_workspace SET schema_version = 1;
             DROP TABLE detached_bindings;
             DROP TABLE IF EXISTS mapping_write_settings;
             DROP TRIGGER record_inserted_source_activation;
             DROP TRIGGER record_updated_source_activation;
             DROP TABLE source_activations;",
        )
        .expect("模拟只读版本的存储格式");
    let reopened = Store::open(&workspace).expect("可升级旧存储");
    assert_eq!(reopened.active_source().expect("可读取来源"), Some(source.clone()));
    let activation = reopened
        .active_source_activation()
        .expect("可读取启用记录")
        .expect("旧版活动来源获得启用记录");
    assert_eq!(activation.source, source);
    let other = Store::open(&workspace).expect("另一窗口可打开迁移后的存储");
    assert_eq!(other.active_source_activation().expect("读取启用记录"), Some(activation));
    assert_eq!(
        reopened.writeback_preference(&source, &mapping).expect("旧映射有默认值"),
        WritebackPreference::ReadOnly
    );
    assert_eq!(reopened.object(&digest).expect("可读取旧对象"), b"verified original");
    let version: u32 = connection
        .query_row("SELECT schema_version FROM sync_workspace", [], |row| row.get(0))
        .expect("检查已迁移的格式版本");
    assert_eq!(version, 2);
    drop(reopened);
    connection
        .execute("UPDATE sync_workspace SET schema_version = ?1", [version + 1])
        .expect("模拟未知版本");
    assert!(matches!(Store::open(&workspace), Err(notora_sync::store::Error::ForeignStore)));
}

#[test]
fn reviewing_a_legacy_mapping_cannot_restore_a_success_time_from_its_previous_scope() {
    let directory = tempfile::tempdir().expect("测试工作区可用");
    let workspace = Workspace::open_or_initialize(directory.path()).expect("初始化工作区");
    let store = Store::open(&workspace).expect("初始化同步存储");
    let source = store.select_source("https://nas.example", "reader").expect("保存来源");
    let mapping = Mapping { notebook_id: "当前笔记本".into(), directory: "新目录".into() };
    store.save_mapping(&source, &mapping).expect("保存还未核对的范围");

    let connection =
        rusqlite::Connection::open(workspace.metadata_directory().join("sync/state.sqlite3"))
            .expect("打开同步数据库");
    connection
        .execute("INSERT INTO run_status VALUES (?1, ?2)", (source.id.to_string(), 60_u64))
        .expect("模拟旧版本保留上一范围的时间");
    assert_eq!(store.last_success(&source).expect("读取旧版本状态"), None);

    store.confirm_mappings(&source, &[mapping]).expect("核对新映射");
    assert_eq!(store.last_success(&source).expect("读取刚核对的范围"), None);
}

#[test]
fn writeback_preference_requires_the_exact_mapping_and_is_lost_when_it_is_replaced() {
    let directory = tempfile::tempdir().expect("测试工作区可用");
    let workspace = Workspace::open_or_initialize(directory.path()).expect("初始化工作区");
    let store = Store::open(&workspace).expect("初始化同步存储");
    let source = store.select_source("https://nas.example", "writer").expect("保存来源");
    let mapping =
        Mapping { notebook_id: "同一远端笔记本".into(), directory: "会议".into() };
    assert!(matches!(
        store.set_writeback_enabled(&source, &mapping, true),
        Err(Error::StaleMapping)
    ));
    store.save_mapping(&source, &mapping).expect("首次保存映射");
    assert!(!store.writeback_enabled(&source, &mapping).expect("默认只读"));
    store.set_writeback_enabled(&source, &mapping, true).expect("显式启用该映射");

    store.save_mapping(&source, &mapping).expect("重存相同映射");
    assert!(store.writeback_enabled(&source, &mapping).expect("相同映射保持偏好"));
    let moved = Mapping { directory: "新目录".into(), ..mapping.clone() };
    store.save_mapping(&source, &moved).expect("更改映射目录");
    assert!(matches!(store.writeback_enabled(&source, &mapping), Err(Error::StaleMapping)));
    assert!(!store.writeback_enabled(&source, &moved).expect("新目录维持只读"));
    store.save_mapping(&source, &mapping).expect("切换回先前目录");
    assert!(!store.writeback_enabled(&source, &mapping).expect("旧目录也需要重新启用"));
    store.set_writeback_enabled(&source, &mapping, true).expect("重新启用");
    store.remove_mapping(&source, &mapping.notebook_id).expect("移除映射");
    store.save_mapping(&source, &mapping).expect("重新创建同笔记本同目录");
    assert!(!store.writeback_enabled(&source, &mapping).expect("重建不能继承授权"));
}

#[test]
fn explicit_pause_and_switching_account_keep_saved_objects_but_require_a_new_opt_in() {
    let directory = tempfile::tempdir().expect("测试工作区可用");
    let workspace = Workspace::open_or_initialize(directory.path()).expect("初始化工作区");
    let store = Store::open(&workspace).expect("初始化同步存储");
    let source = store.select_source("https://nas.example", "first").expect("保存第一账号");
    let mapping = Mapping { notebook_id: "共享笔记本".into(), directory: "会议".into() };
    store.save_mapping(&source, &mapping).expect("登记映射");
    store.set_writeback_enabled(&source, &mapping, true).expect("开启写入");
    assert_eq!(
        store.select_source("https://NAS.EXAMPLE:443", "first").expect("重认证同一来源"),
        source
    );
    assert!(store.writeback_enabled(&source, &mapping).expect("同源保留显式偏好"));

    let object = store.put_object(b"pending saved revision").expect("缓存本地工作记录");
    store.set_writeback_enabled(&source, &mapping, false).expect("主动暂停");
    drop(store);
    let store = Store::open(&workspace).expect("重开存储");
    assert_eq!(
        store.writeback_preference(&source, &mapping).expect("重开后保持暂停"),
        WritebackPreference::Paused
    );
    assert_eq!(store.object(&object).expect("暂存对象继续保留"), b"pending saved revision");
    store.set_writeback_enabled(&source, &mapping, true).expect("用户明确重新启用");

    let other = store.select_source("https://nas.example", "second").expect("切换至另一账号");
    store.save_mapping(&other, &mapping).expect("第二账号映射同一名称和目录");
    assert!(!store.writeback_enabled(&other, &mapping).expect("第二账号维持只读"));
    assert!(matches!(
        store.set_writeback_enabled(&source, &mapping, true),
        Err(Error::InactiveSource)
    ));
    let returned = store.select_source("https://nas.example", "first").expect("返回原账号");
    assert_eq!(returned, source);
    assert_eq!(
        store.writeback_preference(&source, &mapping).expect("原账号仍保留暂停"),
        WritebackPreference::Paused
    );
    store.set_writeback_enabled(&source, &mapping, true).expect("用户重新启用后再次断开");
    store.disconnect(&source).expect("断开连接");
    store.select_source("https://nas.example", "first").expect("重新连接");
    assert!(!store.writeback_enabled(&source, &mapping).expect("重新连接不能自动写入"));
}

#[test]
fn root_mapping_persists_and_can_only_be_selected_for_an_unmapped_source() {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
    let store = Store::open(&workspace).expect("打开同步存储");
    let source = store.select_source("https://nas.example", "reader").expect("保存连接");
    let nested = Mapping { notebook_id: "会议".into(), directory: "已有目录".into() };
    store.save_mapping(&source, &nested).expect("保存已有子目录映射");
    assert!(matches!(
        store.select_root_mapping(&source, &nested.notebook_id),
        Err(Error::OverlappingMapping)
    ));
    assert_eq!(store.mappings(&source).expect("检查已有映射"), std::slice::from_ref(&nested));
    store.remove_mapping(&source, &nested.notebook_id).expect("移除已有映射");

    assert!(store.select_root_mapping(&source, "根笔记本").expect("首次选择根笔记本"));
    assert!(!store.select_root_mapping(&source, "根笔记本").expect("重复选择为幂等操作"));
    assert!(matches!(
        store.select_root_mapping(&source, "其他笔记本"),
        Err(Error::OverlappingMapping)
    ));
    assert!(matches!(store.save_mapping(&source, &nested), Err(Error::OverlappingMapping)));
    drop(store);

    let store = Store::open(&workspace).expect("重开同步存储");
    let root = Mapping { notebook_id: "根笔记本".into(), directory: PathBuf::new() };
    assert_eq!(store.mappings(&source).expect("读取根映射"), std::slice::from_ref(&root));
    assert_eq!(
        store.validate_mapping_path(&root.directory).expect("根是有效映射"),
        workspace.root()
    );
    assert!(root.contains_note_path(Path::new("根笔记.md")));
    assert!(root.contains_note_path(Path::new("子目录/笔记.md")));
    for protected in ["", ".", "../outside.md", ".notora/internal.md", "Note Station 资源/a.md"] {
        assert!(!root.contains_note_path(Path::new(protected)));
    }
    for invalid in [".", "../outside", ".notora/sync", "Note Station 资源/cache"] {
        assert!(store.validate_mapping_path(Path::new(invalid)).is_err());
    }
}

#[test]
fn switching_root_mapping_resets_approvals_without_discarding_local_work() {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
    let store = Store::open(&workspace).expect("打开同步存储");
    let source = store.select_source("https://nas.example", "reader").expect("保存连接");
    let previous = Mapping { notebook_id: "原笔记本".into(), directory: PathBuf::new() };
    let next = Mapping { notebook_id: "新笔记本".into(), directory: PathBuf::new() };
    store.select_root_mapping(&source, &previous.notebook_id).expect("保存根映射");
    store.confirm_mappings(&source, std::slice::from_ref(&previous)).expect("确认旧映射");
    store.set_writeback_enabled(&source, &previous, true).expect("手动启用写回");
    let lease = store.acquire_writer().expect("获取写入租约");
    let state = store.hold_writeback_locked(&source, &lease).expect("建立初始审批轮次");
    store.record_success(&lease, &source, std::time::SystemTime::now()).expect("记录同步完成");
    drop(lease);
    store.set_writeback_enabled(&source, &previous, true).expect("重新启用写回");

    let note_path = workspace.root().join("笔记.md");
    let body = "保持在本机的笔记";
    std::fs::write(&note_path, body).expect("写入原笔记");
    assert!(
        !store
            .switch_root_mapping(&source, &previous.notebook_id, &previous.notebook_id)
            .expect("重复选择当前笔记本")
    );
    assert_eq!(store.writeback_state(&source).expect("审批轮次保持"), Some(state));

    assert!(
        store
            .switch_root_mapping(&source, &previous.notebook_id, &next.notebook_id)
            .expect("原子切换根映射")
    );
    assert_eq!(store.mappings(&source).expect("当前映射"), std::slice::from_ref(&next));
    assert_eq!(
        store.writeback_preference(&source, &next).expect("读取新笔记本偏好"),
        WritebackPreference::ReadOnly
    );
    assert!(!store.mappings_reviewed(&source).expect("新映射尚未核对"));
    assert_eq!(store.last_success(&source).expect("新范围没有同步时间"), None);
    assert_ne!(store.writeback_state(&source).expect("已轮换审批代际"), Some(state));
    assert_eq!(std::fs::read_to_string(note_path).expect("原笔记仍可读取"), body);
    assert!(matches!(
        store.switch_root_mapping(&source, &previous.notebook_id, "过期请求"),
        Err(Error::OverlappingMapping)
    ));
    assert_eq!(store.mappings(&source).expect("防止过期操作覆盖"), [next]);
}

#[test]
fn switching_root_mapping_rejects_existing_directory_mappings() {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
    let store = Store::open(&workspace).expect("打开同步存储");
    let source = store.select_source("https://nas.example", "reader").expect("保存连接");
    let previous = Mapping { notebook_id: "会议".into(), directory: "会议".into() };
    store.save_mapping(&source, &previous).expect("保存旧子目录映射");
    assert!(matches!(
        store.switch_root_mapping(&source, &previous.notebook_id, "新映射"),
        Err(Error::OverlappingMapping)
    ));
    let second = Mapping { notebook_id: "计划".into(), directory: "计划".into() };
    store.save_mapping(&source, &second).expect("保存另一旧子目录映射");
    assert!(matches!(
        store.switch_root_mapping(&source, &previous.notebook_id, "新映射"),
        Err(Error::OverlappingMapping)
    ));
    assert_eq!(store.mappings(&source).expect("保留所有旧映射"), [previous, second]);
}

#[test]
fn switching_root_mapping_rolls_back_on_failure_and_preserves_original_bindings() {
    let directory = tempfile::tempdir().expect("创建测试工作区");
    let workspace = Workspace::open_or_initialize(directory.path()).expect("打开工作区");
    let store = Store::open(&workspace).expect("打开同步存储");
    let source = store.select_source("https://nas.example", "reader").expect("保存连接");
    let previous = Mapping { notebook_id: "原笔记本".into(), directory: PathBuf::new() };
    let next_notebook = "新笔记本";
    store.select_root_mapping(&source, &previous.notebook_id).expect("保存旧根映射");
    store.confirm_mappings(&source, std::slice::from_ref(&previous)).expect("确认旧映射");
    store.set_writeback_enabled(&source, &previous, true).expect("启用旧映射的写回");
    let connection =
        rusqlite::Connection::open(workspace.metadata_directory().join("sync/state.sqlite3"))
            .expect("打开同步数据库");
    let source_id = source.id.to_string();
    let object_id = "远端笔记标识";
    let note_id = notora_core::NoteId::generate().to_string();
    let baseline = r#"{"notebook_id":"原笔记本"}"#;
    connection
        .execute(
            "INSERT INTO bindings VALUES (?1, ?2, ?3, ?4)",
            (&source_id, object_id, &note_id, baseline),
        )
        .expect("保存旧笔记绑定样例");
    connection
        .execute_batch(
            "CREATE TRIGGER fail_mapping_insert BEFORE INSERT ON mappings
             BEGIN SELECT RAISE(ABORT, 'interrupted mapping switch'); END;",
        )
        .expect("模拟删除旧映射后插入新映射失败");

    assert!(matches!(
        store.switch_root_mapping(&source, &previous.notebook_id, next_notebook),
        Err(Error::Database(_))
    ));
    assert_eq!(store.mappings(&source).expect("旧映射已回滚"), std::slice::from_ref(&previous));
    assert!(store.mappings_reviewed(&source).expect("旧审核记录已回滚"));
    assert!(store.writeback_enabled(&source, &previous).expect("旧写回偏好已回滚"));

    connection.execute_batch("DROP TRIGGER fail_mapping_insert").expect("取消故障模拟");
    assert!(
        store.switch_root_mapping(&source, &previous.notebook_id, next_notebook).expect("重试切换")
    );
    let saved: (String, String) = connection
        .query_row(
            "SELECT note_id, baseline FROM bindings WHERE source_id = ?1 AND object_id = ?2",
            (&source_id, object_id),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("切换后仍可读取旧绑定");
    assert_eq!(saved, (note_id, baseline.to_owned()));
}
