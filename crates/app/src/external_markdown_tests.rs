use super::*;
use appkit_core::edit_command::EditCommand;
use appkit_shell::{ClipboardSnapshot, DocumentClipboard};

struct MarkdownClipboard(String);

impl DocumentClipboard for MarkdownClipboard {
    fn read_plain_text(&mut self) -> Option<String> {
        panic!("智能粘贴应读取 Markdown 快照")
    }

    fn read_snapshot(&mut self) -> Option<ClipboardSnapshot> {
        Some(ClipboardSnapshot {
            markdown_text: Some(self.0.clone()),
            plain_text: Some("纯文本回退".into()),
            ..ClipboardSnapshot::default()
        })
    }
}

#[derive(Debug, Clone, Copy)]
enum Origin {
    File,
    MarkdownPaste,
    PlainPaste,
}

fn imported(marked: &str, newline: &str, origin: Origin) -> App {
    if matches!(origin, Origin::File) {
        return open_markdown(marked, newline);
    }
    let (left, right) = marked.split_once('¦').expect("样例标有光标");
    let source = format!("{left}{right}");
    let clipboard = format!("\u{feff}{}", source.replace('\n', newline));
    let mut app = open_markdown("¦", "\n");
    let pasted = match origin {
        Origin::MarkdownPaste => {
            app.dispatch_edit_command(EditCommand::Paste, &mut MarkdownClipboard(clipboard))
        }
        Origin::PlainPaste => app.dispatch_edit_command(
            EditCommand::PastePlainText,
            &mut crate::clipboard::TestDocumentClipboard::with_plain(&clipboard),
        ),
        Origin::File => unreachable!(),
    };
    assert!(pasted.redraw);
    let mut tab = app.active_tab_session_mut().expect("粘贴目标");
    assert_eq!(tab.document().full_text(), source);
    tab.document_mut().cursor_move_to_offset(left.len());
    app
}

fn check_first_edit(
    marked: &str,
    action: EditIntent,
    expected: &str,
    shaper: &mut shaping::Shaper,
) {
    for origin in [Origin::File, Origin::MarkdownPaste, Origin::PlainPaste] {
        for newline in ["\n", "\r\n"] {
            let mut app = imported(&format!("{marked}\n\n后"), newline, origin);
            let before = render(&mut app, shaper);
            assert!(app.dispatch_transactional_edit(action.clone()).redraw);
            let edited = render(&mut app, shaper);
            let mut actual = edited.source.clone();
            actual.insert(edited.cursor, '¦');
            let ending = if matches!(origin, Origin::File) { newline } else { "\n" };
            assert_eq!(
                actual,
                format!("{expected}\n\n后").replace('\n', ending),
                "{origin:?} {marked:?} {action:?}"
            );
            compose(&mut app, shaper, &edited);
            assert!(app.dispatch_ime_commit("新".into()).redraw);
            let committed = render(&mut app, shaper);
            assert_eq!(committed.source, actual.replace('¦', "新"));
            assert_eq!(committed.following_y, edited.following_y);
            check_history(&mut app, shaper, &[before, edited, committed]);
        }
    }
}

fn check_deletion(prefix: &str, spelling: &str, suffix: &str, shaper: &mut shaping::Shaper) {
    let expected = format!("{prefix}¦{suffix}");
    check_first_edit(
        &format!("{prefix}{spelling}¦{suffix}"),
        EditIntent::DeleteBackward,
        &expected,
        shaper,
    );
    check_first_edit(
        &format!("{prefix}¦{spelling}{suffix}"),
        EditIntent::DeleteForward,
        &expected,
        shaper,
    );
}

#[test]
fn imported_entities_and_escapes_delete_the_visible_unit() {
    let mut shaper = shaping::Shaper::new().expect("字体排版器");
    for spelling in
        ["&amp;", "&nbsp;", "&#20013;", "&#x1F600;", "&fjlig;", r"\*", r"\_", r"\\", r"\[", r"\&"]
    {
        check_deletion("甲", spelling, "乙", &mut shaper);
    }
}

#[test]
fn imported_soft_wraps_and_html_breaks_delete_once() {
    let mut shaper = shaping::Shaper::new().expect("字体排版器");
    for first in ["  1. 甲", "  2. 甲", "  - 甲", "  1. 甲\n  续", "  - 甲\n  续"] {
        check_deletion(first, "\n  ", "乙", &mut shaper);
    }
    for (prefix, continuation) in [
        ("甲", ""),
        ("- 甲", "  "),
        ("1. 甲", "   "),
        ("- [x] 甲", "  "),
        ("> 甲", "> "),
        ("> > 甲", "> > "),
        ("- > 甲", "  > "),
    ] {
        for br in ["", "<br>", "<BR />", "  ", "\\"] {
            check_deletion(prefix, &format!("{br}\n{continuation}"), "乙", &mut shaper);
        }
    }
}

#[test]
fn imported_breaks_split_cleanly_on_first_enter() {
    let mut shaper = shaping::Shaper::new().expect("字体排版器");
    for br in ["", "<br>", "  ", "\\"] {
        for (prefix, continuation, target) in [
            ("甲", "  ", "甲\n\n¦乙"),
            ("- 甲", "  ", "- 甲\n- ¦乙"),
            ("> 甲", "> ", "> 甲\n>\n> ¦乙"),
        ] {
            check_first_edit(
                &format!("{prefix}¦{br}\n{continuation}乙"),
                EditIntent::InsertParagraphBreak,
                target,
                &mut shaper,
            );
        }
    }
}

#[test]
fn paste_ending_in_newline_then_compose_before_existing_block() {
    let mut shaper = shaping::Shaper::new().expect("字体排版器");
    for newline in ["\n", "\r\n"] {
        for paste in ["甲\n乙\n", "甲\n乙\n\n", "甲\n乙\n \t", "- 甲\n- 乙\n", "> 甲\n> 乙\n"]
        {
            for following in ["后", "# 后", "- 后", "```\n后\n```"] {
                let mut app = open_markdown(&format!("前\n\n¦\n{following}"), newline);
                let original = render(&mut app, &mut shaper);
                assert!(
                    app.dispatch_edit_command(
                        EditCommand::Paste,
                        &mut MarkdownClipboard(paste.into())
                    )
                    .redraw
                );
                let pasted = render(&mut app, &mut shaper);
                compose(&mut app, &mut shaper, &pasted);
                assert!(app.dispatch_ime_commit("新".into()).redraw);
                let committed = render(&mut app, &mut shaper);
                assert_eq!(committed.ime.y, pasted.ime.y, "{pasted:?} → {committed:?}");
                assert_eq!(committed.following_y, pasted.following_y, "{pasted:?} → {committed:?}");
                check_history(&mut app, &mut shaper, &[original, pasted, committed]);
            }
        }
    }
}

#[test]
fn paste_non_text_block_does_not_send_new_input_into_its_syntax() {
    let mut shaper = shaping::Shaper::new().expect("字体排版器");
    for spelling in ["***", "乙\n===", "```\n乙\n```", "| 甲 |\n| --- |\n| 乙 |"] {
        let mut app = open_markdown("前\n\n¦\n后", "\n");
        let original = render(&mut app, &mut shaper);
        let mut clipboard = MarkdownClipboard(format!("{spelling}\n"));
        assert!(app.dispatch_edit_command(EditCommand::Paste, &mut clipboard).redraw);
        let pasted = render(&mut app, &mut shaper);
        compose(&mut app, &mut shaper, &pasted);
        assert!(app.dispatch_ime_commit("新".into()).redraw);
        let committed = render(&mut app, &mut shaper);
        assert_eq!(committed.source, format!("前\n\n{spelling}\n\n新\n\n后"));
        assert_eq!(committed.ime.y, pasted.ime.y);
        assert_eq!(committed.following_y, pasted.following_y);
        check_history(&mut app, &mut shaper, &[original, pasted, committed]);
    }
}

#[test]
fn paste_over_selection_restores_exact_source_and_caret_on_undo() {
    let mut shaper = shaping::Shaper::new().expect("字体排版器");
    for newline in ["\n", "\r\n"] {
        for original in ["旧段落", " \t"] {
            let start = format!("前{newline}{newline}").len();
            let end = start + original.len();
            for (anchor, cursor) in [(start, end), (end, start)] {
                let mut app = open_markdown(&format!("前\n\n¦{original}\n\n后"), newline);
                app.active_tab_session_mut()
                    .expect("Markdown 编辑页")
                    .document_mut()
                    .set_selection(Some(anchor), cursor);
                let selected = render(&mut app, &mut shaper);
                let mut clipboard = MarkdownClipboard("甲\r\n乙\r\n".into());
                assert!(app.dispatch_edit_command(EditCommand::Paste, &mut clipboard).redraw);
                let pasted = render(&mut app, &mut shaper);
                compose(&mut app, &mut shaper, &pasted);
                assert!(app.dispatch_ime_commit("新".into()).redraw);
                let committed = render(&mut app, &mut shaper);
                assert_eq!(committed.following_y, pasted.following_y);
                assert_eq!(committed.ime.y, pasted.ime.y);
                assert!(committed.source[..committed.cursor].ends_with('新'));
                check_history(&mut app, &mut shaper, &[selected, pasted, committed]);
            }
        }
    }
}

#[cfg(feature = "markdown-rich")]
#[test]
fn pasted_html_retains_structure_and_caret_across_edit_and_history() {
    let mut shaper = shaping::Shaper::new().expect("字体排版器");
    let enter = EditIntent::InsertParagraphBreak;
    let backspace = EditIntent::DeleteBackward;
    for (html, plain, markdown) in [
        (
            "<h2>标题</h2><p><strong>正文</strong><br>续行</p>",
            "标题\n\n正文\n续行",
            "## 标题\n\n**正文**  \n续行",
        ),
        ("<blockquote><p>引文</p></blockquote><p>结尾</p>", "引文\n结尾", "> 引文\n\n结尾"),
        (
            "<ol start=3><li>甲<ul><li>乙</li></ul></li><li>丙</li></ol>",
            "甲\n乙\n丙",
            "3. 甲\n   - 乙\n4. 丙",
        ),
        (
            "<p class=MsoListParagraph><span>1.&nbsp;</span><b>甲</b></p><p class=MsoListParagraph><span>2.&nbsp;</span>乙</p>",
            "1. 甲\n2. 乙",
            "1. **甲**\n2. 乙",
        ),
        (
            "<pre><code>let x = 1;</code></pre><p>正文</p>",
            "let x = 1;\n正文",
            "```\nlet x = 1;\n```\n\n正文",
        ),
        (
            "<table><tr><td>甲</td></tr><tr><td>乙</td></tr></table><p>正文</p>",
            "甲\n乙\n正文",
            "| 甲 |\n| --- |\n| 乙 |\n\n正文",
        ),
    ] {
        for newline in ["\n", "\r\n"] {
            for actions in
                [&[][..], &[enter.clone(), enter.clone()], &[enter.clone(), backspace.clone()]]
            {
                let mut app = open_markdown("前\n\n¦\n后", newline);
                let mut history = vec![render(&mut app, &mut shaper)];
                let mut clipboard = crate::clipboard::TestDocumentClipboard::with_html(html, plain);
                assert!(app.dispatch_edit_command(EditCommand::Paste, &mut clipboard).redraw);
                let pasted = render(&mut app, &mut shaper);
                assert_eq!(
                    pasted.source,
                    format!("前{newline}{newline}{markdown}{newline}{newline}后")
                );
                history.push(pasted);
                for action in actions {
                    assert!(app.dispatch_transactional_edit(action.clone()).redraw);
                    history.push(render(&mut app, &mut shaper));
                }
                let before = history.last().expect("已粘贴");
                compose(&mut app, &mut shaper, before);
                assert!(app.dispatch_ime_commit("新".into()).redraw);
                let committed = render(&mut app, &mut shaper);
                assert_eq!(committed.ime.y, before.ime.y);
                assert_eq!(committed.following_y, before.following_y);
                history.push(committed);
                check_history(&mut app, &mut shaper, &history);
            }
        }
    }
}

#[cfg(feature = "markdown-rich")]
#[test]
fn html_ending_in_table_or_code_places_new_input_outside_syntax() {
    let mut shaper = shaping::Shaper::new().expect("字体排版器");
    for (html, plain, markdown) in [
        ("<pre><code>let x = 1;</code></pre>", "let x = 1;", "```\nlet x = 1;\n```"),
        (
            "<table><tr><td>甲</td></tr><tr><td>乙</td></tr></table>",
            "甲\n乙",
            "| 甲 |\n| --- |\n| 乙 |",
        ),
        ("<p>甲</p><hr>", "甲", "甲\n\n---"),
    ] {
        let mut app = open_markdown("前\n\n¦\n后", "\n");
        let original = render(&mut app, &mut shaper);
        let mut clipboard = crate::clipboard::TestDocumentClipboard::with_html(html, plain);
        assert!(app.dispatch_edit_command(EditCommand::Paste, &mut clipboard).redraw);
        let pasted = render(&mut app, &mut shaper);
        compose(&mut app, &mut shaper, &pasted);
        assert!(app.dispatch_ime_commit("新".into()).redraw);
        let committed = render(&mut app, &mut shaper);
        assert_eq!(committed.source, format!("前\n\n{markdown}\n\n新\n\n后"));
        assert_eq!(committed.ime.y, pasted.ime.y);
        assert_eq!(committed.following_y, pasted.following_y);
        check_history(&mut app, &mut shaper, &[original, pasted, committed]);
    }
}

#[test]
fn cocoa_rtf_paste_then_edit_and_undo_preserves_chinese_and_paragraphs() {
    struct CocoaClipboard;
    impl DocumentClipboard for CocoaClipboard {
        fn read_plain_text(&mut self) -> Option<String> {
            panic!("智能粘贴应读取 RTF 快照")
        }

        fn read_snapshot(&mut self) -> Option<ClipboardSnapshot> {
            Some(ClipboardSnapshot {
                plain_text: Some("中文\n加粗\n末行".into()),
                rtf_bytes: Some(b"{\\rtf1\\ansi\\ansicpg936\\cocoartf2909 \\'d6\\'d0\\'ce\\'c4\\\n\\b \\'bc\\'d3\\'b4\\'d6\\b0\\uc0\\u8232 \\'c4\\'a9\\'d0\\'d0}".to_vec()),
                ..ClipboardSnapshot::default()
            })
        }
    }
    let mut shaper = shaping::Shaper::new().expect("字体排版器");
    for newline in ["\n", "\r\n"] {
        let mut app = open_markdown("前\n\n¦\n后", newline);
        let mut history = vec![render(&mut app, &mut shaper)];
        assert!(app.dispatch_edit_command(EditCommand::Paste, &mut CocoaClipboard).redraw);
        let pasted = render(&mut app, &mut shaper);
        assert_eq!(
            pasted.source,
            format!("前{newline}{newline}中文\n\n**加粗**  \n末行{newline}{newline}后")
        );
        history.push(pasted);
        for action in [
            EditIntent::InsertParagraphBreak,
            EditIntent::InsertParagraphBreak,
            EditIntent::DeleteBackward,
        ] {
            assert!(app.dispatch_transactional_edit(action).redraw);
            history.push(render(&mut app, &mut shaper));
        }
        let before = history.last().expect("已退格");
        compose(&mut app, &mut shaper, before);
        assert!(app.dispatch_ime_commit("新".into()).redraw);
        let committed = render(&mut app, &mut shaper);
        assert_eq!(committed.ime.y, before.ime.y);
        assert_eq!(committed.following_y, before.following_y);
        history.push(committed);
        check_history(&mut app, &mut shaper, &history);
    }
}

#[cfg(feature = "markdown-rich")]
#[path = "html_paste_target_tests.rs"]
mod html_targets;
