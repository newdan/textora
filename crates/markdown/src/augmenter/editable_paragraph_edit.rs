//! Source edits use the same empty paragraph ownership as the layout builder.

use super::{
    canonical_container_prefix, format_container_multiline_insertion, preferred_newline_sequence,
};
use crate::augmenter::EditAugmentation;
use crate::builder::{
    BlockKind, BlockNode, EditableParagraphMap, EditableParagraphRun, InlineStyle,
};
use crate::source_snapshot::MarkdownSource;
use std::ops::Range;
use textora_core::unicode::grapheme_start_indices;

pub(super) fn insert_text(
    source: &MarkdownSource<'_>,
    current_byte: usize,
    text: &str,
) -> Option<EditAugmentation> {
    fill_empty_paragraphs(source, current_byte..current_byte, text)
}

pub(super) fn fill_empty_paragraphs(
    source: &MarkdownSource<'_>,
    target: Range<usize>,
    text: &str,
) -> Option<EditAugmentation> {
    if text.trim_matches([' ', '\t', '\r', '\n']).is_empty() {
        return None;
    }
    if !target.is_empty()
        && !source.get(target.clone())?.trim_matches([' ', '\t', '\r', '\n']).is_empty()
    {
        return None;
    }
    let current_byte = target.start;
    let (line_start, _, line_end) = super::locate_snapshot_line_bounds(source, current_byte)?;
    if !source[line_start..line_end]
        .chars()
        .all(|character| character.is_whitespace() || character == '>')
    {
        return None;
    }
    let document = source.structure();
    let content_end = super::source_line_content_end(source, line_end);
    if current_byte == content_end
        && target.is_empty()
        && document.is_hard_break_continuation(source, content_end)
    {
        if ends_with_blank_line(text) {
            return None;
        }
        let prefix = &source[line_start..content_end];
        let separator = super::boundary_separator(source, line_end + 1, prefix)?;
        let mut insertion = paragraph_content(text, prefix);
        let cursor_byte_after = current_byte + insertion.len();
        insertion.push_str(&separator);
        return Some(EditAugmentation {
            replace_range: Some(target),
            insert_text: Some(insertion),
            cursor_byte_after,
        });
    }
    let paragraphs = EditableParagraphMap::from_blocks(&document.blocks, source);
    let run = paragraphs.run_at_byte(current_byte)?;
    let line_index = run.lines.iter().position(|line| {
        line.source_range.contains(&current_byte) || line.source_range.end == current_byte
    })?;
    let line = &run.lines[line_index];
    if current_byte < line.source_byte {
        return None;
    }
    materialize_paragraph(source, target, text, run, line_index)
}

fn paragraph_content(text: &str, prefix: &str) -> String {
    if prefix.is_empty() || !text.contains(['\r', '\n']) {
        return text.to_owned();
    }
    format_container_multiline_insertion(text, prefix, prefix.trim_end_matches([' ', '\t']))
}

fn ends_with_blank_line(text: &str) -> bool {
    text.rsplit_once('\n')
        .is_some_and(|(_, last_line)| last_line.trim_matches([' ', '\t']).is_empty())
}

// 粘贴尾部的换行可能刚好充当块分隔。不能把 IME 锚点留在没有排版行的分隔上。
pub(super) fn resolve_paste_caret(
    source: &str,
    cursor: usize,
    text: &str,
    edit: Option<EditAugmentation>,
) -> Option<EditAugmentation> {
    if !ends_with_blank_line(text) || text.trim().is_empty() {
        return edit;
    }
    let range = edit.as_ref().and_then(|plan| plan.replace_range.clone()).unwrap_or(cursor..cursor);
    // 文件尾的最后一行本来就可编辑，无需为整篇粘贴再解析一遍。
    if range.end == source.len() || source.get(range.clone()).is_none() {
        return edit;
    }
    let inserted = edit.as_ref().and_then(|plan| plan.insert_text.as_deref()).unwrap_or(text);
    let anchor = edit.as_ref().map_or(cursor + text.len(), |plan| plan.cursor_byte_after);
    let mut candidate = source.to_owned();
    candidate.replace_range(range.clone(), inserted);
    let candidate = MarkdownSource::owned(candidate);
    let paragraphs = EditableParagraphMap::from_blocks(&candidate.structure().blocks, &candidate);
    let Some(run) = paragraphs.run_at_byte(anchor) else { return edit };
    let line = &run.lines[0];
    if run.hidden_separator_count == 0 || anchor > line.source_range.end {
        return edit;
    }
    let mut insertion = inserted.to_owned();
    let cursor_byte_after = if let Some(next) = run.lines.get(run.hidden_separator_count) {
        next.source_byte
    } else if let Some(end) = preceding_text_end(&candidate, line.source_range.start) {
        end
    } else {
        // 围栏、表格等结构末尾不能直接输入，给它们留出独立的可编辑行。
        let newline = preferred_newline_sequence(source, cursor);
        insertion.insert_str(anchor - range.start, newline);
        anchor + newline.len()
    };
    Some(EditAugmentation {
        replace_range: Some(range),
        insert_text: Some(insertion),
        cursor_byte_after,
    })
}

fn preceding_text_end(source: &MarkdownSource<'_>, line_start: usize) -> Option<usize> {
    use super::EnterContext;
    let end = line_start - super::newline_sequence_width_before(source, line_start)?;
    match super::classify_source(source, end) {
        EnterContext::TopLevelParagraphEnd
        | EnterContext::ParagraphInterior
        | EnterContext::ListItem { .. }
        | EnterContext::BlockQuoteLine { .. } => Some(end),
        EnterContext::Heading { .. } => Some(super::atx_heading_merge_end(source, end)),
        _ => None,
    }
}

fn materialize_paragraph(
    source: &str,
    target: Range<usize>,
    text: &str,
    run: &EditableParagraphRun,
    line_index: usize,
) -> Option<EditAugmentation> {
    let first_line = &run.lines[line_index];
    let last_line =
        run.lines[line_index..].iter().find(|line| target.end <= line.newline_range.end)?;
    let prefix = run
        .continuation_source_start
        .map(|start| canonical_container_prefix(source, start))
        .unwrap_or_default();
    let newline = preferred_newline_sequence(source, target.start);
    // A blank edge in the inserted text can supply the separator itself.
    // Keep the empty run's other source lines available as sibling slots.
    let needs_left_separator = line_index == 0
        && run.has_preceding_block
        && !text.split_once('\n').is_some_and(|(first_line, _)| {
            first_line.strip_suffix('\r').unwrap_or(first_line).trim_matches([' ', '\t']).is_empty()
        });
    let mut insertion = String::new();
    if needs_left_separator {
        insertion.push_str(&prefix);
        insertion.push_str(newline);
    }
    insertion.push_str(&prefix);
    insertion.push_str(&paragraph_content(text, &prefix));
    let cursor_byte_after = first_line.source_range.start + insertion.len();
    let next_start = last_line.newline_range.end;
    let same_owner =
        run.has_following_block || run.lines.last()?.source_range != last_line.source_range;
    if !last_line.newline_range.is_empty() && !ends_with_blank_line(text) {
        if same_owner {
            insertion.push_str(newline);
            insertion.push_str(&prefix);
        } else if let Some(separator) = super::boundary_separator(source, next_start, &prefix) {
            insertion.push_str(&separator);
        }
    }
    let mut replacement_end = last_line.source_range.end;
    if target.end > replacement_end {
        // A selection can include the final line ending. Preserve it as the right boundary.
        insertion.push_str(&source[last_line.newline_range.clone()]);
        replacement_end = last_line.newline_range.end;
    }
    Some(EditAugmentation {
        replace_range: Some(first_line.source_range.start..replacement_end),
        insert_text: Some(insertion),
        cursor_byte_after,
    })
}

pub(super) fn erase_range(
    source: &MarkdownSource<'_>,
    erased: std::ops::Range<usize>,
) -> Option<EditAugmentation> {
    if erased.is_empty() || source.get(erased.clone()).is_none() {
        return None;
    }
    let document = source.structure();
    let (paragraph, owner_path) = erased_paragraph(source, &document.blocks, &erased, &[])?;
    let content_start = paragraph.block_range.start;
    let paragraph_end = paragraph.block_range.end;
    let trailing_newline_width =
        super::newline_sequence_width_before(source, paragraph_end).unwrap_or(0);
    let mut replacement_end = paragraph_end - trailing_newline_width;
    let paragraphs = EditableParagraphMap::from_blocks(&document.blocks, source);
    if let Some(newline_width) = super::newline_sequence_width_at(source, replacement_end) {
        let next_line_start = replacement_end + newline_width;
        if let Some(run) = paragraphs.run_at_byte(next_line_start)
            && run.hidden_separator_count > 0
            && run.owner_path == owner_path
            && let Some(separator) = run.lines.first()
            && separator.source_range.start == next_line_start
        {
            replacement_end = separator.source_range.end;
        }
    }
    Some(EditAugmentation {
        replace_range: Some(content_start..replacement_end),
        insert_text: Some(String::new()),
        cursor_byte_after: content_start,
    })
}

pub(super) fn erase_last_grapheme(
    source: &MarkdownSource<'_>,
    current_byte: usize,
) -> Option<EditAugmentation> {
    let (line_start, _, line_end) = super::locate_snapshot_line_bounds(source, current_byte)?;
    let content_end = super::source_line_content_end(source, line_end);
    let suffix = source.get(current_byte..content_end)?;
    if suffix.trim_start_matches([' ', '\t']).chars().next().is_some_and(char::is_alphanumeric) {
        return None;
    }
    let grapheme_start = if line_start == current_byte {
        current_byte - super::newline_sequence_width_before(source, current_byte)?
    } else {
        let (_, start) = grapheme_start_indices(&source[line_start..current_byte]).last()?;
        line_start + start
    };
    erase_range(source, grapheme_start..current_byte)
}

fn is_setext_heading(source: &str, block: &BlockNode) -> bool {
    if !matches!(block.kind, BlockKind::Heading { .. }) {
        return false;
    }
    let Some(block_source) = source.get(block.block_range.clone()) else {
        return false;
    };
    let trimmed = block_source.trim_end_matches(['\r', '\n']);
    trimmed.contains('\n')
        && !super::classify::heading_source_is_atx(source, block.block_range.start)
}

fn erased_paragraph<'a>(
    source: &str,
    blocks: &'a [BlockNode],
    erased: &std::ops::Range<usize>,
    owner: &[usize],
) -> Option<(&'a BlockNode, Vec<usize>)> {
    for (index, block) in blocks.iter().enumerate() {
        if erased.start < block.block_range.start || erased.end > block.block_range.end {
            continue;
        }
        let is_erased_kind =
            matches!(block.kind, BlockKind::Paragraph) || is_setext_heading(source, block);
        if is_erased_kind
            && block.text_styles.iter().flatten().all(|span| {
                span.style != InlineStyle::InlineCode
                    || erased.start <= span.source_range.start
                        && span.source_range.end <= erased.end
            })
            && !block.projected_lines.is_empty()
            && block.projected_lines.iter().all(|line| {
                !line.text.is_empty()
                    && line.spans.iter().filter(|span| !span.visual_range.is_empty()).all(|span| {
                        erased.start <= span.source_range.start
                            && span.source_range.end <= erased.end
                    })
            })
        {
            return Some((block, owner.to_vec()));
        }
        let mut child_owner = owner.to_vec();
        child_owner.push(index);
        if let Some(paragraph) = erased_paragraph(source, &block.children, erased, &child_owner) {
            return Some(paragraph);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typing_before_an_expanded_quote_marker_preserves_source_editing() {
        let source = "> first\n>\n>\n> second";
        let marker_start = "> first\n>\n".len();
        assert!(insert_text(&MarkdownSource::borrowed(source), marker_start, "x").is_none());
        assert!(insert_text(&MarkdownSource::borrowed(source), marker_start + 1, "x").is_some());
    }
}

#[cfg(test)]
#[path = "editable_paragraph_erasure_tests.rs"]
mod erasure_tests;
