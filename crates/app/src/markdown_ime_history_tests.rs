#[path = "../../../tests/fixtures/markdown_block_pairs.rs"]
mod block_pairs;

use super::App;
use crate::app_test_session::AppTestSession;
use crate::document_fixture::DocumentFixture;
use ui::plugin::{EditIntent, SemanticEditCommand};

#[derive(Debug, PartialEq)]
struct EditorFrame {
    source: String,
    cursor: usize,
    selection: Option<(usize, usize)>,
    ime: ui::Rect,
    following_y: f32,
}

fn open_markdown(marked: &str, newline: &str) -> App {
    AppTestSession::with_markdown(load_document(marked, newline))
}

fn load_document(marked: &str, newline: &str) -> DocumentFixture {
    let marked = marked.replace("\r\n", "\n").replace('\n', newline);
    let (left, right) = marked.split_once('¦').expect("测试文档标有光标");
    let source = format!("{left}{right}");
    let directory = tempfile::tempdir().expect("测试文档可使用临时目录");
    let path = directory.path().join("history.md");
    std::fs::write(&path, &source).expect("保留原始换行写入测试文档");
    let mut document = DocumentFixture::from_file(&path, 40, 40.0).expect("加载 Markdown");
    document.file_path = None;
    assert_eq!(document.full_text(), source);
    document.cursor_move_to_offset(left.len());
    document
}

fn render(app: &mut App, shaper: &mut shaping::Shaper) -> EditorFrame {
    app.sync_plugin_state();
    let bounds = app.plugin_render_bounds();
    let theme = app.editor_runtime.theme().clone();
    let dpi = app.ui_metrics().dpi;
    let drawing = {
        let mut tab = app.active_tab_session_mut().expect("Markdown 编辑页");
        tab.set_cursor_visible(true);
        tab.render_plugin(bounds, &theme, shaper, dpi)
    };
    let tab = app.active_tab_session().expect("Markdown 编辑页");
    let source = tab.document().full_text();
    let cursor = tab.document().cursor_offset().to_usize();
    let ime =
        app.focused_ime_cursor_rect().unwrap_or_else(|| panic!("光标丢失 {source:?}@{cursor}"));
    // 用实际绘制的光标作独立参照，横坐标以笔画中心为准。
    assert!(
        drawing.cmds.iter().any(|cmd| matches!(cmd,
            ui::core::DrawCmd::FillRect { rect, color, .. } if *color == theme.editor.cursor
                && (rect.x + rect.w * 0.5 - ime.x).abs() < 0.01
                && rect.y == ime.y && rect.h == ime.h
        )),
        "候选区与绘制光标不符 {source:?}@{cursor} {ime:?}"
    );
    let lines = tab.flat_lines();
    let following = lines
        .iter()
        .find(|line| line.text.contains('后'))
        .unwrap_or_else(|| panic!("后段丢失 {source:?}@{cursor}"));
    let following_y = bounds.y + following.rect.y - tab.scroll_y();
    assert!(following_y > ime.y, "后段折上来 {source:?}@{cursor} {ime:?} {following:?}");
    EditorFrame { source, cursor, selection: tab.document().selection_range(), ime, following_y }
}

fn compose(app: &mut App, shaper: &mut shaping::Shaper, before: &EditorFrame) {
    for text in ["x", "xin", "", "xin"] {
        let cursor = (!text.is_empty()).then_some((text.len(), text.len()));
        assert!(app.editor_runtime.update_preedit(app.editor_input_context(), text.into(), cursor));
        let preview = render(app, shaper);
        assert_eq!(preview.source, before.source);
        assert_eq!(preview.cursor, before.cursor);
        assert_eq!(preview.ime.y, before.ime.y, "{before:?} → {preview:?}");
        assert_eq!(preview.following_y, before.following_y, "{before:?} → {preview:?}");
        if text.is_empty() {
            assert_eq!(&preview, before);
        } else {
            assert!(preview.ime.x > before.ime.x, "{before:?} → {preview:?}");
        }
    }
}

fn check_history(app: &mut App, shaper: &mut shaping::Shaper, history: &[EditorFrame]) {
    for expected in history.iter().rev().skip(1) {
        assert!(app.dispatch_semantic_edit(SemanticEditCommand::Undo).redraw);
        assert_eq!(&render(app, shaper), expected, "撤销后应恢复原位置");
    }
    for expected in history.iter().skip(1) {
        assert!(app.dispatch_semantic_edit(SemanticEditCommand::Redo).redraw);
        assert_eq!(&render(app, shaper), expected, "重做后应恢复原位置");
    }
}

fn run_sequence(
    app: &mut App,
    marked: &str,
    newline: &str,
    actions: &[EditIntent],
    shaper: &mut shaping::Shaper,
) {
    for dpi in [1.0, 2.0] {
        app.update_scale_factor(dpi);
        let document = load_document(marked, newline);
        let tab = app.push_entry_for_test(
            document,
            Box::new(textora_markdown::view::MarkdownEditorView::new()),
        );
        let _ = app.activate_editor_tab(tab);
        let mut history = vec![render(app, shaper)];
        for action in actions {
            assert!(app.dispatch_transactional_edit(action.clone()).redraw);
            history.push(render(app, shaper));
        }
        let before = history.last().expect("已有编辑帧");
        compose(app, shaper, before);
        assert!(app.dispatch_ime_commit("新".into()).redraw);
        let committed = render(app, shaper);
        assert!(committed.source[..committed.cursor].ends_with('新'), "{committed:?}");
        assert_eq!(committed.ime.y, before.ime.y, "{before:?} → {committed:?}");
        assert_eq!(committed.following_y, before.following_y, "{before:?} → {committed:?}");
        history.push(committed);
        check_history(app, shaper, &history);
        let closed = app.discard_editor_tab(tab).expect("关闭本轮测试文档");
        let _ = app.apply_editor_tab_outcome(closed);
    }
}

#[test]
fn ime_history_after_repeated_enters_at_adjacent_blocks_and_wrapped_inlines() {
    use EditIntent::{DeleteBackward, InsertParagraphBreak};
    let mut shaper = shaping::Shaper::new().expect("测试需要字体排版器");
    let mut app = AppTestSession::headless();
    let actions =
        [InsertParagraphBreak, InsertParagraphBreak, InsertParagraphBreak, DeleteBackward];
    block_pairs::for_each_block_boundary(|first, suffix, newline| {
        let marked = format!("{first}¦{suffix}");
        run_sequence(&mut app, &marked, newline, &actions, &mut shaper);
    });
    block_pairs::for_each_inline_pair(|first, following, newline| {
        let marked = format!("{first}¦{newline}{newline}{following}");
        run_sequence(&mut app, &marked, newline, &actions, &mut shaper);
        let marked = format!("{first}{newline}{newline}{newline}¦中{newline}{newline}{following}");
        run_sequence(&mut app, &marked, newline, &[DeleteBackward], &mut shaper);
    });
}

#[test]
fn ime_history_after_repeated_enters() {
    use EditIntent::{DeleteBackward, InsertParagraphBreak};
    let mut shaper = shaping::Shaper::new().expect("测试需要字体排版器");
    let mut app = AppTestSession::headless();
    block_pairs::for_each_block_pair(|first, following, newline| {
        let (left, right) = first.split_at(block_pairs::block_end_cursor(first));
        let marked = format!("{left}¦{right}{newline}{newline}{following}");
        run_sequence(
            &mut app,
            &marked,
            newline,
            &[InsertParagraphBreak, InsertParagraphBreak, InsertParagraphBreak, DeleteBackward],
            &mut shaper,
        );
    });
}

#[test]
fn ime_history_after_line_start_backspace() {
    let mut shaper = shaping::Shaper::new().expect("测试需要字体排版器");
    let mut app = AppTestSession::headless();
    block_pairs::for_each_block_pair(|first, following, newline| {
        let marked = format!("{first}{newline}{newline}{newline}¦中{newline}{newline}{following}");
        run_sequence(&mut app, &marked, newline, &[EditIntent::DeleteBackward], &mut shaper);
    });
    for newline in ["\n", "\r\n"] {
        for marked in [
            "    前\n    ¦中\n    后",
            "\t前\n\t¦中\n\t后",
            "```\n前\n¦中\n后\n```",
            "前\\\n¦中\n\n后",
            "前  \n¦中\n\n后",
            "- 前\n- ¦中\n\n后",
            "> 前\n> ¦中\n\n后",
            "- > 前\n  > ¦中\n\n后",
            "> > > 前\n> > > ¦中\n\n后",
            "- 父项\n  - 前\n  - ¦中\n\n后",
        ] {
            run_sequence(&mut app, marked, newline, &[EditIntent::DeleteBackward], &mut shaper);
        }
        for first in [
            "前",
            "前👩🏽‍💻",
            "**前**",
            "[前](a)",
            "# 前",
            "- 前",
            "1. 前",
            "- [x] 前",
            "> 前",
            "> > 前",
        ] {
            let marked = format!("{first}\n\n¦中\n\n后");
            run_sequence(&mut app, &marked, newline, &[EditIntent::DeleteBackward], &mut shaper);
        }
    }
}

fn cancel_preedit(app: &mut App, shaper: &mut shaping::Shaper, expected: &EditorFrame) {
    assert!(app.editor_runtime.update_preedit(app.editor_input_context(), String::new(), None));
    assert_eq!(&render(app, shaper), expected);
}

#[test]
fn ime_history_cancel_allows_redo_and_new_commit_branches_after_undo() {
    use SemanticEditCommand::{Redo, Undo};
    let mut shaper = shaping::Shaper::new().expect("测试需要字体排版器");
    for newline in ["\n", "\r\n"] {
        for marked in [
            "前\n\n¦中\n\n后",
            "前\n\n¦\n后",
            "- 前\n- ¦\n\n后",
            "> 前\n> ¦\n\n后",
            "前\\\n¦中\n\n后",
        ] {
            let mut app = open_markdown(marked, newline);
            let initial = render(&mut app, &mut shaper);
            compose(&mut app, &mut shaper, &initial);
            cancel_preedit(&mut app, &mut shaper, &initial);
            assert!(app.dispatch_transactional_edit(EditIntent::DeleteBackward).redraw);
            let joined = render(&mut app, &mut shaper);
            assert_ne!(joined.source, initial.source);
            compose(&mut app, &mut shaper, &joined);
            assert!(app.dispatch_ime_commit("新".into()).redraw);
            let original_commit = render(&mut app, &mut shaper);
            assert!(app.dispatch_semantic_edit(Undo).redraw);
            assert_eq!(render(&mut app, &mut shaper), joined);
            compose(&mut app, &mut shaper, &joined);
            cancel_preedit(&mut app, &mut shaper, &joined);
            assert!(app.dispatch_semantic_edit(Redo).redraw);
            assert_eq!(render(&mut app, &mut shaper), original_commit);
            compose(&mut app, &mut shaper, &original_commit);
            cancel_preedit(&mut app, &mut shaper, &original_commit);
            assert!(app.dispatch_semantic_edit(Undo).redraw);
            assert_eq!(render(&mut app, &mut shaper), joined);
            compose(&mut app, &mut shaper, &joined);
            assert!(app.dispatch_ime_commit("另".into()).redraw);
            let branch = render(&mut app, &mut shaper);
            assert_eq!(branch.source, original_commit.source.replace('新', "另"));
            let _ = app.dispatch_semantic_edit(Redo);
            assert_eq!(render(&mut app, &mut shaper), branch);
            check_history(&mut app, &mut shaper, &[initial, joined, branch]);
        }
    }
}

#[test]
fn ime_history_across_paragraph_selection_in_both_directions() {
    let mut shaper = shaping::Shaper::new().expect("测试需要字体排版器");
    for newline in ["\n", "\r\n"] {
        let left = "前".len();
        let right = format!("前甲{newline}{newline}乙").len();
        for (anchor, cursor) in [(left, right), (right, left)] {
            let mut app = open_markdown("前¦甲\n\n乙中\n\n后", newline);
            app.active_tab_session_mut()
                .expect("Markdown 编辑页")
                .document_mut()
                .set_selection(Some(anchor), cursor);
            let selected = render(&mut app, &mut shaper);
            assert_eq!(selected.selection, Some((left, right)));
            for text in ["x", "xin"] {
                assert!(app.editor_runtime.update_preedit(
                    app.editor_input_context(),
                    text.into(),
                    Some((text.len(), text.len()))
                ));
                let preview = render(&mut app, &mut shaper);
                assert_eq!(preview.source, selected.source);
                cancel_preedit(&mut app, &mut shaper, &selected);
            }
            assert!(app.editor_runtime.update_preedit(
                app.editor_input_context(),
                "xin".into(),
                Some((3, 3))
            ));
            let preview = render(&mut app, &mut shaper);
            assert!(app.dispatch_ime_commit("新".into()).redraw);
            let committed = render(&mut app, &mut shaper);
            assert_eq!(committed.source, format!("前新中{newline}{newline}后"));
            assert_eq!(preview.ime.y, committed.ime.y);
            assert_eq!(preview.following_y, committed.following_y);
            check_history(&mut app, &mut shaper, &[selected, committed]);
        }
    }
}

#[test]
fn ime_history_in_scrolled_document() {
    let mut shaper = shaping::Shaper::new().expect("测试需要字体排版器");
    let padding = "中英文 mixed\n\n".repeat(40);
    for dpi in [1.0, 2.0] {
        let marked = format!("{padding}前\n\n¦中\n\n后\n\n{padding}");
        let mut app = open_markdown(&marked, "\n");
        app.update_scale_factor(dpi);
        app.sync_plugin_state();
        AppTestSession::render_wysiwyg(&mut app);
        let bounds = app.plugin_render_bounds();
        let target_y = app.focused_ime_cursor_rect().expect("目标光标").y - bounds.y;
        let scroll = target_y - bounds.h * 0.5;
        assert!(scroll > 0.0);
        assert!(
            app.active_tab_session_mut().expect("Markdown 编辑页").restore_plugin_scroll_y(scroll)
        );
        let before = render(&mut app, &mut shaper);
        assert!(before.ime.y >= bounds.y && before.ime.bottom() <= bounds.bottom());
        assert!(app.dispatch_transactional_edit(EditIntent::DeleteBackward).redraw);
        let joined = render(&mut app, &mut shaper);
        assert!(joined.ime.y < before.ime.y);
        compose(&mut app, &mut shaper, &joined);
        assert!(app.dispatch_ime_commit("新".into()).redraw);
        let committed = render(&mut app, &mut shaper);
        assert_eq!(committed.ime.y, joined.ime.y);
        assert_eq!(committed.following_y, joined.following_y);
        check_history(&mut app, &mut shaper, &[before, joined, committed]);
    }
}

#[test]
fn ime_history_backspace_and_undo_without_intermediate_paint() {
    use EditIntent::{DeleteBackward, InsertParagraphBreak};
    let mut shaper = shaping::Shaper::new().expect("测试需要字体排版器");
    for newline in ["\n", "\r\n"] {
        for first in ["前", "- 前", "> 前", "# 前", "    前"] {
            let marked = format!("{first}¦\n\n后");
            let mut app = open_markdown(&marked, newline);
            let initial = render(&mut app, &mut shaper);
            assert!(app.dispatch_transactional_edit(InsertParagraphBreak).redraw);
            let entered = render(&mut app, &mut shaper);
            compose(&mut app, &mut shaper, &entered);
            // 清空预编辑、退格、开始下一次组字可能先于下一帧一起到达。
            assert!(app.editor_runtime.update_preedit(
                app.editor_input_context(),
                String::new(),
                None
            ));
            assert!(app.dispatch_transactional_edit(DeleteBackward).redraw);
            assert!(app.editor_runtime.update_preedit(
                app.editor_input_context(),
                "x".into(),
                Some((1, 1))
            ));
            let preview = render(&mut app, &mut shaper);
            assert!(app.dispatch_ime_commit("新".into()).redraw);
            let committed = render(&mut app, &mut shaper);
            assert_eq!(preview.ime.y, committed.ime.y);
            assert_eq!(preview.following_y, committed.following_y);
            const EDITS_IN_BURST: usize = 3; // 回车、退格、上屏
            for _ in 0..EDITS_IN_BURST {
                assert!(app.dispatch_semantic_edit(SemanticEditCommand::Undo).redraw);
            }
            compose(&mut app, &mut shaper, &initial);
            cancel_preedit(&mut app, &mut shaper, &initial);
            for _ in 0..EDITS_IN_BURST {
                assert!(app.dispatch_semantic_edit(SemanticEditCommand::Redo).redraw);
            }
            assert_eq!(render(&mut app, &mut shaper), committed);
        }
    }
}

#[test]
fn ime_history_at_soft_wrap_after_link() {
    let mut shaper = shaping::Shaper::new().expect("测试需要字体排版器");
    for newline in ["\n", "\r\n"] {
        let mut app = open_markdown("[前](page.md)\n\n¦中\n\n后", newline);
        app.update_scale_factor(2.0);
        let initial = render(&mut app, &mut shaper);
        assert!(app.dispatch_transactional_edit(EditIntent::DeleteBackward).redraw);
        let joined = render(&mut app, &mut shaper);
        // 上一行的余宽可能只容得下首字母。用预编辑字形所在的视觉行校验候选区。
        for text in ["x", "xin", "", "xin"] {
            let cursor = (!text.is_empty()).then_some((text.len(), text.len()));
            assert!(app.editor_runtime.update_preedit(
                app.editor_input_context(),
                text.into(),
                cursor
            ));
            let preview = render(&mut app, &mut shaper);
            assert_eq!(preview.source, joined.source);
            assert_eq!(preview.following_y, joined.following_y);
            if text.is_empty() {
                assert_eq!(preview, joined);
                continue;
            }
            let tab = app.active_tab_session().expect("Markdown 编辑页");
            let lines = tab.flat_lines();
            let row = lines.iter().find(|line| line.text.contains(text)).expect("预编辑文字可见");
            let row_y = app.plugin_render_bounds().y + row.rect.y - tab.scroll_y();
            let center = preview.ime.y + preview.ime.h * 0.5;
            assert!((row_y..row_y + row.rect.h).contains(&center));
            let middle = lines.iter().find(|line| line.text.contains('中')).expect("原文仍在");
            assert!(!middle.text.contains('前'), "链接后的中文应留在下一行");
        }
        assert!(app.dispatch_ime_commit("新".into()).redraw);
        let committed = render(&mut app, &mut shaper);
        assert_eq!(committed.source, format!("[前](page.md)新中{newline}{newline}后"));
        // 上屏后光标已离开链接，地址收起可减少一行。与同一源码直接排版的结果对照。
        let mut fresh = open_markdown("[前](page.md)新¦中\n\n后", newline);
        fresh.update_scale_factor(2.0);
        assert_eq!(committed, render(&mut fresh, &mut shaper));
        let tab = app.active_tab_session().expect("Markdown 编辑页");
        assert!(tab.flat_lines().iter().any(|line| line.text == "前新中"));
        check_history(&mut app, &mut shaper, &[initial, joined, committed]);
    }
}

#[path = "external_markdown_tests.rs"]
mod external_markdown_tests;
