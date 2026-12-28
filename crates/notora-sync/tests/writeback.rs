use std::collections::BTreeMap;

use notora_sync::conversion::project_html;
use notora_sync::conversion::writeback::{WritebackError, rebuild_html};
use pulldown_cmark::{Event, Parser, Tag, TagEnd};

#[test]
fn unchanged_projection_returns_every_original_byte() {
    let html = "<!--NS--><p style=\"color:#420\">不动</p><script>retained()</script>\r\n";
    let attachments = BTreeMap::new();
    let baseline = project_html(html, &attachments);

    assert_eq!(
        rebuild_html(html, &baseline, &baseline.markdown, &attachments).expect("返回原文"),
        html
    );
}

#[test]
fn edits_partial_chinese_emphasis_and_keeps_neighboring_html_bytes() {
    let html = "<section CLASS='custom'>\n<p>请审核<span style='font-weight:700'>这段</span>文字。</p>\n\
        <!--位置-->\n<p style='color:#420;text-align:right'>第二段保留</p></section>";
    let attachments = BTreeMap::new();
    let baseline = project_html(html, &attachments);
    let edited = baseline.markdown.replace("审核", "复核");
    let rebuilt = rebuild_html(html, &baseline, &edited, &attachments).expect("只重建改动段");
    assert_eq!(
        rebuilt,
        "<section CLASS='custom'>\n<p>请复核<strong>这段</strong>文字。</p>\n\
        <!--位置-->\n<p style='color:#420;text-align:right'>第二段保留</p></section>"
    );

    let round_trip = project_html(&rebuilt, &attachments);
    let mut bold = String::new();
    let mut strong = false;
    for event in Parser::new(&round_trip.markdown) {
        match event {
            Event::Start(Tag::Strong) => strong = true,
            Event::End(TagEnd::Strong) => strong = false,
            Event::Text(text) if strong => bold.push_str(&text),
            _ => {}
        }
    }
    assert_eq!(bold, "这段");
}

#[test]
fn preserves_a_remote_image_reference_in_a_changed_paragraph() {
    let image = "<IMG ref='same' src='data:image/gif;base64,fixture' alt='截图' width='600'>";
    let html = format!("<p>之前 {image} 之后。</p><p>其他段落</p>");
    let attachments = BTreeMap::from([("same".into(), "../资源/fixture.gif".into())]);
    let baseline = project_html(&html, &attachments);
    let edited = baseline.markdown.replace("之后", "后面的文字");

    let rebuilt = rebuild_html(&html, &baseline, &edited, &attachments).expect("复用现有图像引用");
    assert_eq!(rebuilt, format!("<p>之前 {image} 后面的文字。</p><p>其他段落</p>"));
}

#[test]
fn inserts_replaces_and_removes_ordinary_blocks_without_reformatting_neighbors() {
    let html = "<div>\n<H2>标题</H2>\n<!--保留这行-->\n<p>中间内容</p>\n<p>末尾内容</p>\n</div>";
    let attachments = BTreeMap::new();
    let baseline = project_html(html, &attachments);

    let inserted = "## 标题\n\n**新增内容**\n\n中间内容\n\n末尾内容\n";
    assert_eq!(
        rebuild_html(html, &baseline, inserted, &attachments).expect("插入一个普通区块"),
        "<div>\n<H2>标题</H2>\n<!--保留这行-->\n<p><strong>新增内容</strong></p><p>中间内容</p>\n<p>末尾内容</p>\n</div>"
    );

    let edited = "## 标题\n\n改过的内容\n\n末尾内容\n";
    assert_eq!(
        rebuild_html(html, &baseline, edited, &attachments).expect("替换一个普通区块"),
        "<div>\n<H2>标题</H2>\n<!--保留这行-->\n<p>改过的内容</p>\n<p>末尾内容</p>\n</div>"
    );

    let deleted = "## 标题\n\n末尾内容\n";
    assert_eq!(
        rebuild_html(html, &baseline, deleted, &attachments).expect("删除一个普通区块"),
        "<div>\n<H2>标题</H2>\n<!--保留这行-->\n\n<p>末尾内容</p>\n</div>"
    );
}

#[test]
fn rejects_repeated_or_reordered_blocks_that_might_change_the_wrong_html() {
    let attachments = BTreeMap::new();
    let repeated = "<p>相同</p><P>相同</P><p>尾部</p>";
    let baseline = project_html(repeated, &attachments);
    assert_eq!(
        rebuild_html(repeated, &baseline, "相同\n\n改了\n\n尾部\n", &attachments),
        Err(WritebackError::AmbiguousAlignment)
    );

    let reordered = "<p>甲</p><p>乙</p><p>丙</p>";
    let baseline = project_html(reordered, &attachments);
    assert_eq!(
        rebuild_html(reordered, &baseline, "乙\n\n丙\n\n甲\n", &attachments),
        Err(WritebackError::AmbiguousAlignment)
    );
}

#[test]
fn reports_the_saved_line_of_the_block_that_overlaps_complex_source_format() {
    let attachments = BTreeMap::new();
    let html = "<p>第一段</p><div style='color:red'><p>彩色段落</p></div><p>末段</p>";
    let baseline = project_html(html, &attachments);
    let edited = format!("新增一段\n\n{}", baseline.markdown.replace("彩色段落", "编辑彩色段落"));

    let error = rebuild_html(html, &baseline, &edited, &attachments).expect_err("复杂区块暂缓写回");
    assert!(error.to_string().contains("本地正文第 5 行"), "{error}");

    let deleted = baseline.markdown.replace("彩色段落\n\n", "");
    let error = rebuild_html(html, &baseline, &deleted, &attachments).expect_err("删除复杂区块");
    assert!(error.to_string().contains("已同步正文第 3 行"), "{error}");
}

#[test]
fn rejects_edits_that_overlap_complex_styles_and_unsafe_markdown() {
    let attachments = BTreeMap::new();
    let html = "<p>首段</p><div style='color:red'><p>彩色段落</p></div>";
    let baseline = project_html(html, &attachments);
    let edited = baseline.markdown.replace("彩色段落", "改了颜色段落");
    assert!(matches!(
        rebuild_html(html, &baseline, &edited, &attachments),
        Err(WritebackError::FormatOverlap(_))
    ));

    let unsafe_link = baseline.markdown.replace("首段", "[打开](javascript:alert%281%29)");
    assert_eq!(
        rebuild_html(html, &baseline, &unsafe_link, &attachments),
        Err(WritebackError::UnsafeReference)
    );
    let active_html = baseline.markdown.replace("首段", "<script>new()</script>");
    assert_eq!(
        rebuild_html(html, &baseline, &active_html, &attachments),
        Err(WritebackError::UnsupportedMarkdown)
    );
}

#[test]
fn refuses_an_image_without_a_confirmed_remote_reference() {
    let attachments = BTreeMap::new();
    let html = "<p>首段</p>";
    let baseline = project_html(html, &attachments);
    assert_eq!(
        rebuild_html(html, &baseline, "首段 ![新图](./local.png)\n", &attachments),
        Err(WritebackError::UnresolvedImage)
    );
}

#[test]
fn unchanged_text_and_style_reuse_html_when_markdown_delimiters_change() {
    let html = "<p>看 <b style='font-weight:700'>重点</b>。</p>";
    let attachments = BTreeMap::new();
    let baseline = project_html(html, &attachments);

    assert_eq!(
        rebuild_html(html, &baseline, "看 __重点__。\n", &attachments).expect("样式语义相同"),
        html
    );
}

#[test]
fn changes_are_checked_after_markdown_code_table_and_list_round_trip() {
    let html = "<p>保留</p>";
    let attachments = BTreeMap::new();
    let baseline = project_html(html, &attachments);
    let edited = "保留\n\n> 摘要\n\n1. 一级\n\n   - 二级\n\n```rust\n  let x = 1;\n\n```\n\n\
        | 表头 | 值 |\n| --- | --- |\n| 表达式 | `a \\| b` |\n";

    let rebuilt = rebuild_html(html, &baseline, edited, &attachments).expect("插入 Markdown 区块");
    assert!(rebuilt.starts_with(html));
    assert!(rebuilt.contains("<ol><li><p>一级</p><ul><li>二级</li></ul></li></ol>"), "{rebuilt}");
    assert!(rebuilt.contains("<pre><code class=\"language-rust\">  let x = 1;\n\n</code></pre>"));
    assert!(rebuilt.contains("<td><code>a | b</code></td>"));
}

#[test]
fn preserves_untouched_table_caption_as_part_of_its_source_block() {
    let table =
        "<TABLE><caption>说明</caption><tr><th>名称</th></tr><tr><td>记录</td></tr></TABLE>";
    let html = format!("<p>修改所在段</p>{table}");
    let attachments = BTreeMap::new();
    let baseline = project_html(&html, &attachments);
    let edited = baseline.markdown.replace("修改所在段", "修订说明");

    assert_eq!(
        rebuild_html(&html, &baseline, &edited, &attachments).expect("表格保持字节相同"),
        format!("<p>修订说明</p>{table}")
    );
}

#[test]
fn ambiguous_changes_across_containers_are_rejected() {
    let html = "<div><p>前一节</p></div><div><p>后一节</p></div>";
    let attachments = BTreeMap::new();
    let baseline = project_html(html, &attachments);

    assert_eq!(
        rebuild_html(html, &baseline, "修改甲\n\n修改乙\n", &attachments),
        Err(WritebackError::AmbiguousAlignment)
    );
}

#[test]
fn inserts_into_an_empty_note_without_losing_its_document_wrapper() {
    let html = "<html><body><div><p><br></p></div></body></html>";
    let attachments = BTreeMap::new();
    let baseline = project_html(html, &attachments);
    assert!(baseline.markdown.is_empty());

    assert_eq!(
        rebuild_html(html, &baseline, "第一段\n", &attachments).expect("首次添加正文"),
        "<html><body><div><p><br></p><p>第一段</p></div></body></html>",
    );
}

#[test]
fn refuses_to_copy_an_active_original_image_address_into_a_rebuilt_block() {
    let html = "<p>之前<img ref='same' src='javascript:alert(1)' alt='图'>之后</p>";
    let attachments = BTreeMap::from([("same".into(), "../asset.png".into())]);
    let baseline = project_html(html, &attachments);
    let edited = baseline.markdown.replace("之后", "这里已修改");

    assert!(matches!(
        rebuild_html(html, &baseline, &edited, &attachments),
        Err(WritebackError::FormatOverlap(_))
    ));
}

#[test]
fn first_upload_preserves_runs_of_spaces_in_paragraphs_and_emphasis() {
    let markdown = "甲  乙   丙\n\n**丁  戊**\n";
    let refs = BTreeMap::new();
    let html = rebuild_html("", &project_html("", &refs), markdown, &refs).expect("保留连续空格");
    let roundtrip = project_html(&html, &refs);
    assert_eq!(roundtrip.markdown.trim_end(), markdown.trim_end());
}

#[test]
fn first_upload_preserves_indented_code_and_inner_spaces() {
    let markdown = "正文\n\n    alpha  beta\n\n    gamma\n\n结尾\n";
    let refs = BTreeMap::new();
    let html = rebuild_html("", &project_html("", &refs), markdown, &refs).expect("保留代码缩进");
    assert!(html.contains("<pre><code>alpha  beta\n\ngamma\n</code></pre>"), "{html}");
}

#[test]
fn edits_inserts_and_merges_note_station_div_paragraphs() {
    let html = "<div><div>第一行</div><div><br></div><div>第二行</div><div>保留末尾</div></div>";
    let attachments = BTreeMap::new();
    let baseline = project_html(html, &attachments);
    assert_eq!(baseline.markdown, "第一行\n\n第二行\n\n保留末尾\n");

    let single_edit = "改后第一行\n\n第二行\n\n保留末尾\n";
    let rebuilt =
        rebuild_html(html, &baseline, single_edit, &attachments).expect("支持修改原生 div 段落");
    assert!(rebuilt.ends_with("<div>第二行</div><div>保留末尾</div></div>"), "{rebuilt}");
    assert_eq!(project_html(&rebuilt, &attachments).markdown, single_edit);

    let inserted = "第一行\n\n插入段\n\n第二行\n\n保留末尾\n";
    let rebuilt =
        rebuild_html(html, &baseline, inserted, &attachments).expect("支持在 div 段落间插入");
    assert!(rebuilt.ends_with("<div>保留末尾</div></div>"), "{rebuilt}");
    assert_eq!(project_html(&rebuilt, &attachments).markdown, inserted);

    let expanded = "甲\n\n乙\n\n丙\n\n保留末尾\n";
    let rebuilt =
        rebuild_html(html, &baseline, expanded, &attachments).expect("支持相邻 div 多段增删");
    assert!(rebuilt.ends_with("<div>保留末尾</div></div>"), "{rebuilt}");
    assert_eq!(project_html(&rebuilt, &attachments).markdown, expanded);

    let merged = "合并一段\n\n保留末尾\n";
    let rebuilt =
        rebuild_html(html, &baseline, merged, &attachments).expect("支持相邻 div 多段合并");
    assert!(rebuilt.ends_with("<div>保留末尾</div></div>"), "{rebuilt}");
    assert_eq!(project_html(&rebuilt, &attachments).markdown, merged);
}

#[test]
fn replaces_contiguous_sibling_blocks_when_paragraph_count_changes() {
    let html =
        "<section CLASS='custom'><p>段一</p>\n<p>段二</p>\n<!--保留注释--><p>段三</p></section>";
    let attachments = BTreeMap::new();
    let baseline = project_html(html, &attachments);

    let expanded = "## 新标题\n\n新段一\n\n新段二\n\n段三\n";
    let rebuilt =
        rebuild_html(html, &baseline, expanded, &attachments).expect("同容器相邻多段可扩展");
    assert!(rebuilt.starts_with("<section CLASS='custom'>"), "{rebuilt}");
    assert!(rebuilt.ends_with("<!--保留注释--><p>段三</p></section>"), "{rebuilt}");
    assert_eq!(project_html(&rebuilt, &attachments).markdown, expanded);

    let merged = "合并成一段\n\n段三\n";
    let rebuilt =
        rebuild_html(html, &baseline, merged, &attachments).expect("同容器相邻多段可合并");
    assert!(rebuilt.ends_with("<!--保留注释--><p>段三</p></section>"), "{rebuilt}");
    assert_eq!(project_html(&rebuilt, &attachments).markdown, merged);

    let with_inner_comment = "<section><p>段一</p><!--夹在中间--><p>段二</p></section>";
    let comment_baseline = project_html(with_inner_comment, &attachments);
    assert_eq!(
        rebuild_html(with_inner_comment, &comment_baseline, "甲\n\n乙\n\n丙\n", &attachments),
        Err(WritebackError::AmbiguousAlignment)
    );
}

#[test]
fn preserves_literal_dollar_signs_in_prose_without_math_rejection() {
    let html = "<p>环境变量说明</p>";
    let attachments = BTreeMap::new();
    let baseline = project_html(html, &attachments);
    let edited = "配置 PATH=$HOME/bin:$PATH 或连接 $USER@$HOST，预算 $10 到 $20。\n";

    let rebuilt =
        rebuild_html(html, &baseline, edited, &attachments).expect("普通美元符号不应误判为公式");
    assert!(rebuilt.contains("PATH=$HOME/bin:$PATH"), "{rebuilt}");
    assert!(rebuilt.contains("$USER@$HOST"), "{rebuilt}");
}

#[test]
fn reports_subdivided_writeback_errors_for_unsupported_markdown_constructs() {
    let html = "<p>首段</p>";
    let attachments = BTreeMap::new();
    let baseline = project_html(html, &attachments);

    assert_eq!(
        rebuild_html(html, &baseline, "- [ ] 待办事项\n", &attachments),
        Err(WritebackError::TaskList)
    );
    assert_eq!(
        rebuild_html(html, &baseline, "| 列 |\n| :---: |\n| 值 |\n", &attachments),
        Err(WritebackError::AlignedTable)
    );
    assert_eq!(
        rebuild_html(html, &baseline, "[链接][ref]\n\n[ref]: https://example.test\n", &attachments),
        Err(WritebackError::ReferenceDefinition)
    );
    assert_eq!(
        rebuild_html(html, &baseline, "# 标题 {#custom}\n", &attachments),
        Err(WritebackError::HeadingAttributes)
    );
    assert_eq!(
        rebuild_html(html, &baseline, "```rust,ignore\nlet x = 1;\n```\n", &attachments),
        Err(WritebackError::CodeBlockLanguage)
    );
    assert_eq!(
        rebuild_html(html, &baseline, "---\ntitle: note\n---\n\n正文\n", &attachments),
        Err(WritebackError::MetadataBlock)
    );
}
