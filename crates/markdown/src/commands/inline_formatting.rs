use crate::source_snapshot::MarkdownSource;
use std::ops::Range;

use crate::parser::{MarkdownEvent, MarkdownTag, MarkdownTagEnd};
use ui::plugin::SemanticEditPlan;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum InlineFormat {
    Bold,
    Italic,
    Strikethrough,
}

impl InlineFormat {
    fn marker(self) -> &'static str {
        match self {
            Self::Bold => "**",
            Self::Italic => "*",
            Self::Strikethrough => "~~",
        }
    }

    fn from_event(event: &MarkdownEvent) -> Option<Self> {
        match event {
            MarkdownEvent::Start(MarkdownTag::Strong) => Some(Self::Bold),
            MarkdownEvent::Start(MarkdownTag::Emphasis) => Some(Self::Italic),
            MarkdownEvent::Start(MarkdownTag::Strikethrough) => Some(Self::Strikethrough),
            _ => None,
        }
    }

    fn span(self, source: &str, range: Range<usize>, wrappers: &[FormatSpan]) -> FormatSpan {
        let marker_length = match self {
            Self::Bold | Self::Italic => self.marker().len(),
            Self::Strikethrough => {
                source[range.clone()].bytes().take_while(|byte| *byte == b'~').count()
            }
        };
        // An outer style with exactly the same content must travel with this span.
        let extent = wrappers
            .last()
            .filter(|outer| outer.opening.end == range.start && outer.closing.start == range.end)
            .map_or_else(|| range.clone(), |outer| outer.extent.clone());
        FormatSpan {
            extent,
            opening: range.start..range.start + marker_length,
            closing: range.end - marker_length..range.end,
            range,
        }
    }
}

struct FormatSpan {
    extent: Range<usize>,
    range: Range<usize>,
    opening: Range<usize>,
    closing: Range<usize>,
}

#[derive(Default)]
struct InlineRanges {
    blocks: Vec<Range<usize>>,
    styles: Vec<FormatSpan>,
    wrappers: Vec<FormatSpan>,
    visible_content: Vec<Range<usize>>,
}

struct InlineEdit {
    range: Range<usize>,
    text: String,
    caret_offset: usize,
}

impl InlineEdit {
    fn at_end(range: Range<usize>, text: String) -> Self {
        Self { range, caret_offset: text.len(), text }
    }

    // Only widen the transaction as far as the outermost changed delimiter.
    fn trim_context(&mut self, source: &str, target: &Range<usize>) {
        let prefix = source[self.range.start..target.start]
            .chars()
            .zip(self.text[..self.caret_offset].chars())
            .take_while(|(old, new)| old == new)
            .map(|(ch, _)| ch.len_utf8())
            .sum::<usize>();
        let suffix = source[target.end..self.range.end]
            .chars()
            .rev()
            .zip(self.text[self.caret_offset..].chars().rev())
            .take_while(|(old, new)| old == new)
            .map(|(ch, _)| ch.len_utf8())
            .sum::<usize>();
        self.range.start += prefix;
        self.range.end -= suffix;
        self.text.truncate(self.text.len() - suffix);
        self.text.drain(..prefix);
        self.caret_offset -= prefix;
    }
}

enum ContentBlock {
    Inline(Option<Range<usize>>),
    Opaque,
}

pub(super) fn plan_toggle(
    source: &MarkdownSource<'_>,
    source_generation: u32,
    cursor_byte: usize,
    selection: Option<Range<usize>>,
    format: InlineFormat,
) -> SemanticEditPlan {
    let Some(selection) = selection.filter(|range| range.start < range.end) else {
        let marker = format.marker();
        return super::apply_transaction(
            source_generation,
            cursor_byte..cursor_byte,
            marker.repeat(2),
            cursor_byte + marker.len(),
        );
    };
    if source[selection.clone()] == *format.marker() {
        let replacement = format.marker().repeat(3);
        let cursor_after = selection.start + replacement.len();
        return super::apply_transaction(source_generation, selection, replacement, cursor_after);
    }
    let inline = inline_ranges(source, Some(format));
    let targets: Vec<_> = inline
        .blocks
        .iter()
        .filter_map(|block| selected_content(source, block.clone(), &selection, &inline))
        .collect();
    let remove = targets.iter().all(|target| fully_formatted(source, target, &inline));
    plan_targets(source, source_generation, &targets, |target| {
        if remove {
            remove_style(source, target, &inline.styles, format)
        } else {
            add_style(source, target, &inline, format)
        }
    })
}

pub(super) fn selected_blocks(
    source: &MarkdownSource<'_>,
    selection: &Range<usize>,
) -> Vec<Range<usize>> {
    if !source[selection.clone()].contains('\n') {
        return vec![selection.clone()];
    }
    let inline = inline_ranges(source, None);
    inline
        .blocks
        .iter()
        .filter_map(|block| selected_content(source, block.clone(), selection, &inline))
        .collect()
}

pub(super) fn plan_block_transform(
    source: &str,
    source_generation: u32,
    targets: &[Range<usize>],
    transform: impl Fn(&str) -> String,
) -> SemanticEditPlan {
    plan_targets(source, source_generation, targets, |target| {
        InlineEdit::at_end(target.clone(), transform(&source[target.clone()]))
    })
}

fn plan_targets(
    source: &str,
    source_generation: u32,
    targets: &[Range<usize>],
    transform: impl Fn(&Range<usize>) -> InlineEdit,
) -> SemanticEditPlan {
    let mut edits = targets.iter().map(transform);
    let Some(first) = edits.next() else {
        return SemanticEditPlan::NoChange;
    };
    let InlineEdit { mut range, mut text, caret_offset } = first;
    let mut cursor_after = range.start + caret_offset;
    for edit in edits {
        text.push_str(&source[range.end..edit.range.start]);
        cursor_after = range.start + text.len() + edit.caret_offset;
        text.push_str(&edit.text);
        range.end = edit.range.end;
    }
    if text == source[range.clone()] {
        return SemanticEditPlan::NoChange;
    }
    super::apply_transaction(source_generation, range, text, cursor_after)
}

fn inline_ranges(source: &MarkdownSource<'_>, format: Option<InlineFormat>) -> InlineRanges {
    let parsed = source.parsed();
    let mut inline = InlineRanges::default();
    let mut containers = Vec::new();
    for (event, range) in parsed.events.iter().zip(&parsed.event_ranges) {
        match event {
            MarkdownEvent::Start(
                MarkdownTag::Paragraph
                | MarkdownTag::Heading { .. }
                | MarkdownTag::TableCell
                | MarkdownTag::Item,
            ) => {
                flush_inline_block(containers.last_mut(), &mut inline.blocks);
                containers.push(ContentBlock::Inline(None));
            }
            MarkdownEvent::Start(MarkdownTag::CodeBlock { .. }) => {
                flush_inline_block(containers.last_mut(), &mut inline.blocks);
                containers.push(ContentBlock::Opaque);
            }
            MarkdownEvent::End(
                MarkdownTagEnd::Paragraph
                | MarkdownTagEnd::Heading
                | MarkdownTagEnd::TableCell
                | MarkdownTagEnd::Item
                | MarkdownTagEnd::CodeBlock,
            ) => {
                flush_inline_block(containers.last_mut(), &mut inline.blocks);
                containers.pop();
            }
            _ => {
                let Some(ContentBlock::Inline(content)) = containers.last_mut() else {
                    continue;
                };
                record_inline_event(&mut inline, source, event, range, content, format);
            }
        }
    }
    inline
}

fn record_inline_event(
    inline: &mut InlineRanges,
    source: &str,
    event: &MarkdownEvent,
    range: &Range<usize>,
    content: &mut Option<Range<usize>>,
    format: Option<InlineFormat>,
) {
    if !is_inline_content(event) {
        return;
    }
    if let (Some(requested), Some(style)) = (format, InlineFormat::from_event(event)) {
        let span = style.span(source, range.clone(), &inline.wrappers);
        if style == requested {
            inline.styles.push(span);
        } else {
            inline.wrappers.push(span);
        }
    }
    if matches!(
        event,
        MarkdownEvent::Text(_)
            | MarkdownEvent::Code(_)
            | MarkdownEvent::InlineMath(_)
            | MarkdownEvent::DisplayMath(_)
            | MarkdownEvent::InlineHtml(_)
    ) {
        inline.visible_content.push(range.clone());
    }
    match content {
        Some(content) => content.end = content.end.max(range.end),
        None => *content = Some(range.clone()),
    }
}

fn flush_inline_block(block: Option<&mut ContentBlock>, blocks: &mut Vec<Range<usize>>) {
    if let Some(ContentBlock::Inline(content)) = block
        && let Some(range) = content.take()
    {
        blocks.push(range);
    }
}

fn is_inline_content(event: &MarkdownEvent) -> bool {
    matches!(
        event,
        MarkdownEvent::Text(_)
            | MarkdownEvent::Code(_)
            | MarkdownEvent::InlineMath(_)
            | MarkdownEvent::DisplayMath(_)
            | MarkdownEvent::InlineHtml(_)
            | MarkdownEvent::Start(
                MarkdownTag::Emphasis
                    | MarkdownTag::Strong
                    | MarkdownTag::Strikethrough
                    | MarkdownTag::Link { .. }
                    | MarkdownTag::Image { .. }
            )
            | MarkdownEvent::End(
                MarkdownTagEnd::Emphasis
                    | MarkdownTagEnd::Strong
                    | MarkdownTagEnd::Strikethrough
                    | MarkdownTagEnd::Link
                    | MarkdownTagEnd::Image
            )
    )
}

fn fully_formatted(source: &str, target: &Range<usize>, inline: &InlineRanges) -> bool {
    inline.visible_content.iter().all(|content| {
        let selected = content.start.max(target.start)..content.end.min(target.end);
        selected.start >= selected.end
            || source[selected.clone()].trim().is_empty()
            || enclosing_style(&selected, &inline.styles).is_some()
    })
}

fn selected_content(
    source: &str,
    block: Range<usize>,
    selection: &Range<usize>,
    inline: &InlineRanges,
) -> Option<Range<usize>> {
    let mut target = block.start.max(selection.start)..block.end.min(selection.end);
    if target.start >= target.end {
        return None;
    }
    // Hidden markers at the selection edges do not select the adjacent text.
    for span in &inline.styles {
        if span.closing.contains(&target.start) {
            target.start = span.closing.end;
        }
        if span.opening.contains(&target.end) || target.end == span.opening.end {
            target.end = span.opening.start;
        }
    }
    if target.is_empty() {
        return None;
    }
    let selected = &source[target.clone()];
    target.start += selected.len() - selected.trim_start().len();
    target.end -= selected.len() - selected.trim_end().len();
    if target.start >= target.end {
        return None;
    }
    target = include_complete_wrappers(target, &inline.wrappers);
    for span in &inline.styles {
        if target.start >= span.opening.start && target.start <= span.opening.end {
            target.start = span.range.start;
        }
        if target.end >= span.closing.start && target.end <= span.closing.end {
            target.end = span.range.end;
        }
    }
    Some(target)
}

fn enclosing_style<'a>(target: &Range<usize>, styles: &'a [FormatSpan]) -> Option<&'a FormatSpan> {
    styles.iter().find(|span| span.range.start <= target.start && span.range.end >= target.end)
}

// A fully selected nested style moves with its text, including both delimiters.
fn include_complete_wrappers(mut range: Range<usize>, wrappers: &[FormatSpan]) -> Range<usize> {
    for wrapper in wrappers.iter().rev() {
        if range.start <= wrapper.opening.end && range.end >= wrapper.closing.start {
            range.start = range.start.min(wrapper.range.start);
            range.end = range.end.max(wrapper.range.end);
        }
    }
    range
}

fn add_style(
    source: &str,
    target: &Range<usize>,
    inline: &InlineRanges,
    format: InlineFormat,
) -> InlineEdit {
    if enclosing_style(target, &inline.styles).is_some() {
        return InlineEdit::at_end(target.clone(), source[target.clone()].to_owned());
    }

    let mut merged = target.clone();
    let mut marker = None;
    for span in &inline.styles {
        let extent = &span.extent;
        if extent.end < target.start || extent.start > target.end {
            continue;
        }
        merged.start = merged.start.min(extent.start);
        merged.end = merged.end.max(extent.end);
        let spelling = &source[span.opening.clone()];
        marker = Some(match marker {
            Some(previous) if previous != spelling => format.marker(),
            _ => spelling,
        });
    }

    let mut edit = strip_markers(source, merged, target.end, &inline.styles);
    let marker = merged_marker(source, &edit, format, marker);
    let at_end = edit.caret_offset == edit.text.len();
    edit.text = format!("{marker}{}{marker}", edit.text);
    edit.caret_offset = if at_end { edit.text.len() } else { marker.len() + edit.caret_offset };
    edit.trim_context(source, target);
    edit
}

fn merged_marker<'a>(
    source: &str,
    edit: &InlineEdit,
    format: InlineFormat,
    existing: Option<&'a str>,
) -> &'a str {
    // Underscores and single tildes cannot delimit a style inside a word.
    if source[..edit.range.start].ends_with(char::is_alphanumeric)
        || source[edit.range.end..].starts_with(char::is_alphanumeric)
    {
        return format.marker();
    }
    // Separate outer emphasis from the two inner runs of asterisks.
    if existing.is_some() && edit.text.starts_with('*') && edit.text.ends_with('*') {
        return match format {
            InlineFormat::Bold => "__",
            InlineFormat::Italic => "_",
            InlineFormat::Strikethrough => format.marker(),
        };
    }
    existing.unwrap_or_else(|| format.marker())
}

fn remove_style(
    source: &str,
    target: &Range<usize>,
    styles: &[FormatSpan],
    format: InlineFormat,
) -> InlineEdit {
    let mut edit = strip_markers(source, target.clone(), target.end, styles);
    let marker = format.marker();
    // Re-emit the two surviving intervals independently. Whitespace at a split
    // belongs outside the delimiters, and the new boundaries may be inside a word.
    if let Some(left) = style_at_boundary(target.start, styles) {
        let before = &source[left.opening.end..target.start];
        let content = before.trim_end();
        let space = &before[content.len()..];
        let prefix = format!("{marker}{content}{marker}{space}");
        edit.range.start = left.range.start;
        edit.caret_offset += prefix.len();
        edit.text.insert_str(0, &prefix);
    }
    if let Some(right) = style_at_boundary(target.end, styles) {
        let after = &source[target.end..right.closing.start];
        let content = after.trim_start();
        let space = &after[..after.len() - content.len()];
        edit.range.end = right.range.end;
        edit.text.push_str(space);
        edit.text.push_str(marker);
        edit.text.push_str(content);
        edit.text.push_str(marker);
    }
    edit.trim_context(source, target);
    edit
}

fn style_at_boundary(boundary: usize, styles: &[FormatSpan]) -> Option<&FormatSpan> {
    styles.iter().find(|span| span.opening.end < boundary && boundary < span.closing.start)
}

fn strip_markers(
    source: &str,
    range: Range<usize>,
    caret: usize,
    styles: &[FormatSpan],
) -> InlineEdit {
    let mut delimiters: Vec<_> = styles
        .iter()
        .flat_map(|span| [&span.opening, &span.closing])
        .filter(|marker| marker.start >= range.start && marker.end <= range.end)
        .collect();
    delimiters.sort_unstable_by_key(|marker| marker.start);

    let mut text = String::with_capacity(range.len());
    let mut caret_offset = caret - range.start;
    let mut position = range.start;
    for marker in delimiters {
        text.push_str(&source[position..marker.start]);
        caret_offset -= marker.end.min(caret).saturating_sub(marker.start);
        position = marker.end;
    }
    text.push_str(&source[position..range.end]);
    InlineEdit { range, text, caret_offset }
}
