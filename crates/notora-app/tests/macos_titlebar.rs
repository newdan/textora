#[cfg(target_os = "macos")]
fn main() {
    use appkit_shell::macos::{native_window, with_full_size_content_view};
    use appkit_shell::{align_macos_traffic_lights, synchronize_macos_pointer_dragging};
    use objc2_app_kit::{NSWindowStyleMask, NSWindowTitleVisibility};

    let event_loop = winit::event_loop::EventLoop::new()
        .expect("native titlebar regression must initialize on the main thread");
    let attributes =
        with_full_size_content_view(winit::window::WindowAttributes::default().with_visible(false));
    #[allow(deprecated)]
    let window = event_loop
        .create_window(attributes)
        .expect("native titlebar regression should create a hidden window");
    let dpi = window.scale_factor() as f32;
    synchronize_macos_pointer_dragging(&window, (94.0 * dpi, 18.0 * dpi));
    align_macos_traffic_lights(&window);
    let native_window =
        native_window(&window).expect("the hidden window must have an AppKit window");
    assert!(native_window.titlebarAppearsTransparent());
    assert_eq!(native_window.titleVisibility(), NSWindowTitleVisibility::Hidden);
    assert!(native_window.styleMask().contains(NSWindowStyleMask::FullSizeContentView));
    assert!(
        !native_window.isMovable(),
        "native titlebar dragging must not swallow client button presses"
    );
    assert!(!native_window.isMovableByWindowBackground());
    native_window.setMovable(true);
    align_macos_traffic_lights(&window);
    assert!(
        native_window.isMovable(),
        "geometry synchronization must not cancel an asynchronous native drag"
    );
    synchronize_macos_pointer_dragging(&window, (250.0 * dpi, 18.0 * dpi));
    assert!(native_window.isMovable(), "blank titlebar must enable native dragging");
    synchronize_macos_pointer_dragging(&window, (94.0 * dpi, 18.0 * dpi));
    assert!(
        !native_window.isMovable(),
        "returning to the sidebar toggle must restore client titlebar input"
    );
    for (x, y) in [(4.0, 18.0), (40.0, 4.0), (76.0, 18.0)] {
        synchronize_macos_pointer_dragging(&window, (x * dpi, y * dpi));
        assert!(
            native_window.isMovable(),
            "blank space around the traffic lights must allow native dragging at ({x}, {y})"
        );
    }
    synchronize_macos_pointer_dragging(&window, (40.0 * dpi, 100.0 * dpi));
    assert!(!native_window.isMovable(), "content below the traffic lights must keep client input");
}

#[cfg(not(target_os = "macos"))]
fn main() {}
