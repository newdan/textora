use std::collections::HashMap;
use std::ops::Range;

use ego_tree::NodeId;
use scraper::{ElementRef, Html};

#[derive(Default)]
pub(super) struct SourceRanges(HashMap<NodeId, Range<usize>>);

impl SourceRanges {
    pub(super) fn new(fragment: &Html, html: &str) -> Self {
        let Some(elements) = Scan::new(html).complete_elements() else {
            return Self::default();
        };
        Self::match_dom(fragment, &elements).unwrap_or_default()
    }

    pub(super) fn get(&self, element: ElementRef<'_>) -> Option<Range<usize>> {
        self.0.get(&element.id()).cloned()
    }

    fn match_dom(fragment: &Html, elements: &[SourceElement<'_>]) -> Option<Self> {
        let mut dom_positions = HashMap::new();
        let mut ranges = HashMap::new();
        let mut remaining = elements.iter().enumerate().peekable();
        for node in fragment.tree.root().descendants().filter_map(ElementRef::wrap) {
            let next_name = remaining.peek().map(|(_, source)| source.name);
            if shell_element(node.value().name())
                || implicit_table_parent(node.value().name(), next_name)
            {
                continue;
            }
            let (position, source) = remaining.next()?;
            let dom_parent = node.ancestors().find_map(|parent| dom_positions.get(&parent.id()));
            if !source.name.eq_ignore_ascii_case(node.value().name())
                || source.parent != dom_parent.copied()
            {
                return None;
            }
            dom_positions.insert(node.id(), position);
            ranges.insert(node.id(), source.range.clone());
        }
        remaining.next().is_none().then_some(Self(ranges))
    }
}

struct SourceElement<'a> {
    name: &'a str,
    parent: Option<usize>,
    range: Range<usize>,
}

struct Scan<'a> {
    html: &'a str,
    cursor: usize,
    open_elements: Vec<(&'a str, Option<usize>)>,
    elements: Vec<SourceElement<'a>>,
}

impl<'a> Scan<'a> {
    fn new(html: &'a str) -> Self {
        Self { html, cursor: 0, open_elements: Vec::new(), elements: Vec::new() }
    }

    /// Certify only balanced explicit tags whose ancestry survives HTML parsing.
    fn complete_elements(mut self) -> Option<Vec<SourceElement<'a>>> {
        while self.cursor < self.html.len() {
            let end = self.next_markup()?;
            if end == self.html.len() {
                break;
            }
            self.cursor = end;
            if let Some(comment) = self.html[self.cursor..].strip_prefix("<!--") {
                self.cursor += "<!--".len() + comment.find("-->")? + "-->".len();
                continue;
            }
            self.consume_tag()?;
        }
        self.open_elements.is_empty().then_some(self.elements)
    }

    fn next_markup(&self) -> Option<usize> {
        let remaining = &self.html[self.cursor..];
        let text_length = remaining.find('<').unwrap_or(remaining.len());
        // HTML can move text directly inside a table outside the table's source range.
        if self.open_elements.last().is_some_and(|(name, _)| table_structure(name))
            && !remaining[..text_length].bytes().all(|byte| byte.is_ascii_whitespace())
        {
            return None;
        }
        Some(self.cursor + text_length)
    }

    fn consume_tag(&mut self) -> Option<()> {
        let start = self.cursor;
        let rest = &self.html[start + 1..];
        let end = start + 1 + tag_end(rest)? + 1;
        if rest.get(..8).is_some_and(|prefix| prefix.eq_ignore_ascii_case("!doctype")) {
            self.cursor = end;
            return Some(());
        }
        let (closing, name_input) =
            rest.strip_prefix('/').map_or((false, rest), |tail| (true, tail));
        let name_end = name_input.find(|character: char| {
            character.is_ascii_whitespace() || matches!(character, '/' | '>')
        })?;
        let name = &name_input[..name_end];
        if !name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) {
            return None;
        }
        self.cursor = end;
        if closing {
            let (open, element) = self.open_elements.pop()?;
            if !name.eq_ignore_ascii_case(open) {
                return None;
            }
            if let Some(position) = element {
                self.elements[position].range.end = end;
            }
        } else {
            self.open_tag(name, start..end)?;
        }
        Some(())
    }

    fn open_tag(&mut self, name: &'a str, range: Range<usize>) -> Option<()> {
        let lower = name.to_ascii_lowercase();
        let position = if shell_element(&lower) {
            None
        } else {
            let position = self.elements.len();
            let parent = self.open_elements.iter().rev().find_map(|(_, index)| *index);
            self.elements.push(SourceElement { name, parent, range });
            Some(position)
        };
        if void_element(&lower) {
            return Some(());
        }
        self.open_elements.push((name, position));
        if raw_element(&lower) {
            self.cursor += raw_text_end(&self.html[self.cursor..], name)?;
        }
        Some(())
    }
}

fn tag_end(source: &str) -> Option<usize> {
    let mut quote = None;
    for (position, byte) in source.bytes().enumerate() {
        match (quote, byte) {
            (Some(active), byte) if active == byte => quote = None,
            (None, b'"' | b'\'') => quote = Some(byte),
            (None, b'>') => return Some(position),
            (None, b'<') => return None,
            _ => {}
        }
    }
    None
}

fn raw_text_end(source: &str, tag: &str) -> Option<usize> {
    source.match_indices("</").find_map(|(start, _)| {
        let tail = &source[start + 2..];
        let candidate = tail.get(..tag.len())?;
        let delimiter = *tail.as_bytes().get(tag.len())?;
        (candidate.eq_ignore_ascii_case(tag)
            && (delimiter.is_ascii_whitespace() || matches!(delimiter, b'>' | b'/')))
        .then_some(start)
    })
}

fn shell_element(name: &str) -> bool {
    matches!(name, "html" | "body" | "head")
}

fn void_element(name: &str) -> bool {
    matches!(
        name,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn raw_element(name: &str) -> bool {
    matches!(name, "script" | "style" | "title" | "textarea" | "xmp" | "iframe" | "noframes")
}

fn table_structure(name: &str) -> bool {
    matches!(name.to_ascii_lowercase().as_str(), "table" | "thead" | "tbody" | "tfoot" | "tr")
}

fn implicit_table_parent(name: &str, next_source_name: Option<&str>) -> bool {
    matches!(name, "tbody" | "colgroup")
        && next_source_name.is_some_and(|next| !name.eq_ignore_ascii_case(next))
}
