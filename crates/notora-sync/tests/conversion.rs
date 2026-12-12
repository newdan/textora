use std::collections::BTreeMap;

use notora_sync::conversion::{LimitationKind, project_html};
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

fn markdown_events(markdown: &str) -> Vec<Event<'_>> {
    Parser::new_ext(markdown, Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH).collect()
}

fn styled_text(markdown: &str, opening: Tag<'_>, closing: TagEnd) -> String {
    let mut styled = String::new();
    let mut inside = false;
    for event in markdown_events(markdown) {
        match event {
            Event::Start(tag) if tag == opening => inside = true,
            Event::End(tag) if tag == closing => inside = false,
            Event::Text(text) if inside => styled.push_str(&text),
            _ => {}
        }
    }
    styled
}

#[test]
fn preserves_bold_at_chinese_punctuation_and_css_cancellation() {
    let html = "<p>安排<span style=\"font-weight: 700\">（重点）</span>在周五。</p>\n\
        <p><strong>看<span style=\"font-weight: normal\">原文</span>再确认</strong></p>\n\
        <p>已经<em style=\"font-style: oblique\">预约</em>后天，<del>昨天</del>取消。</p>";
    let projection = project_html(html, &BTreeMap::new());

    assert_eq!(styled_text(&projection.markdown, Tag::Strong, TagEnd::Strong), "（重点）看再确认");
    assert_eq!(styled_text(&projection.markdown, Tag::Emphasis, TagEnd::Emphasis), "预约");
    assert_eq!(
        styled_text(&projection.markdown, Tag::Strikethrough, TagEnd::Strikethrough),
        "昨天"
    );
    assert!(projection.limitations.is_empty());
}

#[test]
fn records_exact_utf8_ranges_for_balanced_source_blocks() {
    let html = "<div><h2>周会</h2>\n<p title=\"a>b\">观察 <b>第二段</b></p><!-- comment --></div>";
    let projection = project_html(html, &BTreeMap::new());
    let ranges: Vec<_> = projection
        .blocks
        .iter()
        .map(|block| {
            (
                &html[block.html_range.clone().expect("balanced HTML has a source range")],
                &projection.markdown[block.markdown_range.clone()],
            )
        })
        .collect();
    assert_eq!(
        ranges,
        vec![
            ("<h2>周会</h2>", "## 周会"),
            ("<p title=\"a>b\">观察 <b>第二段</b></p>", "观察 **第二段**")
        ]
    );
}

#[test]
fn malformed_source_has_no_certified_ranges() {
    let projection = project_html("<p>第一段<p>第二段</p>", &BTreeMap::new());
    assert_eq!(projection.markdown.trim(), "第一段\n\n第二段");
    assert!(projection.blocks.iter().all(|block| block.html_range.is_none()));
}

#[test]
fn converts_nested_lists_and_preserves_code_language_and_whitespace() {
    let html = "<ol start=\"4\"><li>外层<ul><li>内层</li></ul></li></ol>\
        <pre><code class=\"language-rust\">  let a = ```;\n\n</code></pre>\
        <blockquote><p>断行<br>第二行</p></blockquote>";
    let projection = project_html(html, &BTreeMap::new());
    let events = markdown_events(&projection.markdown);
    assert!(events.contains(&Event::Start(Tag::List(Some(4)))));
    assert!(events.contains(&Event::Start(Tag::List(None))));
    assert!(events.contains(&Event::Start(Tag::CodeBlock(pulldown_cmark::CodeBlockKind::Fenced(
        "rust".into(),
    )))));
    assert!(events.contains(&Event::Text("  let a = ```;\n\n".into())));
    assert!(events.contains(&Event::HardBreak));
}

#[test]
fn projects_simple_tables_and_reports_complex_layout_with_readable_content() {
    let html = "<table><thead><tr><th>功能</th><th>详情</th></tr></thead>\
        <tbody><tr><td>A | B</td><td><b>重要</b></td></tr></tbody></table>\
        <table><tr><td colspan=\"2\" style=\"color: blue\">跨列保留</td></tr></table>";
    let projection = project_html(html, &BTreeMap::new());
    let events = markdown_events(&projection.markdown);
    assert!(events.iter().any(|event| matches!(event, Event::Start(Tag::Table(_)))));
    assert!(projection.markdown.contains("跨列保留"));
    assert!(projection.limitations.iter().any(|item| item.kind == LimitationKind::ComplexLayout));
    assert!(
        projection.limitations.iter().any(|item| item.kind == LimitationKind::UnsupportedStyle)
    );
}

#[test]
fn matches_embedded_images_only_within_the_provided_manifest() {
    let html = "<p>开始<img ref=\"pic\" src=\"data:image/gif;base64,placeholder\" alt=\"截图\">\
        结束<img ref=\"pic\" alt=\"重复\"><img ref=\"missing\" src=\"https://example.test/fake.jpg\" alt=\"缺图\"></p>\
        <p><img src=\"https://example.test/picture.png\" alt=\"外部图\">\
        <a href=\"javascript:alert(1)\">保留链接文字</a><img src=\"file:///tmp/file.png\" alt=\"本机图\">\
        <script>window.alert('secret')</script></p>";
    let attachments = BTreeMap::from([(
        "pic".into(),
        "../Note%20Station%20%E8%B5%84%E6%BA%90/example.png".into(),
    )]);
    let projection = project_html(html, &attachments);
    let images: Vec<_> = markdown_events(&projection.markdown)
        .into_iter()
        .filter_map(|event| match event {
            Event::Start(Tag::Image { dest_url, .. }) => Some(dest_url.into_string()),
            _ => None,
        })
        .collect();
    assert_eq!(
        images,
        [attachments["pic"].as_str(), &attachments["pic"], "https://example.test/picture.png"]
    );
    assert!(projection.markdown.contains("保留链接文字"));
    assert!(projection.markdown.contains("缺图"));
    assert!(projection.markdown.contains("本机图"));
    assert!(!projection.markdown.contains("placeholder"));
    assert!(!projection.markdown.contains("fake.jpg"));
    assert!(!projection.markdown.contains("window.alert"));
    assert!(!projection.markdown.contains("javascript:"));
    assert!(projection.limitations.iter().any(|item| item.kind == LimitationKind::MissingImage));
    assert!(projection.limitations.iter().any(|item| item.kind == LimitationKind::UnsafeLink));
    assert!(projection.limitations.iter().any(|item| item.kind == LimitationKind::ActiveContent));
}

#[test]
fn preserves_overlapping_styles_and_link_label_cancellation() {
    let html = "<p>一<b>粗<i>粗斜</i>粗</b>二<i>斜<b>粗斜</b>斜</i>三</p>\
        <p><b><i>前<span style=\"font-style:normal\">中</span>后</i></b></p>\
        <p><b><a href=\"https://example.test/\">加粗<span style=\"font-weight:normal\">普通</span></a></b></p>";
    let projection = project_html(html, &BTreeMap::new());

    assert_eq!(
        styled_text(&projection.markdown, Tag::Strong, TagEnd::Strong),
        "粗粗斜粗粗斜前中后加粗",
        "{}",
        projection.markdown,
    );
    assert_eq!(
        styled_text(&projection.markdown, Tag::Emphasis, TagEnd::Emphasis),
        "粗斜斜粗斜斜前后",
        "{}",
        projection.markdown,
    );
}

#[test]
fn keeps_captions_and_inline_code_pipes_in_table_cells() {
    let html = "<table><caption>观察记录</caption><thead><tr><th>表达式</th></tr></thead>\
        <tbody><tr><td><code>a | b</code></td></tr></tbody></table>";
    let projection = project_html(html, &BTreeMap::new());

    assert!(markdown_events(&projection.markdown).contains(&Event::Code("a | b".into())));
    assert!(projection.markdown.contains("观察记录"));
}
