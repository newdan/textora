use super::*;
use crate::parser::{
    MarkdownEvent::{Code, Start},
    MarkdownTag::{Table, TableCell, TableRow},
    parse_markdown,
};
use AugmentKind::*;
use textora_core::unicode::grapheme_byte_boundaries;
use ui::plugin::{EditIntent, EditPlan, EditPolicy, EditRequest};

macro_rules! cases {
    ($key:ident; $($name:ident: $before:literal => $after:literal),+ $(,)?) => {
        cases! { $($name: check($key, $before, $after)),+ }
    };
    ($($name:ident: $case:expr),+ $(,)?) => {
        $(#[test] fn $name() { $case; })+
    };
}

// 表格、链接和反斜杠均按原文书写。¦ 标记光标，期望值省略标记时只检查文本。
fn caret(marked: &str) -> (String, usize) {
    let (left, right) = marked.split_once('¦').expect("fixture needs a caret");
    assert!(!right.contains('¦'));
    (format!("{left}{right}"), left.len())
}

#[derive(Clone, Debug)]
enum Action {
    Key(AugmentKind),
    Delete,
}
use Action::Delete;

impl From<AugmentKind> for Action {
    fn from(key: AugmentKind) -> Self {
        Self::Key(key)
    }
}

fn plan(action: impl Into<Action>, source: &str, cursor: usize) -> Option<EditAugmentation> {
    match action.into() {
        Delete => augment_delete_forward(&MarkdownSource::borrowed(source), cursor),
        Action::Key(key) => augment_edit(source, cursor, key),
    }
}

fn apply(source: &str, cursor: usize, edit: &EditAugmentation) -> String {
    let mut output = source.to_owned();
    let range = edit.replace_range.clone().unwrap_or(cursor..cursor);
    output.replace_range(range, edit.insert_text.as_deref().unwrap_or_default());
    output
}

fn run(action: impl Into<Action>, source: &str, cursor: usize) -> (String, EditAugmentation) {
    let action = action.into();
    let edit = plan(action.clone(), source, cursor)
        .unwrap_or_else(|| panic!("expected {action:?} at {cursor} in {source:?}"));
    (apply(source, cursor, &edit), edit)
}

fn step(action: impl Into<Action>, marked: &str) -> (String, EditAugmentation) {
    let (source, cursor) = caret(marked);
    run(action, &source, cursor)
}

fn check(action: impl Into<Action>, before: &str, after: &str) -> EditAugmentation {
    let (output, edit) = step(action, before);
    if after.contains('¦') {
        assert_eq!((output, edit.cursor_byte_after), caret(after), "{before:?}");
    } else {
        assert_eq!(output, after, "{before:?}");
    }
    edit
}

fn edits(action: impl Into<Action>, pairs: &[(&str, &str)]) {
    let action = action.into();
    for &(before, after) in pairs {
        check(action.clone(), before, after);
    }
}

fn paste(rows: &[(&str, &str, &str)]) {
    for &(before, text, after) in rows {
        check(InsertText(text.into()), before, after);
    }
}

fn fallback(action: impl Into<Action>, inputs: &[&str]) {
    let action = action.into();
    for &before in inputs {
        let (source, cursor) = caret(before);
        assert!(plan(action.clone(), &source, cursor).is_none(), "{before:?}");
    }
}

fn guarded(action: impl Into<Action>, inputs: &[&str]) {
    let action = action.into();
    for &before in inputs {
        check(action.clone(), before, before);
    }
}

fn protected(inputs: &[&str]) {
    for &before in inputs {
        assert_eq!(check(Delete, before, before).replace_range, None);
    }
}

fn inserted(before: &str, expected: &str, insertion: &str) {
    assert_eq!(check(Enter, before, expected).insert_text.as_deref(), Some(insertion));
}

fn table_count(source: &str, columns: usize) -> usize {
    parsed_table_count(&MarkdownSource::borrowed(source), columns)
}

fn columns(events: &[MarkdownEvent]) -> Option<usize> {
    events.iter().find_map(|event| match event {
        Start(Table(columns)) => Some(columns.len()),
        _ => None,
    })
}

fn append_row(before: &str, rows: usize) -> String {
    let (output, edit) = step(Tab, before);
    let parsed = parse_markdown(&output);
    assert_eq!(table_count(&output, 2), 1);
    assert_eq!(parsed.events.iter().filter(|e| matches!(e, Start(TableRow))).count(), rows);
    assert!(output[edit.cursor_byte_after..].starts_with(' '));
    output
}

fn selected(source: &str, range: std::ops::Range<usize>, text: &str) -> EditAugmentation {
    augment_selected_text(&MarkdownSource::borrowed(source), range, text, None)
        .expect("selection replacement must be augmented")
}

const TABLE: &str = "| H1 | H2 |\n| --- | --- |\n| A | B |";

fn optional(key: AugmentKind, before: &str) -> String {
    let (source, cursor) = caret(before);
    augment_edit(&source, cursor, key).map(|edit| apply(&source, cursor, &edit)).unwrap_or(source)
}

fn erase(action: impl Into<Action>, source: &str, cursor: usize) -> (String, usize) {
    let action = action.into();
    if let Some(edit) = plan(action.clone(), source, cursor) {
        return (apply(source, cursor, &edit), edit.cursor_byte_after);
    }
    let bounds = grapheme_byte_boundaries(source);
    let at = bounds.binary_search(&cursor).expect("grapheme boundary");
    let index = match action {
        Action::Key(Backspace) => at.checked_sub(1).expect("preceding grapheme"),
        Delete => at,
        _ => panic!("expected deletion"),
    };
    let mut output = source.to_owned();
    output.replace_range(bounds[index]..bounds[index + 1], "");
    (output, bounds[index])
}

fn erased(action: impl Into<Action>, before: &str, after: &str) {
    let (source, cursor) = caret(before);
    let actual = erase(action, &source, cursor);
    if after.contains('¦') {
        assert_eq!(actual, caret(after), "{before:?}");
    } else {
        assert_eq!(actual.0, after, "{before:?}");
    }
}

fn remove_breaks(tokens: &[&str]) {
    for token in tokens {
        let source = format!("before{token}after");
        let start = "before".len();
        let end = start + token.len();
        for (action, cursor) in [(Backspace.into(), end), (Delete, start)] {
            let (output, edit) = run(action, &source, cursor);
            assert_eq!(edit.replace_range, Some(start..end));
            assert_eq!((output, edit.cursor_byte_after), caret("before¦after"));
        }
    }
}

fn parses(count: usize, check: impl FnOnce()) {
    crate::parser::MARKDOWN_PARSE_COUNT.with(|counter| {
        counter.set(0);
        check();
        assert_eq!(counter.get(), count);
    });
}

fn both_endings(check: impl Fn(&str)) {
    for newline in [LF_SEQUENCE, CRLF_SEQUENCE] {
        check(newline);
    }
}

fn editable_paragraph_slots(source: &str) -> Vec<(Vec<usize>, usize)> {
    let parsed = crate::parser::parse_markdown(source);
    let document = crate::builder::MarkdownDoc::build_structure(&parsed);
    let paragraphs = crate::builder::EditableParagraphMap::from_blocks(&document.blocks, source);
    paragraphs
        .runs()
        .iter()
        .flat_map(|run| {
            run.lines[run.hidden_separator_count..]
                .iter()
                .map(|line| (run.owner_path.clone(), line.source_byte))
        })
        .collect()
}

fn slots(marked: &str, suffix: &str, extra: &str, owner: &[usize]) {
    both_endings(|nl| {
        let (source, cursor) = caret(&marked.replace('\n', nl));
        assert_eq!(editable_paragraph_slots(&source), [(owner.to_vec(), cursor)]);
        let mut states = vec![(source, cursor)];
        for count in [2, 3] {
            let (source, cursor) = states.last().expect("preceding state");
            let (output, edit) = run(Enter, source, *cursor);
            let slots = editable_paragraph_slots(&output);
            let expected =
                source.replacen(suffix, &format!("{}{suffix}", extra.replace('\n', nl)), 1);
            assert_eq!(output, expected);
            assert_eq!(slots.len(), count);
            assert_eq!(edit.cursor_byte_after, slots[count - 1].1);
            assert!(slots.iter().all(|(path, _)| path == owner));
            states.push((output, edit.cursor_byte_after));
        }
        for pair in states.windows(2).rev() {
            assert_eq!(erase(Backspace, &pair[1].0, pair[1].1), pair[0]);
        }
    });
}

fn empty_text(pairs: &[(&str, &str)]) {
    both_endings(|nl| {
        for &(before, after) in pairs {
            let before = before.replace('\n', nl);
            let after = after.replace('\n', nl);
            let edit = check(InsertText("新".into()), &before, &after);
            assert_eq!(erase(Backspace, &caret(&after).0, edit.cursor_byte_after), caret(&before));
        }
    });
}

fn reversible(source: &str, cursor: usize, count: usize) {
    if count == 0 {
        return;
    }
    let (output, edit) = run(Enter, source, cursor);
    reversible(&output, edit.cursor_byte_after, count - 1);
    let (restored, back) = run(Backspace, &output, edit.cursor_byte_after);
    assert_eq!((restored.as_str(), back.cursor_byte_after), (source, cursor));
}

fn split_breaks(inputs: &[&str], prefix: &str, expected: &str, interior: usize) {
    for &source in inputs {
        let end = source.find("second").expect("second line");
        let start = prefix.len();
        let width = if source.contains("<br") { 0 } else { interior.min(end - start) };
        let last = start + width;
        for at in (start..=last).chain((last < end).then_some(end)) {
            let (output, edit) = run(Enter, source, at);
            assert_eq!((output, edit.cursor_byte_after), caret(expected), "{source:?} at {at}");
        }
    }
}

fn separator(before: &str, after: &str) {
    let (source, cursor) = caret(before);
    assert!(matches!(
        classify_enter_context(&source, cursor),
        EnterContext::EmptyBlockSeparatorLine
    ));
    let edit = check(Enter, before, after);
    assert_eq!(edit.insert_text.as_deref(), Some("\n"));
    assert_eq!(edit.replace_range, None);
}

const INLINE: &[&str] = &[
    "**left¦ right**",
    "**left *nested¦ text* right**",
    "[left¦ right](https://example.com)",
    "before `code¦ text` after",
];

fn reverse_split(key: AugmentKind, undo: impl Into<Action>, fixtures: &[&str]) {
    let undo = undo.into();
    for &before in fixtures {
        let (source, cursor) = caret(before);
        let (split, edit) = run(key.clone(), &source, cursor);
        let expected =
            if source.starts_with("# ") { cursor } else { reversible_split_point(&source, cursor) };
        let (at, restored) = match undo {
            Delete if source.starts_with("# ") => (cursor, cursor),
            Delete => {
                let point = inline_safe_split_point(&source, expected);
                (point, point)
            }
            _ => (edit.cursor_byte_after, expected),
        };
        let (output, back) = run(undo.clone(), &split, at);
        assert_eq!((output, back.cursor_byte_after), (source, restored));
    }
}

fn literal_newline(before: &str, expected: &str) {
    for key in [Enter, LineBreak] {
        let (output, _) = step(key, before);
        assert_eq!(output, expected);
        assert!(!output.contains("\\\n"));
    }
}

fn indent_tree(before: &str, after: &str, expected: &[(usize, &str)]) {
    use pulldown_cmark::{Event::*, Parser, Tag, TagEnd};
    check(Tab, before, after);
    let mut depth = 0usize;
    let mut items: Vec<(usize, String)> = Vec::new();
    // 子列表或首段结束后，父条目的续段不计入首段文本。
    let mut active = None;
    for event in Parser::new_ext(&caret(after).0, crate::parser::markdown_options()) {
        match (event, active) {
            (Start(Tag::List(_)), _) => {
                active = None;
                depth += 1;
            }
            (End(TagEnd::List(_)), _) => depth -= 1,
            (Start(Tag::Item), _) => {
                active = Some(items.len());
                items.push((depth, String::new()));
            }
            (End(TagEnd::Item), _) => active = None,
            (End(TagEnd::Paragraph), Some(i)) if !items[i].1.is_empty() => active = None,
            (Text(text), Some(i)) => items[i].1.push_str(&text),
            (SoftBreak, Some(i)) if !items[i].1.is_empty() => items[i].1.push(' '),
            _ => {}
        }
    }
    let actual: Vec<_> = items.iter().map(|(level, text)| (*level, text.as_str())).collect();
    assert_eq!(actual, expected);
    check(ShiftTab, after, before);
}

fn preserve(action: impl Into<Action>, source: &str, positions: impl IntoIterator<Item = usize>) {
    let action = action.into();
    for cursor in positions {
        assert_eq!(erase(action.clone(), source, cursor), (source.to_owned(), cursor));
    }
}

fn trailing_slots(before: &str, after: &str, count: usize, owner: &[usize]) {
    both_endings(|nl| {
        let source = before.replace('\n', nl);
        let slots = editable_paragraph_slots(&source);
        assert_eq!(slots.len(), count);
        assert!(slots.iter().all(|(path, _)| path == owner));
        assert_eq!(slots[count - 1].1, source.len());
        let (output, edit) = run(Enter, &source, source.len());
        assert_eq!(output, after.replace('\n', nl));
        let entered = editable_paragraph_slots(&output);
        assert_eq!(entered.len(), count + 1);
        assert_eq!(edit.cursor_byte_after, entered[count].1);
        let (restored, cursor) = erase(Backspace, &output, edit.cursor_byte_after);
        let remaining = editable_paragraph_slots(&restored);
        assert_eq!(remaining.len(), count);
        assert_eq!(cursor, remaining[count - 1].1);
        if !owner.is_empty() {
            assert_eq!((restored, cursor), (source.clone(), source.len()));
        }
    });
}

cases! {
    pipe_header_enter_creates_a_parseable_table_and_places_caret_in_first_body_cell: {
        for (header, width) in [("| 名称 | 说明 | 备注 |", 3), ("| 名称 | 说明 \\| 备注 |", 2), ("| 名称 | `a|b` |", 2)] {
            let (output, edit) = run(Enter, header, header.len());
            let parsed = parse_markdown(&output);
            assert_eq!(columns(&parsed.events), Some(width));
            assert_eq!(parsed.events.iter().filter(|e| matches!(e, Start(TableCell))).count(), width * 2);
            assert!(output.starts_with(&escape_inline_code_pipes(header)));
            if header.contains("`a|b`") {
                assert!(parsed.events.iter().any(|e| matches!(e, Code(text) if text == "a|b")));
            }
            assert!(output[edit.cursor_byte_after..].starts_with(' '));
        }
        for header in ["| 名称 | `a|b` |", "| 名称 | 说明 \\| 备注 |"] {
            assert_eq!(pipe_header_column_count(header), Some(2));
        }
    },
    escaped_pipe_inside_inline_code_keeps_parser_table_columns: {
        let parsed = parse_markdown("| 名称 | `a\\|b` |\n| --- | --- |\n|  |  |");
        assert_eq!(columns(&parsed.events), Some(2));
        let code = parsed.events.iter().find_map(|e| match e {
            Code(text) => Some(text.as_str()),
            _ => None,
        });
        assert_eq!(code, Some("a|b"));
    },
    pipe_header_recognition_requires_unescaped_outer_boundaries: {
        assert_eq!(pipe_header_column_count("| A | B \\"), None);
        assert_eq!(pipe_header_column_count("| `A|B` |"), Some(1));
        assert_eq!(pipe_header_column_count("| `A\\|B` |"), Some(1));
    },
    pipe_header_enter_preserves_adjacent_blocks_and_crlf_newlines: for nl in ["\n", "\r\n"] {
        let (source, cursor) = caret(&format!("before{nl}{nl}| A | B |¦{nl}{nl}after"));
        assert!(has_pipe_header_shape_at_cursor(&source, cursor));
        assert!(matches!(classify_enter_context(&source, cursor), EnterContext::TopLevelParagraphEnd));
        let (output, _) = run(Enter, &source, cursor);
        assert!(output.starts_with("before"));
        assert!(output.ends_with(&format!("{nl}{nl}after")));
        assert!(output.contains(&format!("{nl}| --- | --- |{nl}|  |  |")));
        assert_eq!(table_count(&output, 2), 1);
    },
    pipe_header_enter_preserves_blockquote_and_list_prefixes: for (prefix, indent) in [("> ", "> "), ("- ", "  ")] {
        for (nl, end) in [("\n", ""), ("\r\n", "\r\n")] {
            let header = format!("{prefix}| A | B |");
            let (output, edit) = run(Enter, &format!("{header}{end}"), header.len());
            assert_eq!(output, format!("{header}{nl}{indent}| --- | --- |{nl}{indent}|  |  |{end}"));
            assert_eq!(columns(&parse_markdown(&output).events), Some(2));
            assert_eq!(table_count(&output, 2), 1);
            assert!(output[edit.cursor_byte_after..].starts_with(' '));
        }
    },
    pipe_header_enter_rejects_plain_text_nonterminal_cursor_and_code_contexts: {
        let count = |text: &str| parse_markdown(text).events.iter()
            .filter(|event| matches!(event, Start(Table(_)))).count();
        for marked in ["甲 | 乙¦", "| ¦甲 | 乙 |", "```\n| 甲 | 乙 |¦\n```", "| 甲 | 乙 |\n| --- | --- |\n| x | y |¦"] {
            let (source, _) = caret(marked);
            assert_eq!(count(&optional(Enter, marked)), count(&source));
        }
    },
    pipe_header_enter_adds_table_beside_an_existing_table_with_same_width: {
        let (output, _) = step(Enter, "| 新表 | `a|b` |¦\n\n| 现有 | 表格 |\n| --- | --- |\n| x | y |");
        assert_eq!(table_count(&output, 2), 2);
        assert!(output.starts_with("| 新表 | `a\\|b` |"));
    },
    table_tab_moves_to_next_cell_in_visual_row_order: {
        let source = format!("{TABLE}\n| C | D |");
        let cell = |name: &str| source.find(name).expect("fixture cell");
        for (from, to) in [("H1", "H2"), ("H2", "A"), ("A", "B"), ("B", "C"), ("C", "D")] {
            let (_, edit) = run(Tab, &source, cell(from));
            assert_eq!(edit.cursor_byte_after, cell(to));
            assert!(edit.insert_text.as_deref().unwrap_or_default().is_empty());
        }
    },
    table_shift_tab_moves_to_previous_cell_across_table_rows: {
        let mut view = crate::view::MarkdownEditorView::new();
        view.set_source(TABLE.to_owned(), 1);
        let request = EditRequest {
            source_generation: 1, cursor_byte: TABLE.find('A').expect("body cell"),
            selection: None, intent: EditIntent::Outdent,
        };
        assert!(matches!(view.plan_edit(&request), EditPlan::MoveCursor(_)));
    },
    table_last_cell_tab_appends_a_parseable_row_and_places_caret_in_its_first_cell:
        append_row("| H1 | H2 |\n| --- | --- |\n| A | ¦B |", 2),
    tab_on_header_only_table_appends_the_first_body_row:
        assert!(append_row("| H1 | ¦H2 |\n| :--- | ---: |", 1).contains("| :--- | ---: |")),
    table_text_insertion_escapes_pipes_and_flattens_cell_newlines: {
        let (output, _) = step(InsertText("x|y\nz".into()), "| H1 | H2 |\n| --- | --- |\n| A¦ | B |");
        assert!(output.contains("Ax\\|y z |"));
        assert_eq!(table_count(&output, 2), 1);
    },
    table_header_input_preserves_the_divider_row: {
        let (output, _) = step(InsertText("x|y\r\nz".into()), "| H1¦ | H2 |\n| :--- | ---: |\n| A | B |");
        assert!(output.starts_with("| H1x\\|y z | H2 |\n| :--- | ---: |"));
        assert_eq!(table_count(&output, 2), 1);
    },
    table_paste_replacing_selected_cell_text_flattens_newlines_and_escapes_pipes: {
        let cell = TABLE.find('A').expect("body cell");
        let edit = selected(TABLE, cell..cell + 1, "left|right\nnext");
        let mut output = TABLE.to_owned();
        output.replace_range(cell..cell + 1, edit.insert_text.as_deref().unwrap_or_default());
        assert!(output.contains("left\\|right next"));
        assert_eq!(table_count(&output, 2), 1);
    },
    tab_outside_a_table_uses_the_existing_editor_fallback:
        for key in [Tab, ShiftTab] { fallback(key, &["ordinary paragraph¦"]); },
    code_html_literal_backspace_removes_one_character: {
        erased(Backspace, "```\n<br>¦\n```", "```\n<br\n```");
        erased(Backspace, "`<br>¦`", "`<br`");
        erased(Backspace, "\\<br>¦", "\\<br");
    },
    code_html_literal_delete_removes_one_character: {
        erased(Delete, "```\n¦<br>\n```", "```\nbr>\n```");
        erased(Delete, "`¦<br>`", "`br>`");
        erased(Delete, "\\¦<br>", "\\br>");
    },
    inline_html_break_end_check_keeps_a_bare_closing_bracket_cold: parses(0, || {
        let (source, cursor) = caret("alpha >¦ beta");
        assert_eq!(inline_html_break_ending_at(&MarkdownSource::borrowed(&source), cursor), None);
    }),
    inline_html_break_start_check_keeps_a_bare_opening_bracket_cold: parses(0, || {
        let (source, cursor) = caret("alpha ¦< beta");
        assert_eq!(inline_html_break_starting_at(&MarkdownSource::borrowed(&source), cursor), None);
    }),
    bare_closing_angle_bracket_backspace_keeps_the_source_cold: parses(0, || fallback(Backspace, &["alpha >¦ beta"])),
    inline_html_break_deletion_removes_the_complete_element:
        remove_breaks(&["<br>", "<br/>", "<br />", "<br            />"]),
    regular_text_insertion_skips_document_classification_parse:
        parses(0, || fallback(InsertText("x".into()), &["first¦ paragraph\n\nsecond paragraph"])),
    padded_top_level_empty_paragraph_enter_backspace_preserves_source_and_slots:
        slots("head\n \n¦ \ntail", "tail", "\n", &[]),
    trailing_single_empty_paragraph_enter_accounts_for_new_hidden_separator: trailing_slots("head\n", "head\n\n\n", 1, &[]),
    blockquote_empty_paragraph_enter_backspace_stays_in_owner: slots("> first\n>\n>¦\n> second", "> second", ">\n", &[0]),
    all_empty_blockquote_with_multiple_slots_keeps_navigating_in_its_owner: trailing_slots(">\n>\n>", ">\n>\n>\n>", 3, &[0]),
    list_empty_paragraph_enter_backspace_stays_in_owner: slots("- first\n\n¦\n  second", "  second", "\n", &[0]),
    regular_mid_line_backspace_skips_document_classification_parse:
        parses(0, || fallback(Backspace, &["first¦ paragraph\n\nsecond paragraph"])),
    classification_guards_allow_special_edit_candidates: {
        parses(1, || { step(InsertText("x".into()), "first\n¦\nsecond"); });
        parses(1, || { step(Backspace, "first\n\n中¦\n\nsecond"); });
    },
    parses_supported_list_marker_boundaries: {
        use ListBullet::*;
        for (source, bullet, end) in [
            ("42. item", Ordered(42), 4), ("-\titem", Bullet, 2), ("-   item", Bullet, 4),
            ("10.\titem", Ordered(10), 4), ("- [X] done", TaskList(true), 6),
            ("-   [ ]\titem", TaskList(false), 8), ("+ item", Bullet, 2), ("* item", Bullet, 2),
            ("7)\titem", Ordered(7), 3), ("- [ ] item", TaskList(false), 6),
        ] {
            assert_eq!(parse_list_marker(source, 0), Some((bullet, end)));
        }
        assert_eq!(parse_list_marker("1234567890. item", 0), None);
    },
    list_enter_normalizes_task_markers_without_a_content_separator: for source in ["- [ ]todo", "- [x]done", "- [X]done"] {
        assert_eq!(run(Enter, source, source.len()).1.insert_text.as_deref(), Some("\n- [ ] "));
    },
    enter_after_top_level_horizontal_rule_creates_editable_paragraph:
        for source in ["---", "***", "___", "before\n\n---", "---\n"] {
            let end = source.trim_end().len();
            let (output, edit) = run(Enter, source, end);
            assert_eq!(edit.cursor_byte_after, end + 2);
            assert_eq!(&output[end..end + 2], "\n\n");
        },
}

cases! {
    paragraph_enter_before_soft_break_splits_without_extra_empty_paragraph:
        inserted("first line¦\nsecond line", "first line\n\n¦second line", "\n\n"),
    paragraph_enter_before_crlf_soft_break_splits_without_extra_empty_paragraph:
        inserted("first line¦\r\nsecond line", "first line\r\n\r\n¦second line", "\r\n\r\n"),
    paragraph_enter_at_soft_and_hard_breaks_normalizes_without_extra_empty_paragraphs: {
        const MULTILINE: &str = "不做浏览器插件。\n\n¦PDF阅读能力加强\n新建PDF的推荐模版有问题";
        edits(Enter, &[
            ("不做浏览器插件。¦\nPDF阅读能力加强\n新建PDF的推荐模版有问题", MULTILINE),
            ("不做浏览器插件。\n¦PDF阅读能力加强\n新建PDF的推荐模版有问题", MULTILINE),
        ]);
        split_breaks(&["first \n   second", "first  \nsecond"], "first", "first\n\n¦second", " \n   ".len());
        split_breaks(&["first<br>second", "first<br />second", "first<br>\nsecond"], "first", "first\n\n¦second", 0);
        for gap in ["\n", "  \n", "<br>"] {
            check(Enter, &format!("**first¦{gap}second**"), "**first**\n\n**¦second**");
        }
        check(Enter, "a¦\n\u{3000}\nb", "a\n\n¦\u{3000}\nb");
    },
    list_enter_promotes_html_break_and_double_space_interior_to_sibling_item: split_breaks(
        &["- first<br>second", "- first<br />\n  second", "- first  \n  second"],
        "- first", "- first\n- ¦second", 3,
    ),
    splitting_heading_preserves_following_paragraph: both_endings(|nl| {
        for (before, after) in [
            ("# 前¦半\n后", "# 前\n¦半\n\n后"),
            ("# **前¦半**\n后", "# **前**\n**¦半**\n\n后"),
            ("# 前¦半\n\n后", "# 前\n¦半\n\n后"),
            ("> # 前¦半\n> 后", "> # 前\n> ¦半\n>\n> 后"),
            ("- # 前¦半\n  后", "- # 前\n  ¦半\n\n  后"),
        ] {
            check(Enter, &before.replace('\n', nl), &after.replace('\n', nl));
        }
    }),
    heading_enter_before_single_newline_creates_editable_empty_paragraph:
        inserted("# Heading¦\nparagraph", "# Heading\n\n¦\nparagraph", "\n\n"),
    backspace_at_start_of_space_split_paragraph_restores_original_space: reversible("hello world", "hello ".len(), 1),
    backspace_at_atx_heading_marker_start_is_consumed: {
        let edit = check(Backspace, "previous\n¦# Heading", "previous\n¦# Heading");
        assert_eq!(edit.insert_text.as_deref(), Some(""));
        assert_eq!(edit.replace_range, None);
    },
    enter_then_backspace_restores_plain_paragraph_and_heading_cases:
        for before in ["hello¦", "# he¦llo world", "# Heading¦", "first¦\n\nsecond", "# Heading¦\n\nparagraph"] {
            let (source, cursor) = caret(before);
            reversible(&source, cursor, 1);
        },
    backspace_after_repeated_trailing_enter_removes_only_latest_empty_line: {
        let (output, edit) = step(Enter, "first¦");
        reversible(&output, edit.cursor_byte_after, 1);
    },
    backspace_between_blocks_reverses_three_enters_one_at_a_time:
        both_endings(|nl| reversible(&format!("前段{nl}{nl}后段"), "前段".len(), 3)),
    backspace_in_blank_run_before_atomic_block_keeps_nearest_empty_line: edits(Backspace, &[
        ("前段\n\n\n¦\n---", "前段\n\n¦\n---"), ("# 标题\r\n\r\n\r\n¦\r\n```", "# 标题\r\n\r\n¦\r\n```"),
    ]),
    backspace_on_fenced_code_blank_line_keeps_default_physical_newline_edit: {
        let (source, cursor) = caret("```\nfirst\n\n¦\nsecond\n```");
        assert!(matches!(classify_enter_context(&source, cursor), EnterContext::CodeBlock));
        assert!(augment_edit(&source, cursor, Backspace).is_none());
    },
    backspace_without_preceding_block_removes_only_one_empty_slot: both_endings(|nl| {
        for suffix in ["", "head"] {
            let tail = if suffix.is_empty() { String::new() } else { format!("{nl}head") };
            check(Backspace, &format!("{nl}{nl}¦{tail}"), &format!("{nl}¦{tail}"));
        }
    }),
    list_enter_preserves_marker_style_and_resets_completed_tasks: for (source, suffix) in [
        ("* item", "\n* "), ("+ item", "\n+ "), ("7) item", "\n8) "), ("-\titem", "\n-\t"),
        ("- [x] done", "\n- [ ] "), ("- [ ]\ttodo", "\n- [ ]\t"),
    ] {
        assert_eq!(run(Enter, source, source.len()).1.insert_text.as_deref(), Some(suffix));
    },
    backspace_removes_markers_that_use_whitespace_separators: for source in ["-\t", ">\t", "1.\t", "1.  ", "1. \t"] {
        let (_, edit) = run(Backspace, source, source.len());
        assert_eq!(edit.replace_range, Some(0..source.len()));
        assert_eq!(edit.cursor_byte_after, 0);
    },
    backspace_at_soft_line_start_removes_single_source_newline: {
        let edit = check(Backspace, "first line\n¦second line", "first line¦second line");
        assert_eq!(edit.replace_range, Some("first line".len().."first line\n".len()));
    },
    backspace_keeps_non_hard_break_trailing_characters: edits(Backspace, &[
        ("first \n¦second", "first second"), ("first\\\\\n¦second", "first\\\\second"),
    ]),
    backspace_at_crlf_paragraph_start_removes_complete_boundary: {
        let edit = check(Backspace, "first\r\n\r\n¦second", "first¦second");
        assert_eq!(edit.replace_range, Some("first".len().."first\r\n\r\n".len()));
    },
    backspace_on_crlf_empty_line_removes_complete_newline_sequence: {
        let edit = check(Backspace, "first\r\n¦\r\nsecond", "first¦\r\nsecond");
        assert_eq!(edit.replace_range, Some("first\r\n".len().."first\r\n\r\n".len()));
    },
    insert_text_in_crlf_empty_separator_preserves_block_boundaries:
        check(InsertText("中".into()), "first\r\n¦\r\nsecond", "first\r\n\r\n中¦\r\n\r\nsecond"),
    insert_text_in_leading_empty_lines_preserves_every_slot_and_is_reversible: empty_text(&[
        ("¦\n\nhead", "新¦\n\n\nhead"), ("\n¦\nhead", "\n新¦\n\nhead"),
    ]),
    insert_text_in_each_pure_empty_document_line_preserves_all_lines: empty_text(&[
        ("¦\n\n", "新¦\n\n\n"), ("\n¦\n", "\n新¦\n\n"), ("\n\n¦", "\n\n新¦"),
    ]),
    insert_text_in_each_interblock_empty_slot_preserves_the_complete_run: empty_text(&[
        ("head\n\n¦\n\nfoot", "head\n\n新¦\n\n\nfoot"), ("head\n\n\n¦\nfoot", "head\n\n\n新¦\n\nfoot"),
    ]),
    insert_text_in_first_trailing_empty_line_preserves_every_slot_and_is_reversible: empty_text(&[
        ("head\n\n¦\n\n", "head\n\n新¦\n\n\n"),
    ]),
    inserting_only_newlines_keeps_default_semantics_on_empty_lines: for text in ["\n", "\r\n", "\n\n"] {
        fallback(InsertText(text.into()), &["¦\n\nhead"]);
    },
    filling_an_empty_paragraph_with_multiline_text_preserves_adjacent_blocks: both_endings(|nl| {
        use crate::builder::BlockKind::{ListItem, Paragraph};
        for (paste, suffix) in [
            ("联盟  三方\n\n2500w业绩", "---"), ("新段落\n\n第二段", "原段落"),
            ("新段落\n\n第二段", "原标题\n---"), ("新段落\n\n第二段", "    code"),
            ("新段落\n\n第二段", "2. 原项目\n3. 另一个项目"), ("新段落\n\n第二段", "-"),
            ("新段落\n\n| A | B |", "| --- | --- |\n| 原内容 | 原内容 |"),
        ] {
            let text = paste.replace('\n', nl);
            let source = format!("{nl}{}", suffix.replace('\n', nl));
            let (output, edit) = run(InsertText(text.clone()), &source, 0);
            assert_eq!(output, format!("{text}{nl}{source}"));
            assert_eq!(edit.cursor_byte_after, text.len());
            let before = MarkdownSource::borrowed(&source);
            let after = MarkdownSource::borrowed(&output);
            let original = &before.structure().blocks;
            let blocks = &after.structure().blocks;
            assert_eq!(blocks.len(), original.len() + 2);
            assert!(blocks[..2].iter().all(|block| block.kind == Paragraph));
            for (old, new) in original.iter().zip(&blocks[2..]) {
                match (&old.kind, &new.kind) {
                    (ListItem { bullet, tight, .. }, ListItem { bullet: next, tight: compact, .. }) =>
                        assert_eq!((bullet, tight), (next, compact)),
                    _ => assert_eq!(old.kind, new.kind),
                }
                assert_eq!(&output[new.block_range.clone()], &source[old.block_range.clone()]);
            }
        }
    }),
    filling_an_empty_paragraph_counts_existing_and_pasted_line_breaks: paste(&[
        ("¦\n---", "A\nB\n", "A\nB¦\n\n---"), ("¦\n---", "A\nB\n \t", "A\nB¦\n \t\n---"),
        ("¦\r\n---", "A\nB\n", "A\nB¦\n\r\n---"), ("¦\n\n---", "A\nB", "A\nB¦\n\n\n---"),
        ("¦\n\n---", "A\nB\n", "A\nB\n\n¦\n---"),
        ("before\n¦\n---", "\nA\nB", "before\n\nA\nB¦\n\n---"),
        ("before\n\n¦", "A\nB", "before\n\nA\nB¦"),
    ]),
    list_enter_in_crlf_document_continues_with_crlf: inserted("- first¦\r\n- second", "- first\r\n- \r\n- second", "\r\n- "),
    indented_blockquote_enter_preserves_indent_and_marker: inserted("  > quote¦", "  > quote\n  > ", "\n  > "),
    nested_blockquote_enter_preserves_complete_marker_prefix: inserted("> > quote¦", "> > quote\n> > ", "\n> > "),
    backspace_after_non_text_block_uses_existing_specialized_or_fallback_behavior:
        fallback(Backspace, &["---\n\n¦paragraph", "```\ncode\n```\n\n¦paragraph"]),
    pulldown_cmark_emits_heading_event_for_setext_heading: {
        use pulldown_cmark::{Event, Parser, Tag};
        let source = "Title\n===\n";
        let ranges: Vec<_> = Parser::new_ext(source, pulldown_cmark::Options::all())
            .into_offset_iter().filter_map(|(event, range)| {
                matches!(event, Event::Start(Tag::Heading { .. })).then_some(range)
            }).collect();
        assert_eq!(ranges.len(), 1);
        assert!(!source[ranges[0].start..].starts_with('#'));
    },
    setext_heading_is_classified_as_setext_not_atx: {
        let source = "Title\n===";
        for cursor in ["Title".len(), source.len()] {
            assert!(matches!(classify_enter_context(source, cursor),
                EnterContext::SetextHeading { underline_end, .. } if underline_end == source.len()));
        }
    },
    definition_list_is_classified_the_way_the_renderer_lays_it_out: {
        let source = "term\n: definition";
        assert!(matches!(classify_enter_context(source, source.len()), EnterContext::TopLevelParagraphEnd));
    },
    indented_code_block_enter_continues_the_current_line_indent:
        inserted("    let x = 1;¦", "    let x = 1;\n    ¦", "\n    "),
    indented_code_block_enter_preserves_tab_indent:
        assert_eq!(step(Enter, "\tlet x = 1;¦").1.insert_text.as_deref(), Some("\n\t")),
    indented_code_block_blank_line_inherits_nearest_code_indent: {
        let (output, edit) = step(Enter, "    first\n¦\n    second");
        assert_eq!(edit.insert_text.as_deref(), Some("\n    "));
        assert!(augment_edit(&output, edit.cursor_byte_after, InsertText("y".into())).is_none());
    },
    fenced_code_block_enter_still_uses_the_default_plan: fallback(Enter, &["```\nlet x = 1;¦\n```"]),
    table_enter_moves_to_the_next_cell_content_start: {
        let edit = check(Enter, "| ¦a |\n|---|\n| b |", "| a |\n|---|\n| ¦b |");
        assert_eq!(edit.replace_range, None);
        assert_eq!(edit.insert_text.as_deref(), Some(""));
    },
    backspace_merging_paragraph_into_unmergeable_leaf_block_is_noop: guarded(Backspace, &[
        "```\ncode\n```\n¦paragraph", "    code\n¦paragraph", "---\n¦paragraph", "Title\n===\n¦paragraph",
    ]),
    backspace_guard_for_leaf_block_boundary_preserves_crlf_source: guarded(Backspace, &["```\r\ncode\r\n```\r\n¦paragraph"]),
    backspace_across_blank_line_before_leaf_block_keeps_default_fallback: fallback(Backspace, &[
        "```\ncode\n```\n\n¦paragraph", "    code\n\n¦paragraph", "---\n\n¦paragraph",
    ]),
    backspace_at_paragraph_start_after_blockquote_merges_with_explicit_marker: for marker in ["> ", "> > ", "  > "] {
        check(Backspace, &format!("{marker}quote\n\n¦paragraph"), &format!("{marker}quote\n{marker}¦paragraph"));
    },
    backspace_at_paragraph_start_after_list_item_merges_as_continuation_line:
        for (item, indent) in [
            ("- item", "  "), ("1. item", "   "), ("- [x] done", "      "), ("- outer\n  - inner", "    "),
        ] {
            check(Backspace, &format!("{item}\n\n¦paragraph"), &format!("{item}\n{indent}¦paragraph"));
        },
    backspace_merging_into_blockquote_or_list_preserves_crlf_line_endings: edits(Backspace, &[
        ("> quote\r\n\r\n¦paragraph", "> quote\r\n> ¦paragraph"),
        ("- item\r\n\r\n¦paragraph", "- item\r\n  ¦paragraph"),
    ]),
    deleting_last_interblock_paragraph_grapheme_restores_one_editable_blank_line:
        assert!(check(Backspace, "first\n\n中¦\n\nsecond", "first\n\n¦\nsecond").replace_range.is_some()),
    deleting_last_interblock_paragraph_grapheme_preserves_crlf_boundaries:
        assert!(check(Backspace, "first\r\n\r\n中¦\r\n\r\nsecond", "first\r\n\r\n¦\r\nsecond").replace_range.is_some()),
    enter_on_blank_line_between_loose_list_items_inserts_plain_newline: {
        assert!(matches!(classify_enter_context("- a\n\n- b", "- a".len()), EnterContext::ListItem { .. }));
        separator("- a\n¦\n- b", "- a\n\n¦\n- b");
    },
    enter_on_blank_line_after_code_block_inserts_plain_newline:
        separator("```\ncode\n```\n¦\npara", "```\ncode\n```\n\n¦\npara"),
    hard_break_continuation_keeps_multiline_input_inside_the_quote: both_endings(|nl| {
        check(
            InsertText(format!("新{nl}续")),
            &format!("> 前\\{nl}> ¦{nl}后"),
            &format!("> 前\\{nl}> 新{nl}> 续¦{nl}{nl}后"),
        );
    }),
    literal_break_spelling_before_an_independent_block_keeps_the_boundary: both_endings(|nl| {
        for first in ["前", "> 前", "- 前"] {
            for spelling in ["\\", "  "] {
                let suffix = format!("{nl}# 后");
                let before = format!("{first}¦{spelling}{suffix}");
                let (entered, _) = step(Enter, &before);
                assert!(entered.ends_with(&suffix), "{before:?} → {entered:?}");
            }
        }
    }),
    container_enter_preserves_the_entire_following_block: both_endings(|nl| {
        for (first, marker) in [
            ("> first", "> "), ("> > first", "> > "), ("- > first", "  > "),
            ("- first", "- "), ("1. first", "2. "), ("- [x] first", "- [ ] "), ("> - first", "> - "),
        ] {
            for following in ["# second", "---\nsecond", "```rust\nsecond\n```", "  # second", "\nsecond"] {
                let suffix = format!("{nl}{}", following.replace('\n', nl));
                check(Enter, &format!("{first}¦{suffix}"), &format!("{first}{nl}{marker}¦{suffix}"));
            }
        }
    }),
    list_enter_reuses_one_spare_empty_line_and_keeps_the_separator: both_endings(|nl| {
        for (first, marker) in [("- first", "- "), ("1. first", "2. "), ("- [x] first", "- [ ] ")] {
            for following in ["---", "second", "# second"] {
                let suffix = format!("{nl}{nl}{following}");
                check(Enter, &format!("{first}¦{nl}{suffix}"), &format!("{first}{nl}{marker}¦{suffix}"));
            }
        }
    }),
    list_enter_before_blank_separator_preserves_source_for_each_marker: both_endings(|nl| {
        for space in ["", " ", "\t"] {
            for (first, marker) in [("- first", "- "), ("3. first", "4. "), ("- [x] first", "- [ ] ")] {
                let suffix = format!("{nl}{space}{nl}  following");
                check(Enter, &format!("{first}¦{suffix}"), &format!("{first}{nl}{marker}¦{suffix}"));
            }
        }
    }),
    list_enter_before_even_backslashes_does_not_treat_them_as_hard_break: {
        let (output, _) = step(Enter, "- first¦\\\\\n  second");
        assert_ne!(output, "- first\n- second");
        assert!(output.contains('\\'));
    },
    backspace_does_not_join_hard_break_across_a_new_list_item:
        assert_ne!(optional(Backspace, "- first\\\n- ¦second"), "- firstsecond"),
    backspace_does_not_strip_a_new_nested_container_after_a_hard_break:
        for before in ["plain\\\n> ¦quote", "- item\\\n  > ¦quote"] {
            assert!(optional(Backspace, before).contains('>'));
        },
    quote_enter_at_inline_breaks_and_paragraph_ends_preserves_quote_semantics: {
        split_breaks(&["> first<br>> second", "> first<br>\n> second", "> first  \n> second"],
            "> first", "> first\n>\n> ¦second", 2);
        check(Enter, "> > a¦\n> > b", "> > a\n> >\n> > ¦b");
        check(Enter, "> first¦\n>\n> second", "> first\n> \n>\n> second");
        check(Enter, "> first¦\n> - item", "> first\n> \n> - item");
    },
}

cases! { Enter;
    enter_at_double_space_hard_break_promotes_it_to_a_block_boundary: "first¦  \nsecond" => "first\n\n¦second",
    enter_at_backslash_hard_break_promotes_it_to_a_block_boundary: "first¦\\\nsecond" => "first\n\n¦second",
    enter_at_odd_backslash_hard_break_preserves_escaped_backslashes: "first¦\\\\\\\nsecond" => "first\\\\\n\n¦second",
    enter_at_crlf_hard_break_keeps_crlf_line_endings: "first¦  \r\nsecond" => "first\r\n\r\n¦second",
    enter_before_even_backslashes_keeps_soft_break_semantics: "first¦\\\\\nsecond" => "first\n\n\\\\\nsecond",
    empty_list_enter_in_crlf_document_preserves_following_newline: "- ¦\r\nnext" => "¦\r\nnext",
    empty_blockquote_enter_in_crlf_document_exits_quote: "> ¦\r\nnext" => "¦\r\nnext",
    setext_heading_enter_creates_editable_paragraph_after_the_underline: "Title¦\n=====\npara" => "Title\n=====\n\n¦\npara",
    setext_heading_enter_from_the_underline_line_appends_after_it: "Title\n-----¦\npara" => "Title\n-----\n\n¦\npara",
    setext_heading_enter_at_document_end_preserves_existing_empty_paragraph: "Title¦\n=====\n" => "Title\n=====\n\n¦\n",
    table_enter_into_an_empty_cell_stops_at_the_cell_end: "| ¦a |\n|---|\n|   |" => "| a |\n|---|\n|   ¦|",
    list_enter_at_backslash_hard_break_promotes_it_to_a_new_item: "- first¦\\\n  second" => "- first\n- ¦second",
    list_enter_at_odd_backslash_hard_break_preserves_escaped_backslashes:
        "- first¦\\\\\\\n  second" => "- first\\\\\n- second",
    list_enter_at_double_space_hard_break_promotes_it_to_a_new_item: "- first¦  \n  second" => "- first\n- second",
    quote_enter_at_backslash_hard_break_splits_into_two_paragraphs: "> first¦\\\n> second" => "> first\n>\n> ¦second",
    quote_enter_at_crlf_hard_break_keeps_crlf_line_endings: "> first¦\\\r\n> second" => "> first\r\n>\r\n> ¦second",
    list_enter_at_lazy_continuation_newline_becomes_a_new_item: "- item¦\npara" => "- item\n- ¦para",
    list_enter_after_lazy_continuation_newline_prefixes_the_following_line: "- item\n¦para" => "- item\n- ¦para",
    quote_enter_at_lazy_continuation_newline_splits_into_two_quote_paragraphs: "> first¦\nsecond" => "> first\n>\n> ¦second",
    quote_enter_between_explicit_lines_splits_into_two_quote_paragraphs: "> first¦\n> second" => "> first\n>\n> ¦second",
    paragraph_enter_before_a_single_space_preserves_a_reversible_separator: "left¦ right" => "left \n\n¦right",
    paragraph_enter_after_a_single_space_preserves_a_reversible_separator: "left ¦right" => "left \n\nright",
    heading_enter_before_a_single_space_preserves_a_reversible_separator: "# left¦ right" => "# left \nright",
    paragraph_enter_inside_bold_closes_and_reopens_the_inline_element: "**left¦ right**" => "**left** \n\n**¦right**",
    paragraph_enter_inside_nested_inline_elements_preserves_marker_order:
        "**left *nested¦ text* right**" => "**left *nested*** \n\n***text* right**",
    paragraph_enter_inside_link_duplicates_the_link_wrapper:
        "[left¦ right](https://example.com)" => "[left](https://example.com) \n\n[right](https://example.com)",
    paragraph_enter_inside_inline_code_duplicates_the_code_delimiters:
        "before `code¦ text` after" => "before `code` \n\n`text` after",
    paragraph_enter_in_the_middle_of_a_word_keeps_letters_together: "le¦ft right" => "le\n\nft right",
    table_enter_on_the_last_row_appends_a_new_row: "| a |\n|---|\n| ¦b |" => "| a |\n|---|\n| b |\n| ¦ |",
    table_enter_on_a_multi_column_last_row_copies_column_count:
        "| a | b |\n|---|---|\n| ¦c | d |" => "| a | b |\n|---|---|\n| c | d |\n|  |  |",
    table_enter_on_an_empty_last_body_row_exits_the_table: "| a |\n|---|\n| ¦ |" => "| a |\n|---|\n\n¦",
    table_enter_on_the_header_without_a_body_appends_a_body_row: "| ¦a |\n|---|" => "| a |\n|---|\n|  |",
    list_enter_at_indented_lazy_continuation_consumes_the_old_indent: "- item¦\n  continuation" => "- item\n- continuation",
    blockquote_enter_at_indented_lazy_continuation_consumes_the_old_indent: "> first¦\n  second" => "> first\n>\n> second",
    heading_enter_inside_blockquote_preserves_the_quote_container: "> # left¦ right" => "> # left \n> right",
    heading_enter_inside_list_preserves_the_list_item_container: "- # left¦ right" => "- # left \n  right",
    blockquote_inside_list_takes_precedence_over_the_outer_item: "- > left¦ right" => "- > left \n  >\n  > right",
    table_row_insert_inside_blockquote_preserves_the_quote_prefix:
        "> | a |\n> |---|\n> | ¦b |" => "> | a |\n> |---|\n> | b |\n> |  |",
    table_inside_list_takes_precedence_and_preserves_item_indent:
        "- table\n\n  | a |\n  |---|\n  | ¦b |" => "- table\n\n  | a |\n  |---|\n  | b |\n  |  |",
    list_enter_preserves_multi_space_marker_separator: "-   left¦ right" => "-   left \n-   right",
    blockquote_lazy_continuation_mid_line_enter_splits_inside_quote: "> hello\nwor¦ld" => "> hello\nwor\n>\n> ¦ld",
    blockquote_nested_list_continuation_preserves_list_indent:
        "> - para 1\n>\n>   para 2¦" => "> - para 1\n>\n>   para 2\n> - ¦",
}

cases! { Backspace;
    backspace_at_paragraph_start_after_heading_joins_heading: "# Heading\n\n¦paragraph" => "# Heading¦paragraph",
    backspace_after_backslash_hard_break_removes_the_marker: "first\\\n¦second" => "first¦second",
    backspace_after_double_space_hard_break_removes_the_marker: "first  \n¦second" => "first¦second",
    backspace_after_crlf_hard_break_removes_the_complete_boundary: "first  \r\n¦second" => "first¦second",
    backspace_after_odd_backslash_hard_break_preserves_escaped_backslashes: "first\\\\\\\n¦second" => "first\\\\¦second",
    list_backspace_after_backslash_hard_break_joins_visual_lines: "- first\\\n  ¦second" => "- first¦second",
    list_backspace_after_double_space_hard_break_joins_visual_lines: "- first  \n  ¦second" => "- firstsecond",
    quote_backspace_after_backslash_hard_break_joins_visual_lines: "> first\\\n> ¦second" => "> first¦second",
    quote_backspace_after_crlf_hard_break_removes_the_complete_boundary: "> first\\\r\n> ¦second" => "> firstsecond",
    backspace_joins_a_hard_break_when_the_nested_container_path_matches: "- > first\\\n  > ¦second" => "- > firstsecond",
    paragraph_backspace_into_tabbed_list_aligns_to_content_column: "-\titem\n\n¦paragraph" => "-\titem\n    paragraph",
}

cases! {
    line_break_preserves_the_word_separator_and_is_backspace_reversible: {
        let (split, edit) = step(LineBreak, "left¦ right");
        assert_eq!(split, "left \\\nright");
        assert_eq!(run(Backspace, &split, edit.cursor_byte_after).0, "left right");
    },
    line_break_preserves_crlf_and_inline_element_boundaries:
        check(LineBreak, "**left¦ right**\r\nnext", "**left** \\\r\n**right**\r\nnext"),
    inline_element_splits_are_backspace_reversible: reverse_split(Enter, Backspace, INLINE),
    styled_line_break_is_backspace_reversible: reverse_split(LineBreak, Backspace, &["**left¦ right**"]),
    inline_html_line_break_is_backspace_reversible: reverse_split(LineBreak, Backspace, &["# left¦ right"]),
    inline_element_splits_are_delete_forward_reversible: reverse_split(Enter, Delete, INLINE),
    inline_html_line_break_is_delete_forward_reversible: reverse_split(LineBreak, Delete, &["# left¦ right"]),
    line_break_preserves_list_and_quote_container_paths: edits(LineBreak, &[
        ("- left¦ right", "- left \\\n  right"), ("- > left¦ right", "- > left \\\n  > right"),
    ]),
    list_line_break_uses_markdown_content_columns: for marker in ["-\t", "-   ", "10.\t", "- parent\n  - "] {
        check(LineBreak, &format!("{marker}left¦ right"), &format!("{marker}left \\\n    right"));
    },
    line_break_uses_inline_html_where_a_physical_line_would_end_the_leaf:
        for before in ["# left¦ right", "| a |\n|---|\n| left¦ right |"] {
            let (output, _) = step(LineBreak, before);
            assert!(output[caret(before).1..].starts_with("<br>"));
        },
    metadata_enter_and_line_break_insert_indented_literal_newlines: literal_newline(
        "---\nsection:\n  title: he¦llo\n---", "---\nsection:\n  title: he\n  llo\n---",
    ),
    html_block_enter_and_line_break_insert_indented_literal_newlines:
        literal_newline("<div>\n  hello¦ world\n</div>", "<div>\n  hello\n   world\n</div>"),
    line_break_on_empty_or_unknown_structural_line_never_inserts_hard_break_marker:
        for before in ["left\n¦\nright", "¦---"] {
            assert!(!step(LineBreak, before).0.contains("\\\n"));
        },
    enter_on_an_empty_nested_container_exits_exactly_one_level:
        edits(Enter, &[("- > ¦", "- ¦"), ("> - ¦", "> ¦"), ("> > ¦", "> ¦")]),
    setext_heading_enter_preserves_outer_container_path: edits(Enter, &[
        ("> Title¦\n> =====", "> Title\n> =====\n> "), ("- Title¦\n  =====", "- Title\n  =====\n  "),
    ]),
    table_empty_row_exit_preserves_outer_container_path: edits(Enter, &[
        ("> | a |\n> |---|\n> | ¦ |", "> | a |\n> |---|\n> "),
        ("- table\n\n  | a |\n  |---|\n  | ¦ |", "- table\n\n  | a |\n  |---|\n  "),
    ]),
    delete_forward_before_a_sibling_block_line_is_consumed: guarded(Delete, &[
        "文字¦\n\n---", "文字¦\r\n\r\n---", "文字¦\n\n===", "文字¦\n\n# 标题", "文字¦\n\n```",
        "文字¦\n\n- item", "文字¦\n\n> 引用", "- a¦\n\n- b", "| a |¦\n|---|---|\n| b |",
    ]),
    line_column_position_preserves_only_container_tab_overshoot: {
        let position = |source: &str, columns| {
            let path = ContainerPath(vec![ContainerSegment::IndentColumns(columns)]);
            matching_container_position(source, 0, source.len(), &path).expect("indent must match")
        };
        let marker = |source: &str, pos| marker_position_after_optional_indent(source, source.len(), pos);
        for (columns, residual) in [(4, 0), (3, 1), (2, 2), (1, 3)] {
            let pos = position("\t=", columns);
            assert_eq!(pos.leaf_indent_columns(), Some(residual));
            assert!(marker("\t=", pos).is_some());
        }
        assert!(marker("\t=", LineColumnPosition::at_line_start(0)).is_none());
        assert!(marker("  \t=", position("  \t=", 2)).is_none());
    },
    block_quote_segment_consumes_container_tab_residual_as_optional_indent: {
        let quote = |source: &str, columns| {
            let path = ContainerPath(vec![ContainerSegment::IndentColumns(columns), ContainerSegment::BlockQuote]);
            matching_container_position(source, 0, source.len(), &path)
        };
        for (columns, spaces) in [(3, 2), (2, 1), (1, 0)] {
            let source = format!("\t{}> marker", " ".repeat(spaces));
            let pos = quote(&source, columns).expect("quote must match");
            assert_eq!(source.as_bytes().get(pos.byte_offset), Some(&b'm'));
            assert_eq!(pos.absolute_column, pos.container_target_column);
        }
        assert!(quote("\t  > marker", 2).is_none());
    },
    delete_forward_at_paragraph_end_merges_the_following_paragraph: edits(Delete, &[
        ("a¦\n\nb", "a¦b"), ("a¦\r\n\r\nb", "a¦b"), ("first¦\nsecond", "first¦second"),
        ("# 标题¦\n\n正文", "# 标题¦正文"),
    ]),
    delete_forward_inside_code_block_body_falls_back_to_default: fallback(Delete, &["```\nlet a¦\n# b\n```"]),
    delete_forward_before_code_block_closing_fence_is_consumed: guarded(Delete, &["```\ncode¦\n```\n\npara"]),
    delete_forward_protects_short_setext_underlines: protected(&["title¦\n=", "title¦\n==", "title¦\n--"]),
    delete_forward_allows_marker_like_paragraphs: for marker in ["---not-a-rule", "===not-setext", "***plain"] {
        let edit = check(Delete, &format!("first¦\n{marker}"), &format!("first{marker}"));
        assert_eq!(edit.replace_range, Some("first".len().."first\n".len()));
    },
    delete_forward_inside_fenced_code_only_protects_matching_closer: {
        fallback(Delete, &["````\ncode¦\n```\n````", "~~~~\ncode¦\n```\n~~~~", "```\ncode¦\n```not-close\n```"]);
        protected(&["```\ncode¦\n``` \t\npara"]);
    },
    delete_forward_inside_container_fenced_code_matches_the_real_closer: protected(&[
        "> ```\n> code¦\n>````\n> paragraph", "> ```\n> code¦\n> ````\n> paragraph",
        " > ```\n> code¦\n  >````\n> paragraph", "- ```\n   code¦\n   ````\n\nparagraph",
        "- ```\n  code¦\n     ````\n\nparagraph", "- ```\n  code¦\n  ````\n\nparagraph",
        "-\t```\n\tcode¦\n\t````\n\nparagraph",
        "- item\n\n  ```\n  code¦\n     ````\n\nparagraph",
        "- item\n\n  ```\n  code¦\n\t```\n\nparagraph",
        "> 12. ```\n>     code¦\n> \t\t``` \n\nparagraph",
    ]),
    delete_forward_matches_list_quote_fences_across_tab_residual: protected(&[
        "- > ```\n  > code¦\n\t> ```\n", "- item\n\n\t> ```\n\t> code¦\n  > ```\n\nparagraph",
    ]),
    delete_forward_container_code_distinguishes_literal_pseudo_fences_from_neighboring_blocks: {
        edits(Delete, &[
            ("> ```\n> code¦\n> ```not-close\n> ```", "> ```\n> code```not-close\n> ```"),
            ("- ```\n  code¦\n  ```not-close\n  ```", "- ```\n  code```not-close\n  ```"),
        ]);
        guarded(Delete, &["> ```\n> code¦\n```\nparagraph", "- ```\n  code¦\n```\nparagraph"]);
    },
    delete_forward_inside_fenced_code_joins_over_indented_pseudo_fences_as_literal_text: for (source, expected) in [
        ("```\ncode\n    ```\n```", "```\ncode    ```\n```"),
        ("```\ncode\n\t```\n```", "```\ncode\t```\n```"),
        ("> ```\n> code\n>     ```\n> ```", "> ```\n> code    ```\n> ```"),
        ("> ```\n> code\n> \t```\n> ```", "> ```\n> code\t```\n> ```"),
        ("- ```\n  code\n      ```\n  ```", "- ```\n  code    ```\n  ```"),
        ("- ```\n  code\n  \t```\n  ```", "- ```\n  code\t```\n  ```"),
        ("- item\n\n  ```\n  code\n      ```\n  ```", "- item\n\n  ```\n  code    ```\n  ```"),
    ] {
        let cursor = source.find("code").expect("code line") + "code".len();
        let output = match plan(Delete, source, cursor) {
            Some(edit) => apply(source, cursor, &edit),
            None => {
                let width = newline_sequence_width_at(source, cursor).expect("newline after code");
                format!("{}{}", &source[..cursor], &source[cursor + width..])
            }
        };
        assert_eq!(output, expected);
    },
    delete_forward_inside_code_before_blank_line_keeps_default: fallback(Delete, &["```\ncode¦\n\n```"]),
    fenced_code_start_range_points_to_the_opening_marker:
        for source in ["```\ncode\n```", "> ```\n> code\n> ```", "- ```\n  code\n  ```"] {
            use pulldown_cmark::{CodeBlockKind::Fenced, Event, Parser, Tag};
            let mut events = Parser::new_ext(source, crate::parser::markdown_options()).into_offset_iter();
            let start = events.find_map(|(event, range)| {
                matches!(event, Event::Start(Tag::CodeBlock(Fenced(_)))).then_some(range.start)
            });
            assert_eq!(start, source.find("```"));
        },
    delete_forward_rejects_indented_code_as_thematic_break: for before in ["first¦\n\t***", "first¦\n    ***"] {
        let (source, start) = caret(before);
        let end = source.find("***").expect("stars");
        assert_eq!(check(Delete, before, "first***").replace_range, Some(start..end));
    },
    delete_forward_accepts_valid_thematic_break_indentation: protected(&[
        "first¦\n***", "first¦\n *\t*\t*", "first¦\n  ***", "first¦\n   ***",
    ]),
    delete_forward_marker_boundaries_support_crlf: {
        protected(&["title¦\r\n=", "title¦\r\n  ==\t", "first¦\r\n *\t*\t*", "````\r\ncode¦\r\n````` \t\r\nparagraph"]);
        let edit = check(Delete, "first¦\r\n===not-setext", "first===not-setext");
        assert_eq!(edit.replace_range, Some("first".len().."first\r\n".len()));
    },
    delete_forward_protects_markers_after_wide_list_continuation:
        protected(&["123. title¦\n     =", "123. para¦\n     ***"]),
    delete_forward_protects_markers_after_nested_container_continuation: protected(&[
        "123. > title¦\n     > =", "123. > para¦\n     > ***", "> 123. title¦\n>      =",
        "> 123. para¦\n>      ***", "- title¦\n\t=", "- para¦\n\t***", "> - title¦\n>\t=",
    ]),
    delete_forward_protects_list_quote_markers_across_tab_residual: protected(&["- > title¦\n\t> =", "- > para¦\n\t> ***"]),
    delete_forward_rejects_over_indented_or_marker_like_container_lines: for source in [
        "123. para\n         ***", "123. para\n     \t***", "123. para\n     ***plain",
        "123. title\n     ===not-setext", "123. > para\n     >     ***",
        "123. > para\n     > \t***",
    ] {
        let cursor = source.find('\n').expect("boundary");
        assert!(plan(Delete, source, cursor).is_none_or(|edit| edit.replace_range.is_some()));
    },
    delete_forward_after_hard_break_marker_keeps_default_behaviour: fallback(Delete, &["first¦  \n\nsecond"]),
}

cases! {
    enter_on_opening_fence_line_moves_cursor_into_code_body:
        for before in [
            "¦```rust\ncode\n```", "```ru¦st\ncode\n```", "```rust¦\ncode\n```", "~~~¦\ncode\n~~~", "```ru¦st\ncode",
        ] {
            check(Enter, before, &caret(before).0.replacen('\n', "\n¦\n", 1));
        },
    enter_on_new_unclosed_fence_inserts_matching_closer: {
        for (opening, closing) in [("```", "```"), ("```rust", "```"), ("````", "````"), ("~~~~", "~~~~")] {
            check(Enter, &format!("{opening}¦"), &format!("{opening}\n¦\n{closing}"));
        }
        for (prefix, body) in [("  ", "  "), ("> ", "> "), ("- ", "  ")] {
            check(Enter, &format!("{prefix}```¦"), &format!("{prefix}```\n{body}¦\n{body}```"));
        }
        check(Enter, "```¦\n", "```\n¦\n```");
        check(Enter, "```rust¦\r\n", "```rust\r\n¦\r\n```");
    },
    enter_on_closing_fence_line_exits_code_block: edits(Enter, &[
        ("```\ncode\n¦```", "```\ncode\n```\n\n¦"), ("```\ncode\n```¦", "```\ncode\n```\n\n¦"),
        ("~~~\ncode\n~~¦~", "~~~\ncode\n~~~\n\n¦"),
        ("```\ncode\n¦```\npara", "```\ncode\n```\n\n¦\npara"),
    ]),
    enter_inside_code_block_body_keeps_default_newline:
        fallback(Enter, &["```\nco¦de\n```", "````\n``¦`\n````", "````\ncode\n```¦"]),
    delete_forward_after_closing_fence_preserves_hidden_separators_and_deletes_visible_slots: {
        guarded(Delete, &["```\ncode\n```¦\npara", "```\ncode\n```¦\n\npara"]);
        check(Delete, "```\ncode\n```¦\n\n\npara", "```\ncode\n```\n\npara");
    },
    list_item_hosting_only_a_nested_list_is_not_empty: {
        let (source, cursor) = caret("- ¦\n  - x");
        assert!(matches!(classify_enter_context(&source, cursor), EnterContext::ListItem { empty: false, .. }));
        assert!(run(Enter, &source, cursor).0.starts_with("- \n"));
    },
    enter_on_empty_nested_list_item_exits_one_level_at_a_time: {
        let prefix = "- a\n  - b\n    - c\n";
        let mut source = format!("{prefix}    - ");
        for indent in ["    ", "  ", ""] {
            let (output, edit) = run(Enter, &source, source.len());
            assert_eq!(output, format!("{prefix}{indent}"));
            assert_eq!(edit.cursor_byte_after, output.len());
            source = output;
        }
    },
    enter_inside_list_marker_behaves_like_enter_at_content_start:
        edits(Enter, &[("-¦ item", "- \n- ¦item"), ("1.¦ item", "1. \n2. ¦item")]),
    heading_content_start_scans_actual_whitespace_after_hashes: {
        fallback(Enter, &["# ¦ Title", "#\t¦\tTitle", "## ¦  Title"]);
        check(Enter, "#  ¦Title", "\n#  ¦Title");
        check(Enter, "#¦", "#\n\n¦");
    },
    blockquote_mid_line_enter_splits_into_two_paragraphs: edits(Enter, &[
        ("> hel¦lo world", "> hel\n>\n> ¦lo world"),
        ("> hel¦lo world\r\n> next", "> hel\r\n>\r\n> ¦lo world\r\n> next"),
        ("> **left¦ right**", "> **left** \n>\n> **right**"),
    ]),
    backspace_at_soft_line_start_strips_folded_leading_whitespace: {
        for gap in ["\n   ", "\r\n  \t", "\\\n   ", "  \r\n  "] {
            check(Backspace, &format!("left{gap}¦right"), "left¦right");
        }
        check(Backspace, "left \n   ¦right", "left ¦right");
    },
    delete_forward_before_soft_break_strips_folded_leading_whitespace: for gap in ["\n   ", "\r\n  \t", "\n\n   "] {
        check(Delete, &format!("left¦{gap}right"), "left¦right");
    },
    empty_fenced_code_insert_at_closing_fence_writes_inside_code_body: {
        paste(&[
            ("```\n¦```", "x", "```\nx¦\n```"), ("```\r\n¦```", "x", "```\r\nx¦\r\n```"),
            ("```rust\n¦```", "let a = 1;", "```rust\nlet a = 1;¦\n```"),
            ("> ```\n¦> ```", "x", "> ```\n> x¦\n> ```"), ("> ```\n> ¦```", "x", "> ```\n> x¦\n> ```"),
            ("- ```\n¦  ```", "x", "- ```\n  x¦\n  ```"),
        ]);
        fallback(InsertText("x".into()), &["```\na\n¦```"]);
    },
    opening_fence_allows_editing_info_string_and_protects_fence_markers: {
        erased(Backspace, "```rust¦\ncode\n```", "```rus¦\ncode\n```");
        erased(Backspace, "```r¦ust\ncode\n```", "```¦ust\ncode\n```");
        erased(Delete, "```¦rust\ncode\n```", "```¦ust\ncode\n```");
        erased(Backspace, "> ```rust¦\n> code\n> ```", "> ```rus¦\n> code\n> ```");
        erased(Delete, "~~~~¦rust\ncode\n~~~~", "~~~~¦ust\ncode\n~~~~");
        let fenced = "```rust\ncode\n```";
        preserve(Backspace, fenced, 0..=3);
        preserve(Delete, fenced, 0..3);
        let bare = "```\ncode\n```";
        preserve(Backspace, bare, [3]);
        preserve(Backspace, "~~~rust\ncode\n~~~", [3]);
        let quoted = "> ```rust\n> code\n> ```";
        preserve(Backspace, quoted, ["> ".len(), "> ```".len()]);
        preserve(Delete, quoted, ["> ".len()]);
        let closing = "```\ncode\n".len();
        preserve(Backspace, bare, closing..=bare.len());
        preserve(Delete, bare, closing..bare.len());
        preserve(Backspace, quoted, "> ```rust\n> code\n".len()..=quoted.len());
    },
    list_item_tab_and_shift_tab_move_complete_subtree_and_preserve_ast_hierarchy: {
        for key in [Tab, ShiftTab] {
            guarded(key, &["- fir¦st\n- second"]);
        }
        check(ShiftTab, "  - solo¦", "- solo¦");
        check(Tab, "10. first\n11. sec¦ond", "10. first\n    11. sec¦ond");
        for (before, after) in [
            ("- first\n- s¦econd", "- first\n  - s¦econd"),
            ("> - first\n> - s¦econd", "> - first\n>   - s¦econd"),
            ("- [ ] first\n- [ ] s¦econd", "- [ ] first\n  - [ ] s¦econd"),
            ("10. first\n\n11. s¦econd", "10. first\n\n    11. s¦econd"),
            ("10. first\n1. s¦econd", "10. first\n    1. s¦econd"),
        ] {
            indent_tree(before, after, &[(1, "first"), (2, "second")]);
        }
        indent_tree(
            "- parent\n- tar¦get\n  continuation\n\n  more\n  - nested",
            "- parent\n  - tar¦get\n    continuation\n\n    more\n    - nested",
            &[(1, "parent"), (2, "target continuation"), (3, "nested")],
        );
    },
    ordered_list_renumbers_following_siblings_on_enter_split_and_exit: edits(Enter, &[
        ("1. first¦\n2. second\n3. third", "1. first\n2. ¦\n3. second\n4. third"),
        ("1) first¦\n2) second", "1) first\n2) ¦\n3) second"),
        ("9. nine¦\n10. ten", "9. nine\n10. ¦\n11. ten"),
        ("> 1. first¦\r\n> 2. second", "> 1. first\r\n> 2. ¦\r\n> 3. second"),
        ("1. a¦b\n   1. sub1\n   2. sub2\n2. next", "1. a\n2. ¦b\n   1. sub1\n   2. sub2\n3. next"),
        ("1. first\n2. ¦\n3. third\n4. fourth", "1. first\n\n¦\n2. third\n3. fourth"),
        ("> 1. first\n> 2. ¦\n> 3. third", "> 1. first\n> \n> ¦\n> 2. third"),
    ]),
    multiline_insert_in_containers_preserves_blockquote_and_list_continuation_prefixes: {
        paste(&[
            ("> first¦", " second\nthird\n\nfourth", "> first second\n> third\n>\n> fourth¦"),
            ("- fir¦st", "X\nY", "- firX\n  Y¦st"), ("10. first¦", "\nsub", "10. first\n    sub¦"),
            ("> - first¦", "a\n\nb", "> - firsta\n>\n>   b¦"),
            ("> first¦\r\n> second", " line\r\nadded", "> first line\r\n> added¦\r\n> second"),
            ("> first\n> ¦\n> after", "mid1\nmid2", "> first\n> \n> mid1\n> mid2¦\n> \n> after"),
        ]);
        let source = "> hello world";
        let start = "> hello ".len();
        let edit = selected(source, start..source.len(), "a\nb");
        let output = apply(&source[..start], start, &edit);
        assert_eq!((output, edit.cursor_byte_after), caret("> hello a\n> b¦"));
    },
    indented_code_block_line_break_inserts_literal_newline_without_backslash: for (before, expected) in [
        ("    let x = ¦1;", "    let x = \n    1;"),
        ("    let x = 1;¦", "    let x = 1;\n    "),
        ("\tlet x = 1;¦", "\tlet x = 1;\n\t"),
        ("- item\n\n      ¦code", "- item\n\n      \n      code"),
        (">     ¦code", ">     \n>     code"),
        ("    - ¦literal", "    - \n    literal"),
        (">     > ¦literal", ">     > \n>     literal"),
    ] {
        let (output, _) = step(LineBreak, before);
        assert_eq!(output, expected);
        assert!(!output.contains('\\'));
    },
    heading_and_table_line_break_splits_inline_code_only: edits(LineBreak, &[
        ("# `foo¦bar`", "# `foo`<br>`¦bar`"),
        ("| a |\n| --- |\n| `foo¦bar` |", "| a |\n| --- |\n| `foo`<br>`bar` |"),
        ("# **foo¦bar**", "# **foo<br>bar**"),
    ]),
    multiline_inline_code_split_preserves_backtick_delimiters: {
        check(Enter, "`fo¦o\nbar`", "`fo`\n\n`o\nbar`");
        check(Enter, "`foo\nba¦r`", "`foo\nba`\n\n`r`");
        check(LineBreak, "> `fo¦o\nbar`", "> `fo`\\\n> `o\nbar`");
    },
    enter_at_line_start_after_hard_break_promotes_to_clean_boundary: edits(Enter, &[
        ("left\\\n¦right", "left\n\n¦right"), ("left  \n¦right", "left\n\n¦right"),
        ("left\\\\\\\n¦right", "left\\\\\n\n¦right"), ("left\\\r\n¦right", "left\r\n\r\n¦right"),
        ("- left\\\n  ¦right", "- left\n- ¦right"), ("1. left\\\n   ¦right", "1. left\n2. ¦right"),
        ("> left\\\n> ¦right", "> left\n>\n> ¦right"),
        ("> left\\\r\n> ¦right", "> left\r\n>\r\n> ¦right"), ("left\n¦right", "left\n\nright"),
        ("left\\\\\n¦right", "left\\\\\n\nright"),
    ]),
    inline_html_break_case_insensitive_deletion_and_html_block_exclusion: {
        remove_breaks(&["<BR>", "<Br/>", "<BR  />", "<br >"]);
        erased(Backspace, "<div>\n<BR>¦\n</div>", "<div>\n<BR\n</div>");
        erased(Delete, "<div>\n¦<BR>\n</div>", "<div>\nBR>\n</div>");
        erased(Backspace, "<BR>¦\n", "<BR\n");
        erased(Delete, "¦<BR>\n", "BR>\n");
    },
    inline_code_across_inline_html_break_joins_atomically_in_both_directions: {
        for (source, separator) in [("# `foo`<br>`bar`", "`<br>`"), ("| a |\n| --- |\n| `foo`<BR />`bar` |", "`<BR />`")] {
            let start = source.find(separator).expect("separator");
            let expected = (source.replacen(separator, "", 1), start);
            assert_eq!(erase(Backspace, source, start + separator.len()), expected);
            assert_eq!(erase(Delete, source, start), expected);
        }
        erased(Backspace, "# `foo``¦bar`", "# `foo`bar`");
    },
    delete_forward_joins_hard_break_symmetrically_with_backspace: {
        for gap in ["\\\n", "  \n", "\\\r\n", "\\\n   "] {
            check(Delete, &format!("first¦{gap}second"), "first¦second");
        }
        check(Delete, "first\\\\¦\\\nsecond", "first\\\\¦second");
        for (prefix, gap) in [("- first", "\\\n  "), ("> first", "\\\n> ")] {
            for tail in ["", "second"] {
                check(Delete, &format!("{prefix}¦{gap}{tail}"), &format!("{prefix}¦{tail}"));
            }
        }
        edits(Delete, &[("first¦\\\n", "first¦"), ("first¦  \n", "first¦")]);
        guarded(Delete, &["first¦\\\n- item", "first¦\\\n> quote", "- item¦\\\n  > quote"]);
        fallback(Delete, &["first¦  \n\nsecond"]);
    },
    delete_forward_merges_blockquote_and_list_paragraphs_cleanly: {
        edits(Delete, &[
            ("> first¦\n>\n> second", "> first¦second"),
            ("> first¦\r\n>\r\n> second", "> first¦second"), ("> first¦\n> second", "> first¦second"),
            ("- first¦\n\n  second", "- first¦second"), ("- first¦\n  second", "- first¦second"),
            ("> quote¦\n\nparagraph", "> quote¦paragraph"),
        ]);
        guarded(Delete, &["> first¦\n> > nested", "- first¦\n\n- second", "- first¦\n  - nested"]);
    },
    stateless_blockquote_backspace_merges_same_depth_paragraphs_without_split_history: {
        edits(Backspace, &[
            ("> left\n>\n> ¦right", "> left¦right"), ("> left\r\n>\r\n> ¦right", "> left¦right"),
            ("> left\n> ¦right", "> left¦right"), ("> > left\n> >\n> > ¦right", "> > left¦right"),
            ("> # title\n>\n> ¦right", "> # title¦right"),
        ]);
        erased(Backspace, "> ¦hello", "¦hello");
        erased(Backspace, "> outer\n> > ¦inner", "> outer\ninner");
        let (source, cursor) = caret("> ```\n> code\n> ```\n>\n> ¦right");
        assert!(erase(Backspace, &source, cursor).0.contains("```"));
    },
    edit_augmentation_default_is_empty: {
        let aug = EditAugmentation::default();
        assert!(aug.replace_range.is_none());
        assert!(aug.insert_text.is_none());
        assert_eq!(aug.cursor_byte_after, 0);
    },
}

#[test]
fn consecutive_breaks_preserve_structural_boundaries() {
    both_endings(|nl| {
        for (before, expected) in [
            ("- 前\n- ¦\n\n后", "- 前\n\n¦\n后"),
            ("- 前\n- ¦\n# 后", "- 前\n\n¦\n# 后"),
            ("| 标 |\n| --- |\n| ¦值 |\n\n后", "| 标 |\n| --- |\n| 值 |\n| ¦ |\n\n后"),
            ("| 标 |\n| --- |\n| 值 |\n| ¦ |\n\n后", "| 标 |\n| --- |\n| 值 |\n\n¦\n后"),
        ] {
            check(Enter, &before.replace('\n', nl), &expected.replace('\n', nl));
        }
        for (before, expected) in [
            ("- 前\n- ¦\n\n后", "- 前\n\n¦\n后"),
            ("    前\n    \n    ¦\n\n后", "    前\n    ¦\n\n后"),
            ("    前\n    ¦中\n    后", "    前¦中\n    后"),
            ("\t前\n\t¦中\n\t后", "\t前¦中\n\t后"),
            ("\t前\n\t¦\n\n后", "\t前¦\n\n后"),
            ("    前\n\t¦\n\n后", "    前¦\n\n后"),
            ("\t前\n    ¦\n\n后", "\t前¦\n\n后"),
        ] {
            check(Backspace, &before.replace('\n', nl), &expected.replace('\n', nl));
        }
    });
}

#[test]
fn backspace_after_extra_code_indentation_deletes_one_character() {
    both_endings(|nl| {
        for line in ["     ¦", "     ¦中", "\t ¦", "\t ¦中"] {
            fallback(
                Backspace,
                &[&format!("    前{nl}{line}{nl}    后"), &format!("    前{nl}{line}")],
            );
        }
    });
}

#[test]
fn imported_deletion_preserves_literal_spelling() {
    for (left, right) in [("`", "`"), ("```\n", "\n```"), ("    ", ""), ("<div>\n", "\n</div>")] {
        for spelling in ["&amp;", r"\*", "<br>"] {
            fallback(Backspace, &[&format!("{left}甲{spelling}¦乙{right}")]);
            fallback(Delete, &[&format!("{left}甲¦{spelling}乙{right}")]);
        }
    }
    for spelling in [r"\&amp;", "&madeup;", "&#bad;"] {
        fallback(Backspace, &[&format!("甲{spelling}¦乙")]);
    }
}

#[test]
fn paste_terminal_newline_lands_on_an_editable_boundary() {
    both_endings(|nl| {
        let pasted = format!("甲{nl}乙{nl}");
        check(
            InsertText(pasted.clone()),
            &format!("前¦{nl}{nl}后"),
            &format!("前{pasted}{nl}¦{nl}后"),
        );
        check(
            InsertText(pasted.clone()),
            &format!("前{nl}{nl}¦{nl}后"),
            &format!("前{nl}{nl}甲{nl}乙¦{nl}{nl}后"),
        );
        check(
            InsertText(format!("***{nl}")),
            &format!("前{nl}{nl}¦{nl}后"),
            &format!("前{nl}{nl}***{nl}{nl}¦{nl}后"),
        );
    });
}

#[test]
fn lazy_list_soft_break_uses_the_visible_continuation_not_the_marker_width() {
    both_endings(|nl| {
        for first in ["  1. 甲", "  2. 甲", "  - 甲", "  1. 甲\n  续", "  - 甲\n  续"] {
            let first = first.replace('\n', nl);
            let expected = format!("{first}¦乙");
            check(Backspace, &format!("{first}{nl}  ¦乙"), &expected);
            check(Delete, &format!("{first}¦{nl}  乙"), &expected);
        }
    });
}

#[test]
fn table_cell_protection_uses_the_table_at_the_caret() {
    for marked in [
        "|甲|乙|\n|---|---|\n|¦值|邻|",
        "| 甲 | 乙 |\n| --- | --- |\n| 值 | ¦邻 |",
        "|甲|乙|\n|---|---|\n|¦值|邻|\n\n|丙|丁|\n|---|---|\n|一|二|",
        "甲|乙\n---|---\n¦值|邻",
    ] {
        let (source, cursor) = caret(marked);
        assert!(
            matches!(classify_enter_context(&source, cursor), EnterContext::TableCell { .. }),
            "{marked}"
        );
        check(Backspace, marked, marked);
    }
}

#[test]
fn insert_text_in_first_table_keeps_all_following_tables_unchanged() {
    check(
        InsertText("A|B\nC".into()),
        "|甲|乙|\n|---|---|\n|左¦右|邻|\n\n|丙|丁|\n|---|---|\n|一|二|",
        "|甲|乙|\n|---|---|\n|左A\\|B C¦右|邻|\n\n|丙|丁|\n|---|---|\n|一|二|",
    );
}
