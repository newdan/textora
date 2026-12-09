use super::super::block::{layout_doc, layout_doc_with_shaper};
use super::*;
use crate::builder::{BlockKind, BlockNode, MarkdownDoc, NovelStructure};
use crate::edit::EditContext;
use crate::layout::apply_deltas;
use crate::parser::parse_markdown;
use crate::projection::{
    CursorAffinity::{Downstream, Upstream},
    SourceByte,
};
use crate::test_utils::default_style;
use shaping::Shaper;
use textora_core::document::StringDocView as View;
use ui::core::paint::{DrawCmd, DrawList};

type Layout = LazyLayout<MarkdownDoc>;
const WIDTH: f32 = 400.0;
const HEIGHT: f32 = 600.0;
const EDIT_HEIGHT: f32 = 1400.0;
const RULE: &str = "before\n\n---\n\nafter";
const THREE_HEADINGS: &str = "# A\n\n## B\n\n### C";
const LOOSE_LIST: &str = "- a\n\n\n  b";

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

fn shaper() -> Shaper {
    Shaper::new().expect("layout tests require a shaper")
}

fn document(source: &str) -> MarkdownDoc {
    MarkdownDoc::build(&parse_markdown(source), &default_style())
}

fn estimated(source: &str, width: f32) -> Layout {
    LazyLayout::from_doc(document(source), &default_style(), width, &View::new(source))
}

fn flat(source: &str) -> Layout {
    let mut layout = estimated(source, WIDTH);
    layout.build_flat_lines(&View::new(source));
    layout
}

fn block<S: BlockSource>(layout: &LazyLayout<S>, slot: usize) -> &LaidOutBlock {
    layout.laid_out[slot].as_ref().expect("block must be materialized")
}

fn displayed<S: BlockSource>(layout: &LazyLayout<S>, slot: usize) -> Rect {
    let mut rect = block(layout, slot).rect;
    rect.y += layout.y_delta[slot];
    rect
}

#[track_caller]
fn near(actual: f32, expected: f32, tolerance: f32) {
    assert!((actual - expected).abs() < tolerance, "{actual} vs {expected} (±{tolerance})");
}

fn cursor(cursor_byte: usize) -> EditContext {
    EditContext { cursor_byte, preedit_text: None, preedit_cursor: None }
}

fn editing_source(source: &str) -> Layout {
    let style = default_style();
    let doc = MarkdownDoc::build_for_editing(&parse_markdown(source), &style, source);
    let mut layout = LazyLayout::new(doc, &style, WIDTH, &View::new(source));
    layout.set_edit_source(Some(source.to_owned()));
    layout
}

fn pending(source: &str, byte: usize, generation: u32) -> Layout {
    let mut layout = editing_source(source);
    layout.set_source_generation(generation);
    layout.set_edit_ctx(Some(cursor(byte)));
    layout
}

fn materialize(mut layout: Layout, source: &str) -> Layout {
    let view = View::new(source);
    layout.ensure_all_blocks(&default_style(), WIDTH, None, None, &view);
    layout.build_flat_lines(&view);
    layout
}

fn editing(source: &str, byte: usize, generation: u32) -> Layout {
    materialize(pending(source, byte, generation), source)
}

fn reconcile(previous: Layout, source: &str, byte: usize, generation: u32) -> (Layout, usize) {
    let mut layout = pending(source, byte, generation);
    let reused = layout.reuse_unchanged_blocks_from(previous, 0.0, EDIT_HEIGHT);
    (materialize(layout, source), reused)
}

fn index(layout: &Layout) -> &SourceProjectionIndex {
    layout.source_projection_index.as_ref().expect("layout must publish a projection index")
}

fn equivalent(actual: &Layout, expected: &Layout, source: &str) {
    assert_eq!(actual.total_height, expected.total_height);
    assert_eq!(actual.flat_lines.len(), expected.flat_lines.len());
    for (line, fresh) in actual.flat_lines.iter().zip(&expected.flat_lines) {
        assert_eq!(line.flat_idx, fresh.flat_idx);
        assert_eq!(line.rect, fresh.rect);
        assert_eq!(line.text, fresh.text);
        assert_eq!(line.font_size, fresh.font_size);
        assert_eq!(line.source_projection, fresh.source_projection);
    }
    assert_eq!(index(actual).visual_lines(), index(expected).visual_lines());
    for byte in (0..=source.len()).filter(|byte| source.is_char_boundary(*byte)) {
        for affinity in [Upstream, Downstream] {
            let position = |layout| {
                index(layout)
                    .visual_position_for_source(SourceByte::new(byte), affinity)
                    .map(|pos| (pos.projection_line_idx, pos.grapheme_pos))
            };
            assert_eq!(position(actual), position(expected), "byte {byte} in {source:?}");
        }
    }
}

fn check_edits(steps: &[(&str, usize)], minimum_reuse: usize) {
    let (initial, cursor_byte) = steps[0];
    let mut previous = editing(initial, cursor_byte, 1);
    for (offset, &(source, byte)) in steps.iter().enumerate().skip(1) {
        let generation = u32::try_from(offset + 1).expect("short edit sequence");
        let fresh = editing(source, byte, generation);
        let (next, reused) = reconcile(previous, source, byte, generation);
        assert!(reused >= minimum_reuse, "edit {offset} reused {reused} blocks");
        equivalent(&next, &fresh, source);
        previous = next;
    }
}

fn refresh(layout: &mut Layout, source: &str, shaper: &mut Shaper) {
    let view = View::new(source);
    layout.refresh_precise_range(0.0, EDIT_HEIGHT, &default_style(), shaper, None, &view);
    layout.build_flat_lines(&view);
}

fn text_lines(block: &LaidOutBlock) -> &[LaidOutLine] {
    let LaidOutBlockKind::Text { lines } = &block.kind else {
        panic!("expected a text block");
    };
    lines
}

fn shaped(layout: &Layout, slot: usize) -> Arc<ui::core::text_layout::UiTextLayout> {
    text_lines(block(layout, slot))[0].text_layout.clone().expect("block has been shaped")
}

fn check_refresh(old: &str, new: &str, old_byte: usize, new_byte: usize, retained: Option<usize>) {
    let mut fonts = shaper();
    let mut previous = editing(old, old_byte, 1);
    refresh(&mut previous, old, &mut fonts);
    let unchanged = retained.map(|slot| (slot, shaped(&previous, slot)));
    let (mut next, _) = reconcile(previous, new, new_byte, 2);
    refresh(&mut next, new, &mut fonts);
    let mut fresh = editing(new, new_byte, 2);
    refresh(&mut fresh, new, &mut fonts);
    equivalent(&next, &fresh, new);
    if let Some((slot, original)) = unchanged {
        assert!(Arc::ptr_eq(&original, &shaped(&next, slot)));
    }
}

cases! {
    horizontal_rule_flat_line_retains_atomic_source_range: {
        let start = RULE.find("---").expect("rule marker");
        let layout = editing(RULE, 0, 1);
        let rule = layout.flat_lines.iter()
            .find(|line| line.text.is_empty() && line.source_projection.is_none())
            .expect("atomic rule");
        assert_eq!(rule.atomic_source_range, Some(start..start + 3));
    },
    one_enter_after_rule_marker_collapses_source_marker: {
        for source in ["---\n", "before\n\n---\n", "---\r\n"] {
            let layout = editing(source, source.len(), 1);
            assert!(layout.laid_out.iter().flatten()
                .any(|block| matches!(block.kind, LaidOutBlockKind::HorizontalRule)), "{source:?}");
        }
    },
    active_horizontal_rule_keeps_both_external_paragraph_gaps: {
        let layout = editing(RULE, RULE.find("---").expect("rule marker"), 1);
        let style = default_style();
        assert_eq!(layout.laid_out.len(), 3);
        for slot in 0..2 {
            let gap = displayed(&layout, slot + 1).y - displayed(&layout, slot).bottom();
            near(gap, style.paragraph_spacing.max(style.rule_spacing), 0.01);
        }
    },
    rule_activation_and_neighbor_edits_reconcile_to_fresh_layout: check_edits(&[
        (RULE, 0),
        (RULE, RULE.find("---").expect("rule marker")),
        ("before\n\n---\n\n# after", 0),
        ("before\n\n---\n\n\nafter", 0),
        (RULE, 0),
    ], 0),
    precise_layout_refresh_only_reshapes_the_invalidated_plain_paragraph: {
        let source = "typing here\n\n正文 keeps its shaping";
        let mut fonts = shaper();
        let mut layout = editing(source, 1, 1);
        refresh(&mut layout, source, &mut fonts);
        let [edited, unrelated] = [0, 1].map(|slot| shaped(&layout, slot));
        layout.invalidate_lines_for_source_bytes([1]);
        refresh(&mut layout, source, &mut fonts);
        assert!(!Arc::ptr_eq(&edited, &shaped(&layout, 0)));
        assert!(Arc::ptr_eq(&unrelated, &shaped(&layout, 1)));
    },
    precise_reconciliation_keeps_an_unchanged_paragraph_after_a_source_shift: {
        let tail = format!("\n\n{}\n\nlast", "WWWWWWWW ".repeat(30));
        check_refresh(&format!("first{tail}"), &format!("first edited 你好{tail}"), 1, 1, Some(1));
    },
    precise_reconciliation_respects_leading_whitespace_outside_the_parser_range: {
        let mut style = default_style();
        style.paragraph_first_line_indent = 24.0;
        let mut fonts = shaper();
        let mut check_indent = |layout: &mut Layout, source, expected| {
            let view = View::new(source);
            layout.refresh_precise_range(0.0, 400.0, &style, &mut fonts, None, &view);
            layout.build_flat_lines(&view);
            assert_eq!(layout.flat_lines.last().expect("paragraph line").rect.x, expected);
        };
        let old = "first\n\n正文";
        let new = "first\n\n  正文";
        let mut previous = editing(old, 0, 1);
        check_indent(&mut previous, old, 24.0);
        let (mut next, _) = reconcile(previous, new, 0, 2);
        check_indent(&mut next, new, 0.0);
    },
    precise_reconciliation_keeps_trailing_crlf_projections_current: {
        let old = "<div>hello</div>\n\npara";
        let new = "<div>hello</div>\r\n\npara";
        check_refresh(old, new, old.len(), new.len(), None);
    },
    reconciled_zero_width_paragraphs_match_fresh_layout_through_edits: {
        let byte = "# title\n\nhead\n\n".len();
        check_edits(&[
            "# title\n\nhead\n\n\n---\n\n# tail",
            "# title\n\nhead\n\n\n\n---\n\n# tail",
            "# title\n\nhead\n\n新\n\n\n---\n\n# tail",
            "# title\n\nhead\n\n\n---\n\n# tail",
            "# title\n\nhead\n\n---\n\n# tail",
        ].map(|source| (source, byte)), 1);
    },
    reconciled_layout_reuses_prefix_and_shifted_suffix_equivalently: {
        let old = "# Title\n\nalpha\n\nomega 👩‍💻";
        let new = "# Title\n\nalpha changed\n\nomega 👩‍💻";
        let previous = editing(old, old.find("alpha").expect("paragraph"), 1);
        let byte = new.find("changed").expect("insertion");
        let expected = editing(new, byte, 2);
        let mut next = pending(new, byte, 2);
        assert_eq!(next.reuse_unchanged_blocks_from(previous, 0.0, EDIT_HEIGHT), 2);
        assert_eq!([0, 1, 2].map(|i| next.laid_out[i].is_some()), [true, false, true]);
        assert_eq!(next.reconciled_flat_lines.iter().flatten().map(Vec::len).sum::<usize>(), 2);
        equivalent(&materialize(next, new), &expected, new);
    },
    reconciled_edit_sequence_matches_full_layout_and_projection_index: {
        let steps = [
            ("# Title\n\nalpha 👩‍💻\n\n- item\n\n```rust\ncode\n```\n\n尾声", "alpha"),
            ("# Title\n\nalpha! 👩‍💻\n\n- item\n\n```rust\ncode\n```\n\n尾声", "alpha!"),
            ("# Title\n\nalpha! 👩‍💻\n\ninserted\n\n- item\n\n```rust\ncode\n```\n\n尾声", "inserted"),
            ("# Title\n\nalpha! 👩‍💻\n\ninserted\n\n```rust\ncode\n```\n\n尾声", "inserted"),
            ("# Title\n\nalpha! 👩‍💻\n\ninserted\n\n- first\n- second\n\n```rust\ncode\n```\n\n尾声", "second"),
            ("# Title\n\nalpha! 👩‍💻\n\ninserted\n\n- first\n- second\n\n```rust\ncode edited\n```\n\n尾声", "code edited"),
            ("# Title\n\nalpha! 👩‍💻\n\n- first\n- second\n\n```rust\ncode edited\n```\n\n尾声", "alpha!"),
        ];
        check_edits(&steps.map(|(source, needle)| {
            (source, source.find(needle).expect("fixture contains the cursor target"))
        }), 1);
    },
}

macro_rules! height_delta_cases {
    ($($name:ident: $deltas:expr => $expected:expr),+ $(,)?) => {
        $(
            #[test]
            fn $name() {
                let expected: &[f32] = &$expected;
                let mut positions = vec![0.0; expected.len()];
                apply_deltas(&mut positions, &$deltas);
                assert_eq!(positions, expected);
            }
        )+
    };
}

height_delta_cases! {
    apply_deltas_empty_height_deltas_noop: [] => [0.0; 5],
    apply_deltas_single_block_shifts_subsequent: [(2, 10.0)] => [0.0, 0.0, 0.0, 10.0, 10.0],
    apply_deltas_multiple_blocks_accumulate: [(1, 5.0), (3, 7.0)] => [0.0, 0.0, 5.0, 5.0, 12.0],
    apply_deltas_negative_delta: [(2, -3.0)] => [0.0, 0.0, 0.0, -3.0, -3.0],
    apply_deltas_first_block_shifts_all_others: [(0, 8.0)] => [0.0, 8.0, 8.0],
    apply_deltas_single_element: [(0, 5.0)] => [0.0],
}

#[test]
fn apply_deltas_very_small_delta() {
    let mut offsets = [0.0; 3];
    apply_deltas(&mut offsets, &[(0, 0.001)]);
    assert_eq!(offsets[0], 0.0);
    assert!((offsets[1] - 0.001).abs() < 1e-10);
    assert!((offsets[2] - 0.001).abs() < 1e-10);
}

enum EmptyLineContext {
    Heading,
    Paragraph,
    ListItem,
}

fn check_empty_line(source: &str, before: &str, after: &str, context: EmptyLineContext) {
    let layout = editing(source, source.len(), 1);
    let style = default_style();
    let first = layout
        .flat_lines
        .iter()
        .find(|line| {
            if matches!(context, EmptyLineContext::Heading) {
                line.text.trim_end() == before
            } else {
                line.text == before
            }
        })
        .expect("preceding line");
    let bottom = first.rect.bottom();
    let top =
        layout.flat_lines.iter().find(|line| line.text == after).expect("following line").rect.y;
    let empty = layout.projected_empty_lines.first().expect("editable empty paragraph");
    if matches!(context, EmptyLineContext::Heading) {
        assert_eq!(layout.projected_empty_lines.len(), 1);
        assert!(empty.y_top >= bottom - 0.01);
        assert!(empty.y_top + empty.height <= top + 0.01);
        near(
            top - bottom,
            style.heading_spacing_bottom + style.line_height + style.paragraph_spacing,
            0.01,
        );
    } else if matches!(context, EmptyLineContext::Paragraph) {
        near(empty.y_top, bottom + style.paragraph_spacing, 0.01);
        near(top - bottom, style.paragraph_spacing * 2.0 + style.line_height, 0.01);
    } else {
        near(empty.y_top - bottom, style.paragraph_spacing, 0.01);
    }
    near(top - (empty.y_top + empty.height), style.paragraph_spacing, 0.01);
}

fn diagram_view(source: &str, height: f32) -> (Layout, Shaper) {
    let view = View::new(source);
    let style = default_style();
    let mut layout = LazyLayout::new(document(source), &style, WIDTH, &view);
    let mut fonts = shaper();
    layout.ensure_visible(0.0, height, &style, WIDTH, &mut fonts, None, &view);
    (layout, fonts)
}

cases! {
    lazy_layout_estimation_has_all_blocks: {
        let layout = estimated("# Title\n\nparagraph\n\n## Section\n\n- item\n\n```\ncode\n```", WIDTH);
        assert!(!layout.laid_out.is_empty());
        assert_eq!(layout.precise.len(), layout.laid_out.len());
        assert_eq!(layout.y_delta.len(), layout.laid_out.len());
        assert!(layout.precise.iter().all(|p| !*p));
        assert!(layout.y_delta.iter().all(|&d| d == 0.0));
        assert!(layout.total_height > 0.0);
    },
    trailing_empty_source_lines_are_included_in_total_height: {
        let source = "paragraph\n\n\n";
        let layout = materialize(editing_source(source), source);
        let bottom = layout.projected_empty_lines.iter().map(|line| line.y_top + line.height)
            .max_by(f32::total_cmp).expect("trailing empty lines");
        assert!(layout.total_height >= bottom);
    },
    heading_blank_run_projects_editable_line_inside_real_gap:
        check_empty_line("# T\n\n\npara", "T", "para", EmptyLineContext::Heading),
    blank_run_between_paragraphs_reserves_empty_paragraph_height_and_spacing:
        check_empty_line("a\n\n\nb", "a", "b", EmptyLineContext::Paragraph),
    editable_empty_paragraph_inside_loose_list_keeps_both_boundaries:
        check_empty_line(LOOSE_LIST, "a", "b", EmptyLineContext::ListItem),
    loose_list_item_reserves_empty_paragraph_height_and_spacing: {
        let layout = editing(LOOSE_LIST, LOOSE_LIST.len(), 1);
        let style = default_style();
        let children = layout.laid_out.iter().flatten().find_map(|block| match &block.kind {
            LaidOutBlockKind::ListItem { blocks, .. } if blocks.len() == 3 => Some(blocks),
            _ => None,
        }).expect("two text paragraphs and an explicit empty paragraph");
        let gap = children[2].rect.y - children[0].rect.bottom();
        near(gap, style.paragraph_spacing * 2.0 + style.line_height, 0.01);
    },
    viewport_eviction_discards_ascii_diagram_sidecars_without_mismatching_same_first_row: {
        let filler = "filler line\n".repeat(100);
        let source = format!("```\n┌───┐\n│甲  │\n└───┘\n```\n\n{filler}\n```\n┌───┐\n│乙  │\n└───┘\n```");
        let (mut layout, mut fonts) = diagram_view(&source, 80.0);
        let scroll = (layout.total_height - 80.0).max(0.0);
        let view = View::new(&source);
        layout.ensure_visible(scroll, 80.0, &default_style(), WIDTH, &mut fonts, None, &view);
        let code = layout.laid_out.iter().flatten().find_map(|block| match &block.kind {
            LaidOutBlockKind::CodeBlock { lines, .. }
                if lines.iter().any(|line| line.text.contains('乙')) => Some(lines),
            _ => None,
        }).expect("second diagram after scrolling");
        let diagram = layout.ascii_diagrams().diagram_for(code).expect("second sidecar");
        let row: String = diagram.rows[1].cells.iter().map(|cell| cell.text.as_str()).collect();
        assert_eq!(row, "│乙  │");
        assert_eq!(layout.ascii_diagrams().entry_count(), 1);
    },
    invalidation_discards_ascii_diagram_sidecars_before_relayout: {
        let source = "```\n┌───┐\n│甲  │\n└───┘\n```\n\nparagraph";
        let (mut layout, _) = diagram_view(source, HEIGHT);
        assert_eq!(layout.ascii_diagrams().entry_count(), 1);
        layout.invalidate_lines_for_source_bytes([source.find('甲').expect("diagram label")]);
        assert_eq!(layout.ascii_diagrams().entry_count(), 0);
    },
}

fn precision(
    layout: &mut Layout,
    source: &str,
    scroll: f32,
    fonts: &mut Shaper,
) -> Vec<(usize, f32)> {
    layout.ensure_precise_range(scroll, HEIGHT, &default_style(), fonts, None, &View::new(source))
}

fn rendered_text(source: &str, first_visible: usize) -> String {
    let mut layout = estimated(source, WIDTH);
    let mut fonts = shaper();
    let start = if first_visible == 0 { 0.0 } else { block(&layout, first_visible).rect.y };
    precision(&mut layout, source, start, &mut fonts);
    let scroll = if first_visible == 0 {
        0.0
    } else {
        block(&layout, first_visible - 1).rect.bottom() + 10.0
    };
    let mut draw = DrawList::new();
    let (blocks, offsets) = layout.materialized_blocks();
    crate::render::render_doc_with_offset(
        &blocks,
        &default_style(),
        &mut draw,
        scroll,
        HEIGHT,
        0.0,
        0.0,
        Some(&mut fonts),
        &offsets,
    );
    draw.cmds
        .iter()
        .filter_map(|cmd| match cmd {
            DrawCmd::TextLayout { layout, .. } => Some(layout.text.as_str()),
            _ => None,
        })
        .collect()
}

cases! {
    precision_pass_marks_block_precise: {
        let source = "# Title\n\nparagraph text here\n\n## Another heading";
        let mut layout = estimated(source, WIDTH);
        precision(&mut layout, source, 0.0, &mut shaper());
        assert!(layout.precise[0]);
        assert!(layout.precise.iter().any(|p| *p));
    },
    precision_pass_respects_scroll_offset: {
        let source = "# Block 1\n\n## Block 2\n\n### Block 3\n\nparagraph";
        let mut layout = estimated(source, WIDTH);
        assert!(layout.laid_out.len() >= 3);
        let scroll = block(&layout, 1).rect.y + 10.0;
        precision(&mut layout, source, scroll, &mut shaper());
        assert!(layout.precise.iter().any(|p| *p));
    },
    lazy_layout_e2e_renders_all_text: {
        let source = "# Title\n\nparagraph with **bold**\n\n- list item\n\n```\ncode\n```";
        let text = rendered_text(source, 0);
        for expected in ["Title", "paragraph", "bold", "list item", "code"] {
            assert!(text.contains(expected), "{expected:?} missing from {text:?}");
        }
    },
    lazy_layout_scroll_culling_still_works: {
        let text = rendered_text("# Top\n\n## Middle\n\n### Bottom", 1);
        assert!(!text.contains("Top"));
        assert!(text.contains("Middle") || text.contains("Bottom"));
    },
    lazy_layout_y_delta_propagates_correctly: {
        let layout = estimated(THREE_HEADINGS, WIDTH);
        assert_eq!(&layout.y_delta[..3], &[0.0; 3]);
        near(displayed(&layout, 0).y, block(&layout, 0).rect.y, 0.01);
    },
}

/// 合成的多输出文档块源：一个顶层块展开为多个 LaidOutBlock
/// （根 Container，或意外到达顶层的 TableRow_）。
struct MultiOutputDocSource {
    blocks: Vec<BlockNode>,
}

impl BlockSource for MultiOutputDocSource {
    fn blocks(&self) -> &[BlockNode] {
        &self.blocks
    }

    fn headings(&self) -> &[crate::layout::HeadingEntry] {
        &[]
    }
}

fn multi_output_source(kind: BlockKind, md: &str) -> MultiOutputDocSource {
    let doc = document(md);
    let wrapper = BlockNode {
        kind,
        children: doc.blocks,
        text_lines: vec![],
        projected_lines: vec![],
        text_styles: vec![],
        source_range: crate::builder::BlockSourceSpan::Continuous(0..md.len()),
        block_range: 0..md.len(),
        code_line_source_starts: None,
    };
    MultiOutputDocSource { blocks: vec![wrapper] }
}

enum Pass {
    All,
    Precise,
}

fn check_slots(kind: BlockKind, pass: Pass) {
    let source = "alpha\n\nomega";
    let view = View::new(source);
    let style = default_style();
    let mut layout = LazyLayout::new(multi_output_source(kind, source), &style, WIDTH, &view);
    match pass {
        Pass::All => {
            layout.ensure_all_blocks(&style, WIDTH, None, None, &view);
            assert_eq!(layout.laid_out.len(), 2);
        }
        Pass::Precise => {
            layout.precise_block_at(0, &style, &mut shaper(), None, &view);
            assert!(layout.precise.iter().all(|&p| p));
        }
    }
    for (slot, expected) in ["alpha", "omega"].into_iter().enumerate() {
        let lines = text_lines(block(&layout, slot));
        assert_eq!(lines.iter().map(|line| line.text.as_str()).collect::<String>(), expected);
    }
}

cases! {
    ensure_all_blocks_distributes_multi_output_doc_blocks:
        check_slots(BlockKind::Container, Pass::All),
    precise_block_at_distributes_multi_output_doc_blocks:
        check_slots(BlockKind::Container, Pass::Precise),
    top_level_table_row_expands_without_layout_mismatch:
        check_slots(BlockKind::TableRow_, Pass::All),
}

#[test]
fn precise_multi_output_group_propagates_each_height_delta_once() {
    const NARROW: f32 = 120.0;
    let style = default_style();
    let source = format!("{}\n\nomega", "wide ".repeat(40));
    let group = || multi_output_source(BlockKind::Container, &source);
    let view = View::new(&source);
    let mut layout = LazyLayout::new(group(), &style, NARROW, &view);
    let estimated_height = layout.estimated_heights[0];
    let mut fonts = shaper();
    layout.precise_block_at(0, &style, &mut fonts, None, &view);
    assert!((layout.estimated_heights[0] - estimated_height).abs() > 0.5);
    let reference =
        layout_doc_with_shaper(group().blocks(), &style, NARROW, Some(&mut shaper()), None, &view);
    let second_y = displayed(&layout, 1).y;
    let height = layout.total_height;
    near(second_y, reference.blocks[1].rect.y, 0.01);
    near(height, reference.total_height, 0.01);
    layout.precise_block_at(0, &style, &mut fonts, None, &view);
    near(displayed(&layout, 1).y, second_y, 0.01);
    near(layout.total_height, height, 0.01);
}

#[test]
fn incremental_relayout_matches_one_shot_block_positions() {
    // 逐块内容重排必须保留估计阶段解析的边界，与全文布局落点一致。
    // 覆盖紧凑列表、列表组边界、连续标题和分割线邻接。
    let fixtures = [
        "para\n- a\n- b",
        "- a\n- b\n\npara",
        "para\n\n- a\n\n# H",
        "# H\n\npara\n- x",
        "- a\n\n# H\n\npara",
        "para\n\n---\n\n# H\n\ntail",
        "# A\n# B\n\n> q\n\n```\ncode\n```\n\nend",
    ];
    for source in fixtures {
        let view = View::new(source);
        let style = default_style();
        let reference = layout_doc(document(source).blocks(), &style, WIDTH, &view);
        let mut layout = LazyLayout::new(document(source), &style, WIDTH, &view);
        layout.ensure_all_blocks(&style, WIDTH, None, None, &view);
        assert_eq!(layout.laid_out.len(), reference.blocks.len(), "{source:?}");
        for (slot, expected) in reference.blocks.iter().enumerate() {
            near(displayed(&layout, slot).y, expected.rect.y, 0.01);
        }
        near(layout.total_height, reference.total_height, 0.01);
    }
}

cases! {
    precise_block_at_returns_height_delta: {
        let source = "# Title\n\nparagraph text";
        let mut layout = estimated(source, WIDTH);
        let mut fonts = shaper();
        assert!(!layout.precise[0]);
        for _ in 0..2 {
            layout.precise_block_at(0, &default_style(), &mut fonts, None, &View::new(source));
            assert!(layout.precise[0]);
            assert!(layout.total_height > 0.0);
        }
    },
    precise_block_at_out_of_bounds_returns_zero: {
        let mut layout = estimated("hello", WIDTH);
        let view = View::new("hello");
        let delta = layout.precise_block_at(999, &default_style(), &mut shaper(), None, &view);
        assert_eq!(delta, 0.0);
    },
    lazy_layout_empty_document: {
        let layout = estimated("", WIDTH);
        assert!(layout.laid_out.is_empty());
        assert!(layout.precise.is_empty());
        assert!(layout.y_delta.is_empty());
        assert_eq!(layout.total_height, 0.0);
    },
    ensure_precise_range_twice_no_double_count: {
        let mut layout = estimated(THREE_HEADINGS, WIDTH);
        let mut fonts = shaper();
        precision(&mut layout, THREE_HEADINGS, 0.0, &mut fonts);
        let height = layout.total_height;
        let offsets = layout.y_delta.clone();
        assert!(precision(&mut layout, THREE_HEADINGS, 0.0, &mut fonts).is_empty());
        assert_eq!(layout.total_height, height);
        assert_eq!(layout.y_delta, offsets);
    },
    first_visible_block_idx_with_y_delta: {
        use crate::render::first_visible_block_idx;
        let view = View::new(THREE_HEADINGS);
        let doc = document(THREE_HEADINGS);
        let blocks = layout_doc(doc.blocks(), &default_style(), WIDTH, &view).blocks;
        assert!(blocks.len() >= 3);
        assert_eq!(first_visible_block_idx(&blocks, &[], 0.0), 0);
        let mut offsets = vec![0.0; blocks.len()];
        offsets[1] = 50.0;
        let scroll = blocks[0].rect.bottom() + 1.0;
        let initial = first_visible_block_idx(&blocks, &[], scroll);
        let shifted = first_visible_block_idx(&blocks, &offsets, scroll);
        assert!(initial < blocks.len());
        assert!(shifted < blocks.len());
        assert!(shifted <= initial + 1);
    },
}

const HEADING_CODE: &str = "### 1.2 关键不变量\n\n```text\nΣ entry.visual_line_count\n                          = display_map.tree.total_rows()\n```";

fn heading_layout(source: &str, height: f32, heading: usize) -> Layout {
    let mut layout = estimated(source, 600.0);
    layout.ensure_precise_range(
        0.0,
        height,
        &default_style(),
        &mut shaper(),
        None,
        &View::new(source),
    );
    assert!(layout.laid_out.len() >= heading + 2);
    layout
}

fn check_heading_gap(source: &str, height: f32, heading: usize) {
    let layout = heading_layout(source, height, heading);
    let gap = displayed(&layout, heading + 1).y - displayed(&layout, heading).bottom();
    assert!(gap >= default_style().heading_spacing_bottom - 1.0, "gap {gap}");
}

cases! {
    heading_followed_by_code_block_spacing_after_precision:
        check_heading_gap(HEADING_CODE, HEIGHT, 0),
    large_code_block_then_heading_then_code_block_spacing: {
        let diagram = "line\n".repeat(84);
        let source = format!("```\n{diagram}```\n\n### 1.2 关键不变量\n\n```text\nΣ entry.visual_line_count\n```");
        check_heading_gap(&source, 10000.0, 1);
    },
    precision_block_rect_y_equals_estimation_rect_y: {
        let md = "A long paragraph that might wrap differently with HarfBuzz shaping than with the simple byte-based estimation used during the initial layout pass.\n\nSecond paragraph here.";
        let mut layout = estimated(md, WIDTH);
        let positions = [0, 1].map(|slot| block(&layout, slot).rect.y);
        precision(&mut layout, md, 0.0, &mut shaper());
        // rect.y 保留估算坐标，渲染时才叠加 y_delta。
        for (slot, y) in positions.into_iter().enumerate() {
            near(block(&layout, slot).rect.y, y, 0.5);
        }
    },
    no_overlap_heading_code_block_lines: {
        let layout = heading_layout(HEADING_CODE, HEIGHT, 0);
        let heading = text_lines(block(&layout, 0)).last().expect("heading line");
        let LaidOutBlockKind::CodeBlock { lines, .. } = &block(&layout, 1).kind else {
            panic!("expected code after heading");
        };
        let bottom = heading.rect.bottom() + layout.y_delta[0];
        let gap = lines[0].rect.y + layout.y_delta[1] - bottom;
        let style = default_style();
        assert!(gap >= style.heading_spacing_bottom + style.code_block_padding - 2.0, "gap {gap}");
    },
}

fn joined(layout: &Layout) -> String {
    assert!(!layout.flat_lines.is_empty());
    layout.flat_lines.iter().map(|line| line.text.as_str()).collect::<Vec<_>>().join(" ")
}

cases! {
    flat_lines_update_after_y_delta: {
        let source = "Line 1\nLine 2";
        let mut layout = flat(source);
        let y = layout.flat_lines[0].rect.y;
        layout.y_delta[0] = 10.0;
        layout.build_flat_lines(&View::new(source));
        assert_ne!(layout.flat_lines[0].rect.y, y);
    },
    build_flat_lines_text_block: {
        let layout = flat("Hello world\nSecond line");
        let text = joined(&layout);
        assert!(text.contains("Hello world"));
        assert!(text.contains("Second line"));
        for (i, line) in layout.flat_lines.iter().enumerate() {
            assert_eq!(line.flat_idx, i);
        }
    },
    build_flat_lines_blockquote: {
        let layout = flat("> quoted text\n> second line");
        assert!(!layout.flat_lines.is_empty());
        assert!(layout.flat_lines.iter().any(|line| line.text.contains("quoted text")));
    },
    build_flat_lines_table: {
        let text = joined(&flat("| A | B |\n|---|---|\n| 1 | 2 |"));
        assert!(text.contains('A') || text.contains('B'));
    },
    build_flat_lines_horizontal_rule: {
        let mut layout = flat("---");
        assert_eq!(layout.flat_lines.len(), 1);
        assert_eq!(layout.flat_lines[0].text, "");
        assert_eq!(layout.flat_lines[0].font_size, 14.0);
        layout.set_edit_ctx(Some(cursor(0)));
        layout.validate_editable_projections().expect("non-editable rule");
    },
    build_flat_lines_sorted_by_rect_y: {
        let layout = flat("First\n\nSecond\n\nThird");
        for pair in layout.flat_lines.windows(2) {
            assert!(pair[1].rect.y >= pair[0].rect.y);
        }
    },
    build_flat_lines_empty_doc: flat(""),
    flat_lines_y_within_content_height: {
        let source = "# Title\n\nFirst paragraph.\n\nSecond paragraph.\n\n> Blockquote text\n\n- List item";
        let layout = estimated(source, WIDTH);
        for line in &layout.flat_lines {
            assert!(line.rect.y < layout.total_height + default_style().line_height * 2.0);
        }
    },
    flat_line_y_matches_block_y: {
        let layout = estimated("Hello world", WIDTH);
        assert!(!layout.flat_lines.is_empty());
        assert!(!layout.laid_out.is_empty());
        near(layout.flat_lines[0].rect.y, block(&layout, 0).rect.y, 1.0);
    },
}

#[test]
fn novel_paragraph_spacing_not_doubled() {
    let view = View::new("第一段内容文字。\n\n第二段内容文字。\n");
    let novel = NovelStructure::scan(&view);
    let style = default_style();
    assert_eq!(novel.blocks().len(), 2);
    for paragraph in novel.blocks() {
        assert!(matches!(paragraph.kind, BlockKind::Paragraph));
        assert_eq!(paragraph.lines(&view).len(), 1);
    }
    let full = LazyLayout::from_doc(novel.clone(), &style, WIDTH, &view);
    assert!(full.laid_out.len() >= 2);
    let gap = block(&full, 1).rect.y - block(&full, 0).rect.bottom();
    near(gap, style.paragraph_spacing, 1.0);

    let mut viewport = LazyLayout::new(novel, &style, WIDTH, &view);
    let height = viewport.total_height + 10.0;
    viewport.ensure_visible(0.0, height, &style, WIDTH, &mut shaper(), None, &view);
    viewport.build_flat_lines(&view);
    assert!(viewport.laid_out.len() >= 2);
    let gap = displayed(&viewport, 1).y - displayed(&viewport, 0).bottom();
    near(gap, style.paragraph_spacing, 1.0);
    assert!(gap < style.line_height * 1.2);
}

fn active(source: &str, byte: usize, width: f32) -> Layout {
    let mut layout = estimated(source, width);
    layout.set_edit_source(Some(source.to_string()));
    layout.set_edit_ctx(Some(cursor(byte)));
    precision(&mut layout, source, 0.0, &mut shaper());
    layout.build_flat_lines(&View::new(source));
    layout
}

#[test]
fn every_editable_flat_line_has_projection_after_full_layout() {
    let corpus = [
        "plain paragraph",
        "# wrapped heading wrapped heading wrapped heading",
        "> first\n> second",
        "- first\n  continuation",
        "| a | b |\n| --- | --- |\n| c | d |",
        "```rust\nlet value = 1;\n```",
    ];

    for source in corpus {
        let lazy = active(source, 0, 160.0);
        lazy.validate_editable_projections()
            .unwrap_or_else(|error| panic!("missing projection for {source:?}: {error:?}"));
    }
}

#[test]
fn estimated_soft_wrap_preserves_editable_projections() {
    let source = "a paragraph that is deliberately long enough to require an estimated soft wrap";
    let style = default_style();
    let doc = document(source);
    let view = View::new(source);
    let wrapped = layout_doc_with_shaper(doc.blocks(), &style, 40.0, None, None, &view);
    let mut layout = LazyLayout::new(doc, &style, 40.0, &view);
    layout.laid_out = wrapped.blocks.into_iter().map(Some).collect();
    layout.viewport_range = 0..layout.laid_out.len();
    layout.set_edit_ctx(Some(cursor(0)));
    layout.build_flat_lines(&view);
    assert!(
        layout
            .flat_lines
            .iter()
            .any(|line| line.text.is_empty() && line.source_projection.is_some())
    );
    layout.validate_editable_projections().expect("editable estimated continuations");
}

fn middle_viewport<T>(snapshot: impl FnOnce(&Layout) -> T) -> (Layout, T) {
    let source = "first paragraph\n\nsecond paragraph\n\nthird paragraph";
    let mut layout = active(source, 0, 240.0);
    let before = snapshot(&layout);
    layout.evict_outside(&(1..2));
    layout.viewport_range = 1..2;
    layout.build_flat_lines(&View::new(source));
    (layout, before)
}

#[test]
fn local_viewport_rebuild_retains_stable_projection_identity_and_geometry() {
    let identity = |layout: &Layout| {
        index(layout)
            .visual_lines()
            .iter()
            .map(|line| (line.owner, line.source_extent.clone()))
            .collect::<Vec<_>>()
    };
    let (layout, before) = middle_viewport(identity);
    assert_eq!(identity(&layout), before);
}

#[test]
fn offscreen_projection_remains_addressable_without_a_rendered_line() {
    let (lazy, ()) = middle_viewport(|_| ());

    let index = index(&lazy);
    let offscreen = index
        .visual_position_for_source(SourceByte::new(0), Downstream)
        .expect("the first paragraph remains in the projection index");
    assert_eq!(offscreen.projection_line_idx, ProjectionLineIdx::new(0));
    assert_eq!(lazy.flat_line_for_projection(offscreen.projection_line_idx), None);
    assert_eq!(
        index.source_anchor_at(lazy.source_generation, offscreen),
        Ok(SourceAnchor::downstream(SourceByte::new(0))),
    );

    let rendered = lazy.flat_lines.first().expect("the second paragraph is rendered");
    let rendered_idx = FlatLineIdx::new(rendered.flat_idx);
    let visible = lazy
        .projection_line_for_flat_line(rendered_idx)
        .expect("the visible paragraph has an editable projection");
    assert_ne!(visible, offscreen.projection_line_idx);
    assert_eq!(lazy.flat_line_for_projection(visible), Some(rendered_idx));
}

#[test]
fn atomic_flat_line_has_no_editable_projection() {
    let lazy = active("first paragraph\n\n---\n\nthird paragraph", 0, 240.0);
    let rule = lazy
        .flat_lines
        .iter()
        .find(|line| line.atomic_source_range.is_some())
        .expect("the horizontal rule is rendered as an atomic line");
    assert_eq!(lazy.projection_line_for_flat_line(FlatLineIdx::new(rule.flat_idx)), None);
}

#[test]
fn wrapped_layout_publishes_upstream_and_downstream_positions_at_shared_boundary() {
    let source = "a plain paragraph that is deliberately long enough to wrap several times";
    let layout = active(source, 0, 80.0);
    let index = index(&layout);
    let (slot, pair) = index
        .visual_lines()
        .windows(2)
        .enumerate()
        .find(|(_, pair)| {
            let last = pair[0].boundaries.last().map(|anchor| anchor.byte);
            last.is_some() && last == pair[1].boundaries.first().map(|anchor| anchor.byte)
        })
        .expect("automatic wrap boundary");
    let previous = &pair[0].boundaries;
    let shared = previous.last().expect("preceding boundary").byte;
    let expected = SourceAnchor::downstream(shared);
    assert_eq!(previous.last(), Some(&expected));
    assert_eq!(pair[1].boundaries.first(), Some(&expected));
    for (affinity, line, column) in
        [(Upstream, slot, previous.len() - 1), (Downstream, slot + 1, 0)]
    {
        let position = index.visual_position_for_source(shared, affinity).expect("wrap position");
        assert_eq!(position.projection_line_idx.get(), line);
        assert_eq!(position.grapheme_pos.get(), column);
    }
}

#[test]
#[should_panic(expected = "source projection layout revision must not overflow")]
fn source_projection_revision_does_not_wrap_on_overflow() {
    let mut lazy = active("plain paragraph", 0, 240.0);
    lazy.layout_revision = u64::MAX;

    let _ = lazy.rebuild_source_projection_index();
}

#[test]
fn active_wrapped_heading_gives_every_segment_explicit_projection() {
    let source = "# a heading long enough to wrap across three visual rows";
    let lazy = active(source, 4, 120.0);
    let lines = &lazy.flat_lines;
    assert!(lines.len() >= 3);
    assert!(lines.iter().all(|line| line.source_projection.is_some()));
}

#[test]
fn consecutive_blockquote_projection_jumps_over_second_marker() {
    let source = "> first physical line\n> second physical line";
    let second = source.find("second").expect("fixture must contain second");
    let lazy = active(source, second, 180.0);
    let second_line = lazy
        .flat_lines
        .iter()
        .find(|line| line.text.contains("second"))
        .expect("second text must be visible");
    let projection = second_line.source_projection.as_ref().expect("projection required");
    assert!(projection.boundaries.iter().any(|anchor| anchor.byte.get() == second));
    assert!(!projection.boundaries.iter().any(|anchor| anchor.byte.get() == 0));
}

#[test]
fn nested_blockquote_syntax_gap_has_canonical_projection() {
    let layout = active("> outer\n> > **inner** — continuation", 8, 140.0);
    for byte in 7..14 {
        assert!(
            index(&layout).visual_position_for_source(SourceByte::new(byte), Downstream).is_some(),
            "syntax byte {byte}"
        );
    }
}

fn marker(source: &str, byte: usize, prefix: &str, content: Option<&str>) {
    let layout = active(source, byte, WIDTH);
    let text = &layout.flat_lines.first().expect("marker line").text;
    assert!(text.starts_with(prefix), "{text:?} must start with {prefix:?}");
    if let Some(content) = content {
        assert!(text.contains(content), "{content:?} missing from {text:?}");
    }
}

fn boundaries(line: &FlatLine) -> Vec<usize> {
    line.source_projection
        .as_ref()
        .expect("marker projection")
        .boundaries
        .iter()
        .map(|anchor| anchor.byte.get())
        .collect()
}

fn check_offsets(source: &str, offsets: &[usize]) {
    let layout = active(source, 3, WIDTH);
    let bytes = boundaries(&layout.flat_lines[0]);
    assert!(bytes.len() > source.len(), "missing sentinel: {bytes:?}");
    for &offset in offsets {
        assert_eq!(bytes[offset], offset, "{source:?} at visual offset {offset}");
    }
}

const ORDERED: &str = "1. first\n7. second\n4. third";
const ITEMS: &str = "- first\n- second\n";

fn check_ordered(layout: Layout) {
    let lines: Vec<_> = layout.flat_lines.iter().map(|line| line.text.as_str()).collect();
    assert_eq!(lines, ["first", "7. second", "third"]);
}

cases! {
    heading_active_marker_appears_in_flat_line_text: marker("# Title", 3, "# ", Some("Title")),
    heading_h2_active_marker_text: marker("## Section", 5, "## ", None),
    list_item_active_marker_appears_in_flat_line_text: marker("- item", 3, "- ", Some("item")),
    blockquote_active_marker_appears_in_flat_line_text: marker("> quoted", 5, "> ", Some("quoted")),
    task_list_active_marker_appears_in_flat_line_text: marker("- [ ] todo", 7, "- [ ] ", Some("todo")),
    ordered_list_active_marker: marker("3. item", 4, "3. ", None),
    heading_no_marker_when_cursor_outside_block: {
        let layout = active("# Title\n\nparagraph", 10, WIDTH);
        let text = &layout.flat_lines[0].text;
        assert!(!text.starts_with("# "));
        assert!(text.contains("Title"));
    },
    heading_active_marker_projection_correct: check_offsets("# Title", &[0, 1, 2, 3, 6, 7]),
    list_item_active_marker_projection_correct: check_offsets("- item", &[0, 1, 2, 6]),
    heading_with_inline_bold_active_marker_projection: {
        for (byte, text, expected) in [
            (5, "# **bold**", (0..=10).collect::<Vec<_>>()),
            (1, "# bold", vec![0, 1, 4, 5, 6, 7, 8]),
        ] {
            let layout = active("# **bold**", byte, WIDTH);
            assert_eq!(layout.flat_lines[0].text, text);
            assert_eq!(boundaries(&layout.flat_lines[0]), expected);
        }
    },
    heading_followed_immediately_by_paragraph_does_not_activate_from_next_line: {
        let layout = active("# Title\nparagraph", "# Title\n".len(), WIDTH);
        assert_eq!(layout.flat_lines[0].text, "Title");
    },
    activating_ordered_list_materializes_only_the_current_source_number:
        check_ordered(active(ORDERED, ORDERED.find("second").expect("item"), WIDTH)),
    moving_cursor_into_ordered_list_invalidates_only_the_current_item: {
        let byte = ORDERED.find("second").expect("item");
        let mut layout = estimated(ORDERED, WIDTH);
        layout.set_edit_source(Some(ORDERED.to_owned()));
        layout.set_edit_ctx(Some(cursor(byte)));
        layout.invalidate_lines_for_source_bytes([byte]);
        check_ordered(materialize(layout, ORDERED));
    },
}

#[cfg(feature = "rich-markdown")]
#[test]
fn changing_selection_invalidates_embedded_block_on_enter_and_exit() {
    let source = "before\n\n```mermaid\ngraph TD\nA-->B\n```";
    let mut layout = active(source, 0, WIDTH);
    let diagram_start = source.find("graph TD").expect("diagram source");
    assert!(layout.laid_out.iter().any(Option::is_some));
    layout.set_selection_range(Some(diagram_start..diagram_start + 5));
    assert!(layout.laid_out.iter().any(Option::is_none));
    layout.ensure_all_blocks(&default_style(), WIDTH, None, None, &View::new(source));
    assert!(layout.laid_out.iter().all(Option::is_some));
    layout.set_selection_range(None);
    assert!(layout.laid_out.iter().any(Option::is_none));
}

fn marker_pair(source: &str, outside: usize) -> (Layout, Layout) {
    (active(source, outside, WIDTH), active(source, 3, WIDTH))
}

fn check_marker_position(source: &str, outside_byte: usize, prefix: &str) -> (Layout, Layout) {
    let (outside, inside) = marker_pair(source, outside_byte);
    assert!(!outside.flat_lines[0].text.starts_with(prefix));
    assert!(inside.flat_lines[0].text.starts_with(prefix));
    assert!(outside.laid_out.len() >= 2);
    assert!(inside.laid_out.len() >= 2);
    near(displayed(&outside, 1).y, displayed(&inside, 1).y, 0.5);
    (outside, inside)
}

cases! {
    list_item_y_stable_when_cursor_moves_into_marker: check_marker_position(ITEMS, 10, "- "),
    heading_y_stable_when_cursor_moves_into_marker:
        check_marker_position("# Title\n\nparagraph", 10, "# "),
    blockquote_y_stable_when_cursor_moves_into_marker: {
        let (outside, inside) = check_marker_position("> quoted\n\nparagraph", 12, "> ");
        near(block(&outside, 0).rect.h, block(&inside, 0).rect.h, 0.5);
    },
    list_item_height_stable_when_cursor_moves_into_marker: {
        let (outside, inside) = marker_pair(ITEMS, 10);
        near(block(&outside, 0).rect.h, block(&inside, 0).rect.h, 0.5);
    },
    total_height_stable_when_list_marker_appears: {
        let (outside, inside) = marker_pair(ITEMS, 10);
        near(outside.total_height, inside.total_height, 0.5);
    },
}
