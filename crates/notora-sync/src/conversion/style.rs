use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write;

use unicode_categories::UnicodeCategories;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct InlineStyle(u8);

impl InlineStyle {
    const BOLD: u8 = 1;
    const ITALIC: u8 = 2;
    const STRIKE: u8 = 4;
    const MARKERS: [(u8, &'static str); 3] =
        [(Self::BOLD, "**"), (Self::ITALIC, "_"), (Self::STRIKE, "~~")];

    pub(super) fn apply_tag(&mut self, tag: &str) {
        let marker = match tag {
            "strong" | "b" => Self::BOLD,
            "em" | "i" => Self::ITALIC,
            "del" | "s" | "strike" => Self::STRIKE,
            _ => return,
        };
        self.0 |= marker;
    }

    pub(super) fn apply_declarations(&mut self, css: &str) -> StyleReport {
        let mut report = StyleReport::default();
        for (property, (_, value)) in declarations(css) {
            let decision = match property {
                "font-weight" => parse_bold(value).map(|active| (Self::BOLD, active)),
                "font-style" => match value {
                    "italic" | "oblique" => Some((Self::ITALIC, true)),
                    "normal" => Some((Self::ITALIC, false)),
                    _ => None,
                },
                "text-decoration" | "text-decoration-line" => {
                    if value == "none" {
                        Some((Self::STRIKE, false))
                    } else {
                        let strike =
                            value.split_ascii_whitespace().any(|word| word == "line-through");
                        report.unsupported |= value != "line-through";
                        strike.then_some((Self::STRIKE, true))
                    }
                }
                "display" if value == "none" => {
                    report.hidden = true;
                    continue;
                }
                "visibility" if matches!(value, "hidden" | "collapse") => {
                    report.hidden = true;
                    continue;
                }
                _ => None,
            };
            if let Some((marker, active)) = decision {
                if active {
                    self.0 |= marker;
                } else {
                    self.0 &= !marker;
                }
            } else {
                report.unsupported = true;
            }
        }
        report
    }
}

fn parse_bold(value: &str) -> Option<bool> {
    match value {
        "normal" | "lighter" => Some(false),
        "bold" | "bolder" => Some(true),
        _ => value
            .parse::<u16>()
            .ok()
            .filter(|weight| (1..=1000).contains(weight))
            .map(|weight| weight >= 600),
    }
}

fn declarations(css: &str) -> BTreeMap<&str, (bool, &str)> {
    let mut selected = BTreeMap::new();
    for (property, value) in css.split(';').filter_map(|part| part.split_once(':')) {
        let property = property.trim();
        let value = value.trim();
        let (important, value) = value
            .strip_suffix("important")
            .and_then(|prefix| prefix.trim_end().strip_suffix('!'))
            .map_or((false, value), |prefix| (true, prefix.trim_end()));
        if selected.get(property).is_some_and(|(earlier, _)| *earlier && !important) {
            continue;
        }
        selected.insert(property, (important, value));
    }
    selected
}

#[derive(Default)]
pub(super) struct StyleReport {
    pub(super) hidden: bool,
    pub(super) unsupported: bool,
}

#[derive(Default)]
pub(super) struct InlineBuffer {
    pieces: Vec<Piece>,
    table_cell: bool,
}

impl InlineBuffer {
    pub(super) fn new(table_cell: bool) -> Self {
        Self { table_cell, ..Self::default() }
    }

    pub(super) fn is_table_cell(&self) -> bool {
        self.table_cell
    }

    pub(super) fn text(&mut self, text: &str, style: InlineStyle) {
        for word in text.split_inclusive(is_html_space) {
            let plain = word.trim_end_matches(is_html_space);
            if !plain.is_empty() {
                self.pieces.push(Piece::new(InlineContent::Text(plain.to_owned()), style));
            }
            if plain.len() != word.len() {
                self.space(style);
            }
        }
    }

    pub(super) fn atom(&mut self, markdown: String, style: InlineStyle) {
        if !markdown.is_empty() {
            self.pieces.push(Piece::new(InlineContent::Markdown(markdown), style));
        }
    }

    pub(super) fn code(&mut self, markdown: String, style: InlineStyle) {
        if !markdown.is_empty() {
            self.pieces.push(Piece::new(InlineContent::Code(markdown), style));
        }
    }

    pub(super) fn line_break(&mut self) {
        if self.pieces.last().is_some_and(Piece::space) {
            self.pieces.pop();
        }
        self.pieces.push(Piece::new(InlineContent::Break, InlineStyle::default()));
    }

    pub(super) fn finish(mut self) -> String {
        let end = self.pieces.iter().rposition(Piece::visible).map_or(0, |index| index + 1);
        self.pieces.truncate(end);
        let mut tokens = Vec::new();
        collect_styled(&self.pieces, 0, &mut tokens);
        protect_delimiter_boundaries(&mut tokens);
        let mut markdown = String::new();
        for token in tokens {
            token.render(self.table_cell, &mut markdown);
        }
        markdown
    }

    fn space(&mut self, style: InlineStyle) {
        if self.pieces.last().is_some_and(Piece::visible) {
            self.pieces.push(Piece::new(InlineContent::Space, style));
        }
    }
}

enum InlineContent {
    Text(String),
    Markdown(String),
    Code(String),
    Space,
    Break,
}

struct Piece {
    content: InlineContent,
    style: InlineStyle,
}

impl Piece {
    fn new(content: InlineContent, style: InlineStyle) -> Self {
        Self { content, style }
    }

    fn has(&self, marker: u8) -> bool {
        self.style.0 & marker != 0
    }

    fn visible(&self) -> bool {
        matches!(
            self.content,
            InlineContent::Text(_) | InlineContent::Markdown(_) | InlineContent::Code(_)
        )
    }

    fn space(&self) -> bool {
        matches!(self.content, InlineContent::Space)
    }
}

fn is_html_space(character: char) -> bool {
    matches!(character, ' ' | '\t' | '\n' | '\r' | '\u{c}')
}

fn punctuation(character: char) -> bool {
    character.is_ascii_punctuation() || character.is_punctuation() || character.is_symbol()
}

fn edge_span(group: &[Piece]) -> Option<std::ops::Range<usize>> {
    let first = group.iter().position(Piece::visible)?;
    let last = group.iter().rposition(Piece::visible)?;
    Some(first..last + 1)
}

/// CommonMark checks delimiter neighbors in the serialized Markdown. Encoding a
/// neighboring letter as a numeric entity changes lexical punctuation without changing text.
fn protect_delimiter_boundaries(tokens: &mut [Token<'_>]) {
    let mut pending: VecDeque<_> = tokens
        .iter()
        .enumerate()
        .filter_map(|(index, token)| token.delimiter().then_some(index))
        .collect();
    while let Some(index) = pending.pop_front() {
        let Token::Delimiter { spelling, opening } = tokens[index] else { continue };
        let before = index.checked_sub(1);
        let after = (index + 1 < tokens.len()).then_some(index + 1);
        let (inside, outside) = if opening { (after, before) } else { (before, after) };
        let Some(inside) = inside else { continue };
        let neighbor = tokens[inside].boundary(opening);
        if neighbor.is_whitespace() && tokens[inside].encode_edge(opening) {
            enqueue_adjacent_delimiters(tokens, inside, &mut pending);
        }
        let Some(outside) = outside else { continue };
        let neighbor = tokens[inside].boundary(opening);
        let outer = tokens[outside].boundary(!opening);
        if (spelling == "_" || punctuation(neighbor))
            && !outer.is_whitespace()
            && !punctuation(outer)
            && tokens[outside].encode_edge(!opening)
        {
            enqueue_adjacent_delimiters(tokens, outside, &mut pending);
        }
    }
}

fn enqueue_adjacent_delimiters(tokens: &[Token<'_>], index: usize, pending: &mut VecDeque<usize>) {
    for neighbor in [index.checked_sub(1), index.checked_add(1)].into_iter().flatten() {
        if tokens.get(neighbor).is_some_and(Token::delimiter) {
            pending.push_back(neighbor);
        }
    }
}

fn collect_styled<'a>(pieces: &'a [Piece], level: usize, output: &mut Vec<Token<'a>>) {
    let Some((marker, delimiter)) = InlineStyle::MARKERS.get(level).copied() else {
        output.extend(pieces.iter().map(|piece| Token::Content {
            value: &piece.content,
            encode_first: false,
            encode_last: false,
        }));
        return;
    };
    let mut remaining = pieces;
    while let Some(first) = remaining.first() {
        let active = first.has(marker);
        let length = remaining
            .iter()
            .position(|piece| piece.has(marker) != active)
            .unwrap_or(remaining.len());
        let (group, rest) = remaining.split_at(length);
        if active && let Some(edges) = edge_span(group) {
            collect_styled(&group[..edges.start], level + 1, output);
            output.push(Token::Delimiter { spelling: delimiter, opening: true });
            collect_styled(&group[edges.clone()], level + 1, output);
            output.push(Token::Delimiter { spelling: delimiter, opening: false });
            collect_styled(&group[edges.end..], level + 1, output);
        } else {
            collect_styled(group, level + 1, output);
        }
        remaining = rest;
    }
}

enum Token<'a> {
    Delimiter { spelling: &'static str, opening: bool },
    Content { value: &'a InlineContent, encode_first: bool, encode_last: bool },
}

impl Token<'_> {
    fn delimiter(&self) -> bool {
        matches!(self, Self::Delimiter { .. })
    }

    fn boundary(&self, first: bool) -> char {
        let Self::Content { value, encode_first, encode_last } = self else {
            // All style delimiter characters are ASCII punctuation.
            return '*';
        };
        match value {
            InlineContent::Text(text) => {
                let one_character = text.chars().nth(1).is_none();
                let encoded = if first { *encode_first } else { *encode_last };
                if encoded || one_character && (*encode_first || *encode_last) {
                    if first { '&' } else { ';' }
                } else {
                    string_edge(text, first)
                }
            }
            InlineContent::Markdown(text) | InlineContent::Code(text) => string_edge(text, first),
            InlineContent::Space | InlineContent::Break => ' ',
        }
    }

    fn encode_edge(&mut self, first: bool) -> bool {
        let Self::Content { value: InlineContent::Text(_), encode_first, encode_last } = self
        else {
            return false;
        };
        let encoded = if first { encode_first } else { encode_last };
        !std::mem::replace(encoded, true)
    }

    fn render(self, table_cell: bool, output: &mut String) {
        let Self::Content { value, encode_first, encode_last } = self else {
            if let Self::Delimiter { spelling, .. } = self {
                output.push_str(spelling);
            }
            return;
        };
        match value {
            InlineContent::Text(text) => {
                escape_text_with_edges(text, encode_first, encode_last, output)
            }
            InlineContent::Markdown(markdown) => output.push_str(markdown),
            InlineContent::Code(markdown) if table_cell => {
                output.push_str(&markdown.replace('|', "\\|"))
            }
            InlineContent::Code(markdown) => output.push_str(markdown),
            InlineContent::Space => output.push(' '),
            InlineContent::Break => output.push_str(if table_cell { "<br>" } else { "  \n" }),
        }
    }
}

fn string_edge(text: &str, first: bool) -> char {
    if first { text.chars().next() } else { text.chars().next_back() }.unwrap_or(' ')
}

pub(super) fn escape_text(text: &str, output: &mut String) {
    escape_text_with_edges(text, false, false, output);
}

fn escape_text_with_edges(text: &str, first: bool, last: bool, output: &mut String) {
    let ordered_marker = text.strip_suffix(['.', ')']).is_some_and(|prefix| {
        !prefix.is_empty() && prefix.bytes().all(|byte| byte.is_ascii_digit())
    });
    for (index, character) in text.char_indices() {
        let at_end = index + character.len_utf8() == text.len();
        if first && index == 0 || last && at_end {
            // Writing to a String cannot fail.
            let _ = write!(output, "&#{};", u32::from(character));
            continue;
        }
        if matches!(
            character,
            '\\' | '`'
                | '*'
                | '_'
                | '['
                | ']'
                | '<'
                | '>'
                | '#'
                | '~'
                | '|'
                | '!'
                | '&'
                | '$'
                | '='
                | '+'
                | '-'
        ) || ordered_marker && at_end
        {
            output.push('\\');
        }
        output.push(character);
    }
}
