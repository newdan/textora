//! Rebuild only Markdown blocks with an unambiguous source interval.

mod alignment;
mod markdown;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::ops::Range;

use ego_tree::NodeId;
use scraper::{ElementRef, Html};

use super::source_ranges::SourceRanges;
use super::{Projection, UrlKind, external_url, project_html};
use alignment::align_blocks;
pub(crate) use markdown::markdown_options;
use markdown::{MarkdownBlock, code_language, markdown_blocks, render_blocks, same_markdown};

const NOTE_STATION_IMAGE_PLACEHOLDER: &str = "webman/3rdparty/NoteStation/images/transparent.gif";

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum WritebackError {
    #[error("原始 HTML 和 Markdown 基线无法对应")]
    InvalidBaseline,
    #[error("编辑区块无法唯一对应到原始 HTML（如移动或重复了相同段落）")]
    AmbiguousAlignment,
    #[error("改动与无法等价表达的原始格式重叠")]
    UnsupportedFormat,
    #[error("{0}与无法安全重建的远端区块重叠")]
    FormatOverlap(FormatBlock),
    #[error("此 Markdown 改动包含暂不支持转换的内嵌 HTML 或语法")]
    UnsupportedMarkdown,
    #[error("暂不支持写回引用式链接定义（[标签]: 地址）")]
    ReferenceDefinition,
    #[error("暂不支持写回任务列表（- [ ] / - [x]）")]
    TaskList,
    #[error("暂不支持写回带列对齐语法的表格（:--- / ---:）")]
    AlignedTable,
    #[error("暂不支持写回带属性标记的标题")]
    HeadingAttributes,
    #[error("代码块语言标识包含暂不支持的字符")]
    CodeBlockLanguage,
    #[error("暂不支持写回 YAML 前置元数据块（Frontmatter）")]
    MetadataBlock,
    #[error("暂不支持在图片说明中使用富文本格式")]
    FormattedImageAlt,
    #[error("转换后的远端 HTML 往返校验与本地 Markdown 不一致")]
    RoundTripMismatch,
    #[error("图片引用无法唯一对应到已确认的远端附件")]
    UnresolvedImage,
    #[error("链接使用了无法安全写回的地址（仅支持 http/https/mailto 或页内锚点）")]
    UnsafeReference,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormatBlock {
    revision: MarkdownRevision,
    first_line: usize,
    last_line: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarkdownRevision {
    Saved,
    Baseline,
}

impl FormatBlock {
    fn new(revision: MarkdownRevision, markdown: &str, range: Range<usize>) -> Self {
        let first_line = line_number(markdown, range.start);
        let last_byte = range.end.saturating_sub(1).max(range.start);
        Self { revision, first_line, last_line: line_number(markdown, last_byte) }
    }
}

impl fmt::Display for FormatBlock {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let document = match self.revision {
            MarkdownRevision::Saved => "本地正文",
            MarkdownRevision::Baseline => "已同步正文",
        };
        if self.first_line == self.last_line {
            write!(formatter, "{document}第 {} 行", self.first_line)
        } else {
            write!(formatter, "{document}第 {}–{} 行", self.first_line, self.last_line)
        }
    }
}

fn line_number(markdown: &str, offset: usize) -> usize {
    let bytes = markdown.as_bytes();
    1 + bytes[..offset]
        .iter()
        .enumerate()
        .filter(|(index, byte)| {
            **byte == b'\n' || (**byte == b'\r' && bytes.get(index + 1) != Some(&b'\n'))
        })
        .count()
}

impl WritebackError {
    fn with_format_block(self, locate: impl FnOnce() -> FormatBlock) -> Self {
        match self {
            Self::UnsupportedFormat => Self::FormatOverlap(locate()),
            other => other,
        }
    }
}

/// Rebuild the body only. The Note Station metadata title is submitted independently.
pub fn rebuild_html(
    original_html: &str,
    baseline: &Projection,
    edited_markdown: &str,
    attachment_refs: &BTreeMap<String, String>,
) -> Result<String, WritebackError> {
    rebuild_html_with_attachments(
        original_html,
        baseline,
        edited_markdown,
        attachment_refs,
        &BTreeMap::new(),
        &BTreeMap::new(),
        &BTreeSet::new(),
    )
}

pub(crate) fn rebuild_html_with_attachments(
    original_html: &str,
    baseline: &Projection,
    edited_markdown: &str,
    attachment_refs: &BTreeMap<String, String>,
    retained_images: &BTreeMap<String, String>,
    inline_images: &BTreeMap<String, String>,
    file_links: &BTreeSet<String>,
) -> Result<String, WritebackError> {
    if edited_markdown == baseline.markdown
        && retained_images.is_empty()
        && inline_images.is_empty()
        && file_links.is_empty()
    {
        return Ok(original_html.into());
    }
    if &project_html(original_html, attachment_refs) != baseline {
        return Err(WritebackError::InvalidBaseline);
    }
    let images =
        ImageComparison::new(edited_markdown, attachment_refs, retained_images, inline_images)?;
    let reference_projection;
    let comparable = if images.original_refs == *attachment_refs {
        baseline
    } else {
        reference_projection = project_html(original_html, &images.original_refs);
        &reference_projection
    };
    let original_blocks = markdown_blocks(&comparable.markdown)?;
    let edited_blocks = markdown_blocks(edited_markdown)?;
    let anchors = align_blocks(&original_blocks, &edited_blocks, &images.edited_urls, file_links)?;

    let dom = Html::parse_fragment(original_html);
    let ranges = SourceRanges::new(&dom, original_html);
    let parsed_source = ParsedSource { html: original_html, dom: &dom, ranges: &ranges };
    let fallback_ranges =
        certified_inline_container_ranges(&parsed_source, comparable, &images.original_refs);
    let source = SourceDocument::new(
        &parsed_source,
        baseline,
        attachment_refs,
        retained_images,
        inline_images,
        file_links,
    );
    let original_blocks = map_original_blocks(comparable, &original_blocks, &fallback_ranges)?;
    let revisions = MarkdownRevisions { baseline: &comparable.markdown, saved: edited_markdown };
    let edits = source.edits(&original_blocks, &edited_blocks, revisions, &anchors)?;
    let rebuilt = apply_edits(original_html, edits)?;
    if !images.round_trips(edited_markdown, &rebuilt, inline_images, file_links)? {
        return Err(WritebackError::RoundTripMismatch);
    }
    Ok(rebuilt)
}

struct ImageComparison {
    original_refs: BTreeMap<String, String>,
    rebuilt_refs: BTreeMap<String, String>,
    edited_urls: BTreeMap<String, String>,
}

impl ImageComparison {
    fn new(
        edited: &str,
        attachment_refs: &BTreeMap<String, String>,
        retained: &BTreeMap<String, String>,
        pending: &BTreeMap<String, String>,
    ) -> Result<Self, WritebackError> {
        let mut original_refs = attachment_refs.clone();
        let mut edited_urls = BTreeMap::new();
        let mut occupied = BTreeSet::new();
        if !retained.is_empty() || !pending.is_empty() {
            occupied.extend(attachment_refs.values().cloned());
            occupied.extend(markdown::image_destinations(edited));
        }
        let mut owners = HashMap::new();
        for url in attachment_refs.values() {
            *owners.entry(url).or_insert(0_usize) += 1;
        }
        for (target, reference) in retained {
            if pending.contains_key(target) {
                continue;
            }
            let original = attachment_refs.get(reference).ok_or(WritebackError::UnresolvedImage)?;
            let canonical =
                original_refs.get_mut(reference).ok_or(WritebackError::UnresolvedImage)?;
            if owners[original] > 1 && canonical == original {
                *canonical = virtual_image_url(&mut occupied);
            }
            edited_urls.insert(target.clone(), canonical.clone());
        }
        let mut rebuilt_refs = original_refs.clone();
        for (target, reference) in pending {
            if attachment_refs.contains_key(reference) {
                return Err(WritebackError::UnresolvedImage);
            }
            let canonical = rebuilt_refs
                .entry(reference.clone())
                .or_insert_with(|| virtual_image_url(&mut occupied));
            edited_urls.insert(target.clone(), canonical.clone());
        }
        Ok(Self { original_refs, rebuilt_refs, edited_urls })
    }

    fn round_trips(
        &self,
        edited: &str,
        html: &str,
        inline_images: &BTreeMap<String, String>,
        file_links: &BTreeSet<String>,
    ) -> Result<bool, WritebackError> {
        let projected = project_html(html, &self.rebuilt_refs);
        if self.edited_urls.is_empty() && file_links.is_empty() {
            return Ok(same_markdown(edited, &projected.markdown));
        }
        markdown::same_markdown_with_attachments(
            edited,
            &projected.markdown,
            &self.edited_urls,
            inline_images,
            file_links,
        )
    }
}

// Internal comparison URLs stay distinct from every actual Markdown destination used in the edit.
fn virtual_image_url(occupied: &mut BTreeSet<String>) -> String {
    for index in occupied.len().. {
        let candidate = format!("./.notora-writeback-image-{index}");
        if occupied.insert(candidate.clone()) {
            return candidate;
        }
    }
    unreachable!("The bounded note cannot exhaust the range of unique image comparison indexes")
}

struct OriginalBlock {
    range: Option<Range<usize>>,
    markdown_range: Range<usize>,
    separately_editable: bool,
}

fn map_original_blocks(
    baseline: &Projection,
    parsed: &[MarkdownBlock<'_>],
    fallback_ranges: &[Option<Range<usize>>],
) -> Result<Vec<OriginalBlock>, WritebackError> {
    let mut source_index = 0;
    parsed
        .iter()
        .enumerate()
        .map(|(index, block)| {
            while baseline
                .blocks
                .get(source_index)
                .is_some_and(|source| source.markdown_range.end <= block.range.start)
            {
                source_index += 1;
            }
            let source =
                baseline.blocks.get(source_index).ok_or(WritebackError::InvalidBaseline)?;
            if !encloses(&source.markdown_range, &block.range) {
                return Err(WritebackError::InvalidBaseline);
            }
            let separately_editable = index
                .checked_sub(1)
                .is_none_or(|prev| parsed[prev].range.start < source.markdown_range.start)
                && parsed
                    .get(index + 1)
                    .is_none_or(|next| next.range.end > source.markdown_range.end);
            let range = source
                .html_range
                .clone()
                .or_else(|| fallback_ranges.get(source_index).cloned().flatten());
            Ok(OriginalBlock {
                range,
                markdown_range: source.markdown_range.clone(),
                separately_editable,
            })
        })
        .collect()
}

#[derive(Clone, Copy)]
struct ParsedSource<'a> {
    html: &'a str,
    dom: &'a Html,
    ranges: &'a SourceRanges,
}

fn certified_inline_container_ranges(
    source: &ParsedSource<'_>,
    comparable: &Projection,
    refs: &BTreeMap<String, String>,
) -> Vec<Option<Range<usize>>> {
    if !comparable.blocks.iter().any(|block| block.html_range.is_none()) {
        return Vec::new();
    }
    let mut matcher = ContainerRangeMatcher {
        html: source.html,
        ranges: source.ranges,
        comparable,
        refs,
        cursor: 0,
        resolved: vec![None; comparable.blocks.len()],
    };
    if matcher.visit_children(source.dom.root_element()).is_some()
        && matcher.cursor == comparable.blocks.len()
    {
        matcher.resolved
    } else {
        Vec::new()
    }
}

struct ContainerRangeMatcher<'a> {
    html: &'a str,
    ranges: &'a SourceRanges,
    comparable: &'a Projection,
    refs: &'a BTreeMap<String, String>,
    cursor: usize,
    resolved: Vec<Option<Range<usize>>>,
}

impl ContainerRangeMatcher<'_> {
    fn visit_children(&mut self, parent: ElementRef<'_>) -> Option<()> {
        let mut bare_inline = false;
        for child in parent.children() {
            if let Some(element) =
                ElementRef::wrap(child).filter(|el| super::block_element(el.value().name()))
            {
                self.flush_bare_inline(&mut bare_inline)?;
                self.visit_block(element)?;
            } else if node_has_inline_content(child) {
                bare_inline = true;
            }
        }
        self.flush_bare_inline(&mut bare_inline)
    }

    fn flush_bare_inline(&mut self, bare_inline: &mut bool) -> Option<()> {
        if !std::mem::replace(bare_inline, false) {
            return Some(());
        }
        let block = self.comparable.blocks.get(self.cursor)?;
        if block.html_range.is_none() {
            self.cursor += 1;
            return Some(());
        }
        None
    }

    fn visit_block(&mut self, element: ElementRef<'_>) -> Option<()> {
        let tag = element.value().name();
        let range = self.ranges.get(element)?;
        if is_direct_projected_block(tag) {
            if self.comparable.blocks.get(self.cursor).and_then(|b| b.html_range.as_ref())
                == Some(&range)
            {
                self.cursor += 1;
            }
            return Some(());
        }
        let has_block_child = element
            .children()
            .filter_map(ElementRef::wrap)
            .any(|child| super::block_element(child.value().name()));
        if has_block_child {
            return self.visit_children(element);
        }
        let projected = project_html(self.html.get(range.clone())?, self.refs);
        if projected.blocks.is_empty() {
            return Some(());
        }
        if projected.blocks.len() != 1 {
            return None;
        }
        let target = self.comparable.blocks.get(self.cursor)?;
        if target.html_range.is_some() {
            return None;
        }
        if is_plain_wrapper_tag(tag)
            && projected.limitations.is_empty()
            && projected.markdown.trim_end_matches('\n')
                == &self.comparable.markdown[target.markdown_range.clone()]
        {
            self.resolved[self.cursor] = Some(range);
        }
        self.cursor += 1;
        Some(())
    }
}

fn is_direct_projected_block(tag: &str) -> bool {
    matches!(
        tag,
        "p" | "h1"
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

fn is_plain_wrapper_tag(tag: &str) -> bool {
    matches!(tag, "div" | "section" | "article" | "main" | "aside" | "header" | "footer")
}

fn node_has_inline_content(node: ego_tree::NodeRef<'_, scraper::Node>) -> bool {
    match node.value() {
        scraper::Node::Text(text) => !text.chars().all(char::is_whitespace),
        scraper::Node::Element(element) => element.name() != "br" && element.name() != "wbr",
        _ => false,
    }
}

struct Edit {
    range: Range<usize>,
    html: String,
}

#[derive(Clone, Copy)]
struct MarkdownRevisions<'a> {
    baseline: &'a str,
    saved: &'a str,
}

struct SourceDocument<'a> {
    html: &'a str,
    baseline: &'a Projection,
    elements: HashMap<(usize, usize), ElementRef<'a>>,
    images: HashMap<String, Vec<SourceImage<'a>>>,
    attachment_refs: &'a BTreeMap<String, String>,
    retained_images: &'a BTreeMap<String, String>,
    inline_images: &'a BTreeMap<String, String>,
    file_links: &'a BTreeSet<String>,
    empty_insertion: Option<usize>,
}

impl<'a> SourceDocument<'a> {
    fn new(
        parsed: &ParsedSource<'a>,
        baseline: &'a Projection,
        refs: &'a BTreeMap<String, String>,
        retained_images: &'a BTreeMap<String, String>,
        inline_images: &'a BTreeMap<String, String>,
        file_links: &'a BTreeSet<String>,
    ) -> Self {
        let mut elements = HashMap::new();
        let mut images: HashMap<_, Vec<SourceImage<'a>>> = HashMap::new();
        for element in parsed.dom.tree.root().descendants().filter_map(ElementRef::wrap) {
            let Some(range) = parsed.ranges.get(element) else { continue };
            elements.insert((range.start, range.end), element);
            if let Some(url) = source_image_url(element, refs) {
                images.entry(url).or_default().push(SourceImage {
                    html: &parsed.html[range.clone()],
                    range,
                    element,
                });
            }
        }
        let empty_insertion = empty_insertion_point(parsed.html, parsed.dom, parsed.ranges);
        Self {
            html: parsed.html,
            baseline,
            elements,
            images,
            attachment_refs: refs,
            retained_images,
            inline_images,
            file_links,
            empty_insertion,
        }
    }

    fn edits(
        &self,
        original: &[OriginalBlock],
        edited: &[MarkdownBlock<'_>],
        revisions: MarkdownRevisions<'_>,
        anchors: &[(usize, usize)],
    ) -> Result<Vec<Edit>, WritebackError> {
        let (mut old_start, mut new_start) = (0, 0);
        let mut changes = Vec::new();
        for (old_end, new_end) in
            anchors.iter().copied().chain(std::iter::once((original.len(), edited.len())))
        {
            self.plan_region(
                &original[old_start..old_end],
                &edited[new_start..new_end],
                revisions,
                old_start.checked_sub(1).and_then(|index| original.get(index)),
                original.get(old_end),
                &mut changes,
            )?;
            old_start = old_end + 1;
            new_start = new_end + 1;
        }
        Ok(changes)
    }

    fn plan_region(
        &self,
        old: &[OriginalBlock],
        new: &[MarkdownBlock<'_>],
        revisions: MarkdownRevisions<'_>,
        previous: Option<&OriginalBlock>,
        next: Option<&OriginalBlock>,
        output: &mut Vec<Edit>,
    ) -> Result<(), WritebackError> {
        if old.is_empty() {
            if let (Some(first), Some(last)) = (new.first(), new.last()) {
                let position = self.insertion_point(previous, next).map_err(|error| {
                    error.with_format_block(|| {
                        FormatBlock::new(
                            MarkdownRevision::Saved,
                            revisions.saved,
                            first.range.start..last.range.end,
                        )
                    })
                })?;
                let html = render_blocks(self, new, None)?;
                output.push(Edit { range: position..position, html });
            }
            return Ok(());
        }
        if old.len() > 1 && !new.is_empty() {
            let parent = self.parent(self.block_source(&old[0])?)?;
            for block in &old[1..] {
                if self.parent(self.block_source(block)?)? != parent {
                    return Err(WritebackError::AmbiguousAlignment);
                }
            }
            if old.len() != new.len() {
                let edit = self.plan_merged_region(old, new, revisions)?;
                output.push(edit);
                return Ok(());
            }
        }
        for (index, block) in old.iter().enumerate() {
            let changed = if old.len() == 1 {
                new
            } else {
                new.get(index).map(std::slice::from_ref).unwrap_or_default()
            };
            let locate = || match (changed.first(), changed.last()) {
                (Some(first), Some(last)) => FormatBlock::new(
                    MarkdownRevision::Saved,
                    revisions.saved,
                    first.range.start..last.range.end,
                ),
                _ => FormatBlock::new(
                    MarkdownRevision::Baseline,
                    revisions.baseline,
                    block.markdown_range.clone(),
                ),
            };
            if !block.separately_editable {
                return Err(WritebackError::FormatOverlap(locate()));
            }
            let range = self.block_source(block)?.clone();
            self.check_editable(&range).map_err(|error| error.with_format_block(locate))?;
            let html = render_blocks(self, changed, Some(&range))?;
            output.push(Edit { range, html });
        }
        Ok(())
    }

    fn insertion_point(
        &self,
        previous: Option<&OriginalBlock>,
        next: Option<&OriginalBlock>,
    ) -> Result<usize, WritebackError> {
        let left = previous.map(|block| self.block_source(block)).transpose()?;
        let right = next.map(|block| self.block_source(block)).transpose()?;
        let point = match (left, right) {
            (Some(left), Some(right)) => {
                if left.end > right.start || self.parent(left)? != self.parent(right)? {
                    return Err(WritebackError::AmbiguousAlignment);
                }
                right.start
            }
            (Some(left), None) => left.end,
            (None, Some(right)) => right.start,
            (None, None) => self.empty_insertion.ok_or(WritebackError::AmbiguousAlignment)?,
        };
        self.check_limitations(&(point..point))?;
        Ok(point)
    }

    fn block_source<'b>(
        &self,
        block: &'b OriginalBlock,
    ) -> Result<&'b Range<usize>, WritebackError> {
        block.range.as_ref().ok_or(WritebackError::AmbiguousAlignment)
    }

    fn parent(&self, range: &Range<usize>) -> Result<Option<NodeId>, WritebackError> {
        Ok(self.element(range)?.parent().map(|parent| parent.id()))
    }

    fn element(&self, range: &Range<usize>) -> Result<ElementRef<'a>, WritebackError> {
        self.elements.get(&(range.start, range.end)).copied().ok_or(WritebackError::InvalidBaseline)
    }

    fn check_editable(&self, range: &Range<usize>) -> Result<(), WritebackError> {
        self.check_limitations(range)?;
        if self
            .element(range)?
            .descendants()
            .filter_map(ElementRef::wrap)
            .any(|element| !ordinary_markup(element))
        {
            return Err(WritebackError::UnsupportedFormat);
        }
        Ok(())
    }

    fn check_limitations(&self, range: &Range<usize>) -> Result<(), WritebackError> {
        if self.baseline.limitations.iter().any(|item| {
            item.html_range.as_ref().is_none_or(|source| {
                if range.is_empty() {
                    source.start < range.start && range.start < source.end
                } else {
                    source.start < range.end && range.start < source.end
                }
            })
        }) {
            return Err(WritebackError::UnsupportedFormat);
        }
        Ok(())
    }

    fn plan_merged_region(
        &self,
        old: &[OriginalBlock],
        new: &[MarkdownBlock<'_>],
        revisions: MarkdownRevisions<'_>,
    ) -> Result<Edit, WritebackError> {
        let mut previous_end: Option<usize> = None;
        for block in old {
            let locate = || {
                FormatBlock::new(
                    MarkdownRevision::Baseline,
                    revisions.baseline,
                    block.markdown_range.clone(),
                )
            };
            if !block.separately_editable {
                return Err(WritebackError::FormatOverlap(locate()));
            }
            let range = self.block_source(block)?;
            self.check_editable(range).map_err(|error| error.with_format_block(locate))?;
            if let Some(end) = previous_end
                && !self.is_ignorable_gap(end..range.start)?
            {
                return Err(WritebackError::AmbiguousAlignment);
            }
            previous_end = Some(range.end);
        }
        let first = self.block_source(&old[0])?;
        let last = self.block_source(old.last().expect("old region has multiple blocks"))?;
        let span = first.start..last.end;
        let html = render_blocks(self, new, Some(&span))?;
        Ok(Edit { range: span, html })
    }

    fn is_ignorable_gap(&self, gap: Range<usize>) -> Result<bool, WritebackError> {
        if gap.start > gap.end {
            return Ok(false);
        }
        if self.check_limitations(&gap).is_err() {
            return Ok(false);
        }
        let slice = self.html.get(gap).ok_or(WritebackError::InvalidBaseline)?;
        if slice.bytes().all(|byte| byte.is_ascii_whitespace()) {
            return Ok(true);
        }
        if slice.contains("<!--") {
            return Ok(false);
        }
        let projected = project_html(slice, self.attachment_refs);
        if !projected.blocks.is_empty() || !projected.limitations.is_empty() {
            return Ok(false);
        }
        let fragment = Html::parse_fragment(slice);
        Ok(fragment
            .tree
            .root()
            .descendants()
            .filter_map(ElementRef::wrap)
            .filter(|element| !matches!(element.value().name(), "html" | "head" | "body"))
            .all(ordinary_markup))
    }
}

fn empty_insertion_point(html: &str, dom: &Html, ranges: &SourceRanges) -> Option<usize> {
    if html.trim().is_empty() {
        return Some(html.len());
    }
    let mut children = dom.root_element().child_elements();
    let child = children.next()?;
    if children.next().is_some() {
        return None;
    }
    let range = ranges.get(child)?;
    match child.value().name() {
        "p" | "br" => Some(range.end),
        "div" | "section" | "article" => {
            html[range.clone()].rfind("</").map(|offset| range.start + offset)
        }
        _ => None,
    }
}

fn encloses(outer: &Range<usize>, inner: &Range<usize>) -> bool {
    outer.start <= inner.start && inner.end <= outer.end
}

fn apply_edits(html: &str, edits: Vec<Edit>) -> Result<String, WritebackError> {
    let mut rebuilt = String::new();
    let mut copied = 0;
    for edit in edits {
        let unchanged =
            html.get(copied..edit.range.start).ok_or(WritebackError::InvalidBaseline)?;
        rebuilt.push_str(unchanged);
        rebuilt.push_str(&edit.html);
        copied = edit.range.end;
    }
    rebuilt.push_str(html.get(copied..).ok_or(WritebackError::InvalidBaseline)?);
    Ok(rebuilt)
}

fn ordinary_markup(element: ElementRef<'_>) -> bool {
    let name = element.value().name();
    if !(super::block_element(name)
        || super::supported_inline(name)
        || matches!(
            name,
            "a" | "img"
                | "code"
                | "kbd"
                | "samp"
                | "li"
                | "br"
                | "tbody"
                | "thead"
                | "tfoot"
                | "tr"
                | "td"
                | "th"
        ))
    {
        return false;
    }
    if name == "img" {
        // Image attributes survive by reusing the original tag bytes.
        return safe_original_image(element);
    }
    element.value().attrs().all(|(attribute, value)| match (name, attribute) {
        (_, "style") | ("a", "href" | "title") | ("ol", "start") => true,
        ("td" | "th", "colspan" | "rowspan") => value == "1",
        ("code", "class") => value.strip_prefix("language-").is_some_and(code_language),
        _ => false,
    })
}

struct SourceImage<'a> {
    html: &'a str,
    range: Range<usize>,
    element: ElementRef<'a>,
}

fn source_image_url(element: ElementRef<'_>, refs: &BTreeMap<String, String>) -> Option<String> {
    if element.value().name() != "img" {
        return None;
    }
    if let Some(reference) = element.attr("ref") {
        return refs.get(reference).cloned();
    }
    external_url(element.attr("src")?, UrlKind::Image)
}

fn safe_original_image(element: ElementRef<'_>) -> bool {
    element.value().attrs().all(|(name, _)| !name.starts_with("on") && name != "srcset")
        && element.attr("src").is_none_or(|url| {
            url.is_empty()
                || external_url(url, UrlKind::Image).is_some()
                || raster_placeholder(url)
                || (element.attr("ref").is_some() && url == NOTE_STATION_IMAGE_PLACEHOLDER)
        })
}

fn raster_placeholder(url: &str) -> bool {
    let Some((media_type, encoded)) = url.split_once(',') else { return false };
    matches!(
        media_type.to_ascii_lowercase().as_str(),
        "data:image/gif;base64"
            | "data:image/png;base64"
            | "data:image/jpeg;base64"
            | "data:image/webp;base64"
    ) && !encoded.is_empty()
        && encoded
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'='))
}

fn reusable_image<'a>(
    images: &'a [SourceImage<'a>],
    alt: &str,
    title: &str,
    source_range: Option<&Range<usize>>,
    reference: Option<&str>,
) -> Result<&'a str, WritebackError> {
    let matching = |image: &&SourceImage<'_>| {
        let original_alt =
            image.element.attr("alt").filter(|alt| !alt.is_empty()).unwrap_or("图片");
        reference.is_none_or(|reference| image.element.attr("ref") == Some(reference))
            && original_alt.split_whitespace().eq(alt.split_whitespace())
            && image
                .element
                .attr("title")
                .unwrap_or_default()
                .split_whitespace()
                .eq(title.split_whitespace())
            && safe_original_image(image.element)
    };
    let within_block =
        |image: &&SourceImage<'_>| source_range.is_some_and(|range| encloses(range, &image.range));
    let mut scoped = images.iter().filter(matching).filter(within_block).peekable();
    if scoped.peek().is_some() {
        unique_image(scoped)
    } else {
        unique_image(images.iter().filter(matching))
    }
}

fn unique_image<'a>(
    mut images: impl Iterator<Item = &'a SourceImage<'a>>,
) -> Result<&'a str, WritebackError> {
    let first = images.next().ok_or(WritebackError::UnresolvedImage)?;
    if images.any(|image| image.html != first.html) {
        return Err(WritebackError::UnresolvedImage);
    }
    Ok(first.html)
}
