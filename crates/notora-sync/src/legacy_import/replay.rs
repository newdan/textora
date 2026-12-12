//! Historical formatting is used for byte comparisons during adoption.

use ego_tree::NodeRef;
use scraper::{ElementRef, Html, Node};
use unicode_categories::UnicodeCategories;

use crate::conversion::project_html;

pub(super) const RICH_RENDER_VERSION: i64 = 2;
const PLAIN_RENDER_VERSION: i64 = 1;
const MAX_LEGACY_DEPTH: usize = 64;

type HtmlNode<'a> = NodeRef<'a, Node>;

pub(super) fn title(title: &str) -> String {
    let normalized =
        title.split(python_space).filter(|word| !word.is_empty()).collect::<Vec<_>>().join(" ");
    if normalized.is_empty() { "未命名笔记".into() } else { normalized }
}

pub(super) fn legacy_markdown(version: i64, title: &str, html: &str) -> Option<String> {
    if !matches!(version, PLAIN_RENDER_VERSION | RICH_RENDER_VERSION) || html.contains('\r') {
        return None;
    }
    // A repaired HTML5 tree can disagree with the prototype's token stream.
    let source = project_html(html, &Default::default());
    if source.blocks.iter().any(|block| block.html_range.is_none())
        || source
            .limitations
            .iter()
            .any(|item| item.kind == crate::conversion::LimitationKind::NestingLimit)
        || html.to_ascii_lowercase().contains("<head")
        || html.to_ascii_lowercase().contains("<pre") && html.contains(">\n")
    {
        return None;
    }
    let tree = Html::parse_fragment(html);
    let root = tree.root_element();
    let body = if version == PLAIN_RENDER_VERSION {
        let mut plain = Plain::default();
        plain.children(root, 0);
        plain.flush_text();
        plain.blocks.join("\n\n")
    } else {
        rich_blocks(root, 0)
    };
    Some(format!("# {}\n\n{body}\n", escape_markdown(title)))
}

#[derive(Default)]
struct Plain {
    text: String,
    blocks: Vec<String>,
}

impl Plain {
    fn children(&mut self, parent: ElementRef<'_>, depth: usize) {
        for node in parent.children() {
            if let Node::Text(text) = node.value() {
                self.text.push_str(&collapse_whitespace(text));
            } else if let Some(element) = ElementRef::wrap(node) {
                self.element(element, depth + 1);
            }
        }
    }

    fn element(&mut self, element: ElementRef<'_>, depth: usize) {
        let tag = element.value().name();
        if depth > MAX_LEGACY_DEPTH || hidden(tag) {
            return;
        }
        match tag {
            "pre" => {
                self.flush_text();
                self.blocks.push(legacy_code_block(element));
            }
            "br" => self.text.push('\n'),
            "td" | "th" => {
                self.text.push(' ');
                self.children(element, depth);
            }
            _ if paragraph_boundary(tag) => {
                self.text.push_str("\n\n");
                self.children(element, depth);
                self.text.push_str("\n\n");
            }
            _ => self.children(element, depth),
        }
    }

    fn flush_text(&mut self) {
        let mut lines = Vec::new();
        for line in self.text.split('\n').map(|line| line.trim_matches(python_space)) {
            if line.is_empty() && lines.last().is_none_or(|previous: &&str| previous.is_empty()) {
                continue;
            }
            lines.push(line);
        }
        if lines.last().is_some_and(|last| last.is_empty()) {
            lines.pop();
        }
        if !lines.is_empty() {
            self.blocks.push(escape_markdown(&lines.join("\n")));
        }
        self.text.clear();
    }
}

fn rich_blocks(parent: ElementRef<'_>, depth: usize) -> String {
    if depth > MAX_LEGACY_DEPTH {
        return String::new();
    }
    let mut blocks = Vec::new();
    let mut pending = Vec::new();
    for node in parent.children() {
        if let Some(element) =
            ElementRef::wrap(node).filter(|child| rich_block(child.value().name()))
        {
            flush_inlines(&mut pending, &mut blocks);
            let markdown = rich_block_markdown(element, depth + 1);
            if !markdown.is_empty() {
                blocks.push(markdown);
            }
        } else {
            pending.push(node);
        }
    }
    flush_inlines(&mut pending, &mut blocks);
    blocks.join("\n\n")
}

fn flush_inlines(pending: &mut Vec<HtmlNode<'_>>, blocks: &mut Vec<String>) {
    let paragraph = rich_inlines(pending, 0, None, None, 0);
    let paragraph = paragraph.trim_matches(python_space);
    if !paragraph.is_empty() {
        blocks.push(paragraph.into());
    }
    pending.clear();
}

fn rich_block_markdown(element: ElementRef<'_>, depth: usize) -> String {
    match element.value().name() {
        tag @ ("h1" | "h2" | "h3" | "h4" | "h5" | "h6") => {
            let heading = rich_inlines(&element.children().collect::<Vec<_>>(), 0, None, None, 0);
            let heading = heading.trim_matches(python_space);
            if heading.is_empty() {
                return String::new();
            }
            let level = usize::from(tag.as_bytes()[1] - b'0');
            format!("{} {heading}", "#".repeat(level))
        }
        "pre" => legacy_code_block(element),
        "ol" | "ul" => rich_list(element, depth),
        "blockquote" => rich_blocks(element, depth)
            .split('\n')
            .map(|line| if line.is_empty() { ">".into() } else { format!("> {line}") })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => rich_blocks(element, depth),
    }
}

fn rich_list(element: ElementRef<'_>, depth: usize) -> String {
    let mut items =
        element.child_elements().filter(|child| child.value().name() == "li").peekable();
    if items.peek().is_none() {
        return rich_blocks(element, depth);
    }
    let start = element
        .attr("start")
        .filter(|value| value.len() <= 9 && value.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(1);
    items
        .enumerate()
        .filter_map(|(index, item)| {
            let body = rich_blocks(item, depth + 1);
            if body.is_empty() {
                return None;
            }
            let marker = if element.value().name() == "ol" {
                format!("{}. ", start + index)
            } else {
                "- ".into()
            };
            let indent = " ".repeat(marker.len());
            let mut lines = body.split('\n');
            let mut rendered = marker + lines.next().unwrap_or_default();
            for line in lines {
                rendered.push('\n');
                if !line.is_empty() {
                    rendered.push_str(&indent);
                    rendered.push_str(line);
                }
            }
            Some(rendered)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Inline {
    Bold = 1,
    Italic = 2,
    Strike = 4,
    Code = 8,
}

impl Inline {
    fn marker(self) -> &'static str {
        match self {
            Self::Bold => "**",
            Self::Italic => "*",
            Self::Strike => "~~",
            Self::Code => "`",
        }
    }
}

fn inline_style(node: HtmlNode<'_>) -> Option<Inline> {
    let element = ElementRef::wrap(node)?;
    match element.value().name() {
        "strong" | "b" => Some(Inline::Bold),
        "em" | "i" => Some(Inline::Italic),
        "s" | "del" => Some(Inline::Strike),
        "code" => Some(Inline::Code),
        "span" if element.attr("style").is_some_and(legacy_css_bold) => Some(Inline::Bold),
        _ => None,
    }
}

fn legacy_css_bold(style: &str) -> bool {
    style.split(';').filter_map(|declaration| declaration.split_once(':')).any(
        |(property, value)| {
            property.trim().eq_ignore_ascii_case("font-weight")
                && matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "bold" | "bolder" | "600" | "700" | "800" | "900"
                )
        },
    )
}

fn rich_inlines(
    nodes: &[HtmlNode<'_>],
    active: u8,
    mut before: Option<char>,
    after: Option<char>,
    depth: usize,
) -> String {
    if depth > MAX_LEGACY_DEPTH {
        return String::new();
    }
    let groups = inline_groups(nodes);
    let mut after_group = vec![None; groups.len()];
    let mut following = after;
    for (index, (_, _, visible)) in groups.iter().enumerate().rev() {
        after_group[index] = following;
        following = visible.chars().next().or(following);
    }
    let mut markdown = String::new();
    for ((group, style, visible), after) in groups.into_iter().zip(after_group) {
        if let Some(style) = style {
            markdown.push_str(&styled_group(group, style, active, &visible, before, after, depth));
        } else {
            markdown.push_str(&unstyled_inline(group[0], active, before, after, depth));
        }
        before = visible.chars().next_back().or(before);
    }
    markdown
}

fn inline_groups<'a, 'b>(
    nodes: &'b [HtmlNode<'a>],
) -> Vec<(&'b [HtmlNode<'a>], Option<Inline>, String)> {
    let mut groups = Vec::new();
    let mut remaining = nodes;
    while let Some(first) = remaining.first() {
        let style = inline_style(*first);
        let length = if style.is_some() {
            remaining
                .iter()
                .position(|node| inline_style(*node) != style)
                .unwrap_or(remaining.len())
        } else {
            1
        };
        let (group, rest) = remaining.split_at(length);
        let mut visible = String::new();
        for node in group {
            text_content(*node, &mut visible, 0);
        }
        groups.push((group, style, visible));
        remaining = rest;
    }
    groups
}

fn styled_group(
    group: &[HtmlNode<'_>],
    style: Inline,
    active: u8,
    visible: &str,
    before: Option<char>,
    after: Option<char>,
    depth: usize,
) -> String {
    if style == Inline::Code {
        let code = collapse_whitespace(visible);
        let code = code.trim_matches(python_space);
        if code.is_empty() {
            return String::new();
        }
        let fence = code_fence(code, 1);
        let padding = if code.starts_with('`') || code.ends_with('`') { " " } else { "" };
        return format!("{fence}{padding}{code}{padding}{fence}");
    }
    let children: Vec<_> = group.iter().flat_map(|node| node.children()).collect();
    let text = rich_inlines(&children, active | style as u8, before, after, depth + 1);
    if active & style as u8 == 0 {
        wrap_style(&text, style.marker(), visible, before, after)
    } else {
        text
    }
}

fn unstyled_inline(
    node: HtmlNode<'_>,
    active: u8,
    before: Option<char>,
    after: Option<char>,
    depth: usize,
) -> String {
    if let Node::Text(text) = node.value() {
        let text = collapse_whitespace(text);
        let content = text.trim_start_matches(' ');
        return format!("{}{}", &text[..text.len() - content.len()], escape_markdown(content));
    }
    let Some(element) = ElementRef::wrap(node) else { return String::new() };
    let tag = element.value().name();
    if hidden(tag) {
        return String::new();
    }
    if tag == "br" {
        return "  \n".into();
    }
    let nodes = element.children().collect::<Vec<_>>();
    let text = rich_inlines(&nodes, active, before, after, depth + 1);
    if matches!(tag, "td" | "th") { format!(" {text}") } else { text }
}

fn wrap_style(
    text: &str,
    marker: &str,
    visible: &str,
    before: Option<char>,
    after: Option<char>,
) -> String {
    let mut start = text.len() - text.trim_start_matches(python_space).len();
    let mut end = text.trim_end_matches(python_space).len();
    if start == 0
        && before.is_some_and(word_boundary)
        && visible.chars().next().is_some_and(punctuation)
    {
        let middle = text[..end].trim_start_matches(punctuation);
        start = end - middle.len();
    }
    if end == text.len()
        && after.is_some_and(word_boundary)
        && visible.chars().next_back().is_some_and(punctuation)
    {
        end = start + text[start..].trim_end_matches(punctuation).len();
    }
    if start >= end {
        return text.into();
    }
    format!("{}{marker}{}{marker}{}", &text[..start], &text[start..end], &text[end..])
}

fn text_content(node: HtmlNode<'_>, text: &mut String, depth: usize) {
    if depth > MAX_LEGACY_DEPTH {
        return;
    }
    if let Node::Text(value) = node.value() {
        text.push_str(value);
    } else if let Some(element) = ElementRef::wrap(node) {
        match element.value().name() {
            "br" => text.push('\n'),
            tag if hidden(tag) => {}
            _ => {
                for child in node.children() {
                    text_content(child, text, depth + 1);
                }
            }
        }
    }
}

fn legacy_code_block(element: ElementRef<'_>) -> String {
    let mut code = String::new();
    text_content(*element, &mut code, 0);
    let code = code.trim_end_matches('\n');
    let fence = code_fence(code, 3);
    format!("{fence}\n{code}\n{fence}")
}

fn code_fence(text: &str, minimum: usize) -> String {
    let longest = text.split(|character| character != '`').map(str::len).max().unwrap_or(0);
    "`".repeat(minimum.max(longest + 1))
}

fn escape_markdown(text: &str) -> String {
    text.split('\n').map(escape_line).collect::<Vec<_>>().join("\n")
}

fn escape_line(line: &str) -> String {
    let mut escaped = String::new();
    let ordered = line.bytes().take_while(u8::is_ascii_digit).count();
    let marker_offset = if ordered > 0
        && matches!(line.as_bytes().get(ordered), Some(b'.' | b')'))
        && line[ordered + 1..].chars().next().is_none_or(python_space)
    {
        Some(ordered)
    } else if line.starts_with(['-', '+', '='])
        && (line[1..].chars().next().is_none_or(python_space)
            || line.len() > 1 && line.bytes().all(|byte| matches!(byte, b'-' | b'=')))
    {
        Some(0)
    } else {
        None
    };
    for (index, character) in line.char_indices() {
        if marker_offset == Some(index)
            || matches!(
                character,
                '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '{' | '}' | '#' | '~' | '|'
            )
        {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

fn collapse_whitespace(text: &str) -> String {
    let mut output = String::new();
    let mut whitespace = false;
    for character in text.chars() {
        if python_space(character) {
            if !whitespace {
                output.push(' ');
            }
            whitespace = true;
        } else {
            output.push(character);
            whitespace = false;
        }
    }
    output
}

fn python_space(character: char) -> bool {
    character.is_whitespace() || matches!(character, '\u{1c}'..='\u{1f}')
}

fn punctuation(character: char) -> bool {
    character.is_ascii_punctuation() || character.is_punctuation()
}

fn word_boundary(character: char) -> bool {
    !python_space(character) && !punctuation(character)
}

fn hidden(tag: &str) -> bool {
    matches!(tag, "head" | "script" | "style" | "template")
}

fn paragraph_boundary(tag: &str) -> bool {
    matches!(
        tag,
        "article"
            | "blockquote"
            | "div"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "li"
            | "p"
            | "section"
            | "tr"
    )
}

fn rich_block(tag: &str) -> bool {
    paragraph_boundary(tag)
        || matches!(
            tag,
            "body" | "html" | "table" | "tbody" | "tfoot" | "thead" | "ol" | "ul" | "pre"
        )
}
