use appkit_core::tab_set::types::TabId;
use ui::plugin::ViewPluginCapabilities;

use crate::app::App;
use crate::document_fixture::DocumentFixture;

pub(crate) const EXPECTED_MARKDOWN_PLUGIN: &str = if cfg!(feature = "markdown") {
    ui::plugin::PLUGIN_MARKDOWN_EDITOR
} else {
    ui::plugin::PLUGIN_EDITOR
};

pub(crate) struct AppTestSession;

impl AppTestSession {
    pub(crate) fn headless() -> App {
        App::new(None)
    }

    pub(crate) fn document(lines: Vec<String>) -> DocumentFixture {
        const VISIBLE_ROWS: usize = 80;
        const VIEWPORT_HEIGHT: f64 = 10.0;

        DocumentFixture::new(lines, VISIBLE_ROWS, VIEWPORT_HEIGHT)
    }

    pub(crate) fn with_plugin(
        document: DocumentFixture,
        plugin: impl ViewPluginCapabilities + 'static,
    ) -> App {
        let mut app = Self::headless();
        Self::mount_first_tab(&mut app, document, plugin);
        app
    }

    pub(crate) fn mount_first_tab(
        app: &mut App,
        document: DocumentFixture,
        plugin: impl ViewPluginCapabilities + 'static,
    ) -> TabId {
        let tab_id = app.push_entry_for_test(document, Box::new(plugin));
        app.switch_workspace_for_test(0);
        tab_id
    }

    #[cfg(feature = "markdown")]
    pub(crate) fn with_markdown(document: DocumentFixture) -> App {
        Self::with_plugin(document, textora_markdown::view::MarkdownEditorView::new())
    }

    #[cfg(feature = "markdown")]
    pub(crate) fn sync_and_render_wysiwyg(app: &mut App) -> ui::core::paint::DrawList {
        app.sync_plugin_state();
        Self::render_wysiwyg(app)
    }

    #[cfg(feature = "markdown")]
    pub(crate) fn render_wysiwyg(app: &mut App) -> ui::core::paint::DrawList {
        let bounds = app.plugin_render_bounds();
        Self::render_wysiwyg_in_bounds(app, bounds)
    }

    #[cfg(feature = "markdown")]
    pub(crate) fn render_wysiwyg_in_bounds(
        app: &mut App,
        bounds: ui::core::geom::Rect,
    ) -> ui::core::paint::DrawList {
        let theme = app.editor_runtime.theme().clone();
        let dpi = app.ui_metrics().dpi;
        let font_size = app.ui_metrics().font_size;
        let mut shaper = app
            .editor_runtime
            .new_shaper(font_size, "")
            .unwrap_or_else(|| shaping::Shaper::new().expect("test shaper should initialize"));
        let mut tab = app.active_tab_session_mut().expect("active entry");
        tab.render_plugin(bounds, &theme, &mut shaper, dpi)
    }
}
