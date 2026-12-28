use super::*;
use crate::clipboard::TestDocumentClipboard;

fn paste(app: &mut App, shaper: &mut shaping::Shaper, html: &str, plain: &str) -> EditorFrame {
    let mut clipboard = TestDocumentClipboard::with_html(html, plain);
    assert!(app.dispatch_edit_command(EditCommand::Paste, &mut clipboard).redraw);
    render(app, shaper)
}

#[test]
fn html_blocks_keep_both_sides_of_the_original_paragraph() {
    let mut shaper = shaping::Shaper::new().expect("字体排版器");
    let mut app = open_markdown("左¦右\n\n后", "\n");
    let _ = render(&mut app, &mut shaper);
    let frame = paste(&mut app, &mut shaper, "<pre><code>甲</code></pre>", "甲");
    assert_eq!(frame.source, "左\n\n```\n甲\n```\n\n右\n\n后");
    assert!(frame.source[frame.cursor..].starts_with('右'));
}

#[test]
fn html_table_in_existing_cell_does_not_insert_delimiters() {
    let mut shaper = shaping::Shaper::new().expect("字体排版器");
    let mut app = open_markdown("| 名 | 值 |\n| --- | --- |\n| 左¦右 | 邻 |\n\n后", "\n");
    let _ = render(&mut app, &mut shaper);
    let frame = paste(
        &mut app,
        &mut shaper,
        "<table><tr><th>甲</th></tr><tr><td>乙</td></tr></table>",
        "甲\n乙",
    );
    assert_eq!(frame.source, "| 名 | 值 |\n| --- | --- |\n| 左甲 乙右 | 邻 |\n\n后");
}

#[test]
fn html_list_in_quote_preserves_the_nested_level() {
    let mut shaper = shaping::Shaper::new().expect("字体排版器");
    let mut app = open_markdown("> - 左¦右\n> - 邻\n\n后", "\n");
    let _ = render(&mut app, &mut shaper);
    let frame = paste(&mut app, &mut shaper, "<ol><li>甲<ul><li>乙</li></ul></li></ol>", "甲\n乙");
    assert_eq!(frame.source, "> - 左\n>\n>   1. 甲\n>      - 乙\n>\n>   右\n> - 邻\n\n后");
}

#[test]
fn backspace_at_cell_start_after_html_and_enter_does_not_remove_border() {
    let mut shaper = shaping::Shaper::new().expect("字体排版器");
    let mut app = open_markdown("|左¦右|列|\n|---|---|\n|值|邻|\n\n后", "\n");
    let _ = render(&mut app, &mut shaper);
    let pasted = paste(&mut app, &mut shaper, "<b>甲</b>", "甲");
    let _ = app.dispatch_transactional_edit(EditIntent::InsertParagraphBreak);
    let entered = render(&mut app, &mut shaper);
    assert!(entered.source[entered.cursor..].starts_with('值'));
    let _ = app.dispatch_transactional_edit(EditIntent::DeleteBackward);
    let frame = render(&mut app, &mut shaper);
    assert_eq!(frame.source, pasted.source);
    compose(&mut app, &mut shaper, &frame);
}

struct Fragment {
    html: &'static str,
    plain: &'static str,
    flow: &'static str,
    cell: &'static str,
}

const FRAGMENTS: &[Fragment] = &[
    Fragment {
        html: "<p>甲乙</p><hr>", plain: "甲乙", flow: "甲乙\n\n---\n\n", cell: "甲乙"
    },
    Fragment {
        html: "<h3>甲乙</h3>", plain: "甲乙", flow: "\n\n### 甲乙\n\n", cell: "甲乙"
    },
    Fragment {
        html: "<b>甲</b><i>乙</i>", plain: "甲乙", flow: "**甲***乙*", cell: "**甲***乙*"
    },
    Fragment { html: "<p>甲<br>乙</p>", plain: "甲\n乙", flow: "甲  \n乙", cell: "甲 乙" },
    Fragment {
        html: "<p><a href='https://example.org/a'>甲</a></p><p>乙</p>",
        plain: "甲\n乙",
        flow: "[甲](https://example.org/a)\n\n乙",
        cell: "[甲](https://example.org/a) 乙",
    },
    Fragment {
        html: "<h2>甲</h2><p>乙</p>",
        plain: "甲\n乙",
        flow: "\n\n## 甲\n\n乙",
        cell: "甲 乙",
    },
    Fragment {
        html: "<blockquote><p>甲</p><p>乙</p></blockquote>",
        plain: "甲\n乙",
        flow: "\n\n> 甲\n> \n> 乙\n\n",
        cell: "甲 乙",
    },
    Fragment {
        html: "<ol start=3><li>甲<ul><li>乙</li></ul></li><li>丙</li></ol>",
        plain: "甲\n乙\n丙",
        flow: "\n\n3. 甲\n   - 乙\n4. 丙\n\n",
        cell: "甲 乙 丙",
    },
    Fragment {
        html: "<p class=MsoListParagraph><span>1.&nbsp;</span>甲</p><p class=MsoListParagraph><span>2.&nbsp;</span>乙</p>",
        plain: "1. 甲\n2. 乙",
        flow: "\n\n1. 甲\n2. 乙\n\n",
        cell: "甲 乙",
    },
    Fragment {
        html: "<pre><code>甲\n    乙</code></pre>",
        plain: "甲\n    乙",
        flow: "\n\n```\n甲\n    乙\n```\n\n",
        cell: "`甲     乙`",
    },
    Fragment {
        html: "<table><tr><th>甲</th></tr><tr><td>乙</td></tr></table>",
        plain: "甲\n乙",
        flow: "\n\n| 甲 |\n| --- |\n| 乙 |\n\n",
        cell: "甲 乙",
    },
    Fragment {
        html: "<p><b>甲</b>|乙</p>",
        plain: "甲|乙",
        flow: "**甲**|乙",
        cell: "**甲**\\|乙",
    },
];

fn check_paste_edits(
    app: &mut App,
    shaper: &mut shaping::Shaper,
    fragment: &Fragment,
    expected: &str,
    actions: &[EditIntent],
) {
    let original = render(app, shaper);
    let pasted = paste(app, shaper, fragment.html, fragment.plain);
    assert_eq!(pasted.source, expected);
    assert!(pasted.source[pasted.cursor..].starts_with('右'), "{pasted:?}");
    let mut frames = vec![original, pasted];
    for action in actions {
        if matches!(action, EditIntent::DeleteBackward) {
            for (text, cursor) in [("x", Some((1, 1))), ("", None)] {
                assert!(app.editor_runtime.update_preedit(
                    app.editor_input_context(),
                    text.into(),
                    cursor
                ));
            }
        }
        let _ = app.dispatch_transactional_edit(action.clone());
        let frame = render(app, shaper);
        for sentinel in ['左', '右', '邻', '甲', '乙', '后'] {
            assert_eq!(frame.source.matches(sentinel).count(), 1, "{frame:?}");
        }
        // Navigating cells changes the cursor recorded by the next edit, not the undo depth.
        if frames.last().is_some_and(|last| last.source == frame.source) {
            frames.pop();
        }
        frames.push(frame);
    }
    let before = frames.last().expect("粘贴后的光标");
    compose(app, shaper, before);
    assert!(app.dispatch_ime_commit("新".into()).redraw);
    let committed = render(app, shaper);
    assert!(committed.source[..committed.cursor].ends_with('新'), "{committed:?}");
    assert_eq!(committed.ime.y, before.ime.y, "{before:?} → {committed:?}");
    assert_eq!(committed.following_y, before.following_y, "{before:?} → {committed:?}");
    frames.push(committed);
    if original_is_table(&frames[0].source) {
        for frame in &frames {
            check_table_cells(&frame.source);
        }
    }
    check_history(app, shaper, &frames);
}

fn original_is_table(source: &str) -> bool {
    use textora_markdown::augmenter::{EnterContext, classify_enter_context};
    matches!(
        classify_enter_context(source, source.find('左').expect("左侧文字")),
        EnterContext::TableCell { .. }
    )
}

fn check_table_cells(source: &str) {
    use textora_markdown::augmenter::{EnterContext, classify_enter_context};
    let cell = |label| {
        let offset = source.find(label).expect("表格文字");
        let EnterContext::TableCell { cell_range, column_count, .. } =
            classify_enter_context(source, offset)
        else {
            panic!("表格被破坏 {source:?}");
        };
        assert_eq!(column_count, 2, "{source:?}");
        cell_range
    };
    assert_eq!(cell('左'), cell('右'), "{source:?}");
    assert_ne!(cell('左'), cell('邻'), "{source:?}");
}

fn exercise_target(marked: &str, prefix: Option<&str>) {
    use EditIntent::{DeleteBackward, InsertParagraphBreak as Enter};
    let mut app = open_markdown("¦", "\n");
    let mut shaper = shaping::Shaper::new().expect("字体排版器");
    for fragment in FRAGMENTS {
        for newline in ["\n", "\r\n"] {
            let insertion = match prefix {
                None => fragment.cell.to_owned(),
                Some(prefix) => fragment
                    .flow
                    .split('\n')
                    .enumerate()
                    .map(|(index, line)| {
                        let indent = if index == 0 {
                            ""
                        } else if line.is_empty() && index < fragment.flow.matches('\n').count() {
                            prefix.trim_end()
                        } else {
                            prefix
                        };
                        format!("{indent}{line}")
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            };
            let expected = marked.replace('\n', newline).replace('¦', &insertion);
            for actions in [
                &[][..],
                &[Enter, Enter],
                &[Enter, DeleteBackward],
                &[Enter, Enter, DeleteBackward],
                &[DeleteBackward],
            ] {
                if matches!(actions, [DeleteBackward])
                    && (prefix.is_none() || !fragment.flow.ends_with('\n'))
                {
                    continue;
                }
                let tab = app.push_entry_for_test(
                    load_document(marked, newline),
                    Box::new(textora_markdown::view::MarkdownEditorView::new()),
                );
                let _ = app.activate_editor_tab(tab);
                check_paste_edits(&mut app, &mut shaper, fragment, &expected, actions);
                let closed = app.discard_editor_tab(tab).expect("关闭测试页");
                let _ = app.apply_editor_tab_outcome(closed);
            }
        }
    }
}

#[test]
fn paragraph_target() {
    exercise_target("左¦右\n\n邻\n\n后", Some(""));
}

#[test]
fn list_targets() {
    exercise_target("- 父\n  - 左¦右\n  - 邻\n\n后", Some("    "));
    exercise_target("- 左¦右\n- 邻\n\n后", Some("  "));
    exercise_target("10. 左¦右\n11. 邻\n\n后", Some("    "));
    exercise_target("- [x] 左¦右\n- [ ] 邻\n\n后", Some("  "));
}

#[test]
fn quote_targets() {
    exercise_target("> 左¦右\n>\n> 邻\n\n后", Some("> "));
    exercise_target("> - 左¦右\n> - 邻\n\n后", Some(">   "));
    exercise_target("- > 左¦右\n- 邻\n\n后", Some("  > "));
}

#[test]
fn table_targets() {
    exercise_target("> | 名 | 值 |\n> | --- | --- |\n> | 左¦右 | 邻 |\n\n后", None);
    exercise_target(
        "| 名 | 值 |\n| --- | --- |\n| 左¦右 | 邻 |\n\n| 另 | 表 |\n| --- | --- |\n| 一 | 二 |\n\n后",
        None,
    );
    exercise_target("|左¦右|列|\n|---|---|\n|值|邻|\n\n后", None);
    exercise_target("| 名 | 值 |\n| --- | --- |\n| 邻 | 左¦右 |\n\n后", None);
}

#[test]
fn html_over_selection_keeps_both_sides_and_one_undo_step() {
    let mut shaper = shaping::Shaper::new().expect("字体排版器");
    let fragment = Fragment {
        html: "<h2>甲</h2><p><b>乙</b></p>",
        plain: "甲\n乙",
        flow: "\n\n## 甲\n\n**乙**",
        cell: "甲 **乙**",
    };
    for (marked, insertion) in [
        ("左¦旧右\n\n邻\n\n后", fragment.flow),
        ("- 左¦旧右\n- 邻\n\n后", "\n\n  ## 甲\n\n  **乙**"),
        ("> 左¦旧右\n>\n> 邻\n\n后", "\n>\n> ## 甲\n>\n> **乙**"),
        ("| 名 | 值 |\n|---|---|\n| 左¦旧右 | 邻 |\n\n后", fragment.cell),
    ] {
        let start = marked.find('¦').expect("替换起点");
        let end = start + '旧'.len_utf8();
        for (anchor, cursor) in [(start, end), (end, start)] {
            let mut app = open_markdown(marked, "\n");
            app.active_tab_session_mut()
                .expect("编辑页")
                .document_mut()
                .set_selection(Some(anchor), cursor);
            check_paste_edits(
                &mut app,
                &mut shaper,
                &fragment,
                &marked.replace("¦旧", insertion),
                &[EditIntent::InsertParagraphBreak, EditIntent::DeleteBackward],
            );
        }
    }
}
