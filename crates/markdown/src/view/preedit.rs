//! Selection replacement is a separate layout; document coordinates remain authoritative.

use super::*;
use std::ops::Range;

pub(super) struct ReplacementPreedit<S: BlockSource> {
    pub(super) layout: BlockViewLayout<S>,
    selection: Range<usize>,
    inserted_len: usize,
    composing_range: Range<usize>,
}

impl<S: BlockSource> ReplacementPreedit<S> {
    pub(super) fn source_anchor(&self, anchor: SourceAnchor) -> SourceAnchor {
        let byte = self.source_byte(anchor.byte.get());
        match anchor.affinity {
            CursorAffinity::Upstream => SourceAnchor::upstream(SourceByte::new(byte)),
            CursorAffinity::Downstream => SourceAnchor::downstream(SourceByte::new(byte)),
        }
    }

    pub(super) fn preedit_byte(&self, source_byte: usize) -> usize {
        if source_byte <= self.selection.start {
            return source_byte;
        }
        if source_byte < self.selection.end {
            return self.selection.start;
        }
        source_byte - self.selection.len() + self.inserted_len
    }

    pub(super) fn source_byte(&self, preedit_byte: usize) -> usize {
        if preedit_byte <= self.selection.start {
            return preedit_byte;
        }
        if preedit_byte <= self.selection.start + self.inserted_len {
            return self.selection.start;
        }
        preedit_byte - self.inserted_len + self.selection.len()
    }
}

impl<S: BlockSource> BlockViewEngine<S> {
    pub(super) fn update_replacement_preedit(&mut self) {
        let document = &self.document_layout;
        let Some(context) =
            document.edit_ctx.as_ref().filter(|context| context.preedit_text.is_some())
        else {
            self.clear_replacement_preedit();
            return;
        };
        // 选区端点可能来自输入法布局，需由引擎映射回正文。
        let selection = self.byte_selection_range().map(|(start, end)| start..end).or_else(|| {
            document
                .lazy
                .as_ref()
                .filter(|layout| cursor_in_code_block(layout.source.blocks(), context.cursor_byte))
                .map(|_| context.cursor_byte..context.cursor_byte)
        });
        let Some(selection) = selection else {
            self.clear_replacement_preedit();
            return;
        };
        let Some(source) = document.edit_source.as_deref() else { return };
        if source.get(selection.clone()).is_none() {
            return;
        }
        let preedit_text = context.preedit_text.as_deref().expect("active composition has text");
        let padding =
            crate::augmenter::blank_line_replacement(source, selection.clone(), preedit_text);
        let inserted =
            padding.as_ref().and_then(|edit| edit.insert_text.as_deref()).unwrap_or(preedit_text);
        let end = padding
            .as_ref()
            .map_or(selection.start + preedit_text.len(), |edit| edit.cursor_byte_after);
        let composing_range = end - preedit_text.len()..end;
        let requested_caret =
            composing_range.start + preedit_cursor_offset(preedit_text, context.preedit_cursor);
        let inserted_len = inserted.len();
        let mut preedit_source = source.as_str().to_owned();
        preedit_source.replace_range(selection.clone(), inserted);
        let caret_byte = textora_core::unicode::grapheme_start_indices(&preedit_source)
            .map(|(_, byte)| byte)
            .chain(std::iter::once(preedit_source.len()))
            .take_while(|byte| *byte <= requested_caret)
            .last()
            .unwrap_or_default();
        let original_spacing = document.text_spacing_mode;
        let original_generation = document.source_generation;
        let composition = self.replacement_preedit.get_or_insert_with(|| {
            Box::new(ReplacementPreedit {
                layout: BlockViewLayout::new(),
                selection: selection.clone(),
                inserted_len,
                composing_range: composing_range.clone(),
            })
        });
        composition.selection = selection;
        composition.inserted_len = inserted_len;
        composition.composing_range = composing_range;
        let layout = &mut composition.layout;
        if layout.text_spacing_mode != original_spacing {
            layout.text_spacing_mode = original_spacing;
            layout.mark_source_dirty();
        }
        if layout.edit_source.as_deref().map(MarkdownSource::as_str)
            != Some(preedit_source.as_str())
        {
            layout.set_edit_source(Some(preedit_source));
            layout.mark_source_dirty();
        }
        layout.set_source_generation(original_generation);
        layout.handle_set_cursor_byte(caret_byte);
    }

    pub(super) fn displayed_layout(&self) -> &BlockViewLayout<S> {
        self.replacement_preedit
            .as_deref()
            .map_or(&self.document_layout, |replacement| &replacement.layout)
    }

    pub(super) fn preedit_byte(&self, source_byte: usize) -> usize {
        self.replacement_preedit
            .as_deref()
            .map_or(source_byte, |replacement| replacement.preedit_byte(source_byte))
    }

    pub(super) fn source_anchor(&self, anchor: SourceAnchor) -> SourceAnchor {
        self.replacement_preedit
            .as_deref()
            .map_or(anchor, |replacement| replacement.source_anchor(anchor))
    }

    fn clear_replacement_preedit(&mut self) {
        if self.replacement_preedit.take().is_some() {
            self.document_layout.dirty = EngineDirty::SourceChanged;
        }
    }
}

pub(super) fn render_replacement(
    view: &mut MarkdownEditorView,
    bounds: ui::Rect,
    theme: &Theme,
    shaper: &mut shaping::Shaper,
    dpi_scale: f32,
) -> Option<DrawList> {
    let engine = &mut view.engine;
    let original = &mut engine.document_layout;
    let composition = engine.replacement_preedit.as_mut()?;
    let preview = &mut composition.layout;
    #[cfg(feature = "rich-markdown")]
    {
        preview.local_images.clone_from(&original.local_images);
    }
    preview.base_font_family.clone_from(&original.base_font_family);
    preview.base_font_size = original.base_font_size;
    preview.base_line_height = original.base_line_height;
    preview.toc_max_depth = original.toc_max_depth;
    preview.markdown_first_line_indent = original.markdown_first_line_indent;
    if preview.text_spacing_mode != original.text_spacing_mode {
        preview.text_spacing_mode = original.text_spacing_mode;
        preview.mark_source_dirty();
    }
    preview.scroll_y = original.scroll_y;
    preview.cursor_visible = original.cursor_visible;
    let preedit_source = preview.edit_source.clone().expect("replacement preview owns its source");
    let mut commands = editor_render::render_engine(
        preview,
        &preedit_source,
        Some(composition.composing_range.clone()),
        bounds,
        theme,
        shaper,
        dpi_scale,
    );
    draw_replacement_underline(&mut commands, composition, bounds, theme, dpi_scale);
    original.content_height = composition.layout.content_height;
    original.scroll_y = composition.layout.scroll_y;
    Some(commands)
}

fn draw_replacement_underline(
    commands: &mut DrawList,
    composition: &ReplacementPreedit<MarkdownDoc>,
    bounds: ui::Rect,
    theme: &Theme,
    dpi_scale: f32,
) {
    let mut underline = DrawList::new();
    let composing_range = composition.composing_range.clone();
    let thickness = dpi_scale;
    for line in composition.layout.flat_lines() {
        let Some(projection) = &line.source_projection else { continue };
        let covered = projection
            .boundaries
            .windows(2)
            .enumerate()
            .filter_map(|(grapheme, anchors)| {
                (anchors[0].byte.get() < composing_range.end
                    && anchors[1].byte.get() > composing_range.start)
                    .then_some(grapheme)
            })
            .collect::<Vec<_>>();
        let (Some(first), Some(last)) = (covered.first(), covered.last()) else { continue };
        let left = crate::layout::grapheme_x(line, *first);
        let right = crate::layout::grapheme_x(line, last + 1);
        underline.fill(
            ui::Rect::new(
                bounds.x + line.rect.x + left,
                bounds.y + line.rect.y + line.font_size - composition.layout.scroll_y,
                right - left,
                thickness,
            ),
            theme.editor.foreground,
        );
    }
    commands.cmds.extend(composition.layout.clip_code_highlights(underline).cmds);
}

fn cursor_in_code_block(blocks: &[crate::builder::BlockNode], cursor: usize) -> bool {
    blocks.iter().any(|block| {
        block.block_range.start <= cursor
            && cursor <= block.block_range.end
            && (matches!(block.kind, crate::builder::BlockKind::CodeBlock { .. })
                || cursor_in_code_block(&block.children, cursor))
    })
}

pub(super) fn draw_standalone_preedit(
    engine: &mut BlockViewLayout,
    dl: &mut DrawList,
    bounds: ui::Rect,
    theme: &Theme,
    shaper: &mut shaping::Shaper,
) {
    if let Some(preedit) = engine.standalone_preedit_render_data() {
        let preedit_text = preedit.text.to_owned();
        let preedit_cursor = preedit.cursor;
        let preedit_x = preedit.x;
        let preedit_baseline_y = preedit.baseline_y;
        let preedit_font_size = preedit.font_size;
        let cursor_offset = preedit_cursor_offset(&preedit_text, preedit_cursor);
        let cursor_advance = ui::core::text_layout::UiTextLayout::new(
            &preedit_text[..cursor_offset],
            preedit_font_size,
            Some(engine.base_font_family.clone()),
            shaping::Weight::NORMAL,
            shaping::Style::Normal,
            false,
            shaper,
        )
        .map_or(0.0, |layout| layout.shaped.width);
        engine.set_standalone_preedit_cursor_advance(cursor_advance);
        dl.text_shaped_with_font(
            bounds.x + preedit_x,
            bounds.y + preedit_baseline_y,
            preedit_font_size,
            theme.editor.foreground,
            &preedit_text,
            Some(engine.base_font_family.clone()),
            shaping::Weight::NORMAL,
            shaping::Style::Normal,
            false,
            shaper,
        );
    }
}

pub(super) fn build_composition_document(
    source: &MarkdownSource<'_>,
    composing_range: &Range<usize>,
) -> MarkdownDoc {
    MarkdownDoc::build_structure_with_composition(source.parsed(), Some(composing_range))
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use ui::plugin::EditableView;

    #[test]
    fn standalone_preedit_preserves_body_font_and_caret_width() {
        let mut view = MarkdownEditorView::new();
        view.set_source(String::new(), 1);
        view.engine.document_layout.base_font_family = "Menlo".into();
        view.engine.handle_set_cursor_byte(0);
        render(&mut view);
        // Exercise the fallback when the cached layout has no virtual IME projection.
        let context =
            view.engine.document_layout.edit_ctx.as_mut().expect("editor owns an edit context");
        context.preedit_text = Some("Skill".into());
        context.preedit_cursor = Some((5, 5));
        assert!(view.engine.document_layout.standalone_preedit_render_data().is_some());
        let mut shaper = shaping::Shaper::new().expect("preedit test requires system fonts");
        let mut commands = DrawList::new();
        super::draw_standalone_preedit(
            &mut view.engine.document_layout,
            &mut commands,
            ui::Rect::new(0.0, 0.0, 800.0, 600.0),
            &ui::theme::test_theme(),
            &mut shaper,
        );
        let layout = commands
            .cmds
            .iter()
            .find_map(|command| match command {
                ui::DrawCmd::TextLayout { layout, .. } => Some(layout),
                _ => None,
            })
            .expect("fallback preedit text should render");
        assert_eq!(layout.font_family.as_deref(), Some("Menlo"));
        assert_eq!(
            view.engine.document_layout.standalone_preedit_cursor_advance,
            Some(layout.shaped.width)
        );
    }

    fn render(view: &mut MarkdownEditorView) -> DrawList {
        let mut shaper = shaping::Shaper::new().expect("test font shaper must initialize");
        let source = view.source.clone();
        ViewPlugin::render(
            view,
            &textora_core::document::StringDocView::new(&source),
            ui::Rect::new(0.0, 0.0, 800.0, 600.0),
            &ui::theme::test_theme(),
            &mut shaper,
            1.0,
        )
    }

    fn text(view: &MarkdownEditorView) -> String {
        view.engine()
            .flat_lines()
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn composing_selection() -> MarkdownEditorView {
        let mut view = MarkdownEditorView::new();
        view.set_source("old tail".into(), 1);
        view.set_cursor_byte(3);
        view.engine.set_sel_anchor_byte(Some(0));
        view.engine.set_sel_cursor_byte(Some(3));
        view.set_preedit("新".into(), Some((3, 3)));
        render(&mut view);
        assert_eq!(text(&view), "新 tail");
        view
    }

    #[test]
    fn replacing_blank_paragraph_padding_keeps_preview_and_commit_separate_from_next_block() {
        use ui::plugin::{EditIntent, EditPolicy, EditRequest};

        for newline in ["\n", "\r\n"] {
            let prefix = format!("前{newline}{newline}");
            let source = format!("{prefix} {newline}后");
            let padding = prefix.len()..prefix.len() + " ".len();
            let mut view = MarkdownEditorView::new();
            view.set_source(source.clone(), 1);
            view.set_cursor_byte(padding.end);
            view.engine.set_sel_anchor_byte(Some(padding.start));
            view.engine.set_sel_cursor_byte(Some(padding.end));
            view.set_preedit("xin".into(), Some((3, 3)));
            render(&mut view);
            assert_eq!(text(&view), "前\nxin\n后");
            assert_eq!(view.source.as_str(), source);

            let plan = view.plan_edit(&EditRequest {
                source_generation: 1,
                cursor_byte: padding.end,
                selection: Some(padding),
                intent: EditIntent::InsertText("新".into()),
            });
            let (committed, caret) = crate::test_harness::apply_single_replacement(&source, &plan);
            assert_eq!(committed, format!("{prefix}新{newline}{newline}后"));
            assert_eq!(caret, prefix.len() + "新".len());
        }
    }

    #[test]
    fn replacement_preedit_copies_text_spacing_mode() {
        let mut view = MarkdownEditorView::new();
        view.set_source("old tail".into(), 1);
        view.set_cursor_byte(3);
        view.engine.set_sel_anchor_byte(Some(0));
        view.engine.set_sel_cursor_byte(Some(3));
        view.set_preedit("新".into(), Some((3, 3)));
        view.engine.set_view_text_spacing_mode(ui::typography::TextSpacingMode::Verbatim);

        render(&mut view);

        assert_eq!(
            view.engine.document_layout.text_spacing_mode,
            ui::typography::TextSpacingMode::Verbatim
        );
        assert_eq!(
            view.engine
                .replacement_preedit
                .as_ref()
                .expect("replacement preview exists")
                .layout
                .text_spacing_mode,
            ui::typography::TextSpacingMode::Verbatim
        );
    }

    fn assert_preedit_matches_commit(view: &mut MarkdownEditorView, expected: &str) {
        render(view);
        assert_eq!(
            text(view),
            expected,
            "preview must follow current selection even before the next IME event"
        );
        view.set_preedit("新".into(), Some((3, 3)));
        render(view);
        assert_eq!(text(view), expected, "identical IME events must not retain a stale selection");
        let cursor_byte =
            view.engine.document_layout.edit_ctx.as_ref().expect("active caret").cursor_byte;
        let range = view
            .engine
            .selection_source_range()
            .map_or(cursor_byte..cursor_byte, |(start, end)| start..end);
        let mut committed_source = view.source.as_str().to_owned();
        committed_source.replace_range(range, "新");
        assert_eq!(committed_source, expected, "host commit uses authoritative document selection");
        view.set_source(committed_source, 2);
        view.engine.clear_selection();
        render(view);
        assert_eq!(text(view), expected, "committed document must match the composition preview");
    }

    #[test]
    fn replacement_preedit_navigation_reanchors_before_repeated_ime_event() {
        for (direction, expected_cursor, expected) in [
            (ui::plugin::MoveDirection::Right, 4, "old 新tail"),
            (ui::plugin::MoveDirection::Left, 0, "新old tail"),
        ] {
            for cursor_first in [false, true] {
                let mut view = composing_selection();
                let next = view
                    .engine
                    .visual_move(3, direction, None)
                    .expect("visual navigation resolves");
                assert_eq!(next, expected_cursor);
                if cursor_first {
                    view.set_cursor_byte(next);
                    view.engine.set_sel_anchor_byte(None);
                    view.engine.set_sel_cursor_byte(None);
                } else {
                    view.engine.clear_selection();
                    view.set_cursor_byte(next);
                }
                assert_preedit_matches_commit(&mut view, expected);
            }
        }
    }

    #[test]
    fn replacement_preedit_expanded_and_collapsed_selection_matches_commit() {
        for (anchor, cursor, expected) in [(0, 4, "新tail"), (0, 0, "新old tail"), (8, 4, "old 新")]
        {
            let mut view = composing_selection();
            // The host publishes cursor and selection as separate messages.
            view.set_cursor_byte(cursor);
            view.engine.set_sel_anchor_byte(Some(anchor));
            view.engine.set_sel_cursor_byte(Some(cursor));
            assert_preedit_matches_commit(&mut view, expected);
        }
    }

    #[test]
    fn replacement_preedit_select_all_uses_authoritative_source_extent() {
        let mut view = composing_selection();
        view.engine.select_all();
        assert_eq!(view.engine.selection_source_range(), Some((0, 8)));
        assert_preedit_matches_commit(&mut view, "新");
    }

    #[test]
    fn replacement_preedit_merges_selected_source_and_preserves_truth() {
        for (source, range, replacement, expected) in [
            ("one two one", 0..3, "新", "新 two one"),
            ("old", 0..3, "中\n文", "中\n文"),
            ("abc\ndef", 1..5, "中😀", "a中😀ef"),
            ("abc\n\ndef", 1..6, "新", "a新ef"),
            ("中😀文 tail", 0..10, "替换", "替换 tail"),
            ("**ab\n\ncd**", 4..6, "新", "**ab新cd**"),
        ] {
            for (anchor, cursor) in [(range.start, range.end), (range.end, range.start)] {
                let mut view = MarkdownEditorView::new();
                view.set_source(source.to_owned(), 1);
                view.engine.handle_set_cursor_byte(cursor);
                render(&mut view);
                view.engine.set_sel_anchor_byte(Some(anchor));
                view.engine.set_sel_cursor_byte(Some(cursor));
                view.engine.set_preedit_text(
                    replacement.to_owned(),
                    Some((replacement.len(), replacement.len())),
                );
                render(&mut view);
                assert_eq!(text(&view), expected, "source={source:?}, cursor={cursor}");
                assert_eq!(view.source.as_str(), source);
                assert_eq!(
                    view.engine
                        .document_layout
                        .edit_ctx
                        .as_ref()
                        .expect("cursor was set")
                        .cursor_byte,
                    cursor
                );
                assert_eq!(view.engine.selection_source_range(), Some((range.start, range.end)));
            }
        }
    }

    #[test]
    fn replacement_preedit_caret_snaps_inside_combining_grapheme() {
        let mut view = MarkdownEditorView::new();
        view.set_source("old tail".into(), 1);
        view.engine.handle_set_cursor_byte(3);
        view.engine.set_sel_anchor_byte(Some(0));
        view.engine.set_sel_cursor_byte(Some(3));
        view.engine.set_preedit_text("a\u{301}b".into(), Some((1, 1)));
        render(&mut view);
        let actual = view
            .engine
            .visual_cursor_screen_pos()
            .expect("IME caret must resolve at grapheme start");
        let first = &view.engine.flat_lines()[0];
        assert!((actual.0 - first.rect.x).abs() < 0.01);
    }

    #[test]
    fn replacement_preedit_candidate_and_hits_use_composition_layout() {
        let mut view = MarkdownEditorView::new();
        view.set_source("abc\n\ndef tail".into(), 1);
        view.engine.handle_set_cursor_byte(6);
        view.engine.set_sel_anchor_byte(Some(1));
        view.engine.set_sel_cursor_byte(Some(6));
        view.engine.set_preedit_text("中\n😀".into(), Some((8, 8)));
        let commands = render(&mut view);
        let caret = view.engine.visual_cursor_screen_pos().expect("composition caret exists");
        let lines = view.engine.flat_lines();
        assert_eq!(lines.len(), 2);
        assert!(caret.1 > lines[0].rect.y + lines[0].font_size);
        assert_eq!(view.cursor_screen_rect(6), Some(caret));
        let line = &lines[1];
        let hit = view.engine.hit_test_byte(
            line.rect.x + crate::layout::grapheme_x(line, 3),
            line.rect.y + line.rect.h * 0.5,
            0.0,
            0.0,
        );
        assert_eq!(hit, Some(8), "suffix coordinates map back after deleted source");
        let underline_count = commands.cmds.iter().filter(|command| matches!(command,
            ui::core::paint::DrawCmd::FillRect { rect, .. } if (rect.h - 1.0).abs() < 0.01 && rect.w > 0.0
        )).count();
        assert!(underline_count >= 2, "each composition line has an underline");
        assert!(view.engine.selection_highlights([1.0; 4]).cmds.is_empty());
    }

    #[test]
    fn replacement_preedit_cancel_restores_selected_document() {
        let source = "abc\n\ndef";
        let mut view = MarkdownEditorView::new();
        view.set_source(source.into(), 1);
        view.engine.handle_set_cursor_byte(6);
        view.engine.set_sel_anchor_byte(Some(1));
        view.engine.set_sel_cursor_byte(Some(6));
        render(&mut view);
        let original = text(&view);
        view.engine.set_preedit_text("新".into(), Some((3, 3)));
        render(&mut view);
        assert_eq!(text(&view), "a新ef");
        let document_text = view
            .engine
            .document_layout
            .flat_lines()
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(document_text, original);
        view.engine.set_preedit_text(String::new(), None);
        render(&mut view);
        assert_eq!(text(&view), original);
        assert!(std::ptr::eq(view.engine.displayed_layout(), &view.engine.document_layout));
        assert_eq!(view.engine.selection_source_range(), Some((1, 6)));
        assert_eq!(view.source.as_str(), source);
    }

    #[test]
    fn replacement_preedit_same_text_commit_ends_composition() {
        let mut view = MarkdownEditorView::new();
        view.set_source("one two".into(), 1);
        view.engine.handle_set_cursor_byte(3);
        view.engine.set_sel_anchor_byte(Some(0));
        view.engine.set_sel_cursor_byte(Some(3));
        view.engine.set_preedit_text("one".into(), Some((3, 3)));
        render(&mut view);
        view.set_source("one two".into(), 2);
        assert!(view.engine.replacement_preedit.is_none());
        assert!(
            view.engine
                .document_layout
                .edit_ctx
                .as_ref()
                .expect("cursor remains")
                .preedit_text
                .is_none()
        );
    }

    #[test]
    fn replacement_preedit_commit_source_update_does_not_duplicate_composition() {
        let mut view = MarkdownEditorView::new();
        view.set_source("one two".into(), 1);
        view.engine.handle_set_cursor_byte(3);
        view.engine.set_sel_anchor_byte(Some(0));
        view.engine.set_sel_cursor_byte(Some(3));
        view.engine.set_preedit_text("新".into(), Some((3, 3)));
        render(&mut view);
        assert_eq!(text(&view), "新 two");
        view.set_source("新 two".into(), 2);
        view.engine.clear_selection();
        view.engine.handle_set_cursor_byte(3);
        render(&mut view);
        assert_eq!(text(&view), "新 two");
    }
}
