use notora_app::action::NotoraAction;
use notora_app::{FocusTarget, NotoraApp, NotoraPaths};
use std::thread;
use std::time::{Duration, Instant};

fn app() -> NotoraApp {
    let directory = tempfile::tempdir().expect("test should create a temporary directory");
    let paths = NotoraPaths::from_config_directory(directory.keep().join("notora"))
        .expect("test should create isolated product paths");
    NotoraApp::with_paths(paths).expect("notora app should construct without a window")
}

#[test]
fn binary_and_three_pane_editor_rect_are_product_specific() {
    let binary = std::path::Path::new(env!("CARGO_BIN_EXE_notora"));
    let layout = app().shell_layout();

    assert!(binary.is_file());
    assert!(layout.editor_rect.x > 0.0);
    assert!(layout.navigation_rect.right() <= layout.editor_rect.x);
    assert!(layout.card_list_rect.right() <= layout.editor_rect.x);
}

#[test]
fn public_notora_composition_root_handles_platform_events_directly() {
    let mut shell = appkit_shell::DesktopAppShell::new(app());
    let _handler: &mut dyn winit::application::ApplicationHandler<appkit_shell::ShellEvent> =
        &mut shell;
}

#[test]
fn runtime_keeps_gpu_and_product_effect_execution_in_their_own_modules() {
    let runtime = include_str!("../src/runtime.rs");
    for forbidden in [
        "wgpu::RenderPassDescriptor",
        "wgpu::BufferDescriptor",
        "DocumentCommand::",
        "NotoraEffect::",
        "impl NotoraEffectService for NotoraRuntime",
        "impl ShellEffectTarget for NotoraRuntime",
    ] {
        assert!(!runtime.contains(forbidden), "运行时入口应委托专用模块处理 {forbidden}");
    }
    assert!(!include_str!("../src/effect_executor.rs").contains("dispatch_action"));
    assert!(!include_str!("../src/runtime/frame_runtime.rs").contains("&mut NotoraState"));
}

#[test]
fn non_editor_focus_and_modal_block_document_ime() {
    let directory = tempfile::tempdir().expect("external fixture directory should exist");
    let path = directory.path().join("ime.md");
    std::fs::write(&path, "# 输入法").expect("external fixture should be written");
    let mut app = app();
    app.receive_system_open_paths(vec![path]);
    let deadline = Instant::now() + Duration::from_secs(2);
    while app.editor_runtime_tab_count() == 0 {
        app.drain_product_events();
        assert!(Instant::now() < deadline, "external preview should install promptly");
        thread::sleep(Duration::from_millis(10));
    }

    app.dispatch_action(NotoraAction::FocusRequested(FocusTarget::Editor));
    assert!(app.update_editor_preedit("编辑器".to_owned(), Some((0, 3))));

    app.dispatch_action(NotoraAction::FocusRequested(FocusTarget::CardList));
    assert!(!app.update_editor_preedit("卡片".to_owned(), Some((0, 2))));

    app.dispatch_action(NotoraAction::OpenSettings);
    assert!(!app.update_editor_preedit("设置".to_owned(), Some((0, 2))));
}

#[test]
fn gpu_preparation_starts_before_event_loop_construction() {
    let main_source = include_str!("../src/main.rs");
    let app_construction = main_source
        .find("NotoraApp::try_new()")
        .expect("main should construct the notora application");
    let event_loop_construction =
        main_source.find("let event_loop =").expect("main should construct the event loop");

    assert!(app_construction < event_loop_construction);
}

#[test]
fn queued_system_open_and_close_keep_the_session_and_tab_in_sync() {
    let directory = tempfile::tempdir().expect("创建外部文件目录");
    let path = directory.path().join("note.md");
    std::fs::write(&path, "# 外部笔记").expect("写入外部文件");
    let mut app = app();
    let sender = app.open_document_sender();
    sender.send(vec![path.clone()]).expect("提交系统打开请求");
    assert_eq!(app.editor_runtime_tab_count(), 0);
    assert!(app.state().external_files.sessions().is_empty());

    let deadline = Instant::now() + Duration::from_secs(2);
    while app.editor_runtime_tab_count() == 0 {
        app.drain_product_events();
        assert!(Instant::now() < deadline, "外部文件应及时打开");
        thread::sleep(Duration::from_millis(10));
    }
    let [session] = app.state().external_files.sessions() else {
        panic!("应当只有一个外部文件会话");
    };
    let identity = session.identity();
    let external_file_id = session.external_file_id();
    assert_eq!(app.state().library.selected_card, Some(identity));
    assert!(app.document_tab_for(identity).is_some());

    app.dispatch_action(NotoraAction::ExternalFileCloseRequested(external_file_id));
    assert!(app.document_tab_for(identity).is_none());
    assert_eq!(app.editor_runtime_tab_count(), 0);
    assert!(app.state().external_files.sessions().is_empty());
    assert_eq!(std::fs::read_to_string(path).expect("关闭后仍能读到文件"), "# 外部笔记");
}

#[test]
fn system_open_entry_reuses_an_external_file_session_without_a_duplicate_tab() {
    let directory = tempfile::tempdir().expect("external fixture directory should exist");
    let path = directory.path().join("shared.txt");
    std::fs::write(&path, "shared external document").expect("external fixture should be written");
    let mut app = app();

    app.receive_system_open_paths(vec![path.clone()]);
    app.receive_system_open_paths(vec![path]);

    let deadline = Instant::now() + Duration::from_secs(2);
    while app.editor_runtime_tab_count() == 0 {
        app.drain_product_events();
        assert!(Instant::now() < deadline, "external preview should install promptly");
        thread::sleep(Duration::from_millis(10));
    }

    assert_eq!(app.editor_runtime_tab_count(), 1);
    assert_eq!(app.state().external_files.sessions().len(), 1);
}
