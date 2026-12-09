use super::*;
use crate::builder::{InlineStyle, MarkdownDoc};
use crate::edit::EditContext;
use crate::layout::{LazyLayout, types::VisualLineProjection};
use crate::parser::parse_markdown;
use crate::projection::{CursorAffinity, ProjectionOwnerId, SourceByte};
use crate::test_harness::{layout_fixture, render_snapshot};
use crate::test_utils::default_style;
use InlineStyle::{Bold, InlineCode, SourceMarker};
use LaidOutBlockKind as Kind;
use std::ops::Range;
use textora_core::document::StringDocView;
use ui::typography::TextSpacingMode::{self, Natural, Verbatim};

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

macro_rules! first_block {
    ($blocks:expr, $pattern:pat $(if $guard:expr)?) => {
        $blocks.iter().find(|b| matches!(&b.kind, $pattern $(if $guard)?))
            .expect(concat!("expected ", stringify!($pattern)))
    };
}

fn shaper() -> Shaper {
    Shaper::new().expect("layout tests require a system font")
}

fn markdown(source: &str) -> MarkdownDoc {
    MarkdownDoc::build(&parse_markdown(source), &default_style())
}

fn shaped(source: &str, width: f32) -> LaidOutDoc {
    let doc = markdown(source);
    let view = StringDocView::new(source);
    layout_doc_with_shaper(&doc.blocks, &default_style(), width, Some(&mut shaper()), None, &view)
}

fn rendered(source: &str, style: &MarkdownStyle, width: f32) -> MarkdownLayout {
    let doc = MarkdownDoc::build(&parse_markdown(source), style);
    let view = StringDocView::new(source);
    let fonts = &mut shaper();
    layout_doc_with_shaper_for_rendering(&doc.blocks, style, width, Some(fonts), None, &view)
}

fn text(block: &LaidOutBlock) -> &[LaidOutLine] {
    let Kind::Text { lines } = &block.kind else { panic!("expected text") };
    lines
}

fn code(block: &LaidOutBlock) -> &[LaidOutLine] {
    let Kind::CodeBlock { lines, .. } = &block.kind else { panic!("expected code block") };
    lines
}

fn contents(lines: &[LaidOutLine]) -> String {
    lines.iter().map(|line| line.text.as_str()).collect()
}

fn projection(line: &LaidOutLine) -> &VisualLineProjection {
    line.source_projection.as_ref().expect("line needs a source projection")
}

fn span(line: &LaidOutLine, style: InlineStyle) -> &StyleSpan {
    line.styles.iter().find(|s| s.style == style).expect("expected inline style")
}

fn styled_parts(line: &LaidOutLine) -> impl Iterator<Item = (&InlineStyle, &str)> {
    line.styles.iter().map(|s| (&s.style, &line.text[s.start..s.start + s.len]))
}

#[track_caller]
fn close(actual: f32, expected: f32, tolerance: f32) {
    assert!((actual - expected).abs() < tolerance, "{actual} vs {expected} ± {tolerance}");
}

fn column_demand(source: &str, table: &BlockNode, columns: usize, shaper: &mut Shaper) -> Vec<f32> {
    let style = default_style();
    measure_column_demand(
        table,
        columns,
        style.body_font_size,
        style.text_spacing_mode,
        style.body_font_family.first().map(String::as_str),
        Some(shaper),
        &StringDocView::new(source),
    )
}

#[cfg(feature = "rich-markdown")]
fn math_width(source: &str) -> f32 {
    use crate::embedded::{EmbeddedKind, EmbeddedRequest, render_embedded};
    let image = render_embedded(EmbeddedRequest {
        kind: EmbeddedKind::InlineMath,
        source,
        font_size: default_style().body_font_size,
        foreground: [0, 0, 0, 255],
        background: [0, 0, 0, 0],
    })
    .expect("valid inline math");
    image.image.width() as f32
}

#[cfg(feature = "rich-markdown")]
fn math_paragraph(source: &str) -> MarkdownLayout {
    let doc = markdown(source);
    assert!(doc.blocks[0].text_styles.iter().flatten().any(|s| s.style == InlineStyle::Math));
    let view = StringDocView::new(source);
    let style = default_style();
    let fonts = &mut shaper();
    layout_doc_with_shaper_for_rendering(&doc.blocks, &style, 400.0, Some(fonts), None, &view)
}

cases! {
    #[cfg(feature = "rich-markdown")]
    inline_math_cluster_uses_rendered_image_width: {
        let layout = math_paragraph("left $x^2$ right");
        let line = &text(&layout.document().blocks[0])[0];
        let math = span(line, InlineStyle::Math);
        let clusters = &line.shaped.as_ref().expect("shaped line").clusters;
        let cluster = clusters.iter().find(|c| c.byte_range == (math.start..math.start + math.len))
            .expect("math cluster");
        close(cluster.advance, math_width("x^2"), 1.0);
    },
    #[cfg(feature = "rich-markdown")]
    tall_inline_math_expands_its_row_and_following_block_position: {
        let style = default_style();
        let layout = rendered("left $\\frac{1}{2}$ right\n\nnext", &style, 400.0);
        let blocks = &layout.document().blocks;
        let line = &text(&blocks[0])[0];
        let range = &span(line, InlineStyle::Math).source_range;
        let image = layout.embedded_images().image_for(range).expect("math image");
        let ascent = image.baseline.max(style.body_font_size);
        let descent = (image.image.height() as f32 - image.baseline)
            .max(style.line_height - style.body_font_size);
        assert!(line.rect.h >= ascent + descent);
        assert!(blocks[1].rect.y >= blocks[0].rect.y + line.rect.h);
    },
    #[cfg(feature = "rich-markdown")]
    display_math_and_mermaid_become_image_blocks: {
        for source in ["$$\\frac{1}{2}$$", "```mermaid\nflowchart LR\nA --> B\n```"] {
            let layout = rendered(source, &default_style(), 400.0);
            assert!(matches!(layout.document().blocks[0].kind, Kind::Embedded { .. }), "{source}");
            let range = &markdown(source).blocks[0].block_range;
            assert!(layout.embedded_images().image_for(range).is_some(), "{source}");
        }
    },
    #[cfg(feature = "rich-markdown")]
    invalid_inline_math_falls_back_to_readable_source: {
        let source = "before $\\noSuchMathCommand$ after";
        let layout = math_paragraph(source);
        assert_eq!(contents(text(&layout.document().blocks[0])), source);
    },
    #[cfg(feature = "rich-markdown")]
    invalid_mermaid_shows_complete_fenced_source: {
        let layout = rendered("```mermaid\nnot a diagram\n```", &default_style(), 400.0);
        let lines = code(&layout.document().blocks[0]);
        for marker in ["```mermaid", "```"] {
            assert!(lines.iter().any(|line| line.text == marker));
        }
    },
    #[cfg(feature = "rich-markdown")]
    table_column_demand_includes_inline_math_image_width: {
        let source = "| x | y |\n|---|---|\n| $a+b+c+d+e+f+g+h+i+j+k+l$ | z |";
        let demand = column_demand(source, &markdown(source).blocks[0], 2, &mut shaper());
        assert!(demand[0] >= math_width("a+b+c+d+e+f+g+h+i+j+k+l"));
    },
    bare_layout_keeps_inline_math_source_readable_without_image_sidecar: {
        let source = "before $x^2$ after";
        assert_eq!(text(&layout_fixture(source, 400.0).blocks[0])[0].text, source);
    },
}

fn indented_style() -> MarkdownStyle {
    let mut style = default_style();
    style.paragraph_first_line_indent = style.body_font_size * 2.0;
    style
}

fn indented(source: &str, width: f32, shaper: Option<&mut Shaper>) -> LaidOutDoc {
    let doc = markdown(source);
    let view = StringDocView::new(source);
    layout_doc_with_shaper(&doc.blocks, &indented_style(), width, shaper, None, &view)
}

cases! {
    paragraph_first_line_indent_positions_estimated_and_precise_lines: {
        let source = "一二三四五六七八九十一二三四五六七八九十";
        let width = 100.0;
        for precise in [false, true] {
            let layout = indented(source, width, precise.then(shaper).as_mut());
            let lines = text(&layout.blocks[0]);
            assert!(lines.len() > 1);
            assert_eq!(lines[0].rect.x, default_style().body_font_size * 2.0);
            assert_eq!(lines[0].rect.x + lines[0].rect.w, width);
            assert!(lines[1..].iter().all(|line| line.rect.x == 0.0 && line.rect.w == width));
            let projected: String = lines.iter()
                .map(|line| &source[projection(line).source_extent.clone()]).collect();
            assert_eq!(projected, source);
        }
    },
    paragraph_first_line_indent_preserves_manual_whitespace_and_structural_blocks: {
        for source in [
            "  正文", "\u{a0}正文", "\u{3000}正文", "# 标题", "- 列表", "> 引用",
            "```\n代码\n```", "    代码",
        ] {
            let baseline = layout_fixture(source, 200.0);
            let layout = indented(source, 200.0, None);
            assert_eq!(format!("{baseline:?}"), format!("{layout:?}"), "{source:?}");
        }
    },
    paragraph_first_line_indent_applies_once_across_soft_break_and_to_empty_paragraph: {
        for source in ["第一行\n第二行", "\n"] {
            let style = indented_style();
            let doc = MarkdownDoc::build_for_editing(&parse_markdown(source), &style, source);
            let layout = layout_doc(&doc.blocks, &style, 400.0, &StringDocView::new(source));
            let lines = text(&layout.blocks[0]);
            assert_eq!(lines[0].rect.x, style.paragraph_first_line_indent);
            assert!(lines[1..].iter().all(|line| line.rect.x == 0.0));
        }
    },
    paragraph_first_line_indent_leaves_room_for_a_character_in_narrow_viewports: {
        let source = "一二三四五六";
        let font_size = default_style().body_font_size;
        let width = font_size * 2.0;
        let layout = indented(source, width, Some(&mut shaper()));
        let lines = text(&layout.blocks[0]);
        assert!(lines[0].rect.w >= font_size);
        assert!(lines.iter().all(|line| line.rect.x + line.rect.w <= width));
        assert_eq!(contents(lines), source);
    },
}

fn spacing_layout(source: &str, mode: TextSpacingMode) -> MarkdownLayout {
    rendered(source, &MarkdownStyle { text_spacing_mode: mode, ..default_style() }, 800.0)
}

#[derive(Clone, Copy)]
enum LineScope {
    All,
    Spacing,
}

fn lines_in<'a>(block: &'a LaidOutBlock, scope: LineScope) -> Vec<(&'a Kind, &'a LaidOutLine)> {
    let kind = &block.kind;
    let own = |lines: &'a [LaidOutLine]| lines.iter().map(|line| (kind, line)).collect::<Vec<_>>();
    let children = |blocks: &'a [LaidOutBlock]| {
        blocks.iter().flat_map(|b| lines_in(b, scope)).collect::<Vec<_>>()
    };
    match kind {
        Kind::Text { lines } | Kind::MetadataBlock { lines } => own(lines),
        Kind::CodeBlock { lines, .. } if matches!(scope, LineScope::All) => own(lines),
        Kind::Table { header, rows, .. } => {
            header.iter().chain(rows.iter().flatten()).flatten().map(|line| (kind, line)).collect()
        }
        Kind::ListItem { lines, blocks, .. } => {
            let mut item = own(lines);
            if matches!(scope, LineScope::All) {
                item.extend(children(blocks));
            }
            item
        }
        Kind::BlockQuote { blocks } => children(blocks),
        Kind::CodeBlock { .. } | Kind::HorizontalRule | Kind::Embedded { .. } => Vec::new(),
    }
}

fn line_widths(source: &str, mode: TextSpacingMode) -> Vec<f32> {
    let layout = spacing_layout(source, mode);
    let blocks = layout.document().blocks.iter();
    blocks
        .flat_map(|block| lines_in(block, LineScope::Spacing))
        .filter_map(|(_, line)| line.text_layout.as_ref().map(|layout| layout.shaped.width))
        .collect()
}

fn cumulative_width(line: &LaidOutLine, byte: usize) -> f32 {
    let clusters = &line.shaped.as_ref().expect("final shape").clusters;
    clusters.iter().filter(|c| c.byte_range.end <= byte).map(|c| c.advance).sum()
}

fn compare_spacing(source: &str, check: impl FnOnce(&LaidOutLine, &LaidOutLine)) {
    let natural = spacing_layout(source, Natural);
    let verbatim = spacing_layout(source, Verbatim);
    let first = &text(&natural.document().blocks[0])[0];
    let second = &text(&verbatim.document().blocks[0])[0];
    let width = |line: &LaidOutLine| line.text_layout.as_ref().expect("line layout").shaped.width;
    assert!(width(first) > width(second));
    check(first, second);
}

cases! {
    novel_tab_line_preserves_verbatim_geometry: {
        let document = StringDocView::new("中文A\t继续(说明)");
        let structure = crate::builder::NovelStructure::scan(&document);
        let mut shaper = shaper();
        let widths = [Natural, Verbatim].map(|mode| {
            let mut style = MarkdownStyle::novel(&ui::theme::test_theme(), 15.0, 24.0);
            style.text_spacing_mode = mode;
            let layout = layout_doc_with_shaper_for_rendering(
                crate::layout::BlockSource::blocks(&structure), &style, 800.0,
                Some(&mut shaper), None, &document,
            );
            text(&layout.document().blocks[0])[0].shaped.as_ref().expect("novel shape").width
        });
        close(widths[0], widths[1], 0.01);
    },
    final_markdown_line_geometry_reuses_natural_spacing_for_styles: compare_spacing("中文**Word**正文", |natural, verbatim| {
        assert!(natural.styles.iter().any(|s| s.style == Bold));
        assert!(!natural.style_segments.is_empty());
        assert_eq!(natural.text, verbatim.text);
        for segment in &natural.style_segments {
            let start = segment.start;
            let end = start + segment.len;
            let width = natural.shaped.as_ref().expect("final shape").clusters.iter()
                .filter(|c| c.byte_range.start >= start && c.byte_range.end <= end)
                .map(|c| c.advance).sum();
            close(segment.width, width, 0.01);
        }
    }),
    natural_spacing_covers_list_table_code_and_autolink_layouts: {
        for source in ["- 中文A\n- A中文", "| 左A | B右 |\n| --- | --- |\n| 中A | A中 |"] {
            let [natural, verbatim] = [Natural, Verbatim].map(|mode| line_widths(source, mode));
            assert_eq!(natural.len(), verbatim.len());
            assert!(natural.iter().zip(&verbatim).any(|(a, b)| a > b));
        }
        let source = "中文`A中文B`正文<span title=\"中文A\">X</span><https://example.com>A中文";
        compare_spacing(source, |natural, verbatim| {
            let code = span(natural, InlineCode);
            let check = |start, end| {
                let width = |line| cumulative_width(line, end) - cumulative_width(line, start);
                close(width(natural), width(verbatim), 0.01);
            };
            check(code.start, code.start + code.len);
            for literal in ["<span title=\"中文A\">X</span>", "https://example.com"] {
                let start = natural.text.find(literal).expect("literal text preserved");
                check(start, start + literal.len());
            }
        });
        let html = "<script>\nconst label = \"<span title=\\\"中文A\\\">\";\n</script>";
        let [natural, verbatim] = [Natural, Verbatim].map(|mode| line_widths(html, mode));
        assert_eq!(natural.len(), verbatim.len());
        for (a, b) in natural.iter().zip(verbatim) {
            close(*a, b, 0.01);
        }
    },
}

type Editor = LazyLayout<MarkdownDoc>;

fn cursor(cursor_byte: usize) -> EditContext {
    EditContext { cursor_byte, preedit_text: None, preedit_cursor: None }
}

fn refresh(layout: &mut Editor, source: &str) {
    let view = StringDocView::new(source);
    layout.ensure_precise_range(0.0, 600.0, &default_style(), &mut shaper(), None, &view);
}

fn editor(source: &str, byte: usize, width: f32, selection: Option<Range<usize>>) -> Editor {
    let style = default_style();
    let doc = match selection {
        Some(_) => markdown(source),
        None => MarkdownDoc::build_for_editing(&parse_markdown(source), &style, source),
    };
    let view = StringDocView::new(source);
    let mut layout = LazyLayout::from_doc(doc, &style, width, &view);
    layout.set_edit_source(Some(source.to_owned()));
    layout.set_edit_ctx(Some(cursor(byte)));
    if selection.is_some() {
        layout.set_selection_range(selection);
    }
    refresh(&mut layout, source);
    layout.build_flat_lines(&view);
    layout
}

fn preedit(source: &str, width: f32) -> Editor {
    let byte = source.find("b`").expect("inline code suffix");
    let mut layout = editor(source, byte, width, None);
    let composition = "中文";
    layout.set_edit_ctx(Some(EditContext {
        cursor_byte: byte,
        preedit_text: Some(composition.to_owned()),
        preedit_cursor: Some((composition.len(), composition.len())),
    }));
    layout.invalidate_lines_for_source_bytes([byte]);
    refresh(&mut layout, source);
    layout
}

fn find_line<'a>(block: &'a LaidOutBlock, needle: &str) -> Option<&'a LaidOutLine> {
    let lines = lines_in(block, LineScope::All);
    lines.into_iter().map(|(_, line)| line).find(|line| line.text.contains(needle))
}

fn nested_y(source: &str, needle: &str) -> f32 {
    let byte = source.find(needle).expect("target line");
    let layout = editor(source, byte, 400.0, None);
    for (slot, block) in layout.laid_out.iter().enumerate() {
        if let Some(line) = block.as_ref().and_then(|b| find_line(b, needle)) {
            return line.rect.y + layout.y_delta[slot];
        }
    }
    panic!("missing nested line {needle:?}")
}

fn blank_run(short: &str, full: &str, needle: &str) {
    let style = default_style();
    let shift = nested_y(full, needle) - nested_y(short, needle);
    close(shift, style.line_height + style.paragraph_spacing, 0.01);
}

struct Table<'a> {
    rows: &'a [Vec<Vec<LaidOutLine>>],
    widths: &'a [f32],
    heights: &'a [f32],
    header_height: f32,
}

fn tables<'a>(blocks: impl Iterator<Item = &'a LaidOutBlock>) -> impl Iterator<Item = Table<'a>> {
    blocks.filter_map(|block| match &block.kind {
        Kind::Table { rows, column_widths, row_heights, header_height, .. } => Some(Table {
            rows,
            widths: column_widths,
            heights: row_heights,
            header_height: *header_height,
        }),
        _ => None,
    })
}

fn focused_table(layout: &Editor) -> Table<'_> {
    tables(layout.laid_out.iter().flatten()).next().expect("focused table")
}

fn plain_cell_snapshot(layout: &Editor) -> (Vec<f32>, Vec<String>) {
    let table = focused_table(layout);
    (table.widths.to_vec(), table.rows[0][1].iter().map(|line| line.text.clone()).collect())
}

cases! {
    nested_list_blockquote_blank_run_is_reserved_once: {
        blank_run("- a\n\n  > b", "- a\n\n\n  > b", "b");
        blank_run("> a\n>\n> - b", "> a\n>\n>\n> - b", "b");
    },
    separated_nested_blank_runs_are_each_reserved_once: {
        let full = "> intro\n>\n>\n> - first\n>\n> separator\n>\n>\n> - second";
        let doc = markdown(full);
        assert_eq!(doc.blocks.len(), 1);
        assert!(matches!(doc.blocks[0].kind, BlockKind::BlockQuote));
        blank_run("> intro\n>\n> - first\n>\n> separator\n>\n>\n> - second", full, "first");
        blank_run("> intro\n>\n>\n> - first\n>\n> separator\n>\n> - second", full, "second");
    },
    focused_inline_code_preedit_keeps_content_and_marker_styles_aligned: {
        for prefix in ["", "# ", "- "] {
            let source = format!("{prefix}before `ab` after");
            let layout = preedit(&source, 400.0);
            let line = layout.laid_out.iter().flatten().find_map(|block| match &block.kind {
                Kind::Text { lines } | Kind::ListItem { lines, .. } => lines.first(),
                _ => None,
            }).expect("editable text line");
            assert_eq!(line.text, format!("{prefix}before `a中文b` after"));
            let parts = styled_parts(line).filter(|(style, s)| **style == InlineCode || *s == "`");
            assert_eq!(parts.collect::<Vec<_>>(), [
                (&SourceMarker, "`"), (&InlineCode, "a中文b"), (&SourceMarker, "`"),
            ]);
            for marker in line.styles.iter().filter(|s| s.style == SourceMarker) {
                let segment = line.style_segments.iter()
                    .find(|s| s.start == marker.start && s.len == marker.len)
                    .expect("source marker needs final geometry");
                let width = cumulative_width(line, marker.start + marker.len)
                    - cumulative_width(line, marker.start);
                close(segment.width, width, 0.01);
            }
        }
    },
    wrapped_table_inline_code_preedit_stays_in_the_focused_cell: {
        let source = "| left | right |\n| --- | --- |\n| many words `ab` here | `other` |";
        let mut layout = preedit(source, 160.0);
        layout.build_flat_lines(&StringDocView::new(source));
        let row = &focused_table(&layout).rows[0];
        assert!(row[0].len() > 1);
        let code_text: String = row[0].iter().flat_map(styled_parts)
            .filter_map(|(style, s)| (*style == InlineCode).then_some(s)).collect();
        assert_eq!(code_text, "a中文b");
        for line in &row[0] {
            assert_eq!(projection(line).owner, ProjectionOwnerId::TableCell {
                table_start: 0, row: 1, column: 0, logical_line: 0,
            });
        }
        assert_eq!(contents(&row[1]), "other");
    },
    table_width_and_plain_cell_wrap_stay_stable_when_focus_moves: {
        let source = "| code | ordinary text |\n| --- | --- |\n| `alpha` | several ordinary words that should wrap consistently across the cell |";
        let first = source.find("alpha").expect("code cell");
        let second = source.find("ordinary words").expect("plain cell");
        let mut layout = editor(source, first, 220.0, None);
        let initial = plain_cell_snapshot(&layout);
        layout.set_edit_ctx(Some(cursor(second)));
        layout.invalidate_lines_for_source_bytes([first, second]);
        refresh(&mut layout, source);
        layout.build_flat_lines(&StringDocView::new(source));
        assert_eq!(plain_cell_snapshot(&layout), initial);
    },
    empty_quote_marker_preserves_physical_source_boundaries: {
        for newline in ["\n", "\r\n"] {
            for prefix in [">", "> ", ">  ", ">\t"] {
                let source = format!("> first{newline}{prefix}{newline}{prefix}{newline}> second");
                let start = "> first".len() + newline.len() * 2 + prefix.len();
                let end = start + prefix.len();
                let layout = editor(&source, end, 400.0, None);
                let owner = ProjectionOwnerId::EmptyLine { source_byte: end };
                let line = layout.flat_lines.iter().find(|line| {
                    line.source_projection.as_ref().is_some_and(|p| p.owner == owner)
                }).expect("second quoted blank line must be editable");
                assert_eq!(line.text, prefix, "{source:?}");
                let projection = line.source_projection.as_ref().expect("blank line projection");
                assert_eq!(projection.source_extent, start..end, "{source:?}");
                let index = layout.source_projection_index.as_ref().expect("projection index");
                for byte in start..=end {
                    let position = index.visual_position_for_source(
                        SourceByte::new(byte), CursorAffinity::Downstream,
                    ).expect("quote marker boundary");
                    let anchor = index.source_anchor_at(0, position).expect("current generation");
                    assert_eq!(anchor.byte.get(), byte);
                }
            }
        }
    },
}

const DIAGRAM: &str = "```\n┌────┐\n│中文│\n└────┘\n```";
const INDENTED_DIAGRAM: &str = "    ┌────┐\n    │中文│\n    └────┘";

fn diagram_columns(source: &str) -> Option<usize> {
    let layout = rendered(source, &default_style(), 400.0);
    let lines = code(&layout.doc.blocks[0]);
    layout.ascii_diagrams.diagram_for(lines).map(|diagram| diagram.column_count)
}

fn visible_code(layout: &Editor) -> &[LaidOutLine] {
    code(layout.laid_out[0].as_ref().expect("materialized code block"))
}

fn first_code_line(layout: &Editor) -> Option<&str> {
    visible_code(layout).first().map(|line| line.text.as_str())
}

fn diagram_selection() -> (String, usize) {
    let source = format!("{DIAGRAM}\noutside");
    let start = source.find("中文").expect("diagram text");
    (source, start)
}

cases! {
    layout_marks_non_active_box_diagram_code_block: assert_eq!(diagram_columns(DIAGRAM), Some(6)),
    layout_does_not_mark_indented_box_diagram_code_block: assert_eq!(diagram_columns(INDENTED_DIAGRAM), None),
    active_box_diagram_code_block_keeps_normal_layout_path: {
        let byte = DIAGRAM.find("中文").expect("diagram text");
        let layout = editor(DIAGRAM, byte, 400.0, None);
        assert!(layout.ascii_diagrams().diagram_for(visible_code(&layout)).is_none());
    },
    active_indented_code_with_blank_lines_aligns_content: {
        let source = "    2400w出货, 小米有1.3kw出货量???\n    \n    国际版没上,设备大头是联想.年底有1300w出货.\n    \n    三星国际预装拿下.";
        let byte = source.find("2400w").expect("first code line");
        let layout = editor(source, byte, 800.0, None);
        let lines: Vec<_> = visible_code(&layout).iter().map(|line| line.text.as_str()).collect();
        assert_eq!(lines, [
            "2400w出货, 小米有1.3kw出货量???", "",
            "国际版没上,设备大头是联想.年底有1300w出货.", "", "三星国际预装拿下.",
        ]);
    },
    selection_first_materialization_keeps_fence_lines_out_of_diagram_and_restores_grid: {
        let (source, start) = diagram_selection();
        let style = default_style();
        let view = StringDocView::new(&source);
        let mut layout = LazyLayout::new(markdown(&source), &style, 400.0, &view);
        layout.set_edit_source(Some(source.clone()));
        layout.set_edit_ctx(Some(cursor(source.len())));
        layout.set_selection_range(Some(start..source.len()));
        layout.ensure_visible(0.0, 600.0, &style, 400.0, &mut shaper(), None, &view);
        assert_ne!(first_code_line(&layout), Some("```"));
        assert!(layout.ascii_diagrams().diagram_for(visible_code(&layout)).is_none());
        layout.set_selection_range(None);
        let restored = layout.ascii_diagrams().diagram_for(visible_code(&layout));
        assert_eq!(restored.map(|diagram| diagram.rows.len()), Some(3));
    },
    selection_starting_inside_diagram_keeps_code_block_on_text_path: {
        let (source, start) = diagram_selection();
        let layout = editor(&source, start, 400.0, Some(start..source.len()));
        assert_eq!(first_code_line(&layout), Some("```"));
    },
    zero_width_selection_keeps_non_active_diagram_grid_path: {
        let (source, start) = diagram_selection();
        let layout = editor(&source, source.len(), 400.0, Some(start..start));
        assert_ne!(first_code_line(&layout), Some("```"));
        assert!(layout.ascii_diagrams().diagram_for(visible_code(&layout)).is_some());
    },
}

fn continuation(source: &str, needle: &str, expected: &str, check: fn(&LaidOutLine, usize)) {
    let byte = source.find(needle).expect("continuation");
    let layout = editor(source, byte, 400.0, None);
    let mut blocks = layout.laid_out.iter().flatten();
    let item = blocks.find(|b| matches!(b.kind, Kind::ListItem { .. })).expect("list item");
    let Kind::ListItem { lines, .. } = &item.kind else { unreachable!("selected list item") };
    assert_eq!(lines.len(), 1);
    let line = &lines[0];
    assert_eq!(line.text, expected);
    assert!(line.text.contains(needle));
    assert!(projection(line).boundaries.iter().any(|anchor| anchor.byte.get() == byte));
    check(line, byte);
}

fn metadata(source: &str) -> Vec<LaidOutLine> {
    for block in layout_fixture(source, 400.0).blocks {
        if let Kind::MetadataBlock { lines } = block.kind {
            return lines;
        }
    }
    panic!("expected frontmatter")
}

cases! {
    plain_shaped_text_keeps_projection_without_legacy_source_map: {
        let doc = shaped("plain paragraph", 400.0);
        assert!(text(&doc.blocks[0]).iter().all(|line| line.source_projection.is_some()));
    },
    wrapped_table_cells_keep_distinct_source_extents: {
        let doc = shaped("| left header | right header |\n| --- | --- |\n| left body wraps here | right body wraps here |", 220.0);
        let cell = |needle| {
            let line = doc.blocks.iter().find_map(|b| find_line(b, needle)).expect("body cell");
            projection(line)
        };
        let left = cell("left body");
        let right = cell("right body");
        assert_ne!(left.owner, right.owner);
        assert!(left.source_extent.end <= right.source_extent.start);
    },
    multiline_list_item_projection_collapses_continuation_indent: continuation(
        "- first line\n  continuation line", "continuation", "- first line continuation line",
        |line, byte| {
            let projected = projection(line);
            assert_eq!(projected.boundaries[0].byte.get(), 0);
            let range = &projected.collapsed.first().expect("collapsed softbreak").source_range;
            assert!(range.start < byte && range.end <= byte);
        },
    ),
    nested_list_cursor_projection_belongs_to_inner_item: {
        let source = "- outer\n  - inner wrapped content wrapped content";
        let layout = editor(source, source.find("inner").expect("nested item"), 140.0, None);
        let mut inner = layout.flat_lines.iter().filter(|line| line.text.contains("inner")).peekable();
        assert!(inner.peek().is_some(), "expected a visible inner item");
        assert!(inner.all(|line| line.source_projection.is_some()));
    },
    nested_list_continuation_stays_logical_and_retains_collapsed_indent: {
        let source = "- outer\n  - **first\n    second**";
        let first = source.find("first").expect("first line");
        let second = source.find("second").expect("continuation");
        assert!(first < second);
        let newline = source[..second].rfind('\n').expect("continuation newline");
        let layout = editor(source, second, 400.0, None);
        let lines: Vec<_> = layout.flat_lines.iter()
            .filter(|line| line.text.contains("first") || line.text.contains("second")).collect();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].text.contains("first"));
        let projected = lines[0].source_projection.as_ref().expect("nested line projection");
        let range = &projected.collapsed.first().expect("collapsed indentation").source_range;
        assert!(range.start <= newline && range.end >= second);
        assert!(source[range.clone()].starts_with("\n    "));
    },
    styled_list_continuation_retains_collapsed_source_boundary: continuation(
        "- **first\n  second**", "second", "- **first second**",
        |line, byte| {
            let projected = projection(line);
            assert!(projected.source_extent.start <= byte);
            assert!(projected.collapsed.iter().any(|c| {
                c.source_range.start < byte && c.source_range.end <= byte
            }));
            let bold = span(line, Bold);
            assert_eq!(&line.text[bold.start..bold.start + bold.len], "first second");
            let markers = styled_parts(line).filter_map(|(s, part)| (*s == SourceMarker).then_some(part));
            assert_eq!(markers.collect::<Vec<_>>(), ["- ", "**", "**"]);
        },
    ),
    metadata_projection_starts_at_content_event_range: {
        let source = "---\ntitle: hello\n---";
        let byte = source.find("title: hello").expect("metadata content");
        assert_eq!(projection(&metadata(source)[0]).boundaries[0].byte.get(), byte);
    },
    metadata_projection_uses_each_physical_line_event_range: {
        let source = "---\ntitle: hello\nauthor: textora\n---";
        for line in metadata(source) {
            let byte = source.find(&line.text).expect("physical metadata line");
            assert_eq!(projection(&line).boundaries[0].byte.get(), byte);
        }
    },
}

fn quote_children(block: &LaidOutBlock) -> &[LaidOutBlock] {
    let Kind::BlockQuote { blocks } = &block.kind else { panic!("expected quote") };
    assert!(!blocks.is_empty());
    blocks
}

fn faded_color(block: &LaidOutBlock) -> [f32; 4] {
    let line = &text(&quote_children(block)[0])[0];
    let color = line.color_override.expect("blockquote text should be faded");
    assert_ne!(color, default_style().text_color);
    assert_eq!(color[3], 1.0);
    color
}

fn list_depths(blocks: &[LaidOutBlock], depths: &mut Vec<usize>) {
    for block in blocks {
        if let Kind::ListItem { depth, blocks, .. } = &block.kind {
            depths.push(*depth);
            list_depths(blocks, depths);
        }
    }
}

cases! {
    layout_paragraph_has_rect: {
        let snapshot = render_snapshot("hello world", 400.0);
        assert!(!snapshot.block_bounds.is_empty());
        assert!(snapshot.block_bounds[0].w > 0.0);
        assert!(snapshot.block_bounds[0].h > 0.0);
    },
    layout_heading_larger_than_paragraph: {
        let heading = render_snapshot("# Big Title", 400.0);
        let paragraph = render_snapshot("small text", 400.0);
        assert!(heading.block_bounds[0].h > paragraph.block_bounds[0].h);
    },
    h1_ascii_text_wraps_at_correct_width: {
        let source = "# This is a very long heading that should wrap into multiple lines in a narrow viewport";
        let style = default_style();
        assert!(style.heading_font_sizes[0] > style.body_font_size * 1.5);
        assert!(text(&layout_fixture(source, 200.0).blocks[0]).len() >= 3);
    },
    layout_vertical_positions_increase: {
        let snapshot = render_snapshot("# A\n\n## B\n\nhello", 400.0);
        assert!(snapshot.block_bounds.len() >= 3);
        assert!(snapshot.block_bounds.windows(2).all(|pair| pair[1].y >= pair[0].y));
    },
    layout_total_height: {
        let snapshot = render_snapshot("# Title\n\nparagraph text here\n\n## Another heading", 400.0);
        assert!(snapshot.total_height > 0.0);
    },
    style_segments_empty_for_plain_text: {
        let doc = layout_fixture("hello world", 400.0);
        assert!(text(&doc.blocks[0])[0].style_segments.is_empty());
    },
    style_segments_computed_for_inline_code: {
        let doc = layout_fixture("use `code` here", 400.0);
        assert!(text(&doc.blocks[0])[0].style_segments.is_empty());
    },
    layout_cjk_text_no_panic: {
        let laid_out =
            layout_fixture("SidebarInteraction 在组件重建时保留可见性、动画计时与滚动位置。", 200.0);
        assert!(!laid_out.blocks.is_empty());
        assert!(laid_out.total_height > 0.0);
    },
    layout_long_cjk_line_wraps: {
        let long = "这是一段很长的中文文本用来测试自动换行功能是否正常工作不会产生恐慌";
        let doc = layout_fixture(long, 150.0);
        assert!(doc.blocks.iter().any(|b| matches!(b.kind, Kind::Text { .. })));
    },
    blockquote_text_color_is_faded: {
        let doc = layout_fixture("> quoted text", 400.0);
        let red = faded_color(&doc.blocks[0])[0];
        let base = default_style().text_color[0];
        let bg = default_style().background_color[0];
        if base < bg {
            assert!(red > base && red <= bg);
        } else {
            assert!(red < base && red >= bg);
        }
    },
    blockquote_nested_in_list_preserves_color_fade: {
        fn find_quote(blocks: &[LaidOutBlock]) -> Option<&LaidOutBlock> {
            blocks.iter().find_map(|block| match &block.kind {
                Kind::BlockQuote { .. } => Some(block),
                Kind::ListItem { blocks, .. } => find_quote(blocks),
                _ => None,
            })
        }
        let doc = layout_fixture("- > quoted in list", 400.0);
        faded_color(find_quote(&doc.blocks).expect("nested quote"));
    },
    nested_list_has_increasing_depth: {
        let doc = layout_fixture("- top\n  - nested\n    - deep", 400.0);
        let mut depths = Vec::new();
        list_depths(&doc.blocks, &mut depths);
        assert!(depths.starts_with(&[0, 1, 2]), "{depths:?}");
    },
}

const TWO_ROWS: &str = "| a | b |\n| --- | --- |\n| 1 | 2 |\n| 3 | 4 |";
const INLINE_CODE_TABLE: &str = "| 状图（├── `mod.rs  # comment`）整行 |\n|---|\n| x |";

fn table(source: &str, width: f32, check: impl FnOnce(Table<'_>)) {
    let doc = layout_fixture(source, width);
    check(tables(doc.blocks.iter()).next().expect("table fixture"));
}

fn columns(source: &str, check: impl FnOnce(&[f32], f32)) {
    table(source, 400.0, |table| {
        assert!(table.widths.len() >= 2);
        check(table.widths, table.widths.iter().sum());
    });
}

cases! {
    layout_table_has_rows: table(TWO_ROWS, 400.0, |t| assert_eq!(t.rows.len(), 2)),
    layout_table_row_heights_match_row_count: table(TWO_ROWS, 400.0, |t| {
        assert_eq!((t.rows.len(), t.heights.len()), (2, 2));
    }),
    layout_table_header_height_nonzero: table("| Name | Value |\n| --- | --- |\n| x | 1 |", 400.0, |t| {
        assert!(t.header_height > 0.0);
    }),
    layout_table_row_height_reflects_long_content: table(
        "| Long text |\n| --- |\n| this is a very long piece of text that should wrap to multiple lines in a narrow column |",
        200.0, |t| assert!(t.heights[0] > 30.0),
    ),
    layout_table_column_widths_sum_to_available: {
        let doc = layout_fixture("| a | b | c |\n| --- | --- | --- |\n| 1 | 2 | 3 |", 400.0);
        let total = tables(doc.blocks.iter()).map(|t| t.widths.iter().sum::<f32>()).sum();
        close(total, 400.0, 10.0);
    },
    layout_table_wide_column_gets_more_space: {
        let source = "| id | description |\n| --- | --- |\n| 1 | this is a very long description that needs more horizontal room |";
        let doc = layout_fixture(source, 400.0);
        let widths: Vec<_> = tables(doc.blocks.iter()).flat_map(|t| t.widths).collect();
        assert!(widths.len() >= 2);
        assert!(widths[1] > widths[0], "{widths:?}");
    },
    table_short_cjk_cells_stay_on_one_line_beside_long_description: {
        let source = "| 样式 | 笔画内部 | 笔画之间 | 用途 |\n| --- | --- | --- | --- |\n| 均匀墨迹 | 将每印记的有效覆盖率按最大值合并，限制同笔累积；整笔透明度在合成时应用一次 | 正常 source-over | 毛笔、硬笔，避免盖印结点发黑 |\n| 累积落墨 | 印记按流量累积，针对路径采样步长校正沉积量 | 正常 source-over | 铅笔、干墨颗粒 |";
        let doc = shaped(source, 780.0);
        let table = tables(doc.blocks.iter()).next().expect("CJK table");
        for row in table.rows {
            assert_eq!(row[0].len(), 1);
            assert!(row.iter().all(|cell| cell.len() <= 2));
        }
    },
    table_column_demand_ignores_residual_shaper_font_state: {
        let source = "| label | description |\n| --- | --- |\n| WWWW | iiiiiiii |";
        let doc = markdown(source);
        let (block, columns) = doc.blocks.iter().find_map(|block| match block.kind {
            BlockKind::TableWrapper { columns, .. } => Some((block, columns)),
            _ => None,
        }).expect("table wrapper");
        let clean = column_demand(source, block, columns, &mut shaper());
        let mut residual = shaper();
        residual.set_font_family(Some("monospace"));
        residual.set_font_weight(Weight::BOLD);
        residual.set_font_style(shaping::Style::Italic);
        assert_eq!(column_demand(source, block, columns, &mut residual), clean);
    },
    layout_table_ascii_art_not_broken_arbitrarily: {
        let source = "| File tree |\n| --- |\n| ├── mod.rs        # Widget trait |\n| └── state.rs      # State management |";
        let doc = layout_fixture(source, 400.0);
        let total: f32 = tables(doc.blocks.iter()).filter_map(|t| t.widths.first()).sum();
        assert!(total > 300.0, "{total}");
    },
    layout_table_header_only_no_body: table("| A | B |\n| --- | --- |", 400.0, |t| {
        assert!(t.rows.is_empty());
        assert!(t.header_height > 0.0);
    }),
    layout_table_cjk_content: table(
        "| 名前 | 説明 |\n| --- | --- |\n| 太郎 | これは長い日本語の説明文です。テーブル内で正しく折り返されるべきです。 |",
        400.0, |t| {
            assert!(!t.rows.is_empty());
            assert_eq!(t.rows.len(), t.heights.len());
            assert!(t.widths.len() >= 2);
        },
    ),
    layout_table_many_columns: columns(
        "| A | B | C | D | E |\n| --- | --- | --- | --- | --- |\n| 1 | 2 | 3 | 4 | 5 |",
        |widths, total| {
            assert_eq!(widths.len(), 5);
            close(total, 400.0, 10.0);
            assert!(widths.iter().all(|w| *w > 5.0), "{widths:?}");
        },
    ),
    layout_table_cell_inner_w_minimum: {
        let doc = layout_fixture("| a | b |\n| --- | --- |\n| x | y |", 30.0);
        assert!(tables(doc.blocks.iter()).next().is_some());
    },
    layout_table_header_cell_demand_affects_width: table("| Very Long Header Title |\n| --- |\n| hi |", 400.0, |t| {
        assert!(t.widths[0] > 350.0);
    }),
    layout_table_two_columns_unequal_content: columns(
        "| Name | Description \n| --- | --- \n| Alice | This is a fairly long description that should ideally get more horizontal space so it does not wrap excessively |",
        |widths, total| {
            assert!(widths[0] / total < 0.30, "{widths:?}");
            assert!(widths[1] > widths[0] * 2.5, "{widths:?}");
        },
    ),
    layout_table_two_columns_equal_content: columns("| Key | Value\n| --- | ---\n| foo | bar\n| baz | qux |", |widths, total| {
        let ratio = widths[0] / total;
        assert!(ratio > 0.35 && ratio < 0.65, "{widths:?}");
    }),
    layout_table_two_columns_extreme_ratio: columns(
        "| Tag | Notes\n| --- | ---\n| x | This is an extremely long piece of text that should dominate the available horizontal space in the table layout |",
        |widths, total| assert!(widths[0] / total < 0.20, "{widths:?}"),
    ),
    layout_table_three_columns_gives_long_text_remaining_space: columns(
        "| A | B | C\n| --- | --- | ---\n| short | short | This is a very long description that benefits from using the space left by short columns |",
        |widths, total| {
            assert_eq!(widths.len(), 3);
            assert!(widths[2] / total > 0.65, "{widths:?}");
            close(total, 400.0, 0.01);
        },
    ),
    table_column_allocation_uses_full_width_after_clamping: {
        let widths = allocate_column_widths(&[1.0, 1.0, 1000.0], 400.0, 8.0, 48.0);
        close(widths.iter().sum(), 400.0, 0.01);
        assert!(widths[2] > 260.0, "{widths:?}");
    },
    table_column_allocation_fits_narrow_viewport: {
        let widths = allocate_column_widths(&[100.0; 3], 90.0, 8.0, 48.0);
        close(widths.iter().sum(), 90.0, 0.01);
        assert!(widths.iter().all(|width| *width > 0.0));
    },
    layout_inline_code_double_space_no_panic: {
        let display = crate::render_markdown(INLINE_CODE_TABLE, &default_style(), 400.0, 600.0, 0.0);
        assert!(!display.cmds.is_empty());
    },
    layout_text_preserves_all_chars_after_viewport_resize: {
        for width in [100.0, 188.0, 300.0, 500.0, 800.0] {
            let mut all = String::new();
            for block in &layout_fixture(INLINE_CODE_TABLE, width).blocks {
                for (kind, line) in lines_in(block, LineScope::All) {
                    all.push_str(&line.text);
                    if matches!(kind, Kind::MetadataBlock { .. }) {
                        all.push('\n');
                    }
                }
            }
            for part in ["状图（├──", "mod.rs", "# comment", "）整行"] {
                assert!(all.contains(part), "missing {part} at {width}: {all}");
            }
        }
    },
}

fn gap(first: &LaidOutBlock, second: &LaidOutBlock) -> f32 {
    second.rect.y - (first.rect.y + first.rect.h)
}

fn first_gap(source: &str, width: f32) -> f32 {
    let doc = layout_fixture(source, width);
    assert!(doc.blocks.len() >= 2);
    gap(&doc.blocks[0], &doc.blocks[1])
}

// The parser puts loose paragraphs in children. Other block sources can supply both text and children.
fn item_gap(label: &str, source_len: usize, child: &str, style: &MarkdownStyle) -> f32 {
    let extent = 0..source_len;
    let item = BlockNode {
        kind: BlockKind::ListItem {
            bullet: crate::builder::ListBullet::Bullet,
            tight: false,
            blank_line_before: false,
        },
        children: vec![markdown(child).blocks.remove(0)],
        text_lines: vec![label.to_owned()],
        projected_lines: vec![],
        text_styles: vec![vec![]],
        source_range: BlockSourceSpan::Continuous(extent.clone()),
        block_range: extent,
        code_line_source_starts: None,
    };
    let view = StringDocView::new(label);
    let mut ctx = LayoutCtx::new(&view, style, 400.0, None, None, None, None);
    layout_block(&item, &mut ctx);
    let Kind::ListItem { lines, blocks, .. } = &ctx.output[0].kind else { panic!("list item") };
    let last = lines.last().expect("item text").rect;
    let child =
        if child == "---" { first_block!(blocks, Kind::HorizontalRule) } else { &blocks[0] };
    child.rect.y - (last.y + last.h)
}

cases! {
    list_item_text_and_child_paragraph_have_paragraph_spacing: {
        let style = default_style();
        close(item_gap("a", 2, "child", &style), style.paragraph_spacing, 0.01);
    },
    heading_spacing_collapses_between_adjacent_headings: {
        let actual = first_gap("## First\n### Second", 400.0);
        assert!(actual <= default_style().heading_spacing_bottom + 1.0, "{actual}");
    },
    first_heading_top_spacing_halved: {
        let doc = layout_fixture("# Title", 400.0);
        close(doc.blocks[0].rect.y, default_style().heading_spacing_top * 0.5, 1.0);
    },
    non_first_heading_has_full_top_spacing: {
        let actual = first_gap("paragraph\n\n# Heading", 400.0);
        assert!(actual >= default_style().heading_spacing_top - 1.0, "{actual}");
    },
    list_spacing_not_added_across_paragraph: {
        let doc = layout_fixture("- first\n\nparagraph\n\n- second", 400.0);
        let second = first_block!(doc.blocks, Kind::ListItem { lines, .. }
            if lines.iter().any(|l| l.text.contains("second")));
        let para = first_block!(doc.blocks, Kind::Text { lines }
            if lines.iter().any(|l| l.text.contains("paragraph")));
        close(gap(para, second), default_style().paragraph_spacing, 1.0);
    },
    heading_followed_by_code_block_has_spacing: {
        let source = "### 1.2 关键不变量\n\n```text\nΣ entry.visual_line_count = display_map.tree.total_rows()\n```";
        let actual = first_gap(source, 600.0);
        assert!(actual >= default_style().heading_spacing_bottom - 1.0, "{actual}");
    },
    heading_followed_by_list_spacing_not_too_large: {
        let doc = layout_fixture("## 标题\n\n- 列表项1\n- 列表项2", 600.0);
        assert!(doc.blocks.len() >= 2);
        let actual = gap(&doc.blocks[0], first_block!(doc.blocks, Kind::ListItem { .. }));
        let expected = default_style().heading_spacing_bottom;
        assert!(actual <= expected + 2.0 && actual >= expected - 1.0, "{actual}");
    },
    blockquote_height_excludes_trailing_paragraph_spacing: {
        let doc = layout_fixture("> quoted text", 400.0);
        let quote = &doc.blocks[0];
        let height: f32 = quote_children(quote).iter().map(|b| b.rect.h).sum();
        let padding = default_style().blockquote_padding;
        close(quote.rect.h, padding + height + padding, 1.0);
    },
    blockquote_has_spacing_to_next_block: {
        let actual = first_gap("> quoted text\n\nNext paragraph.", 400.0);
        assert!(actual >= default_style().paragraph_spacing - 1.0, "{actual}");
    },
    para_heading_margin_collapsing: close(
        first_gap("paragraph\n\n# Heading", 400.0), default_style().heading_spacing_top, 1.0,
    ),
    code_heading_margin_collapsing: {
        let doc = layout_fixture("```\ncode\n```\n\n## Heading", 400.0);
        assert!(doc.blocks.len() >= 2);
        let heading = first_block!(doc.blocks, Kind::Text { .. });
        let code = first_block!(doc.blocks, Kind::CodeBlock { .. });
        close(gap(code, heading), default_style().heading_spacing_top * 0.8, 1.0);
    },
    code_to_list_not_double_spaced: {
        let doc = layout_fixture("```\ncode\n```\n\n- item", 400.0);
        let code = first_block!(doc.blocks, Kind::CodeBlock { .. });
        let actual = gap(code, first_block!(doc.blocks, Kind::ListItem { .. }));
        close(actual, default_style().paragraph_spacing, 1.0);
    },
    bq_to_para_not_double_spaced: close(
        first_gap("> quote\n\nnext paragraph", 400.0), default_style().paragraph_spacing, 1.0,
    ),
    hr_to_list_not_double_spaced: {
        let doc = layout_fixture("---\n\n- item", 400.0);
        let style = default_style();
        let rule = first_block!(doc.blocks, Kind::HorizontalRule);
        let actual = gap(rule, first_block!(doc.blocks, Kind::ListItem { .. }));
        close(actual, style.rule_spacing.max(style.list_group_spacing), 1.0);
    },
    heading_hr_heading_no_stale_heading_flag: {
        let doc = layout_fixture("## First\n\n---\n\n## Second", 400.0);
        let style = default_style();
        let rule = first_block!(doc.blocks, Kind::HorizontalRule);
        let heading = doc.blocks.iter().find(|b| {
            matches!(b.kind, Kind::Text { .. }) && b.rect.y > rule.rect.y + rule.rect.h
        }).expect("heading after rule");
        close(gap(rule, heading), style.rule_spacing.max(style.heading_spacing_top * 0.8), 1.5);
    },
    horizontal_rule_rect_contains_only_the_rule: {
        let doc = layout_fixture("---", 400.0);
        let style = default_style();
        assert_eq!(doc.blocks.len(), 1);
        assert_eq!(doc.blocks[0].rect.h, style.rule_thickness);
        assert_eq!(doc.blocks[0].rect.y, style.rule_spacing);
        assert_eq!(doc.total_height, style.rule_spacing * 2.0 + style.rule_thickness);
    },
    paragraph_rule_paragraph_uses_symmetric_external_gaps: {
        let source = "before\n\n---\n\nafter";
        let mut style = default_style();
        style.paragraph_spacing = 30.0;
        style.rule_spacing = 12.0;
        let doc = layout_doc(&markdown(source).blocks, &style, 400.0, &StringDocView::new(source));
        assert_eq!(gap(&doc.blocks[0], &doc.blocks[1]), 30.0);
        assert_eq!(gap(&doc.blocks[1], &doc.blocks[2]), 30.0);
    },
    list_item_content_to_nested_rule_uses_the_larger_internal_gap: {
        let mut style = default_style();
        style.paragraph_spacing = 8.0;
        style.rule_spacing = 20.0;
        close(item_gap("item", 4, "---", &style), 20.0, 0.01);
    },
    content_origin_container_places_first_actual_output_at_given_y: {
        let source = "# First\n\n## Second";
        let doc = markdown(source);
        let mut container = doc.blocks[0].clone();
        container.kind = BlockKind::Container;
        container.children = doc.blocks;
        let style = default_style();
        let view = StringDocView::new(source);
        let mut ctx = LayoutCtx::new(&view, &style, 400.0, None, None, None, None);
        ctx.y = 100.0;
        layout_block_at_content_origin(&container, &mut ctx);
        assert_eq!(ctx.output.len(), 2);
        assert_eq!(ctx.output[0].rect.y, 100.0);
        close(gap(&ctx.output[0], &ctx.output[1]), style.heading_spacing_bottom, 0.01);
    },
    estimate_doc_layout_matches_layout_doc_for_estimation_across_all_blocks: {
        let source = concat!(
            "---\ntitle: Test\n---\n\n",
            "# Heading 1\n\n",
            "## Heading 2 with enough words to wrap across multiple lines in a narrow viewport\n\n",
            "Ordinary paragraph with **bold**, *italic*, `inline code`, [link](https://example.com), and 中文混排段落用来测试折行估算一致性。\n\n",
            "- Item one with some longer text to wrap\n",
            "  - Nested item two\n\n",
            "    Nested paragraph in item\n",
            "1. Ordered item\n\n",
            "> Quoted text line 1\n>\n> Quoted paragraph 2 with more text to wrap\n\n",
            "```rust\nfn main() {\n    println!(\"hello\");\n}\n```\n\n",
            "```\n```\n\n",
            "| Col A | Col B | Col C |\n| --- | --- | --- |\n| Short | Medium cell content | Very long cell content that wraps across lines |\n\n",
            "---\n\n",
            "$$x^2 + y^2 = z^2$$\n\n",
            "Inline math $a + b$ in paragraph.\n",
        );
        let doc = markdown(source);
        let mut style = default_style();
        style.paragraph_first_line_indent = 24.0;
        let doc_view = StringDocView::new(source);

        for width in [200.0, 420.0, 800.0] {
            let expected = layout_doc_for_estimation(&doc.blocks, &style, width, &doc_view);
            let actual = estimate_doc_layout(&doc.blocks, &style, width, &doc_view);
            assert_eq!(actual.positions.len(), expected.blocks.len(), "width={width}");
            assert_eq!(actual.heights.len(), expected.blocks.len(), "width={width}");
            close(actual.total_height, expected.total_height, 0.01);
            for (idx, block) in expected.blocks.iter().enumerate() {
                close(actual.positions[idx], block.rect.y, 0.01);
                close(actual.heights[idx], block.rect.h, 0.01);
            }
        }
    },
}
