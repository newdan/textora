//! Project remote HTML into safe, editable Markdown while retaining coordinates in the original.

mod source_ranges;
mod style;
pub mod writeback;

use std::collections::BTreeMap;
use std::fmt::Write;
use std::ops::Range;

use ego_tree::NodeRef;
use scraper::{ElementRef, Html, Node};
use serde::{Deserialize, Serialize};
use url::Url;

use source_ranges::SourceRanges;
use style::{InlineBuffer, InlineStyle, escape_text};

pub const CONVERTER_VERSION: u32 = 1;

const PRESERVED_SPACES_STYLE: &str = "white-space: pre-wrap";
const MAX_RENDER_DEPTH: usize = 64;
const MAX_ORDERED_LIST_NUMBER: u32 = 999_999_999;
const MIN_CODE_FENCE_LENGTH: usize = 3;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Projection {
    pub markdown: String,
    pub blocks: Vec<SourceBlock>,
    pub limitations: Vec<FormatLimitation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceBlock {
    /// UTF-8 byte range in the projected Markdown.
    pub markdown_range: Range<usize>,
    /// Original UTF-8 byte range when the explicit HTML structure was verified.
    pub html_range: Option<Range<usize>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormatLimitation {
    pub kind: LimitationKind,
    pub html_range: Option<Range<usize>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LimitationKind {
    ComplexLayout,
    UnsupportedStyle,
    UnsupportedElement,
    ActiveContent,
    MissingImage,
    UnsafeLink,
    NestingLimit,
}

/// The manifest supplies encoded, note-relative image paths from this note only.
pub fn project_html(html: &str, attachments: &BTreeMap<String, String>) -> Projection {
    let fragment = Html::parse_fragment(html);
    let mut renderer = Renderer {
        attachments,
        source_ranges: SourceRanges::new(&fragment, html),
        limitations: Vec::new(),
    };
    let rendered = renderer.blocks(fragment.root_element(), InlineStyle::default(), 0);
    let mut projection = Projection { limitations: renderer.limitations, ..Projection::default() };
    for block in rendered {
        if !projection.markdown.is_empty() {
            projection.markdown.push_str("\n\n");
        }
        let start = projection.markdown.len();
        projection.markdown.push_str(&block.markdown);
        projection.blocks.push(SourceBlock {
            markdown_range: start..projection.markdown.len(),
            html_range: block.html_range,
        });
    }
    if !projection.markdown.is_empty() {
        projection.markdown.push('\n');
    }
    projection
}

struct RenderedBlock {
    markdown: String,
    html_range: Option<Range<usize>>,
}

type HtmlNode<'a> = NodeRef<'a, Node>;

struct Renderer<'a> {
    attachments: &'a BTreeMap<String, String>,
    source_ranges: SourceRanges,
    limitations: Vec<FormatLimitation>,
}

impl Renderer<'_> {
    fn blocks(
        &mut self,
        element: ElementRef<'_>,
        inherited: InlineStyle,
        depth: usize,
    ) -> Vec<RenderedBlock> {
        let mut blocks = Vec::new();
        let mut pending = InlineBuffer::default();
        for node in element.children() {
            if let Some(child) =
                ElementRef::wrap(node).filter(|child| block_element(child.value().name()))
            {
                self.flush_paragraph(&mut pending, &mut blocks);
                self.render_block(child, inherited, depth + 1, &mut blocks);
            } else {
                self.inline(node, inherited, depth + 1, &mut pending);
            }
        }
        self.flush_paragraph(&mut pending, &mut blocks);
        blocks
    }

    fn flush_paragraph(&self, paragraph: &mut InlineBuffer, blocks: &mut Vec<RenderedBlock>) {
        let markdown = std::mem::take(paragraph).finish();
        if !markdown.is_empty() {
            blocks.push(RenderedBlock { markdown, html_range: None });
        }
    }

    fn render_block(
        &mut self,
        element: ElementRef<'_>,
        inherited: InlineStyle,
        depth: usize,
        blocks: &mut Vec<RenderedBlock>,
    ) {
        let Some(style) = self.formatting(element, inherited, depth) else { return };
        let tag = element.value().name();
        let markdown = match tag {
            "p" => self.inlines(element, style, depth, false),
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => self.heading(element, style, depth),
            "pre" => fenced_code(element),
            "blockquote" => quote(&joined_blocks(self.blocks(element, style, depth))),
            "ul" | "ol" => self.list(element, style, depth),
            "table" => self.table(element, style, depth),
            "hr" => String::from("---"),
            _ => {
                self.report_block_attributes(element);
                blocks.extend(self.blocks(element, style, depth));
                return;
            }
        };
        if !markdown.is_empty() {
            blocks.push(RenderedBlock { markdown, html_range: self.source_ranges.get(element) });
        }
    }

    fn heading(&mut self, element: ElementRef<'_>, style: InlineStyle, depth: usize) -> String {
        let level = usize::from(element.value().name().as_bytes()[1] - b'0');
        let title = self.inlines(element, style, depth, false);
        if title.is_empty() {
            return String::new();
        }
        format!("{} {}", "#".repeat(level), title.replace("  \n", " "))
    }

    fn list(&mut self, element: ElementRef<'_>, style: InlineStyle, depth: usize) -> String {
        let ordered = element.value().name() == "ol";
        let mut number =
            element.attr("start").and_then(|start| start.parse::<u32>().ok()).unwrap_or(1);
        if number > MAX_ORDERED_LIST_NUMBER || element.attr("reversed").is_some() {
            self.report(LimitationKind::ComplexLayout, element);
            number = number.min(MAX_ORDERED_LIST_NUMBER);
        }
        let mut items = Vec::new();
        for item in element.child_elements().filter(|child| child.value().name() == "li") {
            let Some(item_style) = self.formatting(item, style, depth + 1) else { continue };
            if item.attr("value").is_some() {
                self.report(LimitationKind::ComplexLayout, item);
            }
            let marker = if ordered { format!("{number}.") } else { "-".into() };
            let body = joined_blocks(self.blocks(item, item_style, depth + 1));
            items.push(indent_list_item(&marker, &body));
            number = (number + 1).min(MAX_ORDERED_LIST_NUMBER);
        }
        items.join("\n")
    }

    fn table(&mut self, element: ElementRef<'_>, style: InlineStyle, depth: usize) -> String {
        let caption = self.table_caption(element, style, depth);
        let rows = self.table_rows(element, style, depth);
        let Some(first) = rows.first() else { return caption };
        let width = first.len();
        let has_header = width > 0 && first.iter().all(|cell| cell.header);
        let body = if has_header { &rows[1..] } else { &rows[..] };
        let simple = width > 0
            && rows.iter().all(|row| row.len() == width && row.iter().all(|cell| !cell.complex))
            && body.iter().all(|row| row.iter().all(|cell| !cell.header));
        let table = if simple {
            simple_table(first, body, has_header)
        } else {
            self.report(LimitationKind::ComplexLayout, element);
            rows.into_iter()
                .map(|row| {
                    row.into_iter().map(|cell| cell.markdown).collect::<Vec<_>>().join(" · ")
                })
                .collect::<Vec<_>>()
                .join("\n\n")
        };
        if caption.is_empty() { table } else { format!("{caption}\n\n{table}") }
    }

    fn table_caption(
        &mut self,
        element: ElementRef<'_>,
        style: InlineStyle,
        depth: usize,
    ) -> String {
        let Some(caption) =
            element.child_elements().find(|child| child.value().name() == "caption")
        else {
            return String::new();
        };
        let Some(caption_style) = self.formatting(caption, style, depth + 1) else {
            return String::new();
        };
        self.inlines(caption, caption_style, depth + 1, false)
    }

    fn table_rows(
        &mut self,
        element: ElementRef<'_>,
        style: InlineStyle,
        depth: usize,
    ) -> Vec<Vec<TableCell>> {
        let mut rows = Vec::new();
        for child in element.child_elements() {
            let tag = child.value().name();
            if tag == "caption" {
                continue;
            }
            let Some(child_style) = self.formatting(child, style, depth + 1) else { continue };
            match tag {
                "thead" | "tbody" | "tfoot" => {
                    rows.extend(self.table_rows(child, child_style, depth + 1))
                }
                "tr" => rows.push(self.table_row(child, child_style, depth + 1)),
                "colgroup" => self.report(LimitationKind::ComplexLayout, child),
                _ => {}
            }
        }
        rows
    }

    fn table_row(
        &mut self,
        element: ElementRef<'_>,
        style: InlineStyle,
        depth: usize,
    ) -> Vec<TableCell> {
        let mut cells = Vec::new();
        for cell in
            element.child_elements().filter(|child| matches!(child.value().name(), "td" | "th"))
        {
            let Some(cell_style) = self.formatting(cell, style, depth + 1) else { continue };
            let contains_blocks =
                cell.child_elements().any(|child| block_element(child.value().name()));
            let merged = ["colspan", "rowspan"]
                .into_iter()
                .any(|attribute| cell.attr(attribute).is_some_and(|value| value != "1"));
            let markdown = if contains_blocks {
                joined_blocks(self.blocks(cell, cell_style, depth + 1))
                    .lines()
                    .filter(|line| !line.is_empty())
                    .collect::<Vec<_>>()
                    .join("<br>")
            } else {
                self.inlines(cell, cell_style, depth + 1, true)
            };
            cells.push(TableCell {
                markdown,
                header: cell.value().name() == "th",
                complex: contains_blocks || merged,
            });
        }
        cells
    }

    fn inlines(
        &mut self,
        element: ElementRef<'_>,
        inherited: InlineStyle,
        depth: usize,
        table_cell: bool,
    ) -> String {
        let mut buffer = InlineBuffer::new(table_cell);
        for child in element.children() {
            self.inline(child, inherited, depth + 1, &mut buffer);
        }
        buffer.finish()
    }

    fn inline(
        &mut self,
        node: HtmlNode<'_>,
        inherited: InlineStyle,
        depth: usize,
        buffer: &mut InlineBuffer,
    ) {
        if let Node::Text(text) = node.value() {
            buffer.text(text, inherited);
            return;
        }
        let Some(element) = ElementRef::wrap(node) else { return };
        if element.value().name() == "span"
            && element
                .attr("style")
                .is_some_and(|css| css.trim_end_matches([';', ' ']) == PRESERVED_SPACES_STYLE)
            && element.value().attrs().count() == 1
            && element.child_elements().next().is_none()
            && let Some(spaces) = element.text().next()
            && spaces.bytes().all(|byte| byte == b' ')
            && element.children().count() == 1
        {
            buffer.atom(spaces.to_owned(), inherited);
            return;
        }
        let Some(style) = self.formatting(element, inherited, depth) else { return };
        match element.value().name() {
            "br" => buffer.line_break(),
            "code" | "kbd" | "samp" => buffer.code(inline_code(element), style),
            "a" => self.link(element, style, depth, buffer),
            "img" => self.image(element, style, buffer),
            "wbr" => {}
            tag => {
                if !supported_inline(tag) {
                    self.report(LimitationKind::UnsupportedElement, element);
                }
                for child in element.children() {
                    self.inline(child, style, depth + 1, buffer);
                }
            }
        }
    }

    fn link(
        &mut self,
        element: ElementRef<'_>,
        style: InlineStyle,
        depth: usize,
        buffer: &mut InlineBuffer,
    ) {
        if let Some(href) = element.attr("href") {
            if let Some(target) = external_url(href, UrlKind::Link) {
                let label = self.inlines(element, style, depth, buffer.is_table_cell());
                buffer.atom(
                    markdown_link("", &label, &target, element.attr("title")),
                    InlineStyle::default(),
                );
                return;
            }
            self.report(LimitationKind::UnsafeLink, element);
        }
        for child in element.children() {
            self.inline(child, style, depth + 1, buffer);
        }
    }

    fn image(&mut self, element: ElementRef<'_>, style: InlineStyle, buffer: &mut InlineBuffer) {
        let alt = element.attr("alt").filter(|text| !text.is_empty()).unwrap_or("图片");
        let target = if let Some(reference) = element.attr("ref") {
            self.attachments.get(reference).filter(|path| relative_image_url(path)).cloned()
        } else {
            element.attr("src").and_then(|source| external_url(source, UrlKind::Image))
        };
        let Some(target) = target else {
            self.report(LimitationKind::MissingImage, element);
            buffer.text(alt, style);
            return;
        };
        let mut label = String::new();
        escape_text(&alt.split_whitespace().collect::<Vec<_>>().join(" "), &mut label);
        buffer.atom(markdown_link("!", &label, &target, element.attr("title")), style);
    }

    fn formatting(
        &mut self,
        element: ElementRef<'_>,
        mut inherited: InlineStyle,
        depth: usize,
    ) -> Option<InlineStyle> {
        if depth > MAX_RENDER_DEPTH {
            self.report(LimitationKind::NestingLimit, element);
            return None;
        }
        let name = element.value().name();
        if active_element(name) {
            self.report(LimitationKind::ActiveContent, element);
            return None;
        }
        if matches!(name, "head" | "title" | "template" | "meta" | "link" | "base")
            || element.attr("hidden").is_some()
        {
            return None;
        }
        inherited.apply_tag(name);
        let report = element.attr("style").map_or_else(Default::default, |css| {
            inherited.apply_declarations(&css.to_ascii_lowercase())
        });
        if report.unsupported
            || ["align", "color", "face", "size", "bgcolor"]
                .iter()
                .any(|name| element.attr(name).is_some())
        {
            self.report(LimitationKind::UnsupportedStyle, element);
        }
        let hidden = report.hidden;
        (!hidden).then_some(inherited)
    }

    fn report_block_attributes(&mut self, element: ElementRef<'_>) {
        if matches!(element.value().name(), "center" | "figure" | "figcaption" | "dl" | "dd" | "dt")
        {
            self.report(LimitationKind::ComplexLayout, element);
        }
    }

    fn report(&mut self, kind: LimitationKind, element: ElementRef<'_>) {
        self.limitations
            .push(FormatLimitation { kind, html_range: self.source_ranges.get(element) });
    }
}

struct TableCell {
    markdown: String,
    header: bool,
    complex: bool,
}

fn block_element(name: &str) -> bool {
    matches!(
        name,
        "p" | "div"
            | "section"
            | "article"
            | "main"
            | "aside"
            | "header"
            | "footer"
            | "center"
            | "figure"
            | "figcaption"
            | "dl"
            | "dt"
            | "dd"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "pre"
            | "blockquote"
            | "ul"
            | "ol"
            | "table"
            | "hr"
    )
}

fn supported_inline(name: &str) -> bool {
    matches!(name, "span" | "strong" | "b" | "i" | "em" | "del" | "s" | "strike")
}

fn active_element(name: &str) -> bool {
    matches!(
        name,
        "script"
            | "style"
            | "iframe"
            | "object"
            | "embed"
            | "applet"
            | "svg"
            | "canvas"
            | "audio"
            | "video"
            | "form"
            | "input"
            | "button"
            | "select"
            | "textarea"
    )
}

fn joined_blocks(blocks: Vec<RenderedBlock>) -> String {
    blocks.into_iter().map(|block| block.markdown).collect::<Vec<_>>().join("\n\n")
}

fn quote(body: &str) -> String {
    body.split('\n')
        .map(|line| if line.is_empty() { ">".into() } else { format!("> {line}") })
        .collect::<Vec<_>>()
        .join("\n")
}

fn indent_list_item(marker: &str, body: &str) -> String {
    let Some((first, remaining)) = body.split_once('\n') else {
        return if body.is_empty() { marker.into() } else { format!("{marker} {body}") };
    };
    let indent = " ".repeat(marker.len() + 1);
    let mut output = format!("{marker} {first}");
    for line in remaining.split('\n') {
        output.push('\n');
        if !line.is_empty() {
            output.push_str(&indent);
            output.push_str(line);
        }
    }
    output
}

fn simple_table(first: &[TableCell], body: &[Vec<TableCell>], has_header: bool) -> String {
    let mut markdown = if has_header {
        table_line(first.iter().map(|cell| cell.markdown.as_str()))
    } else {
        table_line(std::iter::repeat_n("", first.len()))
    };
    markdown.push('\n');
    markdown.push_str(&table_line(std::iter::repeat_n("---", first.len())));
    for row in body {
        markdown.push('\n');
        markdown.push_str(&table_line(row.iter().map(|cell| cell.markdown.as_str())));
    }
    markdown
}

fn table_line<'a>(cells: impl Iterator<Item = &'a str>) -> String {
    let mut line = "|".to_owned();
    for cell in cells {
        // Writing to a String cannot fail.
        let _ = write!(line, " {cell} |");
    }
    line
}

fn fenced_code(element: ElementRef<'_>) -> String {
    let code = visible_code(element);
    let delimiter = backticks(&code, MIN_CODE_FENCE_LENGTH);
    let language = element
        .child_elements()
        .find(|child| child.value().name() == "code")
        .and_then(|child| child.attr("class"))
        .and_then(|class| {
            class.split_ascii_whitespace().find_map(|word| word.strip_prefix("language-"))
        })
        .filter(|name| {
            name.chars().all(|character| {
                character.is_ascii_alphanumeric()
                    || matches!(character, '_' | '-' | '+' | '#' | '.')
            })
        })
        .unwrap_or_default();
    let terminator = if code.is_empty() || code.ends_with('\n') { "" } else { "\n" };
    format!("{delimiter}{language}\n{code}{terminator}{delimiter}")
}

fn inline_code(element: ElementRef<'_>) -> String {
    let code = visible_code(element).replace('\n', " ");
    if code.is_empty() {
        return String::new();
    }
    let delimiter = backticks(&code, 1);
    let padding = if code.starts_with('`')
        || code.ends_with('`')
        || (code.starts_with(' ')
            && code.ends_with(' ')
            && code.chars().any(|character| character != ' '))
    {
        " "
    } else {
        ""
    };
    format!("{delimiter}{padding}{code}{padding}{delimiter}")
}

fn visible_code(element: ElementRef<'_>) -> String {
    fn collect(element: ElementRef<'_>, depth: usize, output: &mut String) {
        if depth > MAX_RENDER_DEPTH
            || active_element(element.value().name())
            || element.attr("hidden").is_some()
        {
            return;
        }
        if element.value().name() == "br" {
            output.push('\n');
            return;
        }
        for node in element.children() {
            if let Node::Text(text) = node.value() {
                output.push_str(text);
            } else if let Some(child) = ElementRef::wrap(node) {
                collect(child, depth + 1, output);
            }
        }
    }
    let mut code = String::new();
    collect(element, 0, &mut code);
    code
}

fn backticks(text: &str, minimum: usize) -> String {
    let mut longest = 0;
    let mut current = 0;
    for byte in text.bytes() {
        if byte == b'`' {
            current += 1;
            longest = longest.max(current);
        } else {
            current = 0;
        }
    }
    "`".repeat(minimum.max(longest + 1))
}

#[derive(Clone, Copy)]
enum UrlKind {
    Link,
    Image,
}

fn external_url(value: &str, kind: UrlKind) -> Option<String> {
    if value.chars().any(char::is_control) {
        return None;
    }
    let value = value.trim();
    if matches!(kind, UrlKind::Link) && value.starts_with('#') && !value.contains(['<', '>', ' ']) {
        return Some(value.into());
    }
    let url = Url::parse(value).ok()?;
    let allowed = matches!(url.scheme(), "https" | "http")
        || matches!((kind, url.scheme()), (UrlKind::Link, "mailto"));
    (allowed && url.username().is_empty() && url.password().is_none()).then(|| url.to_string())
}

fn relative_image_url(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains(['\\', '<', '>', '?', '#'])
        && !path.chars().any(|character| character.is_whitespace() || character.is_control())
        && Url::parse(path).is_err()
}

fn markdown_link(prefix: &str, label: &str, target: &str, title: Option<&str>) -> String {
    let target =
        target.replace('&', "&amp;").replace('|', "%7C").replace('<', "%3C").replace('>', "%3E");
    let title = title.map(|title| {
        let one_line = title.split_whitespace().collect::<Vec<_>>().join(" ");
        let escaped = one_line.replace('\\', "\\\\").replace('"', "\\\"").replace('|', "\\|");
        format!(" \"{escaped}\"")
    });
    format!("{prefix}[{label}](<{target}>{})", title.as_deref().unwrap_or_default())
}

pub(crate) fn attachment_markdown_link(name: &str, target: &str) -> String {
    let mut label = String::new();
    escape_text(&name.split_whitespace().collect::<Vec<_>>().join(" "), &mut label);
    markdown_link("", &label, target, None)
}
