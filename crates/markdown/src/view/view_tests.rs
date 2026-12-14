use super::MarkdownEditorView as EditorView;
use super::*;
use crate::augmenter::EditAugmentation;
use crate::projection::SourceByte;
use crate::selection::GraphemeIdx;
use crate::test_harness::{EditCase, apply_single_replacement, source_at_caret};
use textora_core::document::StringDocView;
use ui::core::text_layout::UiTextLayout;
use ui::plugin::{EditIntent, EditPlan, EditPolicy, EditRequest, EditableView};

// Generate independent libtest entries so each table row stays filterable.
macro_rules! cases {
    ($($(#[$attr:meta])* $name:ident: $case:expr),+ $(,)?) => {
        $(
            $(#[$attr])*
            #[test]
            fn $name() {
                $case;
            }
        )+
    };
}

fn dark_theme() -> ui::theme::Theme {
    ui::theme::Theme::from_definition(&ui::theme::ThemeDefinition::default_dark())
}

fn editor_fixture(source: &str) -> EditorView {
    let mut view = EditorView::new();
    view.set_source(source.to_owned(), 1);
    view
}

fn request(source_generation: u32, cursor_byte: usize, intent: EditIntent) -> EditRequest {
    EditRequest { source_generation, cursor_byte, selection: None, intent }
}

fn fresh(check: fn(&mut EditorView)) {
    check(&mut EditorView::new());
}

fn shaper() -> shaping::Shaper {
    shaping::Shaper::new().expect("test fonts")
}

#[cfg(feature = "rich-markdown")]
#[test]
fn markdown_editor_places_local_images_in_source_order_and_resizes() {
    use image::ImageEncoder;
    use std::sync::{Arc, mpsc};
    use ui::core::paint::DrawCmd;
    use ui::plugin::{ViewImageResources, ViewPluginCapabilities};

    let workspace = tempfile::tempdir().expect("fixture workspace");
    let directory = workspace.path().join("resources");
    std::fs::create_dir(&directory).expect("fixture resource directory");
    let file = std::fs::File::create(directory.join("image.png")).expect("fixture PNG file");
    image::codecs::png::PngEncoder::new(file)
        .write_image(&vec![140; 320 * 160 * 3], 320, 160, image::ExtendedColorType::Rgb8)
        .expect("fixture PNG encodes");
    let source = "before [![one](resources/image.png)](https://example.invalid) after\n\n![two](resources/%69mage.png)";
    let document_path = workspace.path().join("note.md");
    let (ready, completed) = mpsc::channel();
    let mut view = MarkdownEditorView::new();
    view.set_view_image_resources(
        Some(ViewImageResources {
            document_path: &document_path,
            workspace_root: workspace.path(),
            resource_directory: Path::new("resources"),
        }),
        Some(Arc::new(move || {
            let _ = ready.send(());
        })),
    );
    view.set_source(source.to_owned(), 1);
    let mut shaper = shaping::Shaper::new().expect("test shaper initializes");
    let document = textora_core::document::StringDocView::new(source);
    let theme = ui::theme::test_theme();
    let mut render = |view: &mut MarkdownEditorView, width| {
        view.render(&document, ui::Rect::new(0.0, 0.0, width, 700.0), &theme, &mut shaper, 1.0)
            .cmds
            .into_iter()
            .filter_map(|command| match command {
                DrawCmd::Image { image, rect } => Some((image, rect)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };

    render(&mut view, 600.0);
    completed.recv_timeout(std::time::Duration::from_secs(5)).expect("worker completes fixture");
    let wide = render(&mut view, 600.0);
    assert_eq!(wide.len(), 2);
    assert!(Arc::ptr_eq(&wide[0].0, &wide[1].0));
    assert!(wide[0].1.x > wide[1].1.x && wide[0].1.y < wide[1].1.y);
    assert_eq!(wide[1].1.w, 320.0);
    let standalone = wide[1].1;
    let image_start = source.find("![two]").expect("fixture has a second image");
    for (horizontal_fraction, expected_byte) in [(0.2, image_start), (0.8, source.len())] {
        let hit = view
            .hit_test_caret(
                standalone.x + standalone.w * horizontal_fraction,
                standalone.y + 2.0,
                0.0,
                0.0,
            )
            .expect("the rendered image row is editable");
        assert_eq!(hit.byte_offset, expected_byte);
    }
    let narrow = render(&mut view, 200.0);
    assert_eq!(narrow.len(), 2);
    assert!(narrow[1].1.w <= 200.0 && narrow[1].1.w < wide[1].1.w);
    assert_eq!(narrow[1].1.w, narrow[1].1.h * 2.0);

    let cursor_inside_image = source.find("one").expect("fixture has an alt label");
    view.set_cursor_byte(cursor_inside_image);
    let during_edit = render(&mut view, 600.0);
    assert_eq!(during_edit.len(), 1);
    let cursor_after_image = source.find("after").expect("fixture has trailing text");
    view.set_cursor_byte(cursor_after_image);
    assert_eq!(render(&mut view, 600.0).len(), 2);
}

#[cfg(feature = "rich-markdown")]
#[test]
fn markdown_editor_explains_missing_and_corrupt_local_images() {
    use std::sync::{Arc, mpsc};
    use ui::core::paint::DrawCmd;
    use ui::plugin::{ViewImageResources, ViewPluginCapabilities};

    let workspace = tempfile::tempdir().expect("fixture workspace");
    let directory = workspace.path().join("resources");
    std::fs::create_dir(&directory).expect("fixture resource directory");
    std::fs::write(directory.join("corrupt.png"), b"\x89PNG\r\n\x1a\n")
        .expect("fixture corrupt PNG written");
    let source = "![missing](resources/missing.png)\n\n![corrupt](resources/corrupt.png)";
    let document_path = workspace.path().join("note.md");
    let (ready, completed) = mpsc::channel();
    let mut view = MarkdownEditorView::new();
    view.set_view_image_resources(
        Some(ViewImageResources {
            document_path: &document_path,
            workspace_root: workspace.path(),
            resource_directory: Path::new("resources"),
        }),
        Some(Arc::new(move || {
            let _ = ready.send(());
        })),
    );
    view.set_source(source.to_owned(), 1);
    let mut shaper = shaping::Shaper::new().expect("test shaper initializes");
    let document = textora_core::document::StringDocView::new(source);
    let theme = ui::theme::test_theme();
    let mut render =
        || view.render(&document, ui::Rect::new(0.0, 0.0, 420.0, 500.0), &theme, &mut shaper, 1.0);
    render();
    for _ in 0..2 {
        completed.recv_timeout(std::time::Duration::from_secs(5)).expect("worker reports failure");
    }
    let visible_text = render()
        .cmds
        .into_iter()
        .filter_map(|command| match command {
            DrawCmd::TextLayout { layout, .. } => Some(layout.text.clone()),
            DrawCmd::Image { .. } => panic!("invalid resources must not render as image pixels"),
            _ => None,
        })
        .collect::<String>();
    assert!(visible_text.contains("图片文件缺失"));
    assert!(visible_text.contains("无法读取图片"));
}

mod dpi_style_tests {
    use super::*;

    use ui::typography::TextSpacingMode::{Natural, Verbatim};
    const RULE: &str = "before\n\n---\n\nafter";
    enum Surface {
        Preview,
        Editor,
        Novel,
    }
    use Surface::*;

    fn dpi(surface: Surface) {
        let theme = ui::theme::test_theme();
        for dpi in [1.0, 1.5, 2.0] {
            let bounds = ui::Rect::new(0.0, 0.0, 800.0 * dpi, 600.0 * dpi);
            let render = |view: &mut dyn ViewPlugin, text: &str| {
                let doc = StringDocView::new(text);
                view.render(&doc, bounds, &theme, &mut shaper(), dpi);
            };
            let style = match surface {
                Preview => {
                    let mut view = MarkdownView::new();
                    view.set_source(RULE.into(), 1);
                    render(&mut view, "");
                    view.engine.document_layout.cached_query_style.take()
                }
                Editor => {
                    let mut view = editor_fixture(RULE);
                    render(&mut view, RULE);
                    view.engine.document_layout.cached_query_style.take()
                }
                Novel => {
                    let mut view = NovelView::new();
                    render(&mut view, "chapter text");
                    view.engine.document_layout.cached_query_style.take()
                }
            }
            .expect("cached render style");
            let spacing = if matches!(surface, Novel) {
                &theme.novel.spacing
            } else {
                &theme.markdown.spacing
            };
            let check = |actual: f32, logical: f32, name: &str| {
                assert!((actual - logical * dpi).abs() < 0.01, "{name} at {dpi}x")
            };
            check(style.rule_spacing, spacing.rule_spacing, "rule spacing");
            check(style.rule_thickness, spacing.rule_thickness, "rule thickness");
            if matches!(surface, Editor) {
                check(style.body_font_size, 15.0, "body font");
            } else {
                let spacing = 24.0 * spacing.paragraph_spacing_ratio;
                check(style.paragraph_spacing, spacing, "paragraph spacing");
            }
        }
    }

    cases! {
        spacing_mode_message_updates_engine_state_once: {
            let mut engine = BlockViewEngine::<MarkdownDoc>::new();
            assert_eq!(engine.document_layout.text_spacing_mode, Natural);
            for _ in 0..2 {
                engine.set_view_text_spacing_mode(Verbatim);
                assert_eq!(engine.document_layout.text_spacing_mode, Verbatim);
            }
        },
        changing_rule_spacing_rebuilds_cached_preview_geometry: {
            let mut theme = ui::theme::test_theme();
            let mut view = MarkdownView::new();
            view.set_source(RULE.into(), 1);
            let settings = MarkdownRenderSettings {
                font_family: "PingFang SC", font_size: 15.0, line_height: 24.0, toc_max_depth: 3,
                markdown_first_line_indent: false, text_spacing_mode: Natural,
            };
            view.render(&theme, 800.0, 600.0, 0.0, 0.0, settings, None);
            let initial = view.engine.document_layout.content_height;
            theme.markdown.spacing.rule_spacing += 24.0;
            view.render(&theme, 800.0, 600.0, 0.0, 0.0, settings, None);
            assert!(view.engine.document_layout.content_height > initial);
        },
        every_block_geometry_dimension_participates_in_style_hash: {
            let style = crate::test_utils::default_style();
            let original = style_hash_quick(&style);
            macro_rules! check_dimensions {
                ($($field:ident $([$index:literal])?),+) => {
                    $({
                        let mut changed = style.clone();
                        changed.$field $([$index])? += 1.0;
                        assert_ne!(style_hash_quick(&changed), original, stringify!($field));
                    })+
                };
            }
            check_dimensions!(
                body_font_size, code_font_size, border_radius_base, border_radius_small,
                list_item_spacing, list_group_spacing, rule_spacing, paragraph_spacing,
                paragraph_first_line_indent, heading_spacing_top, heading_spacing_bottom,
                code_block_padding, blockquote_padding, list_indent, table_cell_padding,
                line_height, code_line_height, rule_thickness, rule_width_ratio, heading_font_sizes[0]
            );
        },
        preview_plugin_resolves_fixed_dimensions_at_render_dpi: dpi(Preview),
        editor_plugin_resolves_fixed_dimensions_at_render_dpi: dpi(Editor),
        novel_plugin_resolves_fixed_dimensions_at_render_dpi: dpi(Novel),
    }
}

mod heading_tests {
    use super::*;

    fn headings(entries: &[(u8, f32)]) -> BlockViewEngine {
        let mut engine = BlockViewEngine::new();
        engine.document_layout.headings = entries
            .iter()
            .map(|&(level, y_offset)| HeadingEntry { text: format!("H{level}"), level, y_offset })
            .collect();
        engine
    }

    const OUTLINE: &[(u8, f32)] = &[(1, 0.0), (2, 100.0), (1, 200.0)];

    fn heading(entries: &[(u8, f32)], y: f32, expected: Option<usize>) {
        assert_eq!(headings(entries).current_heading_index(y), expected);
    }

    fn scroll(entries: &[(u8, f32)], height: f32, initial: f32, index: usize, expected: f32) {
        let mut engine = headings(entries);
        engine.document_layout.content_height = height;
        engine.document_layout.scroll_y = initial;
        engine.scroll_to_heading(index);
        assert_eq!(engine.document_layout.scroll_y, expected);
    }

    fn accessors(entries: &[(u8, f32)], scroll: f32) {
        let mut view = MarkdownView::new();
        if !entries.is_empty() {
            view.engine = headings(entries);
        }
        view.engine.document_layout.scroll_y = scroll;
        assert_eq!(view.scroll_y(), scroll);
        assert_eq!(view.headings().len(), entries.len());
        for (entry, &(level, _)) in view.headings().iter().zip(entries) {
            assert_eq!(entry.level, level);
        }
    }

    fn metrics(check: fn(ui::settings::Settings, ui::settings::UiMetrics)) {
        let settings = ui::settings::Settings::new();
        let metrics = ui::settings::UiMetrics::from_settings(&settings, 2.0);
        check(settings, metrics);
    }

    cases! {
        current_heading_index_empty: heading(&[], 0.0, None),
        current_heading_index_single_at_zero: heading(&[(1, 0.0)], 0.0, Some(0)),
        current_heading_index_single_below: heading(&[(1, 100.0)], 50.0, Some(0)),
        current_heading_index_single_above: heading(&[(1, 0.0)], 50.0, Some(0)),
        current_heading_index_multiple_exact_match: heading(OUTLINE, 100.0, Some(1)),
        current_heading_index_multiple_between: heading(OUTLINE, 150.0, Some(1)),
        current_heading_index_at_last_heading: heading(&[(1, 0.0), (2, 100.0), (3, 200.0)], 200.0, Some(2)),
        current_heading_index_beyond_last: heading(&[(1, 0.0), (2, 100.0)], 500.0, Some(1)),
        scroll_to_heading_valid_index: scroll(OUTLINE, 300.0, 0.0, 1, 100.0),
        scroll_to_heading_first: scroll(&[(1, 0.0), (2, 100.0)], 200.0, 150.0, 0, 0.0),
        scroll_to_heading_out_of_bounds: scroll(&[(1, 0.0)], 100.0, 50.0, 99, 50.0),
        scroll_to_heading_clamps_to_content_height: scroll(&[(1, 500.0)], 300.0, 0.0, 0, 300.0),
        scroll_y_accessor: accessors(&[], 42.0),
        headings_accessor_empty: accessors(&[], 0.0),
        headings_accessor_returns_slice: accessors(&[(1, 0.0), (2, 50.0)], 0.0),
        first_line_indent_settings_scale_and_invalidate_style_cache: metrics(|mut settings, metrics| {
            let theme = dark_theme();
            let disabled = MarkdownRenderSettings::from_metrics(&settings, &metrics).style(&theme);
            settings.markdown_first_line_indent = true;
            let enabled = MarkdownRenderSettings::from_metrics(&settings, &metrics).style(&theme);
            assert_eq!(disabled.paragraph_first_line_indent, 0.0);
            assert_eq!(enabled.paragraph_first_line_indent, 2.0 * metrics.font_size);
            assert_ne!(style_hash_quick(&disabled), style_hash_quick(&enabled));
            let novel = MarkdownStyle::novel(&theme, metrics.font_size, metrics.line_height);
            assert_eq!(novel.paragraph_first_line_indent, 0.0);
        }),
        markdown_render_settings_take_physical_metrics: metrics(|settings, metrics| {
            let input = MarkdownRenderSettings::from_metrics(&settings, &metrics);
            assert_eq!(input.font_size, metrics.font_size);
            assert_eq!(input.line_height, metrics.line_height);
            assert_eq!(input.toc_max_depth, settings.toc_max_depth);
            assert_eq!(input.text_spacing_mode, settings.text_spacing_mode);
        }),
        render_settings_control_style_and_toc_depth: {
            let theme = dark_theme();
            let settings = MarkdownRenderSettings {
                font_family: "PingFang SC", font_size: 36.0, line_height: 58.0, toc_max_depth: 5,
                markdown_first_line_indent: false, text_spacing_mode: ui::typography::TextSpacingMode::Natural,
            };
            let style = settings.style(&theme);
            assert_eq!((style.body_font_size, style.line_height), (36.0, 58.0));
            let mut view = MarkdownView::new();
            view.set_source("# H1\n\n##### H5\n\n###### H6".into(), 1);
            view.render(&theme, 600.0, 400.0, 0.0, 0.0, settings, None);
            assert_eq!(view.headings().len(), 2);
            assert_eq!(view.headings()[1].level, 5);
        },
    }
}

mod wysiwyg_tests {
    use super::*;
    use crate::augmenter::AugmentKind;
    use crate::builder::InlineStyle::{Bold, SourceMarker};
    use crate::layout::{FlatLine, LaidOutLine};
    use crate::projection::{CursorAffinity, ProjectionOwnerId, SourceAnchor};
    use ui::core::paint::DrawCmd;
    use ui::plugin::MoveDirection::{self, Down, Left, LineEnd, LineStart, Right, Up};

    fn selection(view: &dyn ViewPluginCapabilities) -> &dyn ui::plugin::SelectionView {
        view.selection().expect("selectable markdown view")
    }

    fn selection_mut(view: &mut dyn ViewPluginCapabilities) -> &mut dyn ui::plugin::SelectionView {
        view.selection_mut().expect("mutable Markdown selection")
    }

    fn scroller(view: &mut dyn ViewPluginCapabilities) -> &mut dyn ui::plugin::ScrollableView {
        view.scrollable_mut().expect("scrollable markdown view")
    }

    fn flat_texts(view: &EditorView) -> Vec<&str> {
        view.engine.flat_lines().iter().map(|line| line.text.as_str()).collect()
    }

    fn editor_at(source: &str, byte: usize) -> EditorView {
        let mut view = editor_fixture(source);
        view.set_cursor_byte(byte);
        draw_editor(&mut view, source);
        view
    }

    fn default_settings() -> MarkdownRenderSettings<'static> {
        MarkdownRenderSettings {
            font_family: ui::settings::platform_default_font_family(),
            font_size: 15.0,
            line_height: 24.0,
            toc_max_depth: 5,
            markdown_first_line_indent: false,
            text_spacing_mode: ui::typography::TextSpacingMode::Natural,
        }
    }

    fn editor(source: &str, check: fn(&mut EditorView, &str)) {
        check(&mut editor_fixture(source), source);
    }

    fn rendered(source: &str, check: fn(&mut EditorView, &str)) {
        let mut view = editor_fixture(source);
        draw_editor(&mut view, source);
        check(&mut view, source);
    }

    fn render_preview(source: &str, shaper: Option<&mut shaping::Shaper>) -> MarkdownView {
        let mut view = MarkdownView::new();
        view.set_source(source.into(), 1);
        view.engine_mut().document_layout.set_edit_source(Some(source.into()));
        view.render(&dark_theme(), 800.0, 600.0, 0.0, 0.0, default_settings(), shaper);
        view
    }

    fn preview_view(source: &str) -> MarkdownView {
        render_preview(source, None)
    }

    fn empty_projection(source: &str, byte: usize, line_count: Option<usize>) {
        let view = preview_view(source);
        if let Some(count) = line_count {
            assert_eq!(view.engine.flat_lines().len(), count);
        }
        let index = view.engine.document_layout.projection_index();
        let anchor = SourceByte::new(byte);
        let position = index
            .visual_position_for_source(anchor, CursorAffinity::Downstream)
            .expect("editable blank line must be projected");
        let line = &index.visual_lines()[position.projection_line_idx.get()];
        assert_eq!(line.owner, ProjectionOwnerId::EmptyLine { source_byte: byte });
        assert_eq!(line.boundaries, [SourceAnchor::downstream(anchor)]);
    }

    cases! {
        notora_markdown_editor_keeps_the_first_h1_after_titles_become_independent:
            rendered("# 页面标题\n\n正文内容\n\n# 正文章节", |view, doc| {
                for needle in ["页面标题", "正文内容", "正文章节"] {
                    containing_line(&view.engine, needle);
                }
                let index = view.engine.document_layout.projection_index();
                let body = SourceByte::new(locate(doc, "正文内容"));
                assert!(index.visual_position_for_source(body, CursorAffinity::Downstream).is_some());
            }),
        default_markdown_editor_keeps_the_first_h1_for_textora: rendered("# 页面标题\n\n正文内容", |view, _| {
            containing_line(&view.engine, "页面标题");
        }),
        empty_document_has_one_editable_layout_row: rendered("", |view, _| {
            let lines = selection(view).flat_lines();
            assert_eq!(lines.len(), 1);
            assert!(lines[0].text.is_empty());
        }),
        very_long_line_does_not_panic: rendered(&"x".repeat(10_000), |view, _| {
            let _ = selection(view).flat_lines();
        }),
        editor_copy_uses_visible_text_and_paragraph_breaks:
            rendered("# Heading\n\nfirst **bold** paragraph\n\nsecond", |view, _| {
                selection_mut(view).select_all();
                assert_eq!(selection(view).selected_text().as_deref(), Some("Heading\n\nfirst bold paragraph\n\nsecond"));
            }),
        whitespace_only_block_separator_is_not_clickable_as_editable_line: rendered("first\n \nsecond", |view, _| {
            assert_ne!(separator_hit(&view.engine), Some(6));
        }),
        editable_empty_line_is_a_zero_grapheme_projection_line:
            empty_projection("paragraph\n\n\nnext", "paragraph\n\n".len(), Some(3)),
        trailing_editable_empty_line_is_a_zero_grapheme_projection_line:
            empty_projection("paragraph\n\n", "paragraph\n\n".len(), None),
    }

    const QUOTE: &str = "# Promotion & Marketing\n\n> Applicable scenarios: Brand launches and campaigns.\n> Style anchor: Apple Keynote and exhibitions.\n";
    fn quote(check: fn(&BlockViewEngine, usize)) {
        let view = render_preview(QUOTE, Some(&mut shaper()));
        check(&view.engine, locate(QUOTE, "Applicable"));
    }

    const PROMOTION: &str = "# Promotion & Marketing\n\n> Applicable scenarios: Brand launches, marketing campaigns, art/fashion/culture showcases, product introductions, etc.\n> Style anchor: Apple Keynote / Xiaomi product launch / High-end fashion brands / Art exhibitions / Cultural promotion / Premium brand visual systems\n\n## Design Philosophy\n\n- **Top-tier visual impact**: Large images and bold typography, using extreme visual tension to convey brand tone, artistic quality, or cultural depth — every page should leave the audience breathless\n";

    fn promotion(byte: usize, verify: fn(&mut EditorView, usize, f32)) {
        for width in [180.0, 800.0] {
            let mut view = editor_fixture(PROMOTION);
            let focus = |view: &mut EditorView, byte| {
                view.set_cursor_byte(byte);
                render_width(view, PROMOTION, width);
            };
            focus(&mut view, 0);
            let (line, index) = projected_position(&view.engine, byte);
            let x = line.rect.x + crate::layout::grapheme_x(line, index);
            let y = line.rect.y + line.rect.h * 0.5;
            let hit = hit(&view.engine, x, y);
            focus(&mut view, hit);
            assert_eq!(hit, byte);
            assert_eq!(caret_hit(&view.engine), byte);
            verify(&mut view, byte, width);
        }
    }

    fn title_down(view: &mut EditorView, start: usize, width: f32) {
        let mut byte = locate(PROMOTION, "Promotion");
        view.set_cursor_byte(byte);
        render_width(view, PROMOTION, width);
        let target = start..locate(PROMOTION, "\n> Style anchor") + 1;
        let x = caret_rect(&view.engine).0;
        let down = |byte| view.engine.visual_move(byte, Down, Some(x)).expect("Down from title");
        if width == 180.0 {
            let row = projected_position(&view.engine, byte).0.flat_idx;
            byte = down(byte);
            let next = &view.engine.flat_lines()[row + 1];
            let projection = next.source_projection.as_ref().expect("wrapped title");
            assert!(projection.boundaries.iter().any(|anchor| anchor.byte.get() == byte));
            assert!(byte < locate(PROMOTION, "\n"));
        }
        for _ in 0..view.engine.flat_lines().len() {
            byte = down(byte);
            if target.contains(&byte) {
                return;
            }
        }
        panic!("Down never reached {target:?} at width {width}");
    }

    cases! {
        promotion_line_three_real_rect_hits_line_three_source_range: quote(|engine, byte| {
            let line = containing_line(engine, "Applicable");
            let offset = locate(&line.text, "Applicable");
            let grapheme = crate::grapheme_map::grapheme_index_at_byte(&line.text, offset);
            let x = line.rect.x + crate::layout::grapheme_x(line, grapheme);
            let end = locate(QUOTE, "\n> Style") + 1;
            assert!((byte..end).contains(&hit(engine, x, line.rect.y + line.rect.h * 0.5)));
        }),
        promotion_line_three_cursor_position_matches_its_visible_text_line: quote(|engine, byte| {
            let row = engine.flat_lines().iter().position(|l| l.text.contains("Applicable")).expect("quote");
            let pos = engine.document_layout.cursor_visual_position_for_byte(byte, CursorAffinity::Downstream).expect("quote caret");
            let lazy = engine.document_layout.lazy.as_ref().expect("layout");
            assert_eq!(lazy.flat_line_for_projection(pos.projection_line_idx), Some(crate::selection::FlatLineIdx::new(row)));
            assert_eq!(pos.grapheme_pos.get(), 0);
        }),
        wysiwyg_can_scroll_to_trailing_empty_source_lines: editor("paragraph\n\n\n", |view, doc| {
            render_editor_at(view, doc, ui::Rect::new(0.0, 0.0, DEFAULT_EDITOR_WIDTH, 48.0), 1.0);
            assert!(scroller(view).scroll(100.0, 48.0));
            assert!(view.engine.document_layout.scroll_y > 0.0);
        }),
        set_selection_byte_clears_visual_endpoint_when_byte_cannot_map: editor("hello", |view, doc| {
            let position = Some(ui::plugin::ReadingPosition::new(0, 1));
            selection_mut(view).set_selection_cursor(position, &StringDocView::new(doc));
            assert_eq!(selection(view).selection_cursor(), position);
            selection_mut(view).set_selection_cursor_byte(Some(0));
            assert!(selection(view).selection_cursor().is_none());
        }),
        virtual_preedit_roundtrip_keeps_committed_source_byte: editor("ab", |view, doc| {
            view.set_cursor_byte(1);
            view.engine.set_preedit_text("中文".into(), Some((3, 3)));
            draw_editor(view, doc);
            let _ = view.engine.document_layout.projection_index();
            assert_eq!(caret_hit(&view.engine), 1);
        }),
        cursor_screen_pos_query_uses_requested_byte: editor("abc\n\ndef", |view, doc| {
            view.set_cursor_byte(0);
            draw_editor(view, doc);
            let y = |byte| view.cursor_screen_rect(byte).expect("paragraph caret").1;
            assert_ne!(y(0), y(5));
        }),
        promotion_blockquote_click_roundtrip_and_vertical_navigation_reach_line_three:
            promotion(locate(PROMOTION, "Applicable scenarios"), title_down),
        promotion_em_dash_click_roundtrip_never_lands_inside_utf8_sequence: promotion(locate(PROMOTION, "—") + "—".len(), |view, byte, _| {
            let dash = locate(PROMOTION, "—");
            assert!(PROMOTION.is_char_boundary(byte));
            assert_eq!(view.engine.visual_move(byte, Left, None), Some(dash));
            assert_eq!(view.engine.visual_move(dash, Right, None), Some(byte));
        }),
    }

    fn styled_line(engine: &BlockViewEngine, byte: usize) -> &LaidOutLine {
        use crate::layout::LaidOutBlockKind::{ListItem, Text};
        let blocks = &engine.document_layout.lazy.as_ref().expect("layout").laid_out;
        let lines = blocks.iter().flatten().flat_map(|block| match &block.kind {
            Text { lines } | ListItem { lines, .. } => lines.as_slice(),
            _ => &[],
        });
        lines
            .into_iter()
            .find(|line| {
                line.source_projection
                    .as_ref()
                    .is_some_and(|p| p.boundaries.iter().any(|a| a.byte.get() == byte))
            })
            .expect("styled text or list item")
    }

    fn bold_advance(line: &LaidOutLine) -> f32 {
        let segments = &line.style_segments;
        let bold = segments.iter().find(|s| matches!(s.style, Bold)).expect("bold prefix");
        let closing = segments
            .iter()
            .find(|s| matches!(s.style, SourceMarker) && s.start == bold.start + bold.len)
            .expect("closing marker");
        assert!((closing.x_offset - (bold.x_offset + bold.width)).abs() < 0.01);
        closing.x_offset + closing.width
    }

    fn heading_advance(line: &LaidOutLine) -> f32 {
        let segments = &line.style_segments;
        let marker = segments.iter().find(|s| matches!(s.style, SourceMarker)).expect("marker");
        let mut shaper = shaper();
        let style = default_settings().style(&dark_theme());
        shaper.set_font_size(line.font_size);
        shaper.set_font_weight(line.font_weight);
        shaper.set_font_family(style.body_font_family.first().map(String::as_str));
        let width = shaper.shape("# ").expect("heading prefix").width;
        assert!((marker.width - width).abs() < 0.01);
        width
    }

    fn styled_hit(source: &str, byte: usize, advance: fn(&LaidOutLine) -> f32) {
        let view = editor_at(source, byte);
        let (flat, index) = projected_position(&view.engine, byte);
        let line = styled_line(&view.engine, byte);
        let x = caret_rect(&view.engine).0;
        assert!((x - (flat.rect.x + advance(line))).abs() < 0.01);
        assert_eq!(caret_hit(&view.engine), byte);
        assert_eq!(crate::layout::grapheme_x(flat, index) + flat.rect.x, x);
    }

    cases! {
        styled_prefix_cursor_and_hit_test_use_rendered_advance:
            styled_hit(PROMOTION, locate(PROMOTION, "**:") + 2, bold_advance),
        active_heading_marker_cursor_and_hit_test_use_heading_advance:
            styled_hit("# Title", "# ".len(), heading_advance),
    }

    fn preview_edit(marked: &str, kind: AugmentKind) -> Option<EditAugmentation> {
        let (source, byte) = source_at_caret(marked);
        let mut view = preview_view(&source);
        view.engine.handle_set_cursor_byte(byte);
        view.engine.augment_edit(byte, kind)
    }

    fn list_enter(marked: &str, inserted: &str) {
        let edit = preview_edit(marked, AugmentKind::Enter).expect("list continuation");
        assert_eq!(edit.insert_text.as_deref(), Some(inserted));
    }

    fn marker_delete(marked: &str, handled: bool) {
        let edit = preview_edit(marked, AugmentKind::Backspace);
        if !handled {
            assert!(edit.is_none());
            return;
        }
        let edit = edit.expect("delete complete marker");
        assert_eq!(edit.insert_text.as_deref(), Some(""));
        assert_eq!(edit.replace_range, Some(0..source_at_caret(marked).1));
        assert_eq!(edit.cursor_byte_after, 0);
    }

    enum EditSurface {
        Preview,
        Fresh,
        Rendered,
    }
    use EditSurface::*;

    fn enter(
        surface: EditSurface,
        marked: &str,
        text: &str,
        range: Option<std::ops::Range<usize>>,
        advance: usize,
        result: Option<&str>,
    ) {
        let (mut source, byte) = source_at_caret(marked);
        let edit = match surface {
            Preview => preview_edit(marked, AugmentKind::Enter),
            Fresh | Rendered => {
                let mut view = editor_fixture(&source);
                if matches!(surface, Rendered) {
                    draw_editor(&mut view, &source);
                }
                view.set_cursor_byte(byte);
                view.engine.augment_edit(byte, AugmentKind::Enter)
            }
        }
        .expect("Enter must produce an edit");
        assert_eq!(edit.insert_text.as_deref(), Some(text));
        assert_eq!(edit.replace_range, range);
        assert_eq!(edit.cursor_byte_after, byte + advance);
        if let Some(expected) = result {
            source.replace_range(edit.replace_range.expect("explicit break range"), text);
            assert_eq!(source, expected);
        }
    }

    fn applied_edit(
        view: &mut EditorView,
        doc: &mut String,
        byte: usize,
        kind: AugmentKind,
        generation: u32,
    ) -> usize {
        let edit = view.engine.augment_edit(byte, kind.clone()).expect("handled edit");
        let inserted = edit.insert_text.as_deref();
        let range = edit.replace_range;
        let (range, text) = match kind {
            AugmentKind::Enter => (byte..byte, inserted.expect("block break")),
            AugmentKind::Backspace => (range.expect("backspace range"), inserted.unwrap_or("")),
            _ => (range.unwrap_or(byte..byte), inserted.unwrap_or("")),
        };
        doc.replace_range(range, text);
        view.set_source(doc.to_owned(), generation);
        view.set_cursor_byte(edit.cursor_byte_after);
        draw_editor(view, doc);
        edit.cursor_byte_after
    }

    fn after_break(marked: &str, check: fn(&mut EditorView, &mut String, usize)) {
        let (mut doc, byte) = source_at_caret(marked);
        let mut view = editor_fixture(&doc);
        draw_editor(&mut view, &doc);
        view.set_cursor_byte(byte);
        let after = applied_edit(&mut view, &mut doc, byte, AugmentKind::Enter, 2);
        check(&mut view, &mut doc, after);
    }

    fn separator(source: &str, byte: usize) {
        let view = preview_view(source);
        let edit = view
            .engine
            .augment_edit(byte, AugmentKind::InsertText("A".into()))
            .expect("separator input");
        let mut edited = source.to_owned();
        edited.replace_range(
            edit.replace_range.expect("explicit insertion range"),
            edit.insert_text.as_deref().expect("paragraph insertion"),
        );
        assert_eq!(edited, "para1\n\nA\n\npara2");
        assert_eq!(edit.cursor_byte_after, 8);
    }

    cases! {
        augment_edit_bullet_list_inserts_marker: list_enter("- ite|m", "\n- "),
        augment_edit_nested_bullet_list_preserves_indent: list_enter("- parent\n  - child|", "\n  - "),
        augment_edit_ordered_list_increments_number: list_enter("1. i|tem", "\n2. "),
        augment_edit_task_list_inserts_checkbox: list_enter(r"- \[ \] t|ask", "\n- [ ] "),
        augment_edit_backspace_list_item_marker: marker_delete("- |hello", true),
        augment_edit_backspace_ordered_list_item_marker: marker_delete("12. |hello", true),
        augment_edit_backspace_blockquote_marker: marker_delete("> |hello", true),
        augment_edit_backspace_heading_marker: marker_delete("### |hello", true),
        augment_edit_backspace_inside_heading_marker_returns_none: marker_delete("##|# hello", false),
        augment_edit_backspace_indented_list_item_marker: marker_delete("  - |hello", true),
        augment_edit_paragraph_middle_inserts_paragraph_break: enter(Preview, "hell|o world", "\n\n", None, 2, None),
        augment_edit_paragraph_before_timestamp_inserts_visible_break:
            enter(Fresh, "主要使用外部模型进行写作辅助。|29:49", "\n\n", None, 2, None),
        augment_edit_heading_middle_splits_at_cursor_without_empty_line:
            enter(Preview, "# he|llo world", "\n", Some(4..4), 1, Some("# he\nllo world")),
        augment_edit_blockquote_middle_splits_into_two_paragraphs:
            enter(Preview, "> hel|lo world", "\n>\n> ", None, 5, None),
        augment_edit_paragraph_end_inserts_paragraph_break: enter(Preview, "hello world|", "\n\n", None, 2, None),
        augment_edit_paragraph_end_before_existing_newline_inserts_paragraph_break:
            enter(Rendered, "hello world|\n", "\n\n", None, 2, None),
        augment_edit_paragraph_end_before_next_block_inserts_single_editable_line:
            enter(Rendered, "hello world|\n\n# Next", "\n", None, 2, None),
        augment_edit_heading_end_before_next_block_places_cursor_on_visible_empty_line:
            enter(Rendered, "# Heading|\n\nparagraph", "\n", Some(9..9), 2, None),
        heading_enter_before_next_block_cursor_rect_is_visible: after_break("# Heading|\n\nparagraph", |view, _, _| {
            assert!(view.engine.cursor_screen_pos().is_some());
        }),
        heading_enter_before_adjacent_block_creates_visible_empty_line:
            after_break("# Heading|\nparagraph", |view, doc, _| {
                assert_eq!(doc, "# Heading\n\n\nparagraph");
                assert!(view.engine.cursor_screen_pos().is_some());
            }),
        augment_edit_backspace_on_empty_line_between_blocks_keeps_cursor_visible:
            after_break("first|\n\nsecond", |view, doc, byte| {
                assert_eq!(applied_edit(view, doc, byte, AugmentKind::Backspace, 3), "first".len());
                assert_eq!(doc, SEPARATOR);
                assert!(view.engine.cursor_screen_pos().is_some());
            }),
        augment_edit_backspace_on_trailing_empty_paragraph_removes_blank_line:
            after_break("first|", |view, doc, byte| {
                let inserted = applied_edit(view, doc, byte, AugmentKind::InsertText("x".into()), 3);
                doc.replace_range(inserted - 1..inserted, "");
                view.set_source(doc.to_owned(), 4);
                view.set_cursor_byte(inserted - 1);
                draw_editor(view, doc);
                assert_eq!(applied_edit(view, doc, inserted - 1, AugmentKind::Backspace, 5), "first".len());
                assert_eq!(doc, "first");
            }),
        augment_edit_softbreak_boundary_before_newline_splits_without_extra_empty_line:
            enter(Fresh, "first line|\nsecond line", "\n\n", Some(10..11), 2, Some("first line\n\nsecond line")),
        augment_edit_softbreak_boundary_after_newline_splits_without_extra_empty_line:
            enter(Fresh, "first line\n|second line", "\n\n", Some(10..11), 1, None),
        augment_edit_paragraph_end_uses_current_source_before_next_render:
            enter(Fresh, "fresh paragraph|", "\n\n", None, 2, None),
        augment_edit_insert_text_in_empty_separator_line: separator("para1\n\npara2", 6),
        augment_edit_insert_text_in_triple_empty_separator_line: separator("para1\n\n\npara2", 7),
    }

    fn preview(source: &str, check: fn(&mut BlockViewEngine, &str)) {
        let mut view = preview_view(source);
        check(view.engine_mut(), source);
    }

    fn preedit_anchor(anchor: Option<usize>, text: &str, offset: usize) {
        let mut view = preview_view("hello world");
        let engine = view.engine_mut();
        if let Some(byte) = anchor {
            engine.handle_set_cursor_byte(byte);
        }
        let check = |engine: &BlockViewEngine| {
            assert_eq!(engine.document_layout.edit_ctx.as_ref().map(|c| c.cursor_byte), anchor)
        };
        check(engine);
        engine.set_preedit_text(text.into(), Some((offset, offset)));
        check(engine);
        engine.set_preedit_text(String::new(), None);
        check(engine);
    }

    fn preview_move(source: &str, from: usize, direction: MoveDirection, to: usize, active: bool) {
        let mut view = preview_view(source);
        if active {
            view.engine.handle_set_cursor_byte(from);
        }
        assert_eq!(view.engine.visual_move(from, direction, None), Some(to));
    }

    fn span(source: &str, cursor: Option<usize>, inside: bool) {
        let mut view = preview_view(source);
        let span = crate::builder::StyleSpan {
            start: 0,
            len: 4,
            style: crate::builder::InlineStyle::Bold,
            source_range: 2..6,
        };
        if let Some(byte) = cursor {
            view.engine.handle_set_cursor_byte(byte);
        }
        assert_eq!(view.engine.cursor_in_span(&span), inside);
    }

    fn preview_hit(marked: &str) -> (f32, f32) {
        let (source, byte) = source_at_caret(marked);
        let mut view = preview_view(&source);
        view.engine.handle_set_cursor_byte(byte);
        assert_eq!(caret_hit(&view.engine), byte);
        let (x, y, _, _) = caret_rect(&view.engine);
        (x, y)
    }

    cases! {
        augment_edit_backspace_returns_none: preview("- item", |engine, _| {
            engine.handle_set_cursor_byte(4);
            assert!(engine.augment_edit(4, AugmentKind::Backspace).is_none());
        }),
        augment_edit_tab_returns_none: preview("plain", |engine, _| {
            engine.handle_set_cursor_byte(2);
            assert!(engine.augment_edit(2, AugmentKind::Tab).is_none());
            let edit = preview_edit("- it|em", AugmentKind::Tab).expect("consume Tab");
            assert_eq!(edit.insert_text.as_deref(), Some(""));
            assert_eq!(edit.replace_range, None);
            assert_eq!(edit.cursor_byte_after, 4);
        }),
        augment_edit_cursor_after_insert_text: preview("- item", |engine, _| {
            engine.handle_set_cursor_byte(3);
            let edit = engine.augment_edit(3, AugmentKind::Enter).expect("list continuation");
            assert_eq!(edit.cursor_byte_after, 3 + "\n- ".len());
        }),
        hit_test_byte_returns_none_far_outside_content: preview("- item", |engine, _| {
            assert!(engine.hit_test_byte(99999.0, 99999.0, 0.0, 0.0).is_none());
        }),
        hit_test_byte_in_hidden_block_separator_snaps_nearby_text: preview(SEPARATOR, |engine, _| {
            let byte = separator_hit(engine).expect("separator hit");
            assert_ne!(byte, 0);
        }),
        hidden_separator_has_no_independent_caret_geometry: preview("para1\n\npara2", |engine, _| {
            let lazy = engine.document_layout.lazy.as_ref().expect("layout");
            let lines = engine.document_layout.edit_source.as_ref().expect("source").physical_lines();
            let row = lines.line_at_byte("para1\n".len()).expect("separator");
            assert_eq!(engine.document_layout.empty_source_line_role(row, lazy), EmptySourceLineRole::HiddenBlockSeparator);
            assert!(engine.document_layout.empty_source_line_metrics(row, lazy).is_none());
        }),
        visual_move_down_from_first_line: preview("line one\nline two", |engine, _| {
            assert!(engine.visual_move(0, Down, None).is_some());
        }),
        visual_move_at_outer_visual_rows_reaches_document_boundaries: preview("hello\nworld", |engine, source| {
            assert_eq!(engine.visual_move(3, Up, None), Some(0));
            assert_eq!(engine.visual_move(source.len() - 2, Down, None), Some(source.len()));
        }),
        visual_move_line_start_and_end: preview("- list item", |engine, _| {
            let boundary = |dir| engine.visual_move(5, dir, None).expect("line boundary");
            assert!(boundary(LineStart) <= boundary(LineEnd));
        }),
        wrapped_bold_line_end_returns_correct_segment_end:
            preview(&format!("**{}**", "word ".repeat(30)), |engine, _| {
                engine.handle_set_cursor_byte(10);
                let end = engine.visual_move(10, LineEnd, None).expect("wrapped end");
                assert!(end >= 10);
                engine.handle_set_cursor_byte(end);
                assert_eq!(caret_hit(engine), end);
            }),
        promotion_blockquote_left_right_traversal_is_ordered_and_terminates:
            preview("> first physical line\n> second physical line", |engine, source| {
                let mut byte = locate(source, "second");
                let mut visited = std::collections::BTreeSet::new();
                for _ in 0..=source.len() * 2 {
                    assert!(visited.insert(byte), "loop at {byte}");
                    byte = engine.visual_move(byte, Left, None).expect("move left");
                    if byte == 0 { return; }
                }
                panic!("left traversal did not reach document start");
            }),
        set_preedit_does_not_move_edit_ctx_cursor: preedit_anchor(Some(5), "ab", 1),
        set_preedit_without_prior_cursor_does_not_fabricate_zero_cursor: preedit_anchor(None, "中", 3),
        visual_move_left_at_byte_zero: preview_move("hello", 0, Left, 0, false),
        visual_move_right_at_end_returns_current: preview_move("ab", 2, Right, 2, false),
        visual_move_right_advances_one_utf8_char: preview_move("- item", 2, Right, 3, false),
        visual_move_left_retreats_one_utf8_char: preview_move("- item", 3, Left, 2, false),
        visual_move_right_skips_combining_mark: preview_move("**e\u{0301}x**", 2, Right, 5, true),
        visual_move_right_skips_zwj_emoji_cluster: preview_move("**👨‍👩‍👧x**", 2, Right, 2 + "👨‍👩‍👧".len(), true),
        cursor_in_span_inside_returns_true: span("**bold**", Some(3), true),
        cursor_in_span_outside_returns_false: span("**bold** text", Some(8), false),
        cursor_in_span_no_edit_ctx_returns_false: span("**bold**", None, false),
        hit_test_byte_roundtrip_at_expanded_cursor_position: preview_hit("**b|old**"),
        hit_test_byte_at_end_of_single_line_expanded_span: preview_hit("**bol|d** text"),
        hit_test_byte_roundtrip_second_plain_paragraph: assert!(preview_hit("first\n\n|second").1 > 20.0),
        wysiwyg_hit_test_roundtrips_combining_grapheme: preview_hit("**|e\u{0301}**"),
        wysiwyg_hit_test_roundtrips_zwj_emoji: preview_hit("**|👨‍👩‍👧**"),
        hit_test_byte_roundtrip_inside_list_item_respects_indent: assert!(preview_hit("- |item").0 > 0.0),
        visual_move_within_single_line_expanded_span: preview_move("**bold**", 3, Right, 4, true),
        visual_move_up_from_first_line_returns_same: preview_move("hello", 0, Up, 0, false),
    }

    fn locate(source: &str, needle: &str) -> usize {
        source.find(needle).unwrap_or_else(|| panic!("missing {needle:?} in {source:?}"))
    }

    fn line_rect(view: &EditorView, text: &str) -> ui::Rect {
        let line = view.engine.flat_lines().iter().find(|line| line.text == text);
        line.unwrap_or_else(|| panic!("missing rendered line {text:?}")).rect
    }

    fn caret_rect(engine: &BlockViewEngine) -> (f32, f32, f32, f32) {
        engine.cursor_screen_pos().expect("visible editor caret")
    }

    fn caret_top(view: &EditorView) -> f32 {
        let (_, y, _, height) = caret_rect(&view.engine);
        y + view.engine.document_layout.scroll_y - height * (1.0 - WYSIWYG_CURSOR_ASCENT_RATIO)
    }

    fn near(actual: f32, expected: f32) {
        assert!((actual - expected).abs() < 1.0, "actual {actual}, expected {expected}");
    }

    fn line_y(view: &EditorView, byte: usize) -> f32 {
        let line = view.engine.flat_lines().iter().find(|line| {
            let first = line.source_projection.as_ref().and_then(|p| p.boundaries.first());
            first.is_some_and(|a| a.byte.get() == byte)
        });
        line.unwrap_or_else(|| panic!("no line at byte {byte}")).rect.y
    }

    fn extra_lines(before: &str, after: &str, start: usize, end: usize, caret: usize, count: f32) {
        let baseline = editor_at(before, start);
        let expanded = editor_at(after, caret);
        let minimum =
            line_y(&baseline, start) + baseline.engine.document_layout.base_line_height * count;
        assert!(line_y(&expanded, end) >= minimum - 1.0);
    }

    const BLANK: &str = "first\n\n\nsecond";

    fn geometry(source: &str, byte: usize, check: fn(&EditorView, usize)) {
        check(&editor_at(source, byte), byte);
    }

    fn empty_metrics(view: &EditorView, byte: usize) -> (f32, f32, f32, f32) {
        let row = view.source.physical_lines().line_at_byte(byte).expect("blank row");
        let layout = view.engine.document_layout.lazy.as_ref().expect("layout");
        view.engine.document_layout.empty_source_line_metrics(row, layout).expect("editable row")
    }

    fn trailing_spacing(source: &str) {
        let view = editor_at(source, source.len());
        let first = view.engine.flat_lines()[0].rect;
        assert_eq!(caret_rect(&view.engine).0, first.x);
        near(caret_top(&view), first.y + first.h + view.engine.document_layout.paragraph_spacing);
    }

    fn trailing_cursor(source: &str, dpi: f32, check: fn(&EditorView, f32, f32)) {
        let mut view = editor_fixture(source);
        if dpi > 1.0 {
            view.engine.document_layout.base_font_size = 15.0;
            view.engine.document_layout.base_line_height = 24.0;
        }
        draw_at_dpi(&mut view, source, dpi);
        view.set_cursor_byte(source.len());
        let (_, y, _, height) = caret_rect(&view.engine);
        check(&view, y, height);
    }

    cases! {
        extra_empty_source_line_reserves_vertical_space_before_next_paragraph:
            extra_lines(SEPARATOR, BLANK, 7, 8, 7, 1.0),
        leading_empty_source_lines_reserve_vertical_space_before_first_block:
            extra_lines("## title", "\n\n\n## title", 0, 3, 3, 3.0),
        editable_empty_paragraph_between_paragraphs_keeps_both_boundaries: geometry(BLANK, 8, |view, byte| {
            let first = view.engine.flat_lines()[0].rect;
            let gap = line_y(view, byte) - (first.y + first.h);
            near(gap, view.engine.document_layout.paragraph_spacing * 2.0 + view.engine.document_layout.base_line_height);
        }),
        typing_into_editable_empty_paragraph_keeps_vertical_geometry_stable: geometry(BLANK, 7, |empty, byte| {
            let filled = editor_at("first\n\nx\n\nsecond", byte);
            near(caret_top(empty), line_rect(&filled, "x").y);
            near(line_rect(empty, "second").y, line_rect(&filled, "second").y);
        }),
        editable_empty_paragraph_before_list_keeps_trailing_spacing: geometry("first\n\n- item", 7, |before, byte| {
            let after = editor_at("first\n\n\n- item", byte + 1);
            let gap = line_y(&after, byte + 1) - line_y(before, byte);
            near(gap, before.engine.document_layout.base_line_height + before.engine.document_layout.paragraph_spacing);
        }),
        editable_empty_source_line_between_paragraphs_uses_full_line_height:
            geometry("hello\n\n\nnext", 7, |view, byte| {
                let (_, top, _, height) = empty_metrics(view, byte);
                near(height, view.engine.document_layout.base_line_height);
                assert!(line_y(view, byte + 1) >= top + height - 1.0);
            }),
        trailing_empty_paragraph_after_heading_uses_body_metrics:
            geometry("# Heading\n", "# Heading\n".len(), |view, byte| {
                let (_, _, size, height) = empty_metrics(view, byte);
                assert_eq!(size, view.engine.document_layout.rendered_body_font_size);
                assert_eq!(height, view.engine.document_layout.rendered_line_height);
            }),
        editable_empty_paragraphs_keep_spacing_on_both_sides: sources(&[BLANK, "first\n\n\n\nsecond"], |view, doc| {
            draw_editor(view, doc);
            let first = line_rect(view, "first");
            let mut bottom = first.y + first.h;
            let spacing = view.engine.document_layout.paragraph_spacing;
            let height = view.engine.document_layout.base_line_height;
            for byte in 7..locate(doc, "second") {
                view.set_cursor_byte(byte);
                draw_editor(view, doc);
                let top = caret_top(view);
                near(top - bottom, spacing);
                bottom = top + height;
            }
            near(line_rect(view, "second").y - bottom, spacing);
        }),
        source_update_with_new_empty_line_reflows_next_paragraph_immediately: rendered(SEPARATOR, |view, _| {
            let before = line_y(view, 7);
            view.set_source(BLANK.into(), 2);
            view.set_cursor_byte(7);
            draw_editor(view, BLANK);
            assert!(line_y(view, 8) >= before + view.engine.document_layout.base_line_height - 1.0);
        }),
        cursor_leaving_offscreen_heading_clears_active_marker_when_scrolled_back:
            editor(&format!("# Title\n\n{}last paragraph", paragraphs(0..40, |i| format!("filler paragraph {i}\n\n"))), |view, doc| {
                view.set_cursor_byte(2);
                draw_editor(view, doc);
                assert_eq!(containing_line(&view.engine, "Title").text, "# Title");
                view.engine.document_layout.scroll_y = (view.engine.document_layout.content_height - DEFAULT_EDITOR_HEIGHT).max(0.0);
                assert!(view.engine.document_layout.scroll_y > 0.0);
                view.set_cursor_byte(locate(doc, "last paragraph"));
                draw_editor(view, doc);
                view.engine.document_layout.scroll_y = 0.0;
                draw_editor(view, doc);
                assert_eq!(containing_line(&view.engine, "Title").text, "Title");
            }),
        cursor_after_paragraph_enter_uses_paragraph_spacing_immediately: trailing_spacing("hello\n\n"),
        cursor_after_single_trailing_newline_uses_paragraph_geometry: trailing_spacing("hello\n"),
        cursor_after_trailing_newline_moves_to_empty_paragraph_line:
            trailing_cursor("hello\n", 1.0, |_, y, _| assert!(y > 24.0)),
        cursor_after_paragraph_end_enter_y_position: trailing_cursor("hello\n\n", 1.0, |view, y, height| {
            let baseline = y + height * WYSIWYG_CURSOR_ASCENT_RATIO;
            let top = view.engine.document_layout.base_line_height + view.engine.document_layout.paragraph_spacing;
            assert!((top..=top + height).contains(&baseline));
        }),
        cursor_after_trailing_newline_uses_physical_line_metrics: trailing_cursor("hello\n", 2.0, |_, y, height| {
            assert!(y > 48.0);
            assert!(height > 24.0);
        }),
        cursor_after_trailing_newline_roundtrips_to_empty_line_byte:
            trailing_cursor("hello\n", 1.0, |view, y, height| {
                assert_eq!(view.engine.hit_test_byte(caret_rect(&view.engine).0, y + height * 0.5, 0.0, 0.0), Some(6));
            }),
        enter_on_empty_block_separator_keeps_inserting_source_newlines: editor("para1\n\npara2", |view, doc| {
            assert!(matches!(classify_enter_context(doc, 6), EnterContext::EmptyBlockSeparatorLine));
            view.set_cursor_byte(6);
            let edit = view.engine.augment_edit(6, AugmentKind::Enter).expect("separator break");
            assert_eq!(edit.insert_text.as_deref(), Some("\n"));
            assert_eq!(edit.cursor_byte_after, 7);
        }),
        wysiwyg_cursor_y_aligns_to_text_baseline: editor("hello markdown", |view, doc| {
            view.set_cursor_byte(5);
            let draw = draw_editor(view, doc);
            let baseline = draw.cmds.iter().find_map(|cmd| match cmd {
                DrawCmd::TextLayout { y_baseline, layout, .. } if layout.text.contains(doc) => Some(*y_baseline),
                _ => None,
            }).expect("body text baseline");
            let (_, y, _, height) = caret_rect(&view.engine);
            assert!((y - (baseline - height * WYSIWYG_CURSOR_ASCENT_RATIO)).abs() < 0.01);
        }),
    }

    fn select(view: &mut EditorView, anchor: usize, cursor: usize) {
        let selection = selection_mut(view);
        selection.set_selection_anchor_byte(Some(anchor));
        selection.set_selection_cursor_byte(Some(cursor));
    }

    fn highlights(view: &EditorView) -> DrawList {
        selection(view).selection_highlights([0.1, 0.2, 0.3, 1.0])
    }

    fn selection_range(source: &str, anchor: usize, cursor: usize) {
        let mut view = editor_fixture(source);
        draw_editor(&mut view, source);
        select(&mut view, anchor, cursor);
        assert_eq!(selection(&view).selection_source_range(), Some(0..source.len()));
    }

    const PHYSICAL_LINES: &str = "\
first physical line
second physical line
third physical line
final visible physical line

";
    const WRAPPED_LINES: &str = "\
C608-03 武昌职业第03组：2025 最低 389，且是民办、计划 4 人，不应太靠前，除非非常想去海军水面方向。
C503-01、T105-01：疑似非军士，建议后置或剔除。
C501 武汉船舶、C523 湖北交通、C537 武汉交通：如果体检类别匹配，本地公办、计划较多，价值更高，应该优先级更清晰。
C608-01 武昌职业第01组：计划 68，历史低线较低，是表里最像“保底”的组之一，但民办学费高，要接受成本。

";
    enum HighlightRange {
        All,
        Line(&'static str),
        Backward,
    }
    use HighlightRange::*;

    fn highlight(source: &str, probe: &str, range: HighlightRange, offset: f32) {
        let byte = locate(source, probe);
        let mut view = editor_fixture(source);
        if offset > 0.0 {
            scroller(&mut view).scroll(48.0, 48.0);
            let bounds = ui::Rect::new(0.0, offset, DEFAULT_EDITOR_WIDTH, 48.0);
            render_editor_at(&mut view, source, bounds, 1.0);
        } else {
            draw_editor(&mut view, source);
        }
        view.set_cursor_byte(byte);
        let (_, y, _, height) = view.cursor_screen_rect(byte).expect("probe cursor");
        match range {
            All => select(&mut view, 0, source.len()),
            Backward => select(&mut view, source.len(), byte),
            Line(prefix) => {
                let start = locate(source, prefix);
                select(&mut view, start, start + locate(&source[start..], "\n"));
                assert!(selection(&view).has_selection());
            }
        }
        let center = offset + y + height * 0.5;
        assert!(highlights(&view).cmds.iter().any(|cmd| {
            matches!(cmd, DrawCmd::FillRect { rect, .. }
                if rect.y <= center && rect.y + rect.h >= center)
        }));
    }

    fn quoted_paragraphs() -> String {
        paragraphs(0..180, |i| match i {
            40 | 140 => format!("paragraph {i}\n\n> quoted block {i}\n\n"),
            _ => format!("paragraph {i}\n\n"),
        })
    }

    const REFLOW_TEXT: &str = "这是一段很长的中文测试文本 mixed with english and some more text that \
                      should wrap narrowly but fit into fewer lines in a wide editor viewport.";

    cases! {
        selection_endpoint_after_trailing_newline_preserves_empty_line_byte: selection_range("hello\n", 0, 6),
        backward_selection_from_trailing_newline_preserves_empty_line_anchor: selection_range("hello\n", 6, 0),
        trailing_newline_selection_keeps_range_without_empty_line_highlight: rendered("hello\n", |view, doc| {
            let end = doc.len();
            select(view, end - 1, end);
            assert!(selection(view).has_selection());
            assert_eq!(selection(view).selection_source_range(), Some(end - 1..end));
            let limit = view.engine.document_layout.base_line_height * 0.5;
            assert!(!highlights(view).cmds.iter().any(|cmd| matches!(cmd, DrawCmd::FillRect { rect, .. } if rect.y > limit)));
        }),
        editor_selection_range_query_returns_source_bytes: rendered("hello world", |view, _| {
            select(view, 6, 11);
            assert_eq!(selection(view).selection_source_range(), Some(6..11));
        }),
        cursor_after_trailing_blank_line_uses_nearby_paragraph_position:
            rendered(&paragraphs(0..40, |i| format!("paragraph {i}\n\n")), |view, doc| {
                let last = view.engine.flat_lines().last().expect("final paragraph").rect;
                view.set_cursor_byte(doc.len());
                assert!(caret_rect(&view.engine).1 < last.y + last.h * 3.0);
            }),
        empty_fenced_code_block_exposes_editable_content_line: rendered("before\n\n```\n```\n\nafter", |view, doc| {
            let byte = locate(doc, "```\n") + "```\n".len();
            let rect = projected_position(&view.engine, byte).0.rect;
            assert_eq!(hit(&view.engine, rect.x, rect.y + rect.h * 0.5), byte);
            view.set_cursor_byte(byte);
            draw_editor(view, doc);
            assert_eq!(caret_hit(&view.engine), byte);
        }),
        select_all_highlights_last_physical_line_before_trailing_blanks:
            highlight(PHYSICAL_LINES, "final visible", All, 0.0),
        selecting_real_last_physical_text_line_reports_highlight:
            highlight(WRAPPED_LINES, "要接受成本", Line("C608-01"), 0.0),
        backward_selection_from_trailing_blank_highlights_real_final_text_line:
            highlight(WRAPPED_LINES, "要接受成本", Backward, 0.0),
        selection_highlight_at_bottom_respects_render_offset_y:
            highlight("top line\nbottom line\n\n", "bottom", Line("bottom"), 80.0),
        blockquote_marker_byte_selection_highlight_reuses_source_line_index:
            rendered(&quoted_paragraphs(), |view, doc| {
                let start = locate(doc, "> quoted block 40");
                let end = locate(doc, "> quoted block 140");
                SOURCE_LINE_MAP_BUILD_COUNT.with(|count| count.set(0));
                select(view, start, end);
                let _ = highlights(view);
                assert_eq!(SOURCE_LINE_MAP_BUILD_COUNT.with(std::cell::Cell::get), 0);
            }),
        regression_search_refreshes_geometry_on_reflow_and_source_edit:
            editor("many words that wrap over multiple visual rows before the needle", |view, doc| {
                let position = |view: &mut EditorView, doc: &str, width| {
                    render_width(view, doc, width);
                    let draw = view.engine.document_layout.search_highlights("needle", true, false, 0, [1.0; 4], [0.0; 4]);
                    draw.cmds.into_iter().find_map(|cmd| match cmd {
                        DrawCmd::FillRect { rect, .. } => Some((rect.x, rect.y)),
                        _ => None,
                    })
                };
                let narrow = position(view, doc, 180.0).expect("narrow hit");
                let wide = position(view, doc, 800.0).expect("wide hit");
                assert_ne!(narrow, wide);
                let updated = "needle at the start of the line".to_owned();
                view.set_source(updated.clone(), 2);
                assert_ne!(position(view, &updated, 800.0), Some(wide));
            }),
        markdown_editor_reflows_immediately_when_viewport_width_changes: editor(REFLOW_TEXT, |view, doc| {
            render_width(view, doc, 180.0);
            let narrow = view.engine.flat_lines().len();
            render_width(view, doc, 800.0);
            assert!(view.engine.flat_lines().len() < narrow);
        }),
    }

    const RULE_PARAGRAPHS: &str = "# 党内法规发展历程回眸\n\n**作者：林希存**\n> 栏目：党内法规\n---\n第六行普通段落\n\n第八行普通段落";
    const CONSECUTIVE_BLANKS: &str = "\
### 真人感方面有做什么?
anchor 人物性格,背景描述,提示词来决定. 对他自己的了解和对你的了解

2 个

viebcoding 用过吗?

##  吴志全
";

    fn line_hits(source: &str, targets: &[&str], ratios: &[f32], through_end: bool) {
        let mut view = editor_fixture(source);
        draw_editor(&mut view, source);
        for &text in targets {
            let rect = containing_line(&view.engine, text).rect;
            let start = locate(source, text);
            let end = if through_end { source.len() } else { start + text.len() };
            for ratio in ratios {
                let y = rect.y + rect.h * ratio;
                let hit = view.engine.hit_test_byte(rect.x + 1.0, y, 0.0, 0.0).expect("text hit");
                assert!((start..=end).contains(&hit), "{text}, ratio {ratio}, hit {hit}");
            }
        }
    }

    fn rule_rect(view: &EditorView) -> ui::Rect {
        let rule = view.engine.flat_lines().iter().find(|l| l.atomic_source_range.is_some());
        rule.expect("horizontal rule").rect
    }

    const RULE: &str = "国内用增,\n\n---\n\n后续";
    fn rule(source: &str, scales: &[f32], check: fn(&mut EditorView, &str, ui::Rect)) {
        for &dpi in scales {
            let mut view = editor_fixture(source);
            draw_at_dpi(&mut view, source, dpi);
            let rect = rule_rect(&view);
            check(&mut view, source, rect);
        }
    }

    const GRAPHEMES: [&str; 2] = ["a\u{1ACF}b", "a\u{00AD}b"];
    fn clusters(check: fn(&str, &[usize])) {
        for source in GRAPHEMES {
            check(source, &textora_core::unicode::grapheme_byte_boundaries(source));
        }
    }

    fn delete_grapheme(
        view: &EditorView,
        source: &str,
        cursor: usize,
        backward: bool,
    ) -> (String, usize) {
        use textora_core::buffer::TextBuffer;
        use textora_core::buffer::text_buffer::CursorMovement;
        use textora_core::types::ByteIndex;

        let intent = if backward { EditIntent::DeleteBackward } else { EditIntent::DeleteForward };
        let plan = view.plan_edit(&request(1, cursor, intent));
        if !matches!(plan, EditPlan::UseDefault) {
            return apply_single_replacement(source, &plan);
        }
        let mut buffer = TextBuffer::new(true).expect("test buffer must initialize");
        buffer.write_raw(source.as_bytes());
        buffer.cursor_move_to_byte(ByteIndex(cursor));
        buffer.delete(CursorMovement::Grapheme, if backward { -1 } else { 1 });
        let mut edited = String::new();
        buffer.save_as_string(&mut edited);
        (edited, buffer.cursor_offset().to_usize())
    }

    fn advances(source: &str, code: bool) {
        let mut view = render_preview(source, Some(&mut shaper()));
        if !code {
            let settings =
                MarkdownRenderSettings { font_family: "PingFang SC", ..default_settings() };
            let mut shaper = shaper();
            let theme = ui::theme::test_theme();
            view.render(&theme, 800.0, 600.0, 0.0, 0.0, settings, Some(&mut shaper));
        }
        let engine = view.engine_mut();
        let row =
            engine.flat_lines().iter().position(|line| line.text == "Wi").expect("sample row");
        engine.document_layout.lazy.as_mut().expect("projected layout").flat_lines[row].shaped =
            None;
        let line = &engine.flat_lines()[row];
        let wide = engine.document_layout.grapheme_x_for_line(line, 1);
        let narrow = engine.document_layout.grapheme_x_for_line(line, 2) - wide;
        if code {
            assert!((wide - narrow).abs() < wide * 0.15);
        } else {
            assert!(wide > narrow * 1.5);
        }
    }

    cases! {
        hit_test_byte_after_horizontal_rule_keeps_adjacent_paragraphs_distinct:
            line_hits(RULE_PARAGRAPHS, &["第六行普通段落", "第八行普通段落"], &[0.5], false),
        hit_test_byte_after_consecutive_empty_lines_stays_on_following_text:
            line_hits(CONSECUTIVE_BLANKS, &["viebcoding"], &[0.1, 0.5, 0.9], true),
        horizontal_rule_and_its_leading_gap_map_to_marker_boundaries_at_each_dpi:
            rule(RULE, &[1.0, 2.0], |view, _, rect| {
                let start = locate(RULE, "---");
                for (dy, byte) in [(-1.0, start), (rect.h * 0.25, start), (rect.h * 0.75, start + 3)] {
                    assert_eq!(view.engine.hit_test_byte(rect.x + 1.0, rect.y + dy, 0.0, 0.0), Some(byte));
                }
            }),
        first_click_on_inactive_horizontal_rule_expands_its_marker: rule(RULE, &[1.0], |view, doc, rect| {
            let y = rect.y + rect.h * 0.25;
            let hit = view.engine.hit_test_byte(rect.x + 1.0, y, 0.0, 0.0).expect("rule hit");
            view.set_cursor_byte(hit);
            draw_editor(view, doc);
            assert!(view.engine.flat_lines().iter().any(|line| line.text.contains("---")));
        }),
        removing_extra_blank_line_before_horizontal_rule_clears_reserved_height:
            rule("国内用增,\n\n\n---", &[1.0], |view, _, roomy| {
                let doc = "国内用增,\n\n---";
                let mut fresh = editor_fixture(doc);
                view.set_source(doc.to_owned(), 2);
                draw_editor(view, doc);
                let updated = rule_rect(view).y;
                draw_editor(&mut fresh, doc);
                let extent = view.engine.document_layout.base_line_height + view.engine.document_layout.paragraph_spacing;
                assert!((updated - rule_rect(&fresh).y).abs() < 0.01);
                assert!((roomy.y - updated - extent).abs() < 0.01);
            }),
        unshaped_line_end_uses_core_grapheme_boundaries: clusters(|source, boundaries| {
            let mut view = render_preview(source, Some(&mut shaper()));
            let engine = view.engine_mut();
            engine.document_layout.lazy.as_mut().expect("projected layout").flat_lines[0].shaped = None;
            let line = &engine.flat_lines()[0];
            let metrics = engine.document_layout.navigation_font_metrics_for_line(line);
            let x = boundaries.windows(2).map(|pair| {
                metrics.grapheme_advance(&source[pair[0]..pair[1]], line.font_size)
            }).sum::<f32>();
            let count = boundaries.len() - 1;
            assert_eq!(engine.document_layout.grapheme_x_for_line(line, count), x, "{source:?}");
            assert_eq!(engine.document_layout.grapheme_at_x_for_line(line, x), count, "{source:?}");
            assert_eq!(hit(engine, line.rect.x + x, line.rect.y + line.rect.h * 0.5), source.len());
        }),
        projected_navigation_and_deletion_follow_core_grapheme_boundaries: clusters(|source, boundaries| {
            let view = editor_at(source, 0);
            for pair in boundaries.windows(2) {
                let (start, end) = (pair[0], pair[1]);
                assert_eq!(view.engine.visual_move(start, Right, None), Some(end));
                assert_eq!(view.engine.visual_move(end, Left, None), Some(start));
                let mut edited = source.to_owned();
                edited.replace_range(start..end, "");
                for (cursor, backward) in [(end, true), (start, false)] {
                    assert_eq!(delete_grapheme(&view, source, cursor, backward), (edited.clone(), start));
                }
            }
        }),
        projected_empty_paragraph_outside_quote_uses_body_indent: preview("> quoted\n\n", |engine, source| {
            let index = engine.document_layout.projection_index();
            let byte = SourceByte::new(source.len());
            let pos = index.visual_position_for_source(byte, CursorAffinity::Downstream).expect("trailing row");
            assert!(engine.flat_lines()[0].rect.x > 0.0);
            assert_eq!(engine.document_layout.projection_screen_x(engine.document_layout.lazy.as_ref().expect("layout"), pos), Some(0.0));
        }),
        unshaped_navigation_preserves_proportional_font_advances: advances("Wi", false),
        unshaped_code_navigation_preserves_monospace_advances: advances("```\nWi\n```", true),
    }

    const DEFAULT_EDITOR_WIDTH: f32 = 800.0;
    const DEFAULT_EDITOR_HEIGHT: f32 = 600.0;

    fn draw_editor(view: &mut EditorView, doc: &str) -> DrawList {
        draw_at_dpi(view, doc, 1.0)
    }

    fn drawn_text(draw: &DrawList) -> impl Iterator<Item = (f32, &UiTextLayout)> {
        draw.cmds.iter().filter_map(|cmd| match cmd {
            DrawCmd::TextLayout { layout, x, .. } => Some((*x, layout.as_ref())),
            _ => None,
        })
    }

    fn heading_placeholder(draw: &DrawList, matches: fn(&str) -> bool) -> Option<(f32, f32)> {
        drawn_text(draw).find(|(_, layout)| matches(&layout.text)).map(|(x, l)| (x, l.font_size))
    }

    fn heading_editor(inputs: &[&str], check: fn(&mut EditorView, &str, &DrawList)) {
        let mut view = EditorView::new();
        for (generation, &source) in (1..).zip(inputs) {
            view.set_source(source.to_owned(), generation);
            view.set_cursor_byte(source.len());
            let draw = draw_editor(&mut view, source);
            check(&mut view, source, &draw);
        }
    }

    fn headings(scales: &[f32], levels: std::ops::RangeInclusive<usize>, suffixes: &[&str]) {
        let theme = ui::theme::test_theme();
        for &dpi in scales {
            for level in levels.clone() {
                for suffix in suffixes {
                    let prefix = format!("{} ", "#".repeat(level));
                    let doc = format!("{prefix}{suffix}");
                    let mut view = editor_fixture(&doc);
                    view.set_cursor_byte(prefix.len());
                    let bounds = ui::Rect::new(0.0, 0.0, 800.0 * dpi, 600.0 * dpi);
                    let draw =
                        view.render(&StringDocView::new(&doc), bounds, &theme, &mut shaper(), dpi);
                    let (x, size) =
                        heading_placeholder(&draw, |s| s.ends_with("级标题")).expect("placeholder");
                    let line = &view.engine.flat_lines()[0];
                    assert_eq!(line.text, prefix);
                    let style = view
                        .engine
                        .document_layout
                        .cached_query_style
                        .as_ref()
                        .expect("heading style");
                    assert_eq!(size, style.heading_font_sizes[level - 1]);
                    assert_eq!(line.font_size, size);
                    let count = crate::grapheme_map::grapheme_count(&line.text);
                    let end = line.rect.x + crate::layout::grapheme_x(line, count);
                    assert!((x - end).abs() < 0.01);
                    let projection = line.source_projection.as_ref().expect("heading boundaries");
                    let bytes = &projection.boundaries;
                    assert_eq!(bytes[0].byte.get(), 0);
                    assert_eq!(bytes.last().expect("end").byte.get(), prefix.len());
                }
            }
        }
    }

    fn shift_enter(inputs: &[(&str, usize)], inline_html: bool) {
        for &(source, byte) in inputs {
            let mut view = editor_fixture(source);
            let insert = view.plan_edit(&request(1, byte, EditIntent::InsertLineBreak));
            let (edited, caret) = apply_single_replacement(source, &insert);
            view.set_source(edited.clone(), 2);
            view.set_cursor_byte(caret);
            draw_editor(&mut view, &edited);
            let lines = view.engine.flat_lines();
            let last = lines.last().expect("continuation");
            assert_eq!(last.text, "", "{edited:?}");
            if !inline_html {
                assert!(lines.iter().all(|line| !line.text.contains('\\')), "{edited:?}");
                let previous = lines[lines.len() - 2].rect;
                assert!((last.rect.y - previous.y - previous.h).abs() < 0.01);
            }
            let (x, y, _, _) = caret_rect(&view.engine);
            assert_eq!(view.engine.hit_test_byte(x, y + last.rect.h * 0.5, 0.0, 0.0), Some(caret));
            let delete = view.plan_edit(&request(2, caret, EditIntent::DeleteBackward));
            let (restored, cursor) = apply_single_replacement(&edited, &delete);
            assert_eq!(restored, source);
            if inline_html {
                assert_eq!(cursor, byte);
            }
        }
    }

    const PARAGRAPHS: [&str; 9] = [
        "正文",
        "前文\n\n正文",
        "**正文**",
        "- 正文",
        "> 正文",
        "正文\r\n续行",
        "- > 正文",
        "> - 正文",
        "1. 正文",
    ];

    cases! {
        heading_space_shows_empty_heading_feedback_with_source_prefix:
            heading_editor(&["###", "### ", "### 标题"], |view, source, draw| {
                let line = &view.engine.flat_lines()[0];
                assert_eq!(line.text, source);
                let projection = line.source_projection.as_ref().expect("heading projection");
                assert_eq!(projection.boundaries.last().expect("end").byte.get(), source.len());
                let placeholder = heading_placeholder(draw, |text| text == "三级标题");
                let (x, y, _, _) = caret_rect(&view.engine);
                if source == "### " {
                    let left = placeholder.expect("empty heading").0;
                    assert!(left > line.rect.x);
                    assert!((left - x).abs() < 0.01);
                } else {
                    assert!(placeholder.is_none());
                }
                assert_eq!(hit(&view.engine, x, y + line.rect.h * 0.5), source.len());
            }),
        empty_heading_enter_and_backspace_keep_paragraph_semantics: heading_editor(&["### "], |view, source, _| {
            for intent in [EditIntent::DeleteBackward, EditIntent::InsertParagraphBreak] {
                let request = request(1, source.len(), intent.clone());
                let (edited, byte) = apply_single_replacement(source, &view.plan_edit(&request));
                if intent == EditIntent::DeleteBackward { assert_eq!(edited, ""); }
                view.set_source(edited.clone(), 2);
                view.set_cursor_byte(byte);
                let draw = draw_editor(view, &edited);
                assert!(heading_placeholder(&draw, |text| text == "三级标题").is_none());
                let line = view.engine.flat_lines().last().expect("paragraph");
                let style = view.engine.document_layout.cached_query_style.as_ref().expect("body style");
                assert_eq!(line.font_size, style.body_font_size);
                view.set_source(source.into(), 1);
            }
        }),
        empty_heading_feedback_uses_heading_metrics_at_each_dpi_and_source_position:
            headings(&[1.0, 2.0], 1..=6, &["", "\n\n正文"]),
        shift_enter_hides_terminal_hard_break_and_keeps_paragraph_line_spacing:
            shift_enter(&PARAGRAPHS.map(|s| (s, s.len())), false),
        #[cfg(feature = "rich-markdown")]
        shift_enter_in_heading_and_table_cell_keeps_continuation_caret_and_restores_on_backspace:
            shift_enter(&[("# Title", "# Title".len()), ("| a |\n| --- |\n| cell |", "| a |\n| --- |\n| cell".len())], true),
    }

    fn sources(sources: &[&str], check: fn(&mut EditorView, &str)) {
        for source in sources {
            editor(source, check);
        }
    }

    fn rendered_text_commands(draw: &DrawList) -> Vec<&str> {
        drawn_text(draw).map(|(_, layout)| layout.text.as_str()).collect()
    }

    fn draw_at_dpi(view: &mut EditorView, doc: &str, dpi_scale: f32) -> DrawList {
        let bounds = ui::Rect::new(0.0, 0.0, DEFAULT_EDITOR_WIDTH, DEFAULT_EDITOR_HEIGHT);
        render_editor_at(view, doc, bounds, dpi_scale)
    }

    fn render_editor_at(view: &mut EditorView, doc: &str, bounds: ui::Rect, dpi: f32) -> DrawList {
        view.render(&StringDocView::new(doc), bounds, &dark_theme(), &mut shaper(), dpi)
    }

    fn cursor_rect(draw: &DrawList) -> Option<ui::Rect> {
        let cursor = dark_theme().editor.cursor;
        draw.cmds.iter().rev().find_map(|cmd| match cmd {
            DrawCmd::FillRect { rect, color, .. } if *color == cursor => Some(*rect),
            _ => None,
        })
    }

    fn render_width(view: &mut EditorView, doc: &str, width: f32) {
        viewport(view, doc, width, DEFAULT_EDITOR_HEIGHT);
    }

    fn viewport(view: &mut EditorView, doc: &str, width: f32, height: f32) {
        render_editor_at(view, doc, ui::Rect::new(0.0, 0.0, width, height), 1.0);
    }

    cases! {
        first_line_indent_plugin_setting_updates_cached_layout_caret_and_hit_testing:
            sources(&["普通段落内容", ""], |view, doc| {
                view.set_cursor_byte(0);
                let font_size = 15.0;
                let dpi = 2.0;
                for enabled in [false, true, false] {
                    view.set_view_render_settings(ui::plugin::ViewRenderSettings {
                        font_family: ui::settings::platform_default_font_family().to_string(),
                        font_size, line_height: 24.0, toc_max_depth: 3, markdown_first_line_indent: enabled,
                    });
                    draw_at_dpi(view, doc, dpi);
                    let rect = view.engine.flat_lines()[0].rect;
                    let x = if enabled { PARAGRAPH_FIRST_LINE_INDENT_EMS * font_size * dpi } else { 0.0 };
                    assert_eq!(rect.x, x, "setting {enabled}, source {:?}", doc);
                    assert_eq!(caret_rect(&view.engine).0, x);
                    assert_eq!(hit(&view.engine, x, rect.y + rect.h * 0.5), 0);
                }
            }),
        cursor_moves_immediately_after_indenting_an_empty_paragraph: sources(&["", "before\n\n"], |view, doc| {
            const SOFT_TAB: &str = "    ";
            view.set_cursor_byte(doc.len());
            draw_editor(view, doc);
            let before = caret_rect(&view.engine);
            let updated = format!("{doc}{SOFT_TAB}");
            view.set_source(updated.clone(), 2);
            view.set_cursor_byte(updated.len());
            assert!(caret_rect(&view.engine).0 > before.0);
            draw_editor(view, &updated);
            let painted = caret_rect(&view.engine);
            assert!(painted.0 > before.0);
            assert_eq!(painted.1, before.1);
            let line = view.engine.flat_lines().last().expect("indented line");
            let metrics = view.engine.document_layout.navigation_font_metrics_for_line(line);
            let advance = metrics.grapheme_x(SOFT_TAB, SOFT_TAB.len(), line.font_size);
            assert!((painted.0 - before.0 - advance).abs() < f32::EPSILON);
        }),
        indented_code_hit_testing_preserves_multibyte_source_boundaries:
            sources(&["before\n\n    第一行\n\n    第二行\n\nafter", "before\n\n\t第一行\n\n\t第二行\n\nafter"], |view, doc| {
                draw_editor(view, doc);
                for text in ["第一行", "第二行"] {
                    let line = view.engine.flat_lines().iter().find(|l| l.is_code && l.text == text).expect("code");
                    let start = locate(doc, text);
                    assert_eq!(hit(&view.engine, line.rect.x, line.rect.y + line.rect.h * 0.5), start);
                    let projection = line.source_projection.as_ref().expect("code projection");
                    for anchor in &projection.boundaries {
                        let byte = anchor.byte.get();
                        assert!(doc.is_char_boundary(byte) && (start..=start + text.len()).contains(&byte));
                    }
                }
            }),
        internal_soft_break_trailing_whitespace_advances_cursor_x:
            sources(&["hello \nworld", "hello\t\nworld", "hello \t\nworld", "**hello** \t\nworld"], |view, doc| {
                draw_editor(view, doc);
                let x = |byte| view.engine.cursor_screen_pos_for_byte(byte).expect("space caret").0;
                let start = doc.find([' ', '\t']).expect("trailing whitespace");
                let end = locate(doc, "\n");
                let before = x(start);
                for byte in start..end {
                    assert!(x(byte + 1) > x(byte), "{:?} at {byte}", doc);
                }
                if end == start + 1 {
                    view.set_cursor_byte(end);
                    assert!(caret_rect(&view.engine).0 > before);
                }
            }),
        markdown_editor_full_flat_lines_only_precisely_shapes_visible_blocks:
            editor(&paragraphs(0..80, |i| format!("paragraph {i} with enough text for layout\n\n")), |view, doc| {
                viewport(view, doc, 800.0, 80.0);
                let lazy = view.engine.document_layout.lazy.as_ref().expect("layout");
                let count = lazy.estimated_heights.len();
                assert!((1..count).contains(&lazy.laid_out.iter().flatten().count()));
                assert!(!lazy.flat_lines.is_empty());
                assert!(lazy.total_height > 1000.0);
                assert!(lazy.precise.iter().filter(|p| **p).count() < count);
            }),
        markdown_editor_initial_render_highlights_only_visible_code_blocks:
            editor(&paragraphs(0..300, |i| format!("```rust\nfn function_{i}() {{}}\n```\n\n")), |view, doc| {
                viewport(view, doc, 800.0, 240.0);
                let lazy = view.engine.document_layout.lazy.as_ref().expect("layout");
                let limit = lazy.source.blocks().len() / 2;
                let code = lazy.laid_out.iter().flatten().filter_map(|block| match &block.kind {
                    crate::layout::LaidOutBlockKind::CodeBlock { lines, .. } => Some(lines),
                    _ => None,
                });
                assert!(code.clone().count() < limit);
                let highlighted = code.filter(|lines| lines.iter().any(|l| !l.highlight_spans.is_empty()));
                assert!((1..limit).contains(&highlighted.count()));
            }),
        markdown_editor_scrollbar_restore_y_and_restore_ratio_scroll_and_render_target_viewport:
            editor(&paragraphs(0..100, |i| format!("paragraph {i} for scrollbar drag verification\n\n")), |view, doc| {
                let mut fresh = editor_fixture(doc);
                assert!(scroller(&mut fresh).restore_y(180.0));
                assert!((fresh.engine.document_layout.scroll_y - 180.0).abs() < 0.01);
                viewport(view, doc, 800.0, 160.0);
                assert!(view.scrollable().expect("scrollable").content_height() > 1000.0);
                assert_eq!(view.engine.document_layout.scroll_y, 0.0);
                assert!(!scroller(view).restore_y(f32::NAN));
                assert!(!scroller(view).restore_ratio(f32::NAN));
                assert_eq!(view.engine.document_layout.scroll_y, 0.0);
                assert!(scroller(view).restore_y(600.0));
                assert!((view.engine.document_layout.scroll_y - 600.0).abs() < 0.5);
                viewport(view, doc, 800.0, 160.0);
                assert!((view.engine.document_layout.scroll_y - 600.0).abs() < 40.0);
                let lazy = view.engine.document_layout.lazy.as_ref().expect("layout");
                assert!(lazy.laid_out[lazy.block_at_y(view.engine.document_layout.scroll_y)].is_some());
                assert!(scroller(view).restore_ratio(1.0));
                let height = view.scrollable().expect("scrollable").content_height();
                near(view.engine.document_layout.scroll_y, (height - 160.0).max(0.0));
                assert!(scroller(view).restore_y(0.0));
                assert_eq!(view.engine.document_layout.scroll_y, 0.0);
            }),
    }

    fn resize_table() -> String {
        let rows = [
            "| G-01 | P0 | 已确认 | LLM 写入路径未限制在 `wiki/` | 原始来源或状态文件可被覆盖 |",
            "| G-02 | P0 | 已确认 | 任意一个对象写入成功即可判定摄入成功 | 缺页、坏 frontmatter、截断输出被误报成功 |",
            "| G-03 | P0 | 已确认 | 增量批量部分失败后跳过全部后处理 | 页面已落盘但 index/search 不可见或陈旧 |",
            "| G-04 | P0 | 已确认 | 并行重建共享输出目录且没有跨文件上下文 | 同名页面覆盖、知识重复、跨文档关系缺失 |",
            "| G-05 | P0 | 已确认 | 重建只要一个文件成功就发布不完整 Wiki | 旧 Wiki 中对应失败来源的内容被整体丢弃 |",
            "| G-06 | P1 | 已确认 | 重试没有清理第一次尝试的部分输出 | 失败残留混入第二次结果，产生幽灵页/重复页 |",
            "| G-07 | P0 | 已确认 | 最大 10 MB 原文整段进入单次 prompt，无分块 | 上下文溢出、超时、高费用、重试放大成本 |",
            "| G-08 | P1 | 已确认 | index/hot/log/deadlink/search 后处理错误不向上返回 | UI 显示成功但派生数据不完整 |",
            "| G-09 | P1 | 已确认 | 影子重建时 topic registry 写入 live wiki | 破坏影子目录隔离，失败重建也会改线上状态 |",
            "| G-10 | P1 | 已确认 | 死链标记不可逆 | 后续目标页生成后仍保持删除线死链 |",
            "| G-11 | P2 | 已确认 | `log.md` 每次被重建为快照，不是追加日志 | 历史摄入记录丢失，审计能力失效 |",
            "| G-12 | P1 | 已确认 | provider/send 未配置时上传锁不释放 | 文件不生成，后续上传/重建永久被锁住 |",
            "| G-13 | P1 | 已确认 | 重建状态只存在于前端内存 | 断线/切换 persona 后无法恢复进度和结果 |",
            "| G-14 | P1 | 已确认 | 重试和失败也发送 `complete` 进度 | 重建进度可超过总文件数、提前显示完成 |",
            "| G-15 | P2 | 风险 | 原文直接嵌入 prompt，且输出路径权限过宽 | 文档内提示注入可能放大为错误写入 |",
        ];
        format!(
            "| ID | 优先级 | 状态 | 问题 | 主要影响 |\n|---|---|---|---|---|\n{}",
            rows.join("\n")
        )
    }

    fn render_preview_narrow(view: &mut MarkdownView, width: f32) {
        let theme = dark_theme();
        let settings = default_settings();
        let mut shaper = shaper();
        view.render(&theme, width, 600.0, 0.0, 0.0, settings, Some(&mut shaper));
    }

    fn copy(source: &str, width: f32, check: fn(&str)) {
        let mut view = MarkdownView::new();
        view.set_source(source.into(), 1);
        render_preview_narrow(&mut view, width);
        if width < DEFAULT_EDITOR_WIDTH {
            assert!(view.engine.flat_lines().len() > 2);
        }
        selection_mut(&mut view).select_all();
        check(&selection(&view).selected_text().expect("copied text"));
    }

    const TWO_PARAGRAPHS: &str = "first paragraph\n\nsecond paragraph";
    const WRAPPED_COPY: &str =
        "first paragraph has enough words to wrap at a narrow width\n\n\nsecond";

    fn visible_line_snapshots(engine: &BlockViewEngine) -> Vec<(String, i32)> {
        engine
            .flat_lines()
            .iter()
            .map(|line| (line.text.clone(), line.rect.y.round() as i32))
            .collect()
    }

    fn layout_snapshot(engine: &BlockViewEngine) -> (Vec<(String, i32)>, i32) {
        (visible_line_snapshots(engine), engine.document_layout.content_height.round() as i32)
    }

    fn byte_offset_for_line(source: &str, line_number: usize) -> usize {
        source.split_inclusive('\n').take(line_number.saturating_sub(1)).map(str::len).sum()
    }

    cases! {
        markdown_editor_table_resize_preserves_projection_boundaries: editor(&resize_table(), |view, doc| {
            for width in [200.0, 400.0, 800.0, 1200.0, 1600.0, 2000.0] {
                viewport(view, doc, width, 600.0);
            }
        }),
        preview_copy_preserves_paragraph_boundary: copy(TWO_PARAGRAPHS, 800.0, |s| assert_eq!(s, TWO_PARAGRAPHS)),
        preview_copy_preserves_extra_blank_line_without_copying_visual_wraps:
            copy(WRAPPED_COPY, 180.0, |s| assert_eq!(s, WRAPPED_COPY)),
        preview_copy_excludes_fence_lines_from_paragraph_spacing:
            copy("first\n\n```rust\ncode\n```\n\nlast", 800.0, |s| assert_eq!(s, "first\n\ncode\n\nlast")),
        preview_select_all_includes_final_line_outside_initial_lazy_viewport:
            copy(&format!("{}final selectable line\n\n", paragraphs(0..80, |i| format!("ordinary paragraph {i}\n\n"))),
             800.0, |s| assert!(s.contains("final selectable line"))),
        editor_view_cursor_blink_ownership: fresh(|view| {
            assert!(!view.mode().uses_host_cursor());
            assert!(view.needs_cursor_blink_wakeup());
        }),
        new_empty_editor_draws_cursor_without_source_update: fresh(|view| {
            view.set_cursor_byte(0);
            let rect = painted_cursor(view, "", 1.0);
            assert!(rect.x + rect.w > 0.0 && rect.y + rect.h > 0.0);
        }),
    }

    fn blink(visible: bool) {
        let source = "hello world";
        let mut view = editor_fixture(source);
        draw_editor(&mut view, source);
        view.set_cursor_byte(5);
        if visible {
            assert!(view.engine.cursor_screen_pos().is_some());
        } else {
            view.set_cursor_visible(false);
        }
        assert_eq!(cursor_rect(&draw_editor(&mut view, source)).is_some(), visible);
    }

    fn ime_geometry(source: &str, dpi: f32) {
        // A new empty editor has never received set_source or a layout pass.
        let mut view = EditorView::new();
        if !source.is_empty() {
            view.set_source(source.into(), 1);
            draw_editor(&mut view, source);
        }
        view.set_cursor_byte(source.len());
        view.set_preedit("拼音".into(), Some((6, 6)));
        let expected = view.engine.document_layout.base_font_size * dpi;
        let draw = draw_at_dpi(&mut view, source, dpi);
        let (left, layout) = drawn_text(&draw).find(|(_, l)| l.text == "拼音").expect("IME text");
        let end = left + layout.shaped.width;
        let (x, _, _, height) = view.cursor_screen_rect(source.len()).expect("IME cursor");
        let rect = cursor_rect(&draw).expect("IME caret");
        assert!((x - end).abs() < 0.01, "caret {x}, shaped end {end}");

        for actual in [layout.font_size, height, rect.h] {
            assert!((actual - expected).abs() < 0.01, "actual {actual}, expected {expected}");
        }
    }

    fn painted_cursor(view: &mut EditorView, doc: &str, dpi: f32) -> ui::Rect {
        cursor_rect(&draw_at_dpi(view, doc, dpi)).expect("painted cursor")
    }

    fn composition(marked: &str, check: impl FnOnce(&mut EditorView, &str, usize)) {
        let (source, byte) = source_at_caret(marked);
        let mut view = editor_fixture(&source);
        draw_editor(&mut view, &source);
        view.set_cursor_byte(byte);
        check(&mut view, &source, byte);
    }

    const HELLO: &str = "hello| world";

    fn preedit_text(marked: &str, clear: bool, expected: &[&str]) {
        composition(marked, |view, source, _| {
            view.set_preedit("ni".into(), Some((2, 2)));
            draw_editor(view, source);
            if clear {
                view.set_preedit(String::new(), None);
                draw_editor(view, source);
            }
            let lines = selection(view).flat_lines();
            assert_eq!(lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(), expected);
        });
    }

    fn trailing_preedit(source: &str, matches: fn(&str) -> bool) {
        let mut view = editor_fixture(source);
        draw_editor(&mut view, source);
        view.set_cursor_byte(source.len());
        view.set_preedit("拼音".into(), Some((6, 6)));
        let draw = draw_editor(&mut view, source);
        assert!(rendered_text_commands(&draw).into_iter().any(matches));
    }

    cases! {
        editor_view_render_draws_cursor_rect_when_cursor_set: blink(true),
        editor_view_hides_cursor_when_blink_phase_hidden: blink(false),
        new_empty_editor_renders_preedit_without_source_update: ime_geometry("", 1.0),
        new_empty_editor_uses_physical_typography_at_high_dpi: ime_geometry("", 2.0),
        empty_line_preedit_cursor_uses_shaped_advance: ime_geometry("hello\n", 1.0),
        editor_cursor_rect_uses_text_height_not_line_box: composition(HELLO, |view, doc, byte| {
            draw_editor(view, doc);
            let height = view.cursor_screen_rect(byte).expect("caret after render").3;
            assert!((height - view.engine.document_layout.base_font_size).abs() < 0.01);
        }),
        editor_preedit_cursor_follows_materialized_preedit_layout: composition(HELLO, |view, doc, _| {
            let base = painted_cursor(view, doc, 1.0);
            view.set_preedit("abcd".into(), Some((1, 1)));
            let first = painted_cursor(view, doc, 1.0);
            view.set_preedit("abcd".into(), Some((4, 4)));
            let end = painted_cursor(view, doc, 1.0);
            assert!(base.x < first.x && first.x < end.x);
        }),
        editor_multiline_preedit_cursor_uses_the_virtual_second_line: composition(HELLO, |view, doc, _| {
            let base = painted_cursor(view, doc, 1.0);
            let text = "中\n文";
            view.set_preedit(text.into(), Some((text.len(), text.len())));
            assert!(painted_cursor(view, doc, 1.0).y > base.y + base.h * 0.5);
        }),
        editor_cursor_screen_pos_includes_preedit_cursor_advance: composition(HELLO, |view, doc, byte| {
            let base = view.cursor_screen_rect(byte).expect("initial caret").0;
            view.set_preedit("abcd".into(), Some((2, 2)));
            draw_editor(view, doc);
            let x = view.cursor_screen_rect(byte).expect("preedit caret").0;
            let rect = painted_cursor(view, doc, 1.0);
            assert!(x > base);
            assert!((x - (rect.x + rect.w * 0.5)).abs() < 0.01);
        }),
        editor_preedit_cursor_at_paragraph_end_stays_on_same_line: composition("hello|\n\nworld", |view, doc, _| {
            let base = painted_cursor(view, doc, 1.0);
            for text in ["n", "ni", "nih", "nihao"] {
                view.set_preedit(text.into(), Some((text.len(), text.len())));
                let rect = painted_cursor(view, doc, 1.0);
                assert!((rect.y - base.y).abs() < 0.5 && rect.x > base.x, "{text}");
            }
        }),
        editor_preedit_cursor_uses_physical_font_size_at_high_dpi: {
            let doc = "hello world";
            let advance = |dpi| {
                let mut view = editor_fixture(doc);
                draw_at_dpi(&mut view, doc, dpi);
                view.set_cursor_byte(5);
                let base = painted_cursor(&mut view, doc, dpi);
                view.set_preedit("abcd".into(), Some((1, 1)));
                painted_cursor(&mut view, doc, dpi).x - base.x
            };
            assert!((advance(2.0) - advance(1.0) * 2.0).abs() < 0.05);
        },
        editor_preedit_is_materialized_at_cursor: preedit_text(HELLO, false, &["helloni world"]),
        editor_preedit_is_materialized_only_on_cursor_line:
            preedit_text("first line\n\nhello| world\n\nthird line", false, &["first line", "helloni world", "third line"]),
        editor_preedit_clear_restores_source_text: preedit_text(HELLO, true, &["hello world"]),
        editor_renders_preedit_on_trailing_empty_source_line: trailing_preedit("hello\n", |text| text == "拼音"),
        editor_renders_preedit_after_trailing_space: trailing_preedit("hello ", |text| text.contains("拼音")),
        editor_cursor_advances_past_trailing_source_space: rendered("abc", |view, doc| {
            view.set_cursor_byte(3);
            let before = painted_cursor(view, doc, 1.0);
            view.set_source("abc ".into(), 2);
            view.set_cursor_byte(4);
            let after = painted_cursor(view, "abc ", 1.0);
            assert!((after.y - before.y).abs() < 0.5);
            assert!(after.x > before.x + 1.0);
        }),
    }

    fn assert_no_grid(engine: &BlockViewEngine) {
        let lazy = engine.document_layout.lazy.as_ref().expect("published layout");
        let block = lazy.laid_out[0].as_ref().expect("visible code block");
        let crate::layout::LaidOutBlockKind::CodeBlock { lines, .. } = &block.kind else {
            panic!("expected a fenced code block");
        };
        assert!(lazy.ascii_diagrams().diagram_for(lines).is_none());
    }

    fn diagram_selection(reverse: bool) {
        let source = "```\n┌────┐\n│中文│\n└────┘\n```\noutside";
        let mut view = editor_fixture(source);
        draw_editor(&mut view, source);
        let start = locate(source, "中文");
        let end = source.len();
        let (anchor, cursor) = if reverse { (end, start) } else { (start, end) };
        select(&mut view, anchor, cursor);
        draw_editor(&mut view, source);
        assert_no_grid(&view.engine);
    }

    fn shaping(text: &str, check: fn(&str, &StringDocView, &mut shaping::Shaper)) {
        check(text, &StringDocView::new(text), &mut shaper());
    }

    const SOFT_BREAKS: &str = "\
你这个分数，别冲体育统考本科.

一. 定向军士:冲，不押宝.只填愿意去的军士院校和专业；优先技术型、军工/航空/信息/船舶/交通背景强的院校
二. 定体育高职高专批: 主线.\t
主报体育专科里“能考证、能升本、能接就业”的专业；学校上优先湖体职、武体科院专科组、荆州职院、黄冈职院这类稳妥组合，专业上优先体康、体教、体育运营，调剂尽量服从，专升本从进校第一天就开始准备。
体育保健与康复 / 运动健康指导 > 体育教育 > 体育运营与管理 / 健身指导与管理 / 社会体育 > 运动训练。
原因很简单：前两类要么接健康产业，要么接教师资格与校园岗位，路径更稳；后两类更吃城市、平台和个人能力；单纯运动训练则更吃资源和项目背景。
三. 高职高专普通批 : 兜底备选\t
若体育和军士都不理想，再考虑就业型普通专科，如护理康复、机电、轨道、计算机应用、汽车检测等

定向军士
如果考生真想走军士，我建议提前批这样排：
前 3–5 个：好学校好专业冲一下
长沙航空、南京信息、江苏海事、成都航空、西安航空、重庆航天这类，有湖北计划就放前面。
中间 5–8 个：本省或相邻省份务实型军士院校
湖北交通、武汉船舶、长江工程、湖南汽车、湖南国防、张家界航空、江西航空等。

体育专科
体育高职高专批：主线兜底
前 3–4 个冲：武汉文理、荆州理工、湖北幼专、鄂州/咸宁等。
中间 8–10 个稳：湖北体育职业学院、武汉体育学院体育科技学院、黄冈职院、荆州职院等。
最后 6–8 个保：三峡旅游职院及其他往年线更低、计划数较多的体育专科组。";

    fn soft_breaks(height: f32, initial_focus: bool) {
        let width = 420.0;
        let mut editor = editor_fixture(SOFT_BREAKS);
        let draw = |editor: &mut EditorView| viewport(editor, SOFT_BREAKS, width, height);
        if !initial_focus {
            let mut preview = MarkdownView::new();
            preview.set_source(SOFT_BREAKS.into(), 1);
            render_preview_narrow(&mut preview, width);
            draw(&mut editor);
            let preview_lines = visible_line_snapshots(preview.engine());
            assert_eq!(visible_line_snapshots(editor.engine()), preview_lines);
        }
        let baseline = visible_line_snapshots(editor.engine());
        for number in [3, 6, 8, 12, 16, 19, 23] {
            if initial_focus {
                editor = editor_fixture(SOFT_BREAKS);
                draw(&mut editor);
            }
            let before = layout_snapshot(editor.engine());
            editor.set_cursor_byte(byte_offset_for_line(SOFT_BREAKS, number));
            draw(&mut editor);
            let after = layout_snapshot(editor.engine());
            if initial_focus {
                assert_eq!(after.1, before.1);
                assert_eq!(after.0[..before.0.len()], before.0);
            } else {
                assert_eq!(after.0, baseline);
            }
        }
    }

    const BOLD: &str = "hello **world** here";

    cases! {
        selection_intersecting_ascii_diagram_rebuilds_code_block_without_grid: diagram_selection(false),
        reverse_selection_intersecting_ascii_diagram_rebuilds_code_block_without_grid: diagram_selection(true),
        novel_view_spacing_setting_changes_geometry_without_editing_source:
            shaping("中文A,继续(说明)正文", |source, doc, shaper| {
                use ui::typography::TextSpacingMode::{Natural, Verbatim};
                let theme = ui::theme::test_theme();
                let mut width = |view: &mut NovelView| {
                    view.render(doc, ui::Rect::new(0.0, 0.0, 800.0, 600.0), &theme, shaper, 1.0);
                    view.engine.flat_lines()[0].shaped.as_ref().expect("novel line").width
                };
                let mut view = NovelView::new();
                let natural = width(&mut view);
                view.set_view_text_spacing_mode(Verbatim);
                assert!(natural > width(&mut view));
                assert_eq!(textora_core::DocView::doc_text_in_range(doc, 0..usize::MAX), source);
                view.set_view_text_spacing_mode(Natural);
                assert!((width(&mut view) - natural).abs() < 0.01);
                assert_eq!(textora_core::DocView::doc_text_in_range(doc, 0..usize::MAX), source);
            }),
        selection_change_reuses_existing_layout_and_disables_intersecting_diagram_grid:
            shaping("```\n┌────┐\n│中文│\n└────┘\n```\n\nunchanged paragraph", |source, doc, shaper| {
                let theme = dark_theme();
                let style = crate::test_utils::default_style();
                let mut engine = BlockViewEngine::new();
                engine.document_layout.set_edit_source(Some(source.into()));
                let mut builds = 0;
                let mut render = |engine: &mut BlockViewEngine| {
                    engine.document_layout.render_with_mode(&theme, 800.0, 600.0, 0.0, 0.0, &style, |style| {
                        builds += 1;
                        MarkdownDoc::build(&crate::parser::parse_markdown(source), style)
                    }, Some(shaper), doc, LayoutMaterializationMode::FullFlatLines);
                };
                render(&mut engine);
                engine.set_sel_anchor_byte(Some(locate(source, "中文")));
                engine.set_sel_cursor_byte(Some(source.len()));
                render(&mut engine);
                assert_no_grid(&engine);
                assert_eq!(builds, 1);
            }),
        entering_editor_keeps_softbreak_paragraph_layout: soft_breaks(DEFAULT_EDITOR_HEIGHT, false),
        first_cursor_focus_keeps_softbreak_layout_in_short_viewport: soft_breaks(260.0, true),
    }

    fn bold_focus(generation: u32, check: fn(&EditorView)) {
        let mut view = EditorView::new();
        view.set_source(BOLD.into(), generation);
        draw_editor(&mut view, BOLD);
        view.set_cursor_byte(10);
        draw_editor(&mut view, BOLD);
        check(&view);
    }

    fn expanded(view: &EditorView) {
        assert!(selection(view).flat_lines().iter().any(|line| line.text.contains(BOLD)));
    }

    fn expansion(
        source: &str,
        initial: usize,
        row: usize,
        grapheme: usize,
        dx: f32,
    ) -> (EditorView, usize, FlatLine, f32, f32) {
        let mut view = editor_at(source, initial);
        let line = view.engine.flat_lines()[row].clone();
        let left = line.rect.x;
        let x = left + crate::layout::grapheme_x(&line, grapheme) + dx;
        let y = line.rect.y + line.rect.h * 0.5;
        let byte = hit(&view.engine, x, y);
        view.set_cursor_byte(byte);
        draw_editor(&mut view, source);
        (view, byte, line, x, y)
    }

    const FOLDED_H2: &str = "## SubTitle\n\nparagraph";
    const ORDERED: &str = "intro\n\n1. item";

    fn marker(source: &str, marker: &str, positions: &[(usize, bool)]) {
        let mut view = editor_fixture(source);
        for &(byte, visible) in positions {
            view.set_cursor_byte(byte);
            draw_editor(&mut view, source);
            let lines = selection(&view).flat_lines();
            assert_eq!(lines.iter().any(|line| line.text.contains(marker)), visible, "byte {byte}");
        }
    }

    const AFTER_HEADING: &str = "\
## 李现民

对 AI Agent 产品形态有实际演进经验，对记忆、上下文和幻觉控制有较多工程实践";

    cases! {
        editor_render_expands_cursor_span_source_markers: bold_focus(1, expanded),
        cursor_move_does_not_require_source_generation_change:
            bold_focus(7, |view| assert!(!view.needs_source_update(7))),
        hit_test_byte_roundtrip_inside_cjk_bold_span: preview_hit("前缀 **世|界** 后缀"),
        two_phase_hit_test_from_folded_to_expanded_span: {
            let (view, byte, folded, _, _) = expansion(BOLD, 0, 0, 6, 2.0);
            assert!(folded.text.contains("hello"));
            expanded(&view);
            let final_byte = caret_hit(&view.engine);
            assert!((8..=13).contains(&byte) && (8..=13).contains(&final_byte));
            assert!(byte.abs_diff(final_byte) <= 2);
        },
        folded_h2_click_uses_expanded_cursor_rect_after_marker_appears: {
            let (view, byte, folded, x, y) = expansion(FOLDED_H2, FOLDED_H2.len(), 0, 2, 0.0);
            assert!(!folded.text.starts_with("## "));
            assert!(view.engine.flat_lines()[0].text.starts_with("## "));
            assert_ne!(hit(&view.engine, x, y), byte);
            assert_eq!(caret_hit(&view.engine), byte);
        },
        hit_test_byte_roundtrip_inside_ordered_list_item_respects_marker_width: {
            let (view, byte, folded, _, _) = expansion(ORDERED, 0, 1, 1, 0.0);
            assert_eq!(folded.text, "item");
            assert_eq!(byte, locate(ORDERED, "item") + 1);
            assert_eq!(caret_hit(&view.engine), byte);
            let line = containing_line(&view.engine, "1. item");
            assert_eq!(line.text, "1. item");
            let start = line.rect.x + crate::layout::grapheme_x(line, "1. ".len());
            assert!((start - folded.rect.x).abs() < 0.01);
            let x = line.rect.x + prefix_advance(line, "1. i".len());
            assert!((caret_rect(&view.engine).0 - x).abs() < 0.01);
        },
        heading_marker_visible_when_cursor_in_heading_source_range:
            marker("# Title\n\nparagraph", "# ", &[(10, false), (3, true)]),
        blockquote_marker_visible_when_cursor_in_range: marker("> quoted", "> ", &[(3, true)]),
        h2_marker_visible_when_cursor_in_range: marker("## SubTitle", "## ", &[(5, true)]),
        h3_marker_visible_when_cursor_in_range: marker("### Small", "### ", &[(6, true)]),
        task_list_checked_marker_visible: marker("- [x] done", "- [x] ", &[(8, true)]),
        activating_non_first_heading_allows_navigating_and_editing_hashes: editor("正文\n\n### 标题", |view, doc| {
            let start = locate(doc, "标题");
            let mut byte = start + "标".len();
            view.set_cursor_byte(byte);
            draw_editor(view, doc);
            assert_eq!(containing_line(&view.engine, "标题").text, "### 标题");
            for expected in [start, start - 1, locate(doc, "### ") + 2] {
                byte = view.engine.visual_move(byte, Left, None).expect("move through heading prefix");
                assert_eq!(byte, expected);
            }
            for intent in [EditIntent::DeleteBackward, EditIntent::InsertText("#".into())] {
                let request = request(1, byte, intent);
                assert_eq!(view.plan_edit(&request), EditPlan::UseDefault);
            }
        }),
        removing_middle_ordered_marker_recomputes_the_following_preview_number:
            editor("1. first\n2. second\n3. third", |view, doc| {
                view.set_cursor_byte(locate(doc, "second"));
                draw_editor(view, doc);
                let updated = "1. first\nsecond\n3. third".to_owned();
                view.set_source(updated.clone(), 2);
                view.set_cursor_byte(locate(&updated, "second"));
                let draw = draw_editor(view, &updated);
                let texts = rendered_text_commands(&draw);
                assert!(texts.contains(&"2.") && !texts.contains(&"3."));
            }),
        activating_ordered_list_replaces_preview_number_with_source_marker:
            sources(&[0, 1, 7, 42].map(|n| format!("# Title\n\n{n}. item")).each_ref().map(String::as_str), |view, doc| {
                let preview = doc.split_whitespace().nth(2).expect("number");
                let marker = format!("{preview} ");
                for (byte, active) in [(2, false), (locate(doc, "item"), true), (2, false)] {
                    view.set_cursor_byte(byte);
                    let draw = draw_editor(view, doc);
                    let texts = rendered_text_commands(&draw);
                    assert_eq!(texts.contains(&preview), !active);
                    assert_eq!(texts.contains(&marker.as_str()), active);
                }
                assert_eq!(doc, format!("# Title\n\n{preview} item"));
            }),
        whitespace_and_crlf_blank_lines_keep_empty_line_cursor_and_navigation:
            sources(&["first\n \n", "first\r\n\r\n"], |view, doc| {
                let byte = locate(doc, "\n") + 1;
                view.set_cursor_byte(byte);
                draw_editor(view, doc);
                assert!(view.engine.cursor_screen_pos().is_some());
                assert_eq!(view.engine.visual_move(byte, LineStart, None), Some(byte));
            }),
    }

    fn blank_hit(source: &str, byte: usize, initial_render: bool) {
        let mut view = editor_fixture(source);
        if initial_render {
            draw_editor(&mut view, source);
        }
        view.set_cursor_byte(byte);
        draw_editor(&mut view, source);
        let (x, y, w, h) = caret_rect(&view.engine);
        assert_eq!(view.engine.hit_test_byte(x + w * 0.5, y + h * 0.5, 0.0, 0.0), Some(byte));
    }

    fn separator_hit(engine: &BlockViewEngine) -> Option<usize> {
        let first = containing_line(engine, "first").rect;
        let second = containing_line(engine, "second").rect;
        engine.hit_test_byte(first.x, (first.y + first.h + second.y) * 0.5, 0.0, 0.0)
    }

    const SEPARATOR: &str = "first\n\nsecond";
    fn navigation(source: &str, cursor: usize, steps: &[(usize, MoveDirection, usize)]) {
        let view = editor_at(source, cursor);
        for &(from, direction, to) in steps {
            let moved = view.engine.visual_move(from, direction, None);
            assert_eq!(moved, Some(to), "{from} {direction:?}");
        }
    }

    const FENCED: &str = "```rust\nfn a() {}\n\nfn b() {}\n```\n";
    fn blank_crossing(source: &str, first: &str, last: &str, directions: &[MoveDirection]) {
        let first = locate(source, first);
        let last = locate(source, last);
        let blank = first + locate(&source[first..], "\n") + 1;
        let start = if matches!(directions[0], Up) { last } else { first };
        let view = editor_at(source, start);
        assert_eq!(view.engine.visual_move(start, directions[0], None), Some(blank));
        for &direction in &directions[1..] {
            let target = if matches!(direction, Up) { first } else { last };
            assert_eq!(view.engine.visual_move(blank, direction, None), Some(target));
        }
    }

    cases! {
        hit_test_byte_on_visible_empty_line_after_heading_activates_empty_line:
            blank_hit(AFTER_HEADING, "## 李现民\n\n".len(), true),
        cursor_on_blank_line_inside_code_block_stays_on_that_line:
            blank_hit(FENCED, locate(FENCED, "\n\n") + 1, false),
        visual_move_down_from_empty_source_line_goes_to_next_line_start: navigation(SEPARATOR, 6, &[(6, Down, 7)]),
        visual_move_up_from_empty_source_line_goes_to_previous_line_start: navigation(SEPARATOR, 6, &[(6, Up, 0)]),
        visual_move_from_second_editable_empty_line_reaches_adjacent_rendered_lines:
            navigation("first\n\n\nsecond", 7, &[(7, Up, 0), (7, Down, 8)]),
        visual_move_up_from_trailing_editable_empty_line_reaches_previous_rendered_line:
            navigation("first\n\n", 6, &[(6, Up, 0)]),
        visual_move_right_skips_inter_paragraph_empty_source_line: navigation(SEPARATOR, 5, &[(5, Right, 7)]),
        visual_move_left_skips_inter_paragraph_empty_source_line: navigation(SEPARATOR, 7, &[(7, Left, 5)]),
        visual_move_right_from_empty_source_line_goes_to_next_line_start: navigation(SEPARATOR, 6, &[(6, Right, 7)]),
        visual_move_left_from_empty_source_line_goes_to_previous_line_end: navigation(SEPARATOR, 6, &[(6, Left, 5)]),
        visual_move_line_start_and_end_preserve_empty_source_line:
            navigation(SEPARATOR, 6, &[(6, LineStart, 6), (6, LineEnd, 6)]),
        visual_move_down_passes_through_blank_line_inside_active_fenced_code_block:
            blank_crossing(FENCED, "fn a() {}", "fn b() {}", &[Down, Down]),
        visual_move_up_passes_through_blank_line_inside_active_fenced_code_block:
            blank_crossing(FENCED, "fn a() {}", "fn b() {}", &[Up, Up]),
        visual_move_passes_through_blank_line_inside_active_indented_code_block:
            blank_crossing("intro\n\n    first\n\n    second\n", "first", "second", &[Down, Down, Up]),
        visual_move_passes_through_blank_line_inside_crlf_code_block:
            blank_crossing("```\r\nalpha\r\n\r\nbeta\r\n```\r\n", "alpha", "beta", &[Down, Down, Up]),
        visual_move_passes_through_blank_line_inside_metadata_block:
            blank_crossing("---\ntitle: a\n\ndesc: b\n---\nbody\n", "title: a", "desc: b", &[Down, Down, Up]),
    }

    fn containing_line<'a>(engine: &'a BlockViewEngine, text: &str) -> &'a FlatLine {
        let found = engine.flat_lines().iter().find(|line| line.text.contains(text));
        found.unwrap_or_else(|| panic!("missing line containing {text:?}"))
    }

    fn projected_position(engine: &BlockViewEngine, byte: usize) -> (&FlatLine, usize) {
        let position = |line: &FlatLine| {
            let anchors = &line.source_projection.as_ref()?.boundaries;
            Some((line.flat_idx, anchors.iter().position(|anchor| anchor.byte.get() == byte)?))
        };
        let lines = engine.flat_lines();
        let (row, index) = lines.iter().find_map(position).expect("source byte must be projected");
        (&lines[row], index)
    }

    fn hit(engine: &BlockViewEngine, x: f32, y: f32) -> usize {
        engine.hit_test_byte(x, y, 0.0, 0.0).unwrap_or_else(|| panic!("miss at ({x}, {y})"))
    }

    fn caret_hit(engine: &BlockViewEngine) -> usize {
        let (x, y, _, height) = caret_rect(engine);
        hit(engine, x, y + height * 0.5)
    }

    fn prefix_advance(line: &FlatLine, end: usize) -> f32 {
        let clusters = &line.shaped.as_ref().expect("shaped line").clusters;
        clusters.iter().take_while(|c| c.byte_range.start < end).map(|c| c.advance).sum()
    }

    const CELLS: &str =
        "| left | middle | right |\n| --- | --- | --- |\n| left cell | middle cell | right cell |";
    fn caret(source: &str, bytes: &[usize], check: fn(&EditorView, usize)) {
        let mut view = editor_fixture(source);
        for &byte in bytes {
            view.set_cursor_byte(byte);
            draw_editor(&mut view, source);
            check(&view, byte);
        }
    }

    const CODE: &str = "```text\nabcdefghij\n```";
    const TABLE: &str = "| first | second |\n| --- | --- |\n| left | right |";

    fn canonical_hit(view: &EditorView, byte: usize) -> Option<bool> {
        let engine = &view.engine;
        let index = engine.document_layout.projection_index();
        let pos =
            index.visual_position_for_source(SourceByte::new(byte), CursorAffinity::Downstream)?;
        let expected = index.source_anchor_at(1, pos).expect("source anchor").byte.get();
        let (x, y, _, h) = engine.cursor_screen_pos_for_byte(byte).expect("projected caret");
        Some(hit(engine, x, y + h * 0.5) == expected)
    }

    const CORPUS: [&str; 7] = [
        "plain paragraph",
        "# heading heading heading heading heading heading",
        "> outer\n> > **inner** — continuation",
        "- outer\n  - inner wrapped content wrapped content",
        "| left | middle | right |\n| --- | --- | --- |\n| 左侧内容 | middle content | 👨\u{200d}👩 |",
        "paragraph\n\n\nnext",
        "e\u{301} and 👨\u{200d}👩",
    ];

    cases! {
        active_code_block_cursor_uses_shaped_code_font_geometry:
            caret(CODE, &[locate(CODE, "abcdefghij") + 8], |view, byte| {
                let engine = &view.engine;
                let pos = engine.document_layout.cursor_visual_position_for_byte(byte, CursorAffinity::Downstream).expect("visual caret");
                let lazy = engine.document_layout.lazy.as_ref().expect("layout");
                let row = lazy.flat_line_for_projection(pos.projection_line_idx).expect("code row");
                let line = &engine.flat_lines()[row.get()];
                assert!((caret_rect(engine).0 - (line.rect.x + prefix_advance(line, 8))).abs() < 0.01);
                assert_eq!(caret_hit(engine), byte);
            }),
        hit_test_byte_roundtrips_table_middle_and_right_cells:
            caret(CELLS, &[locate(CELLS, "middle cell"), locate(CELLS, "right cell")], |view, byte| {
                let rect = projected_position(&view.engine, byte).0.rect;
                assert!((rect.x..=rect.x + rect.w).contains(&caret_rect(&view.engine).0));
                assert_eq!(caret_hit(&view.engine), byte);
            }),
        markdown_editor_hit_test_edit_target_exposes_table_cell_caret:
            caret(TABLE, &[locate(TABLE, "right")], |view, byte| {
                let (x, y, _, h) = caret_rect(&view.engine);
                let target = view.hit_test_edit_target(x, y + h * 0.5, 0.0, 0.0);
                let ui::plugin::EditHitResult::Hit(ui::plugin::EditHitTarget::TextCaret { byte_offset, selection_scope }) = target else {
                    panic!("expected table caret");
                };
                assert_eq!(byte_offset, byte);
                assert_eq!(selection_scope, None);
            }),
        hit_test_byte_roundtrips_trailing_stripped_whitespace:
            sources(&["plain trailing \t", "| left | right |\n| --- | --- |\n| left cell | right cell \t|"], |view, doc| {
                let byte = locate(doc, "\t") + 1;
                view.set_cursor_byte(byte);
                draw_editor(view, doc);
                assert_eq!(canonical_hit(view, byte), Some(true));
            }),
        preedit_corpus_roundtrips_committed_source_anchor: {
            for (doc, target, text) in [("nested > quote with 中文", "中", "输入"), (CELLS, "middle cell", "中文")] {
                let byte = locate(doc, target);
                let mut view = editor_fixture(doc);
                view.set_cursor_byte(byte);
                view.engine.set_preedit_text(text.into(), Some((text.len(), text.len())));
                render_width(&mut view, doc, 140.0);
                assert_eq!(caret_hit(&view.engine), byte);
            }
        },
        cursor_only_refresh_keeps_unaffected_block_projection_identical:
            editor("# first heading\n\nmiddle paragraph stays stable\n\n> final quote", |view, doc| {
                let mut projection = |target| {
                    view.set_cursor_byte(locate(doc, target));
                    render_width(view, doc, 320.0);
                    let line = containing_line(&view.engine, "middle paragraph");
                    line.source_projection.clone().expect("middle paragraph projection")
                };
                assert_eq!(projection("first"), projection("final"));
            }),
    }

    fn widths(sources: &[&str], widths: &[f32], check: fn(&mut EditorView, &str, f32)) {
        for &source in sources {
            for &width in widths {
                let mut view = editor_fixture(source);
                check(&mut view, source, width);
            }
        }
    }

    const SEGMENTS: &str = "段落00甲乙丙丁 段落01甲乙丙丁 段落02甲乙丙丁 段落03甲乙丙丁 \
                      段落04甲乙丙丁 段落05甲乙丙丁 段落06甲乙丙丁 段落07甲乙丙丁 \
                      段落08甲乙丙丁 段落09甲乙丙丁 段落10甲乙丙丁 段落11甲乙丙丁";

    fn list_layout(source: &str, target: &str, width: f32, check: fn(&EditorView, &str, usize)) {
        let byte = locate(source, target);
        let mut view = editor_fixture(source);
        view.set_cursor_byte(byte);
        render_width(&mut view, source, width);
        check(&view, source, byte);
    }

    const LONG_LIST: &str = "- 前 3-5 个：好学校好专业冲一下\n长沙航空、南京信息、江苏海事、成都航空、西安航空、重庆航天这类，有湖北计划就放前面。\n中间 5-8 个：本省或相邻省份务实型军士院校\n湖北交通、武汉船舶、长江工程、湖南汽车、湖南国防、张家界航空、江西航空等。";
    const STYLED_LIST: &str =
        "- 前 **好学校** 好专业冲一下\n长沙航空、南京 **信息**、江苏海事这类，有湖北计划就放前面。";
    const WRAPPED_LIST: &str =
        "- alpha beta gamma delta epsilon zeta eta theta iota kappa lambda\ncontinuation sentence";
    const INDENTED_LIST: &str = "- alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi rho sigma tau";
    const INACTIVE_LIST: &str =
        "intro\n\n- 前 3-5 个：好学校好专业冲一下\n长沙航空、南京信息、江苏海事、成都航空。";

    const LONG_DOCUMENT: &str = "\
# 版式部门 2026 OKR 战略陈述（新版）

**汇报口径：** 只回答两个问题：

1. **我的目标凭什么支撑战略？**
2. **目标的可达成性如何？**

**评审语境：** 这不是一次功能汇报，而是一次战略承接答辩。评委要集中业务判断力，判断版式 OKR 是否真正支撑公司战略、是否存在方向性问题、是否需要整改。CEO 最后需要定调：核心问题是什么、是否需要整改、方向是否认可。

---

## 0. 先给结论

版式部门 2026 OKR 的方向应当被认可。

它的核心价值不是“继续增强 PDF/OFD 工具”，而是把 PDF/OFD 这类**正式业务结果文档**，从传统阅读、编辑、转换工具，升级为 AI Office 和 WPS 365 中能够被理解、被调用、被处理、被交付、被合规归档的关键能力。

用一句话概括：

> **如果 AI Office 只能生成草稿、总结文档，却不能处理合同、公文、标书、审计报告、签章文件这些最终业务结果，那么它还没有真正进入用户的业务闭环。版式部门要补上的，正是 AI Office 通向正式业务结果的最后一公里。**

所以，版式 OKR 对公司战略的支撑关系是成立的。需要强化的不是方向，而是执行表达：要从“能力清单”进一步收敛为“正式文档处理场景闭环”和“可验证的业务结果”。

---

## 1. 汇报逻辑重构
";

    const LOOSE: &str = "\
- 前 3-4 个冲：武汉文理、荆州理工、湖北幼专、鄂州/咸宁等。

- 中间 8-10 个稳：湖北体育职业学院、武汉体育学院体育科技学院、黄冈职院、荆州职院等。

最后 6-8 个保：三峡旅游职院及其他往年线更低、计划数较多的体育专科组。";
    const NESTED: &str = "\
- parent
  - child one
  - child two
- sibling";

    fn list_counts(source: &str, caret: &str, unique: &[&str], following: Option<&str>) {
        let view = editor_at(source, locate(source, caret));
        let lines = view.engine.flat_lines();
        for &needle in unique {
            assert_eq!(
                lines.iter().filter(|line| line.text.contains(needle)).count(),
                1,
                "{needle}"
            );
        }
        if let Some(needle) = following {
            assert!(lines.iter().any(|line| line.text.contains(needle)));
        }
    }

    cases! {
        projection_corpus_roundtrips_every_source_grapheme_boundary:
            widths(&CORPUS, &[140.0, 320.0, 800.0], |view, doc, width| {
                view.set_cursor_byte(0);
                render_width(view, doc, width);
                for grapheme in 0..=crate::grapheme_map::grapheme_count(doc) {
                    let byte = crate::grapheme_map::byte_at_grapheme_index(doc, grapheme);
                    if canonical_hit(view, byte) == Some(true) { continue; }
                    view.set_cursor_byte(byte);
                    render_width(view, doc, width);
                    assert_eq!(canonical_hit(view, byte), Some(true), "{:?} at {byte}, width {width}", doc);
                }
            }),
        hit_test_byte_on_later_plain_soft_wrap_uses_segment_source_range:
            widths(&[SEGMENTS], &[180.0], |view, doc, width| {
                render_width(view, doc, width);
                let lines = view.engine.flat_lines();
                assert!(lines.len() >= 3);
                let target = lines.iter().skip(2).find(|line| !line.text.trim().is_empty()).expect("wrapped text");
                let start = locate(doc, &target.text);
                let rect = target.rect;
                let byte = hit(&view.engine, rect.x + 1.0, rect.y + rect.h * 0.5);
                assert!((start..=start + target.text.len()).contains(&byte));
            }),
        active_list_collapses_lazy_continuation_softbreaks: list_layout(LONG_LIST, "好学校", 800.0, |view, _, _| {
            let rendered = flat_texts(view).join("");
            for text in ["好学校好专业冲一下 长沙航空", "放前面。 中间 5-8 个", "务实型军士院校 湖北交通"] {
                assert!(rendered.contains(text), "{text}");
            }
        }),
        active_last_list_item_keeps_trailing_empty_paragraph_outside_item:
            list_layout("- a\n- b\n\n", "b", 800.0, |view, _, _| {
                assert_eq!(flat_texts(view), ["a", "- b", ""]);
                assert_eq!(view.engine.flat_lines()[2].rect.x, 0.0);
            }),
        active_list_down_follows_visual_wrap_before_physical_softbreak:
            list_layout(WRAPPED_LIST, "alpha", 170.0, |view, source, byte| {
                let moved = view.engine.visual_move(byte, Down, None).expect("wrapped row");
                assert!(byte < moved && moved < locate(source, "continuation"));
            }),
        active_styled_list_collapses_lazy_continuation_softbreak:
            list_layout(STYLED_LIST, "好专业", 800.0, |view, source, byte| {
                assert_eq!(flat_texts(view), ["- 前 好学校 好专业冲一下 长沙航空、南京 信息、江苏海事这类，有湖北计划就放前面。"]);
                let moved = view.engine.visual_move(byte, Down, None).expect("continuation");
                assert!(moved >= locate(source, "长沙航空"));
            }),
        inactive_list_lazy_continuation_keeps_fast_collapsed_layout:
            list_layout(INACTIVE_LIST, "intro", 800.0, |view, _, _| {
                assert!(flat_texts(view).iter().any(|line| line.contains("冲一下 长沙航空")));
            }),
        visual_move_down_in_indented_soft_wrap_uses_screen_x_as_absolute_coordinate:
            list_layout(INDENTED_LIST, "gamma", 170.0, |view, _, byte| {
                let engine = &view.engine;
                assert!(engine.flat_lines().len() >= 3);
                let pos = engine.find_flat_and_grapheme_for_byte(byte).expect("active row");
                let row = pos.flat_line_idx.get() + 1;
                let line = &engine.flat_lines()[row];
                assert!(line.rect.x > 0.0);
                let x = caret_rect(engine).0;
                let index = engine.document_layout.grapheme_at_x_for_line(line, x - line.rect.x);
                let expected = engine.document_layout.byte_from_flat_line_and_visual_grapheme(
                    crate::selection::FlatLineIdx::new(row), GraphemeIdx::new(index),
                ).expect("target byte");
                assert_eq!(engine.visual_move(byte, Down, Some(x)), Some(expected));
            }),
        visual_move_up_from_empty_line_before_long_paragraph_returns_previous_source_line:
            list_layout(LONG_DOCUMENT, "它的核心价值", 420.0, |view, source, byte| {
                let previous = locate(source, "版式部门 2026 OKR 的方向");
                let last = locate(source, "## 1. 汇报逻辑重构");
                let x = caret_rect(&view.engine).0;
                let moved = view.engine.visual_move(byte, Up, Some(x)).expect("previous paragraph");
                assert!((previous..byte).contains(&moved), "moved to {moved}, final heading at {last}");
            }),
        loose_list_items_do_not_render_parent_and_paragraph_twice:
            list_counts(LOOSE, "武汉文理", &["武汉文理", "湖北体育职业学院"], Some("最后 6-8 个保")),
        active_parent_list_item_does_not_duplicate_nested_list_items:
            list_counts(NESTED, "parent", &["child one", "child two"], None),
    }

    fn wrapped_cursor(row: usize, scroll: f32, offset: f32) {
        let source = "这是一段很长的中文测试文本 mixed with english and some more text that \
                      should definitely wrap across multiple visual lines when the viewport \
                      is narrow enough for testing purposes";
        let mut view = editor_fixture(source);

        render_width(&mut view, source, 160.0);
        assert!(view.engine.flat_lines().len() >= 3);
        let maps = view.engine.flat_line_projection_boundaries();
        let bytes = &maps[row].boundaries;
        assert!(bytes.len() >= 3);
        let byte = bytes[bytes.len() / 2];
        view.set_cursor_byte(byte);
        view.engine.document_layout.scroll_y = scroll;
        render_width(&mut view, source, 160.0);
        let (x, y, width, height) = caret_rect(&view.engine);
        let (hit_x, boundaries) = if scroll == 0.0 {
            let lines = view.engine.flat_lines();
            assert!(lines.len() >= 3);

            let rect = lines[row].rect;
            assert!((rect.y - 0.5..=rect.y + rect.h + 0.5).contains(&y));
            (x + width * 0.5, view.engine.flat_line_projection_boundaries()[row].boundaries.clone())
        } else {
            assert!(height > 0.0);
            let line = projected_position(&view.engine, byte).0;
            let expected = line.rect.y + (line.rect.h - height) * 0.5 - scroll;
            assert!((y - expected).abs() < 2.0);
            (x, bytes.clone())
        };
        let hit = view
            .engine
            .hit_test_byte(hit_x, y + height * 0.5 + offset, 0.0, offset)
            .expect("wrapped hit");
        assert!(boundaries.contains(&hit) || hit.abs_diff(byte) <= 4, "{byte} -> {hit}");
    }

    fn unfocused_enter(source: &str, range: Option<std::ops::Range<usize>>, inserted: &str) {
        let view = preview_view(source);
        let edit = view.engine.augment_edit(source.len(), AugmentKind::Enter).expect("list Enter");
        assert_eq!(edit.replace_range, range);
        assert_eq!(edit.insert_text.as_deref(), Some(inserted));
    }

    fn scrolled_viewport(source: &str, byte: usize, height: f32, delta: f32) -> (EditorView, f32) {
        let mut view = editor_fixture(source);
        view.set_cursor_byte(byte);
        viewport(&mut view, source, 800.0, height);
        let initial_y = editable_y(&view, byte);
        assert!(scroller(&mut view).scroll(delta, height));
        viewport(&mut view, source, 800.0, height);
        (view, initial_y)
    }

    fn editable_y(view: &EditorView, byte: usize) -> f32 {
        view.editable().expect("editable").cursor_screen_rect(byte).expect("caret rect").1
    }

    fn paragraphs(indices: std::ops::Range<usize>, line: fn(usize) -> String) -> String {
        indices.map(line).collect()
    }

    fn offscreen_table() -> String {
        let mut source =
            String::from("before rule\n\n---\n\n| ColA | ColB |\n| --- | --- |\n| r1a | r1b |\n\n");
        source.push_str(&paragraphs(0..80, |i| {
            format!("trailing paragraph {i} pushing viewport far down\n\n")
        }));
        source
    }

    fn search_source() -> String {
        let filler = paragraphs(1..60, |i| format!("filler paragraph {i}\n\n"));
        format!("NEEDLE at top\n\n{filler}NEEDLE at bottom\n\n")
    }

    const MIXED: &str = concat!(
        "## Section Heading\n\n",
        "Paragraph with **bold**, *italic*, `code`, and 中文混排文本。\n\n",
        "- First item\n- Second item\n\n",
        "> Quoted line\n\n",
        "```rust\nfn sample() { println!(\"ok\"); }\n```\n\n",
        "| A | B |\n| --- | --- |\n| 1 | 2 |\n\n",
    );

    cases! {
        wysiwyg_cursor_roundtrips_on_second_soft_wrapped_line: wrapped_cursor(1, 0.0, 0.0),
        wysiwyg_cursor_roundtrips_after_scroll_y: wrapped_cursor(2, 120.0, 200.0),
        code_block_hit_test_returns_code_content_byte: preview_hit("```rust\nabc\nd|ef\n```\n\nparagraph\n"),
        enter_on_empty_bullet_exits_list: unfocused_enter("- ", Some(0..2), ""),
        enter_on_empty_ordered_item_exits_list: unfocused_enter("1. ", Some(0..3), ""),
        enter_on_non_empty_ordered_item_continues_numbering: unfocused_enter("1. abc", None, "\n2. "),
        viewport_scrolling_away_from_cursor_evicts_blocks_and_preserves_cursor_reveal: {
            let doc = paragraphs(0..120, |i| format!("paragraph {i} with enough content for viewport eviction\n\n"));
            let byte = 3;
            let (mut view, initial_y) = scrolled_viewport(&doc, byte, 120.0, 3000.0);
            assert!((0.0..120.0).contains(&initial_y));
            let lazy = view.engine.document_layout.lazy.as_ref().expect("viewport layout");
            let mid = lazy.estimated_heights.len() / 2;
            assert!(lazy.laid_out[mid].is_none());
            assert_eq!(lazy.retained_projection_count(mid), 0);
            assert!(editable_y(&view, byte) < -1000.0);
            assert!(view.editable_mut().expect("editable").reveal_cursor(byte));
            viewport(&mut view, &doc, 800.0, 120.0);
            assert!(view.engine.document_layout.scroll_y < 50.0);
        },
        offscreen_cursor_directional_navigation_crosses_paragraphs_rules_and_tables: {
            let doc = &offscreen_table();
            let byte = 3;
            let (mut view, _) = scrolled_viewport(doc, byte, 160.0, 2500.0);
            let step = |from, dir| view.engine.visual_move(from, dir, None).expect("offscreen move");
            let header = locate(doc, "ColA");
            let cell = locate(doc, "r1a") + 1;
            let first = step(byte, Down);
            let second = step(first, Down);
            assert!(first >= header || second >= header);
            let right = step(byte, Right);
            assert_eq!(right, byte + 1);
            assert_eq!(step(right, Left), byte);
            view.set_cursor_byte(cell);
            viewport(&mut view, doc, 800.0, 160.0);
            let up = |from| view.engine.visual_move(from, Up, None).expect("offscreen Up");
            assert!(up(up(cell)) < header);
        },
        source_search_highlights_in_viewport_mode_skips_offscreen_matches: {
            let doc = search_source();
            let byte = locate(&doc, "NEEDLE at bottom");
            let (view, _) = scrolled_viewport(&doc, byte, 160.0, 3000.0);
            let len = "NEEDLE".len();
            let request = ui::plugin::SourceSearchHighlightsRequest {
                source_generation: 1, matches: &[0..len, byte..byte + len], active_idx: 1,
                match_color: [1.0, 0.8, 0.0, 1.0], inactive_color: [0.5, 0.5, 0.5, 0.5],
            };
            let search = view.search().expect("searchable editor");
            let draw = search.source_search_highlights(request).expect("search results");
            assert_eq!(draw.cmds.iter().filter(|c| matches!(c, DrawCmd::FillRect { .. })).count(), 1);
        },
        select_all_and_scroll_highlights_each_visited_viewport:
            editor(&paragraphs(0..80, |i| format!("selectable paragraph {i} across multiple screens\n\n")), |view, doc| {
                viewport(view, doc, 800.0, 160.0);
                assert!(selection_mut(view).select_all());
                for delta in [0.0, 1200.0, 1200.0] {
                    if delta > 0.0 { assert!(scroller(view).scroll(delta, 160.0)); }
                    viewport(view, doc, 800.0, 160.0);
                    let draw = selection(view).selection_highlights([1.0, 1.0, 1.0, 0.3]);
                    let fills: Vec<_> = draw.cmds.iter().filter_map(|cmd| match cmd {
                        DrawCmd::FillRect { rect, .. } => Some(rect),
                        _ => None,
                    }).collect();
                    assert!(!fills.is_empty());
                    assert!(fills.iter().all(|r| r.y + r.h >= 0.0 && r.y <= 160.0));
                }
            }),
        large_mixed_markdown_initial_render_and_scroll_stay_fast_and_bounded: editor(&MIXED.repeat(300), |view, doc| {
            viewport(view, doc, 800.0, 400.0);
            assert!(view.engine.document_layout.lazy.as_ref().expect("layout").estimated_heights.len() >= 1800);
            for _ in 0..20 {
                scroller(view).scroll(350.0, 400.0);
                viewport(view, doc, 800.0, 400.0);
                let lazy = view.engine.document_layout.lazy.as_ref().expect("layout");
                assert!(lazy.laid_out.iter().flatten().count() < 80);
            }
            assert!(view.engine.document_layout.content_height > 20_000.0);
        }),
    }
}

mod tests {
    use super::*;
    use ui::plugin::{
        EditSelection, EditTransaction, KeyIntentMapper, PastePreference, TextReplacement,
    };

    use EditIntent::{DeleteBackward, InsertLineBreak, InsertParagraphBreak};

    fn policy(
        source: &str,
        byte: usize,
        selection: Option<std::ops::Range<usize>>,
        intent: EditIntent,
        check: fn(&str, EditPlan),
    ) {
        let view = editor_fixture(source);
        let request = EditRequest { source_generation: 1, cursor_byte: byte, selection, intent };
        check(source, view.plan_edit(&request));
    }

    fn document(text: &str, check: fn(&str, &StringDocView)) {
        check(text, &StringDocView::new(text));
    }

    cases! {
        markdown_editor_is_the_only_markdown_view_requesting_semantic_paste: fresh(|view| {
            assert_eq!(view.paste_preference(), PastePreference::SemanticMarkdown);
            assert!(MarkdownView::new().editable().is_none());
        }),
        markdown_key_mapper_distinguishes_shift_enter_from_plain_enter: fresh(|view| {
            let plain = ui::core::Modifiers::NONE;
            let shift = ui::core::Modifiers { shift: true, ..plain };
            assert_eq!(view.map_key(&ui::KeyCode::Enter, &shift), Some(InsertLineBreak));
            assert_eq!(view.map_key(&ui::KeyCode::Enter, &plain), None);
        }),
        zero_width_selection_is_treated_as_no_selection: fresh(|view| {
            view.set_source("hello world".into(), 1);
            let empty = EditRequest {
                source_generation: 1, cursor_byte: 4, selection: Some(4..4), intent: InsertParagraphBreak,
            };
            let none = EditRequest { selection: None, ..empty.clone() };
            assert_eq!(view.plan_edit(&empty), view.plan_edit(&none));
        }),
        markdown_edit_policy_maps_cursor_only_augmentation_to_move_cursor:
            policy("| a |\n|---|\n| b |", 2, None, InsertParagraphBreak, |_, plan| assert!(matches!(plan, EditPlan::MoveCursor(_)))),
        markdown_edit_policy_applies_line_break_after_deleting_selection:
            policy("left selected right", 13, Some(5..13), InsertLineBreak, |source, plan| {
                assert_eq!(apply_single_replacement(source, &plan).0, "left \\\n right");
            }),
        selection_enter_in_code_block_falls_back_to_default:
            policy("```\ncode\n```", 8, Some(4..8), InsertParagraphBreak, |_, plan| assert_eq!(plan, EditPlan::UseDefault)),
        selection_backspace_still_falls_back_to_default:
            policy("hello world", 5, Some(2..5), DeleteBackward, |_, plan| assert_eq!(plan, EditPlan::UseDefault)),
        selection_enter_in_setext_heading_preserves_heading_and_creates_block_after_underline:
            policy("Title\n===\nafter", 4, Some(1..4), InsertParagraphBreak, |source, plan| {
                let EditPlan::Apply(mut transaction) = plan else { panic!("expected setext transaction") };
                assert_eq!(transaction.replacements.len(), 2);
                let mut edited = source.to_owned();
                transaction.replacements.sort_by_key(|edit| edit.range.start);
                for edit in transaction.replacements.into_iter().rev() {
                    edited.replace_range(edit.range, &edit.text);
                }
                assert_eq!(edited, "Te\n===\n\n\nafter");
                assert_eq!(transaction.selection_after, EditSelection::Caret("Te\n===\n\n".len()));
            }),
        augmentation_edit_plan_preserves_transaction_protocol_fields: {
            let request = EditRequest {
                source_generation: 42, cursor_byte: 9, selection: None, intent: EditIntent::InsertText("replacement".into()),
            };
            let edit = EditAugmentation { replace_range: Some(4..9), insert_text: Some("-".into()), cursor_byte_after: 5 };
            assert_eq!(augmentation_edit_plan(&request, edit), EditPlan::Apply(EditTransaction {
                source_generation: 42, replacements: vec![TextReplacement { range: 4..9, text: "-".into() }],
                selection_after: EditSelection::Caret(5),
            }));
        },
        table_cell_empty_insertion: document("| A |\n|---|", |text, _| {
            let context = classify_enter_context(text, 3);
            assert!(matches!(context, EnterContext::TableCell { next_cell_start: None, .. }));
        }),
        blockquote_marker_byte_selection_highlight_reuses_prepared_source_line_index:
            document("> quoted text\n\nparagraph", |text, doc| {
                let mut engine = BlockViewEngine::<MarkdownDoc>::new();
                engine.document_layout.set_edit_source(Some(text.into()));
                let style = crate::test_utils::default_style();
                let parsed = crate::parser::parse_markdown(text);
                let theme = ui::theme::test_theme();
                engine.document_layout.rebuild_layout(
                    MarkdownDoc::build(&parsed, &style), &style, 800.0, 600.0, None,
                    &AppCodeHighlighter { theme: &theme }, doc, LayoutMaterializationMode::FullFlatLines,
                );
                SOURCE_LINE_MAP_BUILD_COUNT.with(|count| count.set(0));
                engine.set_sel_anchor_byte(Some(2));
                engine.set_sel_cursor_byte(Some(2));
                engine.selection_highlights([1.0; 4]);
                assert_eq!(SOURCE_LINE_MAP_BUILD_COUNT.with(std::cell::Cell::get), 0);
            }),
    }

    fn edit(before: &'static str, actions: &'static [EditIntent], after: &'static str) {
        EditCase { name: before, before, actions, after }.check();
    }

    const ENTER: &[EditIntent] = &[InsertParagraphBreak];
    cases! {
        #[cfg(feature = "rich-markdown")]
        markdown_edit_policy_deletes_complete_inline_html_break_forward:
            edit("# left|<br>right", &[EditIntent::DeleteForward], "# left|right"),
        selection_enter_in_paragraph_splits_block_at_deletion_point: edit("he[llo wo]rld", ENTER, "he\n\n|rld"),
        selection_enter_across_paragraphs_uses_deletion_point_context: edit("fo[o\n\n]bar", ENTER, "fo\n\n|bar"),
        selection_enter_in_list_item_continues_marker: edit("- he[llo w]orld", ENTER, "- he\n- |orld"),
        selection_enter_in_heading_middle_splits_heading: edit("# he[llo w]orld", ENTER, "# he\n|orld"),
        selection_enter_leaving_empty_list_item_exits_list: edit("- [a]", ENTER, "|"),
    }

    const WRAPPED_TABLE: &str = concat!(
        "before\n\n| alpha wrap one two | head2 |\n| --- | --- |\n",
        "| bravo | r1c1 top<br>r1c1 bottom |\n| charl | r2c1 |\n\nafter",
    );
    cases! {
        table_vertical_navigation_preserves_column_and_traverses_wrapped_cell_lines: document(WRAPPED_TABLE, |source, doc| {
            use crate::projection::ProjectionOwnerId::TableCell;
            use ui::plugin::MoveDirection::{Down, Up};
            let mut view = editor_fixture(source);
            let bounds = ui::Rect::new(0.0, 0.0, 260.0, 600.0);
            let mut shaper = shaper();
            ViewPlugin::render(&mut view, doc, bounds, &dark_theme(), &mut shaper, 1.0);
            let step = |from, dir| view.engine.visual_move(from, dir, None).expect("vertical move");
            let at = |text: &str| source.find(text).expect("table fixture text");
            let projections = view.engine.flat_lines().iter().filter_map(|line| line.source_projection.as_ref());
            let first_cell = |owner| matches!(owner, TableCell { row: 0, column: 0, .. });
            let wraps: Vec<_> = projections.clone().filter(|line| first_cell(line.owner)).collect();
            assert!(wraps.len() >= 2);
            let wrapped = step(at("alpha") + 2, Down);
            let line = projections.into_iter().find(|p| p.boundaries.iter().any(|b| b.byte.get() == wrapped));
            assert!(first_cell(line.expect("wrapped owner").owner));
            let mut byte = wraps.last().expect("wrapped header").boundaries[0].byte.get();
            for cell in ["bravo", "charl"] {
                byte = step(byte, Down);
                assert!((at(cell)..=at(cell) + cell.len()).contains(&byte), "{cell} at {byte}");
            }
            assert!(step(byte, Down) >= at("after"));
            let header = at("head2") + 2;
            assert!(step(header, Up) <= "before".len());
            let top = at("r1c1 top");
            let bottom = at("r1c1 bottom");
            let end = bottom + "r1c1 bottom".len();
            assert!((top..bottom).contains(&step(header, Down)));
            assert!((bottom..end).contains(&step(top + 2, Down)));
            assert!((bottom..=end).contains(&step(at("r2c1") + 2, Up)));
        }),
    }
}

#[path = "view_font_tests.rs"]
mod font_tests;
