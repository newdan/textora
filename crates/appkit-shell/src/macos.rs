//! Native macOS window and application delegate integration.

mod display_link;
mod open_documents;
mod qos;
mod titlebar;

use winit::{platform::macos::WindowAttributesExtMacOS, window::WindowAttributes};

pub(crate) use display_link::WindowDisplayLink;
pub use open_documents::install_open_document_handler;
pub use qos::LatencyCriticalActivity;
pub use titlebar::{align_traffic_lights, native_window};

/// Allows the editor to draw behind a transparent native title bar.
pub fn with_full_size_content_view(attributes: WindowAttributes) -> WindowAttributes {
    attributes
        .with_titlebar_transparent(true)
        .with_title_hidden(true)
        .with_fullsize_content_view(true)
}
