//! Window, input, plugin-session, and rendering runtime.

#![allow(
    clippy::too_many_arguments,
    reason = "init/dispatch functions take many params; remove when refactored into builder"
)]
#![allow(
    clippy::question_mark,
    reason = "explicit early-return in GPU init for clearer error context; remove when unified"
)]
#![allow(
    clippy::redundant_locals,
    reason = "temporary binding during reshape migration; remove when pipeline is stable"
)]
#![allow(
    clippy::empty_line_after_doc_comments,
    reason = "style preference for readability during active development"
)]

pub mod accessibility_adapter;
pub mod canvas_viewport;
mod clipboard;
pub mod cursor_motion;
mod desktop_app;
pub mod display_line_map;
pub mod display_state;
pub mod document_presentation;
pub mod document_search;
pub mod edit_transaction;
pub mod editor_commands;
pub mod editor_plugin;
pub mod editor_runtime;
pub mod editor_tab_set;
pub mod event;
mod event_runtime;
pub mod frame_cache;
pub mod frame_pacer;
pub mod gpu;
pub mod image_atlas;
pub mod inspector_panel;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod measure_adapter;
pub mod paint_backend;
pub mod pointer_capture;
pub mod prepared_tab;
mod product_host;
pub mod render_cache;
pub mod render_pipeline;
pub mod render_state;
pub mod reshape_worker;
pub mod smooth_scroll;
pub mod source_spacing;
pub use clipboard::{ClipboardSnapshot, DocumentClipboard, SystemClipboard, normalize_paste_text};
pub use desktop_app::{
    DesktopAppDelegate, DesktopAppShell, DesktopFrames, DesktopWindowState, SurfaceSkipRecovery,
    WindowChrome, drag_window, window_frame_state,
};
#[cfg(target_os = "macos")]
pub use desktop_app::{align_macos_traffic_lights, synchronize_macos_pointer_dragging};
pub mod snap_tree;
pub mod tab_runtime;
pub mod tab_session;
pub mod text_rasterize;
pub mod view_route;
pub mod window_input;

pub use event::{ShellEffect, ShellEffectStep, ShellEvent};
pub use event_runtime::{
    DrainStart, EventPump, ProductEventInbox, ProductEventSendError, ProductEventSender,
    ProductWakeRegistrationError, product_event_channel,
};
pub use product_host::{ProductHost, ProductWakeHandle, WakeError};

#[cfg(test)]
mod architecture_boundary_tests {
    #[test]
    fn shell_manifest_has_no_product_dependencies() {
        let manifest = include_str!("../Cargo.toml");
        let markdown_dependency = ["textora", "-markdown"].concat();
        let sync_dependency = ["textora", "-sync"].concat();
        let app_dependency = ["textora", "-app"].concat();

        assert!(!manifest.contains(&markdown_dependency));
        assert!(!manifest.contains(&sync_dependency));
        assert!(
            !manifest
                .lines()
                .any(|line| { line.trim_start().starts_with(&format!("{app_dependency} =")) })
        );
    }

    #[test]
    fn shared_event_runtime_has_no_product_or_domain_dependencies() {
        let source = include_str!("event_runtime.rs");
        let textora_product = ["Textora", "Product"].concat();
        for forbidden in [
            "Notora",
            textora_product.as_str(),
            "NotoraAction",
            "AppAction",
            "WorkspaceId",
            "DocumentIdentity",
        ] {
            assert!(!source.contains(forbidden), "shared event runtime contains {forbidden}");
        }
    }

    #[test]
    fn runtime_has_no_migration_model_bridge() {
        let source = include_str!("editor_runtime/mod.rs");
        let migration_bridge = ["with_model_session_", "for_migration"].concat();
        assert!(!source.contains(&migration_bridge));
    }
}
