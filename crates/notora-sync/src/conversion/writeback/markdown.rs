use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::ops::Range;

use pulldown_cmark::{
    Alignment, CodeBlockKind, CowStr, Event, LinkType, Options, Parser, Tag, TagEnd,
    TextMergeStream,
};

use super::super::{PRESERVED_SPACES_STYLE, UrlKind, external_url};
use super::{NOTE_STATION_IMAGE_PLACEHOLDER, SourceDocument, WritebackError, reusable_image};

pub(super) struct MarkdownBlock<'a> {
    pub(super) range: Range<usize>,
    pub(super) text: &'a str,
}

pub(super) fn markdown_blocks(markdown: &str) -> Result<Vec<MarkdownBlock<'_>>, WritebackError> {
    let parser = Parser::new_ext(markdown, markdown_options());
    if parser.reference_definitions().iter().next().is_some() {
        return Err(WritebackError::ReferenceDefinition);
    }
    let mut blocks = Vec::new();
    let mut depth: usize = 0;
    let mut start = 0;
    for (event, range) in parser.into_offset_iter() {
        match event {
            Event::Start(tag) => {
                if depth == 0 {
                    // The parser excludes the first line's indentation from the code block range.
                    start = if matches!(tag, Tag::CodeBlock(CodeBlockKind::Indented)) {
                        markdown[..range.start].rfind(['\n', '\r']).map_or(0, |offset| offset + 1)
                    } else {
                        range.start
                    };
                }
                depth += 1;
            }
            Event::End(tag) => {
                depth = depth.checked_sub(1).ok_or(WritebackError::UnsupportedMarkdown)?;
                if depth == 0 {
                    let range = start..range.end;
                    let block = if tag == TagEnd::CodeBlock {
                        MarkdownBlock { text: &markdown[range.clone()], range }
                    } else {
                        markdown_block(markdown, range)
                    };
                    blocks.push(block);
                }
            }
            Event::Rule if depth == 0 => blocks.push(markdown_block(markdown, range)),
            _ if depth > 0 => {}
            _ => return Err(WritebackError::UnsupportedMarkdown),
        }
    }
    Ok(blocks)
}

fn markdown_block(markdown: &str, range: Range<usize>) -> MarkdownBlock<'_> {
    let text = markdown[range.clone()].trim_end_matches(['\r', '\n']);
    MarkdownBlock { range: range.start..range.start + text.len(), text }
}

pub(crate) fn markdown_options() -> Options {
    Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_HEADING_ATTRIBUTES
        | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS
}

pub(super) fn render_blocks(
    source: &SourceDocument<'_>,
    blocks: &[MarkdownBlock<'_>],
    source_range: Option<&Range<usize>>,
) -> Result<String, WritebackError> {
    let mut html = String::new();
    for block in blocks {
        let mut writer = HtmlWriter { html: &mut html, source, source_range, table_head: false };
        writer.render(block.text)?;
    }
    Ok(html)
}

struct HtmlWriter<'a, 'source> {
    html: &'a mut String,
    source: &'a SourceDocument<'source>,
    source_range: Option<&'a Range<usize>>,
    table_head: bool,
}

impl HtmlWriter<'_, '_> {
    fn render(&mut self, markdown: &str) -> Result<(), WritebackError> {
        let mut events = visible_link_events(
            Parser::new_ext(markdown, markdown_options()),
            self.source.file_links,
        );
        let mut in_code_block = false;
        while let Some(event) = events.next() {
            match event {
                Event::Start(tag @ Tag::CodeBlock(_)) => {
                    in_code_block = true;
                    self.start(tag)?;
                }
                Event::End(TagEnd::CodeBlock) => {
                    in_code_block = false;
                    self.end(TagEnd::CodeBlock)?;
                }
                Event::Text(text) if !in_code_block => escape_prose(self.html, &text),
                Event::Start(Tag::Image { dest_url, title, .. }) => {
                    let alt = image_alt(&mut events)?;
                    self.image(&dest_url, &alt, &title)?;
                }
                Event::Start(tag) => self.start(tag)?,
                Event::End(tag) => self.end(tag)?,
                Event::Text(text) => escape_html(self.html, &text),
                Event::Code(code) => {
                    self.html.push_str("<code>");
                    escape_html(self.html, &code);
                    self.html.push_str("</code>");
                }
                Event::SoftBreak => self.html.push(' '),
                Event::HardBreak => self.html.push_str("<br>"),
                Event::InlineHtml(html) if line_break(&html) => self.html.push_str("<br>"),
                Event::TaskListMarker(_) => return Err(WritebackError::TaskList),
                Event::Rule => self.html.push_str("<hr>"),
                _ => return Err(WritebackError::UnsupportedMarkdown),
            }
        }
        Ok(())
    }

    fn start(&mut self, tag: Tag<'_>) -> Result<(), WritebackError> {
        let start = match tag {
            Tag::Paragraph => "<p>",
            Tag::Heading { level, id: None, classes, attrs }
                if classes.is_empty() && attrs.is_empty() =>
            {
                let _ = write!(self.html, "<{level}>");
                return Ok(());
            }
            Tag::Heading { .. } => return Err(WritebackError::HeadingAttributes),
            Tag::BlockQuote(None) => "<blockquote>",
            Tag::CodeBlock(CodeBlockKind::Indented) => "<pre><code>",
            Tag::CodeBlock(CodeBlockKind::Fenced(language)) if language.is_empty() => "<pre><code>",
            Tag::CodeBlock(CodeBlockKind::Fenced(language)) if code_language(&language) => {
                let _ = write!(self.html, "<pre><code class=\"language-{language}\">");
                return Ok(());
            }
            Tag::CodeBlock(CodeBlockKind::Fenced(_)) => {
                return Err(WritebackError::CodeBlockLanguage);
            }
            Tag::List(None) => "<ul>",
            Tag::List(Some(1)) => "<ol>",
            Tag::List(Some(start)) => {
                let _ = write!(self.html, "<ol start=\"{start}\">");
                return Ok(());
            }
            Tag::Item => "<li>",
            Tag::Table(alignments)
                if alignments.iter().all(|alignment| *alignment == Alignment::None) =>
            {
                "<table>"
            }
            Tag::Table(_) => return Err(WritebackError::AlignedTable),
            Tag::MetadataBlock(_) => return Err(WritebackError::MetadataBlock),
            Tag::TableHead => {
                self.table_head = true;
                "<thead><tr>"
            }
            Tag::TableRow => "<tr>",
            Tag::TableCell if self.table_head => "<th>",
            Tag::TableCell => "<td>",
            Tag::Emphasis => "<em>",
            Tag::Strong => "<strong>",
            Tag::Strikethrough => "<del>",
            Tag::Link { dest_url, title, .. } => {
                let target = external_url(&dest_url, UrlKind::Link)
                    .ok_or(WritebackError::UnsafeReference)?;
                self.html.push_str("<a");
                attribute(self.html, "href", &target);
                optional_title(self.html, &title);
                ">"
            }
            _ => return Err(WritebackError::UnsupportedMarkdown),
        };
        self.html.push_str(start);
        Ok(())
    }

    fn end(&mut self, tag: TagEnd) -> Result<(), WritebackError> {
        let end = match tag {
            TagEnd::Paragraph => "</p>",
            TagEnd::Heading(level) => {
                let _ = write!(self.html, "</{level}>");
                return Ok(());
            }
            TagEnd::BlockQuote(None) => "</blockquote>",
            TagEnd::CodeBlock => "</code></pre>",
            TagEnd::List(true) => "</ol>",
            TagEnd::List(false) => "</ul>",
            TagEnd::Item => "</li>",
            TagEnd::Table => "</tbody></table>",
            TagEnd::TableHead => {
                self.table_head = false;
                "</tr></thead><tbody>"
            }
            TagEnd::TableRow => "</tr>",
            TagEnd::TableCell if self.table_head => "</th>",
            TagEnd::TableCell => "</td>",
            TagEnd::Emphasis => "</em>",
            TagEnd::Strong => "</strong>",
            TagEnd::Strikethrough => "</del>",
            TagEnd::Link => "</a>",
            _ => return Err(WritebackError::UnsupportedMarkdown),
        };
        self.html.push_str(end);
        Ok(())
    }

    fn image(&mut self, url: &str, alt: &str, title: &str) -> Result<(), WritebackError> {
        if let Some(reference) = self.source.inline_images.get(url) {
            self.html.push_str("<img class=\"syno-notestation-image-object\"");
            attribute(self.html, "ref", reference);
            attribute(self.html, "src", NOTE_STATION_IMAGE_PLACEHOLDER);
            attribute(self.html, "alt", alt);
            optional_title(self.html, title);
            self.html.push('>');
            return Ok(());
        }
        if let Some(reference) = self.source.retained_images.get(url) {
            let archived_url = self
                .source
                .attachment_refs
                .get(reference)
                .ok_or(WritebackError::UnresolvedImage)?;
            let images =
                self.source.images.get(archived_url).ok_or(WritebackError::UnresolvedImage)?;
            self.html.push_str(reusable_image(
                images,
                alt,
                title,
                self.source_range,
                Some(reference),
            )?);
            return Ok(());
        }
        if let Some(images) = self.source.images.get(url) {
            self.html.push_str(reusable_image(images, alt, title, self.source_range, None)?);
            return Ok(());
        }
        let url = external_url(url, UrlKind::Image).ok_or(WritebackError::UnresolvedImage)?;
        self.html.push_str("<img");
        attribute(self.html, "src", &url);
        attribute(self.html, "alt", alt);
        optional_title(self.html, title);
        self.html.push('>');
        Ok(())
    }
}

pub(super) fn code_language(language: &str) -> bool {
    !language.is_empty()
        && language.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'+' | b'#' | b'.')
        })
}

fn image_alt<'a>(events: &mut impl Iterator<Item = Event<'a>>) -> Result<String, WritebackError> {
    let mut alt = String::new();
    for event in events {
        match event {
            Event::End(TagEnd::Image) => return Ok(alt),
            Event::Text(text) => alt.push_str(&text),
            _ => return Err(WritebackError::FormattedImageAlt),
        }
    }
    Err(WritebackError::FormattedImageAlt)
}

fn attribute(html: &mut String, name: &str, value: &str) {
    html.push(' ');
    html.push_str(name);
    html.push_str("=\"");
    escape_html(html, value);
    html.push('"');
}

fn optional_title(html: &mut String, title: &str) {
    if !title.is_empty() {
        attribute(html, "title", title);
    }
}

fn escape_prose(html: &mut String, mut text: &str) {
    while let Some(start) = text.find("  ") {
        escape_html(html, &text[..start]);
        let remaining = &text[start..];
        text = remaining.trim_start_matches(' ');
        let spaces = &remaining[..remaining.len() - text.len()];
        let _ = write!(html, r#"<span style="{PRESERVED_SPACES_STYLE}">{spaces}</span>"#);
    }
    escape_html(html, text);
}

fn escape_html(html: &mut String, text: &str) {
    for character in text.chars() {
        match character {
            '&' => html.push_str("&amp;"),
            '<' => html.push_str("&lt;"),
            '>' => html.push_str("&gt;"),
            '"' => html.push_str("&quot;"),
            _ => html.push(character),
        }
    }
}

fn line_break(html: &str) -> bool {
    matches!(html, "<br>" | "<br/>" | "<br />")
}

pub(super) fn same_markdown(expected: &str, actual: &str) -> bool {
    canonical_events(expected).eq(canonical_events(actual))
}

pub(super) fn same_markdown_with_attachments(
    expected: &str,
    actual: &str,
    aliases: &BTreeMap<String, String>,
    pending: &BTreeMap<String, String>,
    file_links: &BTreeSet<String>,
) -> Result<bool, WritebackError> {
    let mut used = BTreeSet::new();
    let mut expected = canonical_events_with_file_links(expected, file_links).map(|mut event| {
        if let Some(alias) = normalize_image_destination(&mut event, aliases)
            && pending.contains_key(alias)
        {
            used.insert(alias);
        }
        event
    });
    let matches = expected.by_ref().eq(canonical_events(actual));
    expected.for_each(drop);
    if used.len() != pending.len() {
        return Err(WritebackError::UnresolvedImage);
    }
    Ok(matches)
}

pub(super) fn image_destinations(markdown: &str) -> impl Iterator<Item = String> + '_ {
    canonical_events(markdown).filter_map(|event| match event {
        Event::Start(Tag::Image { dest_url, .. }) => Some(dest_url.into_string()),
        _ => None,
    })
}

pub(super) fn normalize_image_destination<'a>(
    event: &mut Event<'a>,
    aliases: &'a BTreeMap<String, String>,
) -> Option<&'a str> {
    let Event::Start(Tag::Image { dest_url, .. }) = event else { return None };
    let (alias, target) = aliases.get_key_value(dest_url.as_ref())?;
    *dest_url = CowStr::from(target.as_str());
    Some(alias.as_str())
}

pub(super) fn canonical_events(markdown: &str) -> impl Iterator<Item = Event<'_>> {
    TextMergeStream::new(Parser::new_ext(markdown, markdown_options()).map(canonical_event))
}

pub(super) fn canonical_events_with_file_links<'a>(
    markdown: &'a str,
    file_links: &BTreeSet<String>,
) -> impl Iterator<Item = Event<'a>> {
    TextMergeStream::new(
        visible_link_events(Parser::new_ext(markdown, markdown_options()), file_links)
            .map(canonical_event),
    )
}

fn visible_link_events<'a>(
    events: impl Iterator<Item = Event<'a>>,
    file_links: &BTreeSet<String>,
) -> impl Iterator<Item = Event<'a>> {
    let mut hidden_links = Vec::new();
    events.filter_map(move |event| {
        let hidden = match &event {
            Event::Start(Tag::Link { dest_url, .. }) => {
                let hidden = file_links.contains(dest_url.as_ref());
                hidden_links.push(hidden);
                hidden
            }
            Event::End(TagEnd::Link) => hidden_links.pop().unwrap_or_default(),
            _ => false,
        };
        (!hidden).then_some(event)
    })
}

fn canonical_event(event: Event<'_>) -> Event<'_> {
    match event {
        Event::SoftBreak => Event::Text(CowStr::from(" ")),
        Event::InlineHtml(html) if line_break(&html) => Event::HardBreak,
        Event::Start(Tag::CodeBlock(CodeBlockKind::Indented)) => {
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(CowStr::from(""))))
        }
        Event::Start(Tag::Link { dest_url, title, .. }) => Event::Start(Tag::Link {
            link_type: LinkType::Inline,
            dest_url: external_url(&dest_url, UrlKind::Link).map_or(dest_url, CowStr::from),
            title,
            id: CowStr::from(""),
        }),
        Event::Start(Tag::Image { dest_url, title, .. }) => Event::Start(Tag::Image {
            link_type: LinkType::Inline,
            dest_url: external_url(&dest_url, UrlKind::Image).map_or(dest_url, CowStr::from),
            title,
            id: CowStr::from(""),
        }),
        other => other,
    }
}
