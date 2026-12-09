use std::ops::Range;

use ui::plugin::{EditIntent, EditPlan, EditPolicy, EditRequest, EditSelection};

use crate::builder::MarkdownDoc;
use crate::layout::{LaidOutDoc, layout_doc};
use crate::parser::parse_markdown;
use crate::test_utils::default_style;
use crate::view::MarkdownEditorView;

pub(crate) fn layout_fixture(source: &str, viewport_width: f32) -> LaidOutDoc {
    let style = default_style();
    let markdown = MarkdownDoc::build(&parse_markdown(source), &style);
    let document = textora_core::document::StringDocView::new(source);
    layout_doc(&markdown.blocks, &style, viewport_width, &document)
}

#[derive(Debug, PartialEq)]
pub(crate) struct LayoutSnapshot {
    pub(crate) block_bounds: Vec<ui::Rect>,
    pub(crate) total_height: f32,
}

pub(crate) fn render_snapshot(source: &str, viewport_width: f32) -> LayoutSnapshot {
    let layout = layout_fixture(source, viewport_width);
    LayoutSnapshot {
        block_bounds: layout.blocks.iter().map(|block| block.rect).collect(),
        total_height: layout.total_height,
    }
}

pub(crate) fn source_at_caret(marked: &str) -> (String, usize) {
    let MarkedSource { text, cursor, selection } = MarkedSource::parse(marked);
    assert!(selection.is_none(), "expected a caret in {marked:?}");
    (text, cursor)
}

pub(crate) struct EditCase {
    pub(crate) name: &'static str,
    pub(crate) before: &'static str,
    pub(crate) actions: &'static [EditIntent],
    pub(crate) after: &'static str,
}

impl EditCase {
    pub(crate) fn check(&self) {
        let mut current = MarkedSource::parse(self.before);
        let mut view = MarkdownEditorView::new();
        for (source_generation, intent) in (1..).zip(self.actions) {
            view.set_source(current.text.clone(), source_generation);
            let plan = view.plan_edit(&EditRequest {
                source_generation,
                cursor_byte: current.cursor,
                selection: current.selection,
                intent: intent.clone(),
            });
            let (text, cursor) = apply_single_replacement(&current.text, &plan);
            current = MarkedSource { text, cursor, selection: None };
        }
        assert_eq!(current, MarkedSource::parse(self.after), "{}", self.name);
    }
}

pub(crate) fn apply_single_replacement(source: &str, plan: &EditPlan) -> (String, usize) {
    let EditPlan::Apply(transaction) = plan else {
        panic!("expected a single Apply plan, got {plan:?}");
    };
    assert_eq!(transaction.replacements.len(), 1, "expected one atomic replacement");
    let replacement = &transaction.replacements[0];
    let mut edited = source.to_owned();
    edited.replace_range(replacement.range.clone(), &replacement.text);
    let EditSelection::Caret(cursor) = transaction.selection_after else {
        panic!("expected the edit to end in a caret");
    };
    (edited, cursor)
}

#[derive(Debug, PartialEq, Eq)]
struct MarkedSource {
    text: String,
    cursor: usize,
    selection: Option<Range<usize>>,
}

impl MarkedSource {
    /// `|` marks a caret and `[text]` marks a selection. Escape literal markers with `\`.
    fn parse(marked: &str) -> Self {
        enum Marker {
            Missing,
            SelectionStart(usize),
            Complete { cursor: usize, selection: Option<Range<usize>> },
        }

        let mut marker = Marker::Missing;
        let mut text = String::with_capacity(marked.len());
        let mut chars = marked.chars().peekable();
        while let Some(ch) = chars.next() {
            let byte = text.len();
            marker = match (ch, marker) {
                ('|', Marker::Missing) => Marker::Complete { cursor: byte, selection: None },
                ('[', Marker::Missing) => Marker::SelectionStart(byte),
                (']', Marker::SelectionStart(start)) => {
                    Marker::Complete { cursor: byte, selection: Some(start..byte) }
                }
                ('|' | '[' | ']', _) => panic!("conflicting editor markers in {marked:?}"),
                ('\\', marker) if matches!(chars.peek(), Some('|' | '[' | ']' | '\\')) => {
                    text.extend(chars.next());
                    marker
                }
                (ch, marker) => {
                    text.push(ch);
                    marker
                }
            };
        }
        let Marker::Complete { cursor, selection } = marker else {
            panic!("expected one caret or a complete selection in {marked:?}");
        };
        Self { text, cursor, selection }
    }
}

#[test]
fn fixture_caret_preserves_utf8_byte_offsets_and_literal_markers() {
    assert_eq!(
        MarkedSource::parse(r"# 你好 \|\[标题\]|正文"),
        MarkedSource {
            text: "# 你好 |[标题]正文".into(),
            cursor: "# 你好 |[标题]".len(),
            selection: None
        }
    );
}

#[test]
fn fixture_selection_uses_its_end_as_the_cursor() {
    assert_eq!(
        MarkedSource::parse("前[选中\n内容]后"),
        MarkedSource {
            text: "前选中\n内容后".into(),
            cursor: "前选中\n内容".len(),
            selection: Some("前".len().."前选中\n内容".len()),
        }
    );
}
