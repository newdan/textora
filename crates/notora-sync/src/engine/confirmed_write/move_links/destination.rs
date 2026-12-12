use std::ops::Range;

use pulldown_cmark::{CowStr, Event, Options, Parser, Tag};

const DECIMAL_ENTITY_DIGITS: usize = 7;
const HEX_ENTITY_DIGITS: usize = 6;

pub(super) struct Destination {
    path: Range<usize>,
    end: usize,
    enclosed: bool,
}

impl Destination {
    pub(super) fn borrowed(markdown: &str, decoded: &CowStr<'_>) -> Option<Self> {
        let CowStr::Borrowed(source) = decoded else { return None };
        let start = (source.as_ptr() as usize).checked_sub(markdown.as_ptr() as usize)?;
        let end = start.checked_add(source.len())?;
        if markdown.get(start..end) != Some(source) {
            return None;
        }
        let path_len = source.split(['#', '?']).next()?.len();
        let enclosed = start.checked_sub(1).and_then(|index| markdown.as_bytes().get(index))
            == Some(&b'<')
            && markdown.as_bytes().get(end) == Some(&b'>');
        Some(Self { path: start..start + path_len, end, enclosed })
    }

    pub(super) fn replace_path(
        self,
        markdown: &str,
        replacement: String,
    ) -> (Range<usize>, String) {
        let suffix = &markdown[self.path.end..self.end];
        if self.enclosed || destination_len(suffix.as_bytes(), false) == Some(suffix.len()) {
            return (self.path, replacement);
        }
        // Encoding the path can remove a parenthesis that balanced the original bare URL.
        (self.path.start..self.end, format!("<{replacement}{}>", escape_angle_brackets(suffix)))
    }
}

pub(super) fn inline_path(
    markdown: &str,
    after_label: Range<usize>,
    decoded: &str,
    in_table: bool,
) -> Option<Destination> {
    let close = markdown[after_label.clone()].find("](")?;
    let start = after_label.start + close + "](".len();
    validated_path(markdown, start..after_label.end, decoded, in_table)
}

pub(super) fn reference_path(
    markdown: &str,
    definition: Range<usize>,
    decoded: &str,
) -> Option<Destination> {
    let mut markup = markdown[definition.clone()].bytes().enumerate();
    while let Some((offset, byte)) = markup.next() {
        if byte == b'\\' {
            markup.next();
        } else if byte == b']' {
            let (_, b':') = markup.next()? else { return None };
            return validated_path(
                markdown,
                definition.start + offset + "]:".len()..definition.end,
                decoded,
                false,
            );
        }
    }
    None
}

fn validated_path(
    markdown: &str,
    span: Range<usize>,
    decoded: &str,
    in_table: bool,
) -> Option<Destination> {
    let rest = &markdown[span.clone()];
    let candidate = rest.trim_ascii_start();
    let raw = if rest[..rest.len() - candidate.len()].contains(['\n', '\r']) {
        skip_quote_prefixes(candidate)
    } else {
        candidate
    };
    let enclosed = raw.starts_with('<');
    let content = raw.strip_prefix('<').unwrap_or(raw);
    let start = span.end - content.len();
    let source = &content[..destination_len(content.as_bytes(), enclosed)?];
    let decoded_path = decoded.split(['#', '?']).next()?;
    let path_len = suffix_offset(source).unwrap_or(source.len());
    let raw_path = &source[..path_len];
    if !decodes_to(source, enclosed, decoded, in_table)
        || !decodes_to(&escape_angle_brackets(raw_path), true, decoded_path, in_table)
    {
        return None;
    }
    Some(Destination { path: start..start + path_len, end: start + source.len(), enclosed })
}

fn escape_angle_brackets(source: &str) -> std::borrow::Cow<'_, str> {
    let terminal_escape =
        !source.bytes().rev().take_while(|byte| *byte == b'\\').count().is_multiple_of(2);
    if !terminal_escape && !source.contains(['<', '>']) {
        return source.into();
    }
    let mut escaped = String::new();
    let mut characters = source.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '\\' if characters.peek().is_some_and(char::is_ascii_punctuation) => {
                escaped.push('\\');
                escaped.extend(characters.next());
                continue;
            }
            '<' | '>' => escaped.push('\\'),
            _ => {}
        }
        escaped.push(character);
    }
    if terminal_escape {
        escaped.push('\\');
    }
    escaped.into()
}

fn skip_quote_prefixes(mut source: &str) -> &str {
    while let Some(quoted) = source.strip_prefix('>') {
        source = quoted.trim_start_matches([' ', '\t']);
    }
    source
}

fn destination_len(bytes: &[u8], enclosed: bool) -> Option<usize> {
    let mut offset = 0;
    let mut parentheses = 0;
    while let Some(&byte) = bytes.get(offset) {
        if byte == b'\\' && bytes.get(offset + 1).is_some_and(u8::is_ascii_punctuation) {
            offset += 2;
            continue;
        }
        if enclosed {
            match byte {
                b'>' => return Some(offset),
                b'<' | b'\r' | b'\n' => return None,
                _ => {}
            }
        } else {
            match byte {
                0..=b' ' => break,
                b'(' => parentheses += 1,
                b')' if parentheses == 0 => break,
                b')' => parentheses -= 1,
                _ => {}
            }
        }
        offset += 1;
    }
    (!enclosed && parentheses == 0).then_some(offset)
}

fn suffix_offset(source: &str) -> Option<usize> {
    let bytes = source.as_bytes();
    let mut offset = 0;
    while let Some(&byte) = bytes.get(offset) {
        match byte {
            b'#' | b'?' => return Some(offset),
            b'\\' if bytes.get(offset + 1).is_some_and(u8::is_ascii_punctuation) => {
                if matches!(bytes[offset + 1], b'#' | b'?') {
                    return Some(offset);
                }
                offset += 2;
                continue;
            }
            b'&' => {
                let rest = &source[offset..];
                if rest.starts_with("&num;") || rest.starts_with("&quest;") {
                    return Some(offset);
                }
                if let Some((width, codepoint)) = numeric_entity(rest) {
                    if codepoint == u32::from(b'#') || codepoint == u32::from(b'?') {
                        return Some(offset);
                    }
                    offset += width;
                    continue;
                }
            }
            _ => {}
        }
        offset += 1;
    }
    None
}

fn numeric_entity(source: &str) -> Option<(usize, u32)> {
    let digits = source.strip_prefix("&#")?;
    let (digits, radix, max_digits) = match digits.strip_prefix(['x', 'X']) {
        Some(hex) => (hex, 16, HEX_ENTITY_DIGITS),
        None => (digits, 10, DECIMAL_ENTITY_DIGITS),
    };
    let count = digits
        .bytes()
        .take(max_digits + 1)
        .take_while(|byte| match radix {
            16 => byte.is_ascii_hexdigit(),
            _ => byte.is_ascii_digit(),
        })
        .count();
    if count == 0 || count > max_digits || digits.as_bytes().get(count) != Some(&b';') {
        return None;
    }
    let width = source.len() - digits.len() + count + 1;
    Some((width, u32::from_str_radix(&digits[..count], radix).ok()?))
}

fn decodes_to(source: &str, enclosed: bool, expected: &str, in_table: bool) -> bool {
    // Evaluate spelling with the same CommonMark parser rather than a second entity table.
    let link = if enclosed { format!("[path](<{source}>)") } else { format!("[path]({source})") };
    let prefix = if in_table { "| path |\n| --- |\n| " } else { "" };
    let suffix = if in_table { " |\n" } else { "" };
    let probe = format!("{prefix}{link}{suffix}");
    let span_of_link = prefix.len()..prefix.len() + link.len();
    Parser::new_ext(&probe, Options::ENABLE_TABLES).into_offset_iter().any(|(event, span)| {
        matches!(event, Event::Start(Tag::Link { dest_url, .. }) if dest_url.as_ref() == expected)
            && span == span_of_link
    })
}
