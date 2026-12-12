use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::Path;

use notora_core::{MarkdownPathReferenceKind, extract_markdown_path_references};
use pulldown_cmark::{Event, LinkType, Parser, Tag, TagEnd};

use crate::conversion::Projection;
use crate::conversion::writeback::markdown_options;

use super::LocalAttachmentAlias;

/// Restore exact local link markup only when both remote projections contain one
/// independent, identical plain paragraph. Leave formatting and layout untouched.
pub(super) fn restore(
    note_path: &Path,
    local: &str,
    previous: &Projection,
    current: &Projection,
    retained: &[LocalAttachmentAlias],
) -> Option<String> {
    let paths: HashSet<_> = retained.iter().map(|alias| alias.local_path.as_path()).collect();
    let approved: HashSet<_> = extract_markdown_path_references(note_path, local)
        .into_iter()
        .filter(|reference| {
            reference.kind == MarkdownPathReferenceKind::Link
                && paths.contains(reference.target_relative_path.as_path())
        })
        .map(|reference| reference.source_byte_range)
        .collect();
    if approved.is_empty() {
        return None;
    }

    let previous = unique_plain_paragraphs(previous);
    let current_paragraphs = unique_plain_paragraphs(current);
    let mut candidates = HashMap::new();
    for range in paragraphs(local) {
        let original = &local[range.clone()];
        let Some(plain) = plain_label_text(original, range.start, &approved) else { continue };
        if plain != original {
            candidates.entry(plain).and_modify(|source| *source = None).or_insert(Some(original));
        }
    }
    let mut replacements: Vec<_> = candidates
        .into_iter()
        .filter_map(|(plain, source)| {
            previous.get(plain.as_str())?.as_ref()?;
            Some((current_paragraphs.get(plain.as_str())?.as_ref()?, source?))
        })
        .collect();
    if replacements.is_empty() {
        return None;
    }
    replacements.sort_by_key(|(range, _)| range.start);
    let mut restored = String::new();
    let mut copied = 0;
    for (range, source) in replacements {
        restored.push_str(&current.markdown[copied..range.start]);
        restored.push_str(source);
        copied = range.end;
    }
    restored.push_str(&current.markdown[copied..]);
    Some(restored)
}

fn unique_plain_paragraphs(projection: &Projection) -> HashMap<&str, Option<Range<usize>>> {
    let html_ranges: HashMap<_, _> = projection
        .blocks
        .iter()
        .filter_map(|block| Some((&block.markdown_range, block.html_range.as_ref()?)))
        .collect();
    let mut by_text = HashMap::new();
    let no_links = HashSet::new();
    for range in paragraphs(&projection.markdown) {
        let text = &projection.markdown[range.clone()];
        if plain_label_text(text, 0, &no_links).is_some() {
            let certified = html_ranges.get(&range).is_some_and(|html| {
                projection.limitations.iter().all(|limitation| {
                    limitation
                        .html_range
                        .as_ref()
                        .is_some_and(|span| span.end <= html.start || html.end <= span.start)
                })
            });
            by_text
                .entry(text)
                .and_modify(|existing| *existing = None)
                .or_insert(certified.then_some(range));
        }
    }
    by_text
}

fn paragraphs(markdown: &str) -> impl Iterator<Item = Range<usize>> {
    let mut depth = 0_usize;
    Parser::new_ext(markdown, markdown_options()).into_offset_iter().filter_map(
        move |(event, range)| {
            let top = depth == 0;
            match event {
                Event::Start(_) => depth += 1,
                Event::End(_) => depth -= 1,
                _ => {}
            }
            if !top || !matches!(event, Event::Start(Tag::Paragraph)) {
                return None;
            }
            let text = markdown[range.clone()].trim_end_matches(['\r', '\n']);
            (!text.contains(['\r', '\n'])).then_some(range.start..range.start + text.len())
        },
    )
}

struct LinkLabel {
    wrapper: Range<usize>,
    text: Option<Range<usize>>,
}

fn plain_label_text(
    paragraph: &str,
    offset: usize,
    approved: &HashSet<Range<usize>>,
) -> Option<String> {
    let mut output = String::new();
    let mut copied = 0;
    let mut label: Option<LinkLabel> = None;
    for (event, range) in Parser::new_ext(paragraph, markdown_options()).into_offset_iter() {
        match event {
            Event::Start(Tag::Paragraph) | Event::End(TagEnd::Paragraph) => {}
            Event::Start(Tag::Link { link_type: LinkType::Inline, .. }) if label.is_none() => {
                if !approved.contains(&(range.start + offset..range.end + offset)) {
                    return None;
                }
                label = Some(LinkLabel { wrapper: range, text: None });
            }
            Event::Text(text) => {
                if let Some(label) = &mut label {
                    if label.text.is_some()
                        || text.is_empty()
                        || text.as_ref() != &paragraph[range.clone()]
                    {
                        return None;
                    }
                    label.text = Some(range);
                }
            }
            Event::End(TagEnd::Link) => {
                let label = label.take()?;
                output.push_str(&paragraph[copied..label.wrapper.start]);
                output.push_str(&paragraph[label.text?]);
                copied = label.wrapper.end;
            }
            _ => return None,
        }
    }
    output.push_str(&paragraph[copied..]);
    Some(output)
}
