//! 分发模块返回 AppEffect，由顶层路由统一应用。另从产品入口验证标签和事件的生命周期。

fn dispatch_sources() -> [(&'static str, &'static str); 10] {
    [
        ("dispatch/mod.rs", include_str!("dispatch/mod.rs")),
        ("app_scroll.rs", include_str!("app_scroll.rs")),
        ("commands.rs", include_str!("dispatch/commands.rs")),
        ("editor.rs", include_str!("dispatch/editor.rs")),
        ("mouse.rs", include_str!("dispatch/mouse.rs")),
        ("search.rs", include_str!("dispatch/search.rs")),
        ("settings.rs", include_str!("dispatch/settings.rs")),
        ("tabs.rs", include_str!("dispatch/tabs.rs")),
        ("chrome.rs", include_str!("dispatch/chrome.rs")),
        ("viewport.rs", include_str!("dispatch/viewport.rs")),
    ]
}

/// Strip everything after `#[cfg(test)]` so test helper code doesn't
/// trigger false positives.
fn production_source(source: &str) -> &str {
    source.split("#[cfg(test)]").next().unwrap_or(source)
}

#[test]
fn only_router_applies_effect() {
    for (name, source) in dispatch_sources() {
        let source = production_source(source);
        let count = source.match_indices("apply_effect(").count();
        let expected = usize::from(name == "dispatch/mod.rs");
        assert_eq!(count, expected, "{name}");
    }
}

#[test]
fn dispatch_domains_do_not_apply_global_followups_directly() {
    let forbidden = [
        "needs_redraw =",
        "schedule_redraw(",
        "request_redraw(",
        "invalidate_reshape(",
        "update_window_title(",
        "persist_workspace_state(",
        "settings_io::save(",
    ];
    for (name, source) in dispatch_sources() {
        let source = production_source(source);
        for needle in forbidden {
            assert!(!source.contains(needle), "{name} contains forbidden call {needle}");
        }
    }
}

#[test]
fn typed_tab_switch_and_discard_keep_the_correct_document_and_defer_redraw() {
    use crate::actions::AppAction;
    use crate::workspace_tab_factory::ViewportDimensions;
    use appkit_shell::editor_tab_set::CloseTabDecision;
    use ui::sidebar::NewDocumentKind;

    let home = tempfile::tempdir().expect("创建独立工作区");
    let mut app = crate::App::new_with_test_home(home.path());
    app.platform.clear_redraw();
    let effect = app.reduce_action(AppAction::NewDocument(NewDocumentKind::Markdown), None);
    let first = app.active_tab_id().expect("新建的 Markdown 标签处于活动状态");
    let tab = app.tab_session(first).expect("新建文档已注册");
    assert_eq!(tab.plugin_name(), crate::app_test_session::EXPECTED_MARKDOWN_PLUGIN);
    assert_eq!(app.active_editor_title().as_deref(), Some("未命名.md"));
    assert!(effect.redraw);
    assert!(!app.platform.redraw_pending());
    app.apply_effect(effect);
    assert!(app.platform.redraw_pending());

    let viewport = ViewportDimensions { visible_rows: 20, viewport_height: 320.0 };
    let text = app.prepare_editor_untitled(viewport);
    let second = app.append_editor_tab(text.prepared, text.suggested_file_name);
    assert_eq!(app.active_tab_id(), Some(first));
    assert_eq!(app.editor_tab_ids_in_order(), [first, second]);
    app.platform.clear_redraw();
    let switch = app.reduce_action(AppAction::SwitchTab(second), None);
    assert!(switch.redraw);
    assert!(!app.platform.redraw_pending());
    assert_eq!(app.active_tab_id(), Some(second));
    assert_eq!(app.active_plugin_name(), Some(ui::plugin::PLUGIN_EDITOR));
    app.active_tab_session_mut().expect("激活纯文本标签").document_mut().insert_at_cursor(b"draft");
    assert_eq!(app.editor_close_decision(second), Some(CloseTabDecision::NeedsSavePrompt));
    assert_eq!(app.editor_close_decision(first), Some(CloseTabDecision::CanClose));

    let outcome = app.discard_editor_tab(second).expect("确认丢弃草稿");
    let _ = app.apply_editor_tab_outcome(outcome);
    assert_eq!(app.active_tab_id(), Some(first));
    assert!(app.tab_session(second).is_none());
    assert!(app.tab_runtime(second).is_none());
    assert!(app.tab_session(first).expect("保留初始文档").document().full_text().is_empty());
}

#[test]
fn closing_a_tab_releases_its_document_and_runtime_together() {
    use crate::app_test_session::AppTestSession;
    use appkit_shell::editor_plugin::EditorPlugin;

    let mut app = crate::App::new(None);
    let document = AppTestSession::document(vec!["正文".into()]);
    let id = app.push_entry_for_test(document, Box::new(EditorPlugin::new()));
    let session = app.tab_session(id).expect("新建标签可访问");
    let model: &appkit_core::document::DocumentModel = session.document();
    assert_eq!(model.full_text(), "正文");
    assert!(std::ptr::eq(session.runtime, app.tab_runtime(id).expect("运行态已登记")));

    let outcome = app.discard_editor_tab(id).expect("关闭标签");
    let _ = app.apply_editor_tab_outcome(outcome);
    assert!(app.editor_runtime.document_summary(id).is_none());
    assert!(app.tab_runtime(id).is_none());
    assert!(app.tab_session(id).is_none());
}

#[test]
fn system_open_batches_are_drained_in_order_exactly_once() {
    use appkit_shell::ProductHost;
    use std::path::PathBuf;

    let mut app = crate::App::new(None);
    let _: &appkit_shell::EventPump<crate::actions::AppAction> = &app.action_pump;
    let first = PathBuf::from("one.md");
    let second = PathBuf::from("two.txt");
    app.open_document_sender().send(vec![first.clone()]).expect("提交首批打开请求");
    app.open_document_sender().send(vec![second.clone()]).expect("提交第二批打开请求");
    assert!(app.product.drain_open_documents().is_empty());

    let _ = app.product.drain_product_events();
    assert_eq!(app.product.drain_open_documents(), [first, second]);
    let _ = app.product.drain_product_events();
    assert!(app.product.drain_open_documents().is_empty());
}
