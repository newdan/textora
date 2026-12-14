//! Source updates publish interaction geometry before the next paint.

use super::*;

impl BlockViewLayout<MarkdownDoc> {
    pub(super) fn prepare_current_source_layout(&mut self, source: &MarkdownSource<'_>) {
        let Some(style) = self.cached_query_style.clone() else { return };
        let document_view = textora_core::document::StringDocView::new(source);
        let document = source.layout_document().with_editable_paragraphs(source);
        let mut layout = self.create_layout_with_view_state(
            document,
            &style,
            self.cached_viewport_w,
            &document_view,
        );
        if incremental_layout_reuse_enabled()
            && let Some(previous) = self.lazy.take()
        {
            layout.reuse_unchanged_blocks_from(previous, self.scroll_y, self.cached_dl_viewport.1);
        }
        let viewport_h = self.cached_dl_viewport.1.max(1.0);
        layout.sync_editor_viewport(
            self.scroll_y,
            viewport_h,
            &style,
            self.cached_viewport_w,
            None,
            None,
            &document_view,
        );
        self.content_height = layout.total_height;
        self.lazy = Some(layout);
        self.dirty = EngineDirty::QueryLayoutReady;
        self.collect_headings();
    }
}

impl<S: BlockSource> BlockViewLayout<S> {
    pub(super) fn cursor_affinity_for_byte(&self, byte: usize) -> CursorAffinity {
        if self.edit_ctx.as_ref().is_some_and(|context| context.cursor_byte == byte) {
            self.cursor_affinity
        } else {
            CursorAffinity::Downstream
        }
    }

    pub(super) fn reveal_pending_cursor(&mut self, viewport_height: f32) -> bool {
        let Some(byte) = self.pending_cursor_reveal else { return false };
        let max_scroll = (self.content_height - viewport_height).max(0.0);
        if let Some((_, cursor_y, _, cursor_height)) = self.cursor_screen_pos_for_layout_byte(byte)
        {
            let delta = if cursor_y < 0.0 {
                cursor_y
            } else {
                (cursor_y + cursor_height - viewport_height).max(0.0)
            };
            self.scroll_y = (self.scroll_y + delta).clamp(0.0, max_scroll);
            return true;
        }
        if let Some(target_y) =
            self.lazy.as_ref().and_then(|lazy| lazy.block_y_for_source_byte(byte))
        {
            self.scroll_y = (target_y - viewport_height * 0.3).clamp(0.0, max_scroll);
        }
        false
    }

    pub(super) fn refresh_query_cursor_layout(&mut self, previous: Option<usize>, current: usize) {
        let Some(style) = self.cached_query_style.as_ref() else { return };
        let Some(source) = self.edit_source.as_deref() else { return };
        let Some(layout) = self.lazy.as_mut() else { return };
        let document_view = textora_core::document::StringDocView::new(source);
        layout.set_edit_ctx(self.edit_ctx.clone());
        layout.invalidate_lines_for_source_bytes(
            previous.into_iter().chain(std::iter::once(current)),
        );
        if layout.window_scoped_projections {
            let viewport_h = self.cached_dl_viewport.1.max(1.0);
            layout.sync_editor_viewport(
                self.scroll_y,
                viewport_h,
                style,
                self.cached_viewport_w,
                None,
                None,
                &document_view,
            );
        } else {
            layout.ensure_all_blocks(style, self.cached_viewport_w, None, None, &document_view);
            layout.build_flat_lines(&document_view);
        }
        self.content_height = layout.total_height;
        self.dirty = EngineDirty::QueryLayoutReady;
    }
}
