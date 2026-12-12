use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;

use crate::layout::types::VisualLineProjection;
use crate::selection::GraphemeIdx;

pub(crate) use ui::plugin::CursorAffinity;

/// Index in the current layout's canonical source projection order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ProjectionLineIdx(usize);

impl ProjectionLineIdx {
    pub(crate) const fn new(index: usize) -> Self {
        Self(index)
    }

    pub(crate) const fn get(self) -> usize {
        self.0
    }
}

/// Byte offset in the Markdown source.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct SourceByte(usize);

impl SourceByte {
    pub(crate) const fn new(index: usize) -> Self {
        Self(index)
    }

    pub(crate) const fn get(self) -> usize {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum ProjectionOwnerId {
    Block { block_start: usize, logical_line: usize },
    TableCell { table_start: usize, row: usize, column: usize, logical_line: usize },
    EmptyLine { source_byte: usize },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct SourceAnchor {
    pub byte: SourceByte,
    pub affinity: CursorAffinity,
    virtual_grapheme_ordinal: Option<usize>,
}

impl SourceAnchor {
    pub(crate) const fn upstream(byte: SourceByte) -> Self {
        Self { byte, affinity: CursorAffinity::Upstream, virtual_grapheme_ordinal: None }
    }

    pub(crate) const fn downstream(byte: SourceByte) -> Self {
        Self { byte, affinity: CursorAffinity::Downstream, virtual_grapheme_ordinal: None }
    }

    const fn virtual_boundary(byte: SourceByte, virtual_grapheme_ordinal: usize) -> Self {
        Self {
            byte,
            affinity: CursorAffinity::Downstream,
            virtual_grapheme_ordinal: Some(virtual_grapheme_ordinal),
        }
    }

    const fn with_affinity(self, affinity: CursorAffinity) -> Self {
        Self { affinity, ..self }
    }

    const fn without_virtual_ordinal(self) -> Self {
        Self { virtual_grapheme_ordinal: None, ..self }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ProjectionSpanKind {
    Direct,
    /// Literal source text whose internal typography must remain unchanged.
    Verbatim,
    Collapsed,
    CollapsedImage {
        destination: Arc<str>,
    },
    Virtual {
        anchor_byte: SourceByte,
        virtual_grapheme_start: usize,
    },
}

impl ProjectionSpanKind {
    pub(crate) fn is_collapsed(&self) -> bool {
        matches!(self, Self::Collapsed | Self::CollapsedImage { .. })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProjectionSpan {
    pub source_range: Range<usize>,
    pub visual_range: Range<usize>,
    pub kind: ProjectionSpanKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProjectedText {
    pub text: String,
    pub spans: Vec<ProjectionSpan>,
    pub boundaries: Vec<SourceAnchor>,
}

#[derive(Default)]
pub(crate) struct TextProjectionBuilder {
    text: String,
    spans: Vec<ProjectionSpan>,
    char_anchors: Vec<SourceAnchor>,
    pending_gap: Option<Range<usize>>,
    truncated_terminal_anchor: Option<SourceAnchor>,
}

impl TextProjectionBuilder {
    /// Map replacement display text to a single source object, without inventing offsets.
    pub(crate) fn push_collapsed(&mut self, text: &str, source_range: Range<usize>) {
        self.push_collapsed_span(text, source_range, ProjectionSpanKind::Collapsed);
    }

    pub(crate) fn push_image(&mut self, text: &str, source_range: Range<usize>, destination: &str) {
        self.push_collapsed_span(
            text,
            source_range,
            ProjectionSpanKind::CollapsedImage { destination: Arc::from(destination) },
        );
    }

    fn push_collapsed_span(
        &mut self,
        text: &str,
        source_range: Range<usize>,
        kind: ProjectionSpanKind,
    ) {
        self.flush_pending_gap(source_range.start);
        let visual_start = self.text.len();
        self.text.push_str(text);
        self.char_anchors.extend(
            text.chars().map(|_| SourceAnchor::downstream(SourceByte::new(source_range.start))),
        );
        self.spans.push(ProjectionSpan {
            source_range,
            visual_range: visual_start..self.text.len(),
            kind,
        });
    }

    pub(crate) fn push_direct(&mut self, text: &str, source_range: Range<usize>) {
        self.push_mapped_text(text, source_range, ProjectionSpanKind::Direct);
    }

    pub(crate) fn push_verbatim(&mut self, text: &str, source_range: Range<usize>) {
        self.push_mapped_text(text, source_range, ProjectionSpanKind::Verbatim);
    }

    fn push_mapped_text(
        &mut self,
        text: &str,
        source_range: Range<usize>,
        kind: ProjectionSpanKind,
    ) {
        self.flush_pending_gap(source_range.start);
        let visual_start = self.text.len();
        self.text.push_str(text);
        self.char_anchors.extend(text.char_indices().map(|(offset, _)| {
            SourceAnchor::downstream(SourceByte::new(source_range.start + offset))
        }));
        if let Some(previous) = self.spans.last_mut()
            && previous.kind == kind
            && previous.source_range.end == source_range.start
            && previous.visual_range.end == visual_start
        {
            previous.source_range.end = source_range.end;
            previous.visual_range.end = self.text.len();
        } else {
            self.spans.push(ProjectionSpan {
                source_range,
                visual_range: visual_start..self.text.len(),
                kind,
            });
        }
    }

    fn flush_pending_gap(&mut self, next_source_start: usize) {
        self.truncated_terminal_anchor = None;
        if let Some(gap) = self.pending_gap.take() {
            let visual_start = self.text.len();
            self.text.push(' ');
            self.char_anchors.push(SourceAnchor::upstream(SourceByte::new(gap.start)));
            self.spans.push(ProjectionSpan {
                source_range: gap.start..next_source_start.max(gap.end),
                visual_range: visual_start..self.text.len(),
                kind: ProjectionSpanKind::Collapsed,
            });
        }
    }

    pub(crate) fn push_soft_break(&mut self, event_range: Range<usize>) {
        self.pending_gap = Some(event_range);
    }

    pub(crate) fn trim_trailing_newline(&mut self) {
        let (newline_start, newline) = self
            .text
            .char_indices()
            .last()
            .expect("a projection trimmed with a newline must contain a final character");
        assert_eq!(newline, '\n', "projection trim must match the pending text newline");

        let anchor =
            self.char_anchors.pop().expect("a projection character must have a source anchor");
        let span =
            self.spans.last_mut().expect("a projection character must belong to a source span");
        assert!(matches!(span.kind, ProjectionSpanKind::Direct | ProjectionSpanKind::Verbatim));
        assert_eq!(span.visual_range.end, self.text.len());

        self.text.truncate(newline_start);
        span.visual_range.end = newline_start;
        span.source_range.end = anchor.byte.get();
        self.truncated_terminal_anchor = Some(anchor);
    }

    pub(crate) fn finish(mut self, source_end: usize) -> ProjectedText {
        if let Some(gap) = self.pending_gap.clone() {
            self.flush_pending_gap(gap.end);
        }
        let last_span_source_end = self.spans.last().map(|span| span.source_range.end);
        let terminal_anchor = self.truncated_terminal_anchor.take().unwrap_or_else(|| {
            SourceAnchor::downstream(SourceByte::new(last_span_source_end.unwrap_or(source_end)))
        });
        self.char_anchors.push(terminal_anchor);
        let boundaries = grapheme_boundary_anchors(&self.text, &self.char_anchors);
        ProjectedText { text: self.text, spans: self.spans, boundaries }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ProjectionError {
    BoundaryCountMismatch {
        expected: usize,
        actual: usize,
    },
    #[cfg(test)]
    InvalidSourceBoundary {
        byte: SourceByte,
    },
    InvalidVisualBoundary {
        visual_byte: usize,
    },
    NonMonotonicSourceOrder {
        previous: SourceByte,
        current: SourceByte,
    },
    StaleGeneration {
        expected: u32,
        actual: u32,
    },
    StaleLayoutRevision {
        expected: u64,
        actual: u64,
    },
    MissingEditableProjection {
        projection_line_idx: ProjectionLineIdx,
    },
    MissingRenderedLineProjection {
        flat_line_idx: crate::selection::FlatLineIdx,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct VisualPosition {
    pub layout_revision: u64,
    pub projection_line_idx: ProjectionLineIdx,
    pub grapheme_pos: GraphemeIdx,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SourceVisualAnchor {
    pub source: SourceAnchor,
    pub visual: VisualPosition,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HorizontalDirection {
    Previous,
    Next,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LineBoundary {
    Start,
    End,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CollapsedSourceRange {
    pub source_range: Range<SourceByte>,
    pub upstream: VisualPosition,
    pub downstream: VisualPosition,
}

fn collect_virtual_boundaries(visual_order: &[SourceVisualAnchor]) -> Vec<SourceVisualAnchor> {
    let mut canonical_boundaries = BTreeMap::new();
    for &entry in visual_order {
        let Some(virtual_grapheme_ordinal) = entry.source.virtual_grapheme_ordinal else {
            continue;
        };
        canonical_boundaries.entry((entry.source.byte, virtual_grapheme_ordinal)).or_insert(entry);
    }
    canonical_boundaries.into_values().collect()
}

#[derive(Clone, Debug)]
pub(crate) struct SourceProjectionIndex {
    source_generation: u32,
    layout_revision: u64,
    visual_lines: Vec<VisualLineProjection>,
    reverse: Vec<SourceVisualAnchor>,
    virtual_boundaries: Vec<SourceVisualAnchor>,
    collapsed: Vec<CollapsedSourceRange>,
}

impl SourceProjectionIndex {
    fn canonical_source_anchor(
        visual_lines: &[VisualLineProjection],
        line_idx: usize,
        grapheme_pos: usize,
        source: SourceAnchor,
    ) -> SourceAnchor {
        if Self::is_source_progressing_wrap_boundary(visual_lines, line_idx, grapheme_pos, source) {
            return source.with_affinity(CursorAffinity::Upstream);
        }

        source
    }

    fn is_source_progressing_wrap_boundary(
        visual_lines: &[VisualLineProjection],
        line_idx: usize,
        grapheme_pos: usize,
        source: SourceAnchor,
    ) -> bool {
        if source.affinity != CursorAffinity::Downstream {
            return false;
        }

        let Some(line) = visual_lines.get(line_idx) else {
            return false;
        };
        let Some(next_line) = visual_lines.get(line_idx + 1) else {
            return false;
        };
        let Some(previous_boundary) =
            grapheme_pos.checked_sub(1).and_then(|position| line.boundaries.get(position))
        else {
            return false;
        };
        let Some(next_boundary) = next_line.boundaries.get(1) else {
            return false;
        };

        grapheme_pos + 1 == line.boundaries.len()
            && next_line.boundaries.first() == Some(&source)
            && line.source_extent.end == source.byte.get()
            && next_line.source_extent.start == source.byte.get()
            && previous_boundary.byte < source.byte
            && source.byte < next_boundary.byte
    }

    /// Build from rows already ordered for the published source projection.
    pub(crate) fn build(
        source_generation: u32,
        layout_revision: u64,
        visual_lines: Vec<VisualLineProjection>,
    ) -> Result<Self, ProjectionError> {
        let mut reverse = Vec::new();
        let mut visual_order = Vec::new();
        let mut collapsed = Vec::new();
        let mut previous_source_byte = None;

        for (line_idx, line) in visual_lines.iter().enumerate() {
            if line.boundaries.is_empty() {
                return Err(ProjectionError::MissingEditableProjection {
                    projection_line_idx: ProjectionLineIdx::new(line_idx),
                });
            }

            for (grapheme_pos, &source) in line.boundaries.iter().enumerate() {
                if let Some(previous) = previous_source_byte
                    && source.byte < previous
                {
                    return Err(ProjectionError::NonMonotonicSourceOrder {
                        previous,
                        current: source.byte,
                    });
                }
                previous_source_byte = Some(source.byte);
                let source =
                    Self::canonical_source_anchor(&visual_lines, line_idx, grapheme_pos, source);
                let anchor = SourceVisualAnchor {
                    source,
                    visual: VisualPosition {
                        layout_revision,
                        projection_line_idx: ProjectionLineIdx::new(line_idx),
                        grapheme_pos: GraphemeIdx::new(grapheme_pos),
                    },
                };
                reverse.push(SourceVisualAnchor {
                    source: anchor.source.without_virtual_ordinal(),
                    visual: anchor.visual,
                });
                visual_order.push(anchor);
            }

            for collapsed_boundary in &line.collapsed {
                collapsed.push(CollapsedSourceRange {
                    source_range: SourceByte::new(collapsed_boundary.source_range.start)
                        ..SourceByte::new(collapsed_boundary.source_range.end),
                    upstream: VisualPosition {
                        layout_revision,
                        projection_line_idx: ProjectionLineIdx::new(line_idx),
                        grapheme_pos: GraphemeIdx::new(collapsed_boundary.upstream_grapheme),
                    },
                    downstream: VisualPosition {
                        layout_revision,
                        projection_line_idx: ProjectionLineIdx::new(line_idx),
                        grapheme_pos: GraphemeIdx::new(collapsed_boundary.downstream_grapheme),
                    },
                });
            }
        }

        reverse.sort_by_key(|entry| {
            (
                entry.source.byte,
                entry.source.affinity,
                entry.visual.projection_line_idx,
                entry.visual.grapheme_pos,
            )
        });
        let virtual_boundaries = collect_virtual_boundaries(&visual_order);
        reverse.dedup_by_key(|entry| entry.source);

        Ok(Self {
            source_generation,
            layout_revision,
            visual_lines,
            reverse,
            virtual_boundaries,
            collapsed,
        })
    }

    pub(crate) fn source_anchor_at(
        &self,
        source_generation: u32,
        position: VisualPosition,
    ) -> Result<SourceAnchor, ProjectionError> {
        if source_generation != self.source_generation {
            return Err(ProjectionError::StaleGeneration {
                expected: self.source_generation,
                actual: source_generation,
            });
        }
        if position.layout_revision != self.layout_revision {
            return Err(ProjectionError::StaleLayoutRevision {
                expected: self.layout_revision,
                actual: position.layout_revision,
            });
        }

        let line_idx = position.projection_line_idx.get();
        self.visual_lines
            .get(line_idx)
            .and_then(|line| line.boundaries.get(position.grapheme_pos.get()))
            .copied()
            .map(|source| {
                Self::canonical_source_anchor(
                    &self.visual_lines,
                    line_idx,
                    position.grapheme_pos.get(),
                    source,
                )
            })
            .ok_or(ProjectionError::MissingEditableProjection {
                projection_line_idx: position.projection_line_idx,
            })
    }

    pub(crate) fn visual_position_for_source(
        &self,
        source_byte: SourceByte,
        affinity: CursorAffinity,
    ) -> Option<VisualPosition> {
        let range_start = self.reverse.partition_point(|entry| entry.source.byte < source_byte);
        let range_end = self.reverse.partition_point(|entry| entry.source.byte <= source_byte);
        if let Some(matching) =
            self.reverse.get(range_start..range_end).filter(|matching| !matching.is_empty())
        {
            return matching
                .iter()
                .find(|entry| entry.source.affinity == affinity)
                .or_else(|| match affinity {
                    CursorAffinity::Upstream => matching.first(),
                    CursorAffinity::Downstream => matching.last(),
                })
                .map(|entry| entry.visual);
        }

        self.collapsed
            .iter()
            .find(|collapsed| {
                collapsed.source_range.contains(&source_byte)
                    || collapsed.source_range.end == source_byte
            })
            .map(|collapsed| match affinity {
                CursorAffinity::Upstream => collapsed.upstream,
                CursorAffinity::Downstream => collapsed.downstream,
            })
    }

    pub(crate) fn virtual_position_for_source(
        &self,
        source_byte: SourceByte,
        virtual_grapheme: usize,
    ) -> Option<VisualPosition> {
        self.virtual_boundaries
            .iter()
            .find(|entry| {
                entry.source.byte == source_byte
                    && entry.source.virtual_grapheme_ordinal == Some(virtual_grapheme)
            })
            .map(|entry| entry.visual)
    }

    pub(crate) fn move_horizontal(
        &self,
        current_byte: SourceByte,
        direction: HorizontalDirection,
    ) -> Option<SourceAnchor> {
        let current = self.visual_position_for_source(current_byte, CursorAffinity::Downstream)?;
        let line_idx = current.projection_line_idx.get();

        match direction {
            HorizontalDirection::Previous => {
                self.previous_distinct_boundary(line_idx, current.grapheme_pos.get(), current_byte)
            }
            HorizontalDirection::Next => {
                self.next_distinct_boundary(line_idx, current.grapheme_pos.get(), current_byte)
            }
        }
    }

    pub(crate) fn line_boundary(
        &self,
        current_byte: SourceByte,
        boundary: LineBoundary,
    ) -> Option<SourceAnchor> {
        self.line_boundary_with_affinity(current_byte, CursorAffinity::Downstream, boundary)
    }

    pub(crate) fn line_boundary_with_affinity(
        &self,
        current_byte: SourceByte,
        affinity: CursorAffinity,
        boundary: LineBoundary,
    ) -> Option<SourceAnchor> {
        let position = self.visual_position_for_source(current_byte, affinity)?;
        let line = self.visual_lines.get(position.projection_line_idx.get())?;
        let grapheme_pos = match boundary {
            LineBoundary::Start => 0,
            LineBoundary::End => line.boundaries.len().checked_sub(1)?,
        };
        self.source_anchor_at(
            self.source_generation,
            VisualPosition { grapheme_pos: GraphemeIdx::new(grapheme_pos), ..position },
        )
        .ok()
    }

    fn previous_distinct_boundary(
        &self,
        current_line_idx: usize,
        current_grapheme: usize,
        current_byte: SourceByte,
    ) -> Option<SourceAnchor> {
        let current_line = self.visual_lines.get(current_line_idx)?;
        if let Some(anchor) = current_line.boundaries[..current_grapheme]
            .iter()
            .rev()
            .find(|anchor| anchor.byte != current_byte)
        {
            return Some(*anchor);
        }

        self.visual_lines[..current_line_idx].iter().rev().find_map(|line| {
            line.boundaries.iter().rev().find(|anchor| anchor.byte != current_byte).copied()
        })
    }

    fn next_distinct_boundary(
        &self,
        current_line_idx: usize,
        current_grapheme: usize,
        current_byte: SourceByte,
    ) -> Option<SourceAnchor> {
        let current_line = self.visual_lines.get(current_line_idx)?;
        if let Some(remaining_boundaries) =
            current_line.boundaries.get(current_grapheme.saturating_add(1)..)
            && let Some(anchor) =
                remaining_boundaries.iter().find(|anchor| anchor.byte != current_byte)
        {
            return Some(*anchor);
        }

        self.visual_lines[current_line_idx.saturating_add(1)..].iter().find_map(|line| {
            line.boundaries.iter().find(|anchor| anchor.byte != current_byte).copied()
        })
    }

    pub(crate) fn visual_lines(&self) -> &[VisualLineProjection] {
        &self.visual_lines
    }

    pub(crate) const fn layout_revision(&self) -> u64 {
        self.layout_revision
    }
}

impl ProjectedText {
    pub(crate) fn direct(text: &str, source_start: usize) -> Self {
        let mut boundaries = text
            .char_indices()
            .map(|(relative_byte, _)| {
                SourceAnchor::downstream(SourceByte::new(source_start + relative_byte))
            })
            .collect::<Vec<_>>();
        boundaries.push(SourceAnchor::downstream(SourceByte::new(source_start + text.len())));
        let boundaries = grapheme_boundary_anchors(text, &boundaries);

        Self {
            text: text.to_string(),
            spans: vec![ProjectionSpan {
                source_range: source_start..source_start + text.len(),
                visual_range: 0..text.len(),
                kind: ProjectionSpanKind::Direct,
            }],
            boundaries,
        }
    }

    pub(crate) fn grapheme_count(&self) -> usize {
        crate::grapheme_map::grapheme_count(&self.text)
    }

    /// Returns the full source extent represented by this visual text,
    /// including collapsed Markdown syntax between direct text spans.
    pub(crate) fn source_extent(&self) -> Range<usize> {
        let boundary_start = self
            .boundaries
            .first()
            .expect("a projected text always has a sentinel boundary")
            .byte
            .get();
        let boundary_end = self
            .boundaries
            .last()
            .expect("a projected text always has a sentinel boundary")
            .byte
            .get();
        self.spans.iter().fold(boundary_start..boundary_end, |extent, span| {
            extent.start.min(span.source_range.start)..extent.end.max(span.source_range.end)
        })
    }

    pub(crate) fn prepend_direct(mut self, text: &str, source_range: Range<usize>) -> Self {
        if text.is_empty() {
            return self;
        }

        let direct = Self::direct_with_source_range(text, source_range);
        let visual_offset = direct.text.len();
        for span in &mut self.spans {
            span.visual_range.start += visual_offset;
            span.visual_range.end += visual_offset;
        }

        let mut spans = direct.spans;
        spans.extend(self.spans);

        let mut boundaries = direct.boundaries;
        boundaries.pop();
        boundaries.extend(self.boundaries);

        Self { text: format!("{}{}", direct.text, self.text), spans, boundaries }
    }

    pub(crate) fn insert_virtual(
        mut self,
        grapheme_index: GraphemeIdx,
        text: &str,
        anchor_byte: SourceByte,
    ) -> Self {
        if text.is_empty() {
            return self;
        }

        let grapheme_index = grapheme_index.get().min(self.grapheme_count());
        let visual_byte = crate::grapheme_map::byte_at_grapheme_index(&self.text, grapheme_index);
        let virtual_grapheme_count = crate::grapheme_map::grapheme_count(text);
        let virtual_grapheme_start = self.next_virtual_grapheme_ordinal();

        self.text.insert_str(visual_byte, text);
        self.boundaries.splice(
            grapheme_index..=grapheme_index,
            (0..=virtual_grapheme_count).map(|offset| {
                SourceAnchor::virtual_boundary(anchor_byte, virtual_grapheme_start + offset)
            }),
        );
        insert_virtual_span(
            &mut self.spans,
            visual_byte,
            text.len(),
            anchor_byte,
            virtual_grapheme_start,
        );
        self
    }

    fn next_virtual_grapheme_ordinal(&self) -> usize {
        self.spans
            .iter()
            .filter_map(|span| {
                let ProjectionSpanKind::Virtual { virtual_grapheme_start, .. } = span.kind else {
                    return None;
                };
                let span_text = self.text.get(span.visual_range.clone())?;
                Some(virtual_grapheme_start + crate::grapheme_map::grapheme_count(span_text) + 1)
            })
            .max()
            .unwrap_or(0)
    }

    pub(crate) fn replace_graphemes_with_direct(
        mut self,
        start_grapheme: GraphemeIdx,
        end_grapheme: GraphemeIdx,
        text: &str,
        source_range: Range<usize>,
    ) -> Self {
        let grapheme_count = self.grapheme_count();
        let start_grapheme = start_grapheme.get().min(grapheme_count);
        let end_grapheme = end_grapheme.get().clamp(start_grapheme, grapheme_count);
        let visual_start = crate::grapheme_map::byte_at_grapheme_index(&self.text, start_grapheme);
        let visual_end = crate::grapheme_map::byte_at_grapheme_index(&self.text, end_grapheme);
        let replaced_source_range =
            self.boundaries[start_grapheme].byte.get()..self.boundaries[end_grapheme].byte.get();
        let direct = Self::direct_with_source_range(text, source_range);

        self.text.replace_range(visual_start..visual_end, text);
        self.boundaries.splice(start_grapheme..=end_grapheme, direct.boundaries.iter().copied());
        replace_spans_with_direct(
            &mut self.spans,
            visual_start..visual_end,
            replaced_source_range,
            direct.spans.into_iter().next().expect("direct text has one projection span"),
        );
        self
    }

    #[cfg(feature = "rich-markdown")]
    pub(crate) fn replace_collapsed_span(&mut self, index: usize, replacement: &str) {
        let span = &self.spans[index];
        debug_assert!(span.kind.is_collapsed());
        let start =
            crate::grapheme_map::grapheme_index_at_byte(&self.text, span.visual_range.start);
        let end_byte = span.visual_range.end;
        let end_grapheme = crate::grapheme_map::grapheme_index_at_byte(&self.text, end_byte);
        // A combining mark after the placeholder can share its last grapheme.
        let ends_inside_cluster =
            crate::grapheme_map::byte_at_grapheme_index(&self.text, end_grapheme) < end_byte;
        let end = end_grapheme + usize::from(ends_inside_cluster);
        let graphemes = crate::grapheme_map::grapheme_count(replacement);
        let first_anchor = self.boundaries[start];
        self.boundaries.splice(start..end, std::iter::repeat_n(first_anchor, graphemes));
        let delta = replacement.len() as isize - span.visual_range.len() as isize;
        self.text.replace_range(span.visual_range.clone(), replacement);
        self.spans[index].visual_range.end =
            self.spans[index].visual_range.start + replacement.len();
        for later in &mut self.spans[index + 1..] {
            later.visual_range.start = shift_visual_byte(later.visual_range.start, delta);
            later.visual_range.end = shift_visual_byte(later.visual_range.end, delta);
        }
    }

    pub(crate) fn from_char_anchors(
        text: String,
        char_anchors: Vec<SourceAnchor>,
        spans: Vec<ProjectionSpan>,
    ) -> Self {
        let boundaries = grapheme_boundary_anchors(&text, &char_anchors);
        Self { text, spans, boundaries }
    }

    #[cfg(test)]
    pub(crate) fn validate(&self, source: &str) -> Result<(), ProjectionError> {
        let expected = self.grapheme_count() + 1;
        if self.boundaries.len() != expected {
            return Err(ProjectionError::BoundaryCountMismatch {
                expected,
                actual: self.boundaries.len(),
            });
        }

        let mut previous = None;
        for anchor in &self.boundaries {
            if anchor.byte.get() > source.len() || !source.is_char_boundary(anchor.byte.get()) {
                return Err(ProjectionError::InvalidSourceBoundary { byte: anchor.byte });
            }
            if let Some(previous_byte) = previous
                && anchor.byte < previous_byte
            {
                return Err(ProjectionError::NonMonotonicSourceOrder {
                    previous: previous_byte,
                    current: anchor.byte,
                });
            }
            previous = Some(anchor.byte);
        }

        Ok(())
    }

    fn direct_with_source_range(text: &str, source_range: Range<usize>) -> Self {
        let mut char_anchors = text
            .char_indices()
            .map(|(relative_byte, _)| {
                SourceAnchor::downstream(SourceByte::new(source_range.start + relative_byte))
            })
            .collect::<Vec<_>>();
        char_anchors.push(SourceAnchor::downstream(SourceByte::new(source_range.end)));

        Self {
            text: text.to_string(),
            spans: vec![ProjectionSpan {
                source_range,
                visual_range: 0..text.len(),
                kind: ProjectionSpanKind::Direct,
            }],
            boundaries: grapheme_boundary_anchors(text, &char_anchors),
        }
    }
}

fn insert_virtual_span(
    spans: &mut Vec<ProjectionSpan>,
    visual_byte: usize,
    inserted_len: usize,
    anchor_byte: SourceByte,
    virtual_grapheme_start: usize,
) {
    let mut transformed = Vec::with_capacity(spans.len() + 2);
    for mut span in spans.drain(..) {
        if span.visual_range.start >= visual_byte {
            span.visual_range.start += inserted_len;
            span.visual_range.end += inserted_len;
            transformed.push(span);
            continue;
        }
        if span.visual_range.end <= visual_byte {
            transformed.push(span);
            continue;
        }

        let split_source_byte =
            anchor_byte.get().clamp(span.source_range.start, span.source_range.end);
        transformed.push(ProjectionSpan {
            source_range: span.source_range.start..split_source_byte,
            visual_range: span.visual_range.start..visual_byte,
            kind: span.kind.clone(),
        });
        transformed.push(ProjectionSpan {
            source_range: split_source_byte..span.source_range.end,
            visual_range: visual_byte + inserted_len..span.visual_range.end + inserted_len,
            kind: span.kind,
        });
    }
    transformed.push(ProjectionSpan {
        source_range: anchor_byte.get()..anchor_byte.get(),
        visual_range: visual_byte..visual_byte + inserted_len,
        kind: ProjectionSpanKind::Virtual { anchor_byte, virtual_grapheme_start },
    });
    transformed.sort_by_key(|span| span.visual_range.start);
    *spans = transformed;
}

fn replace_spans_with_direct(
    spans: &mut Vec<ProjectionSpan>,
    replaced_visual_range: Range<usize>,
    replaced_source_range: Range<usize>,
    mut direct_span: ProjectionSpan,
) {
    let replacement_len = direct_span.visual_range.len();
    let replaced_len = replaced_visual_range.len();
    let visual_delta = replacement_len as isize - replaced_len as isize;
    let mut transformed = Vec::with_capacity(spans.len() + 1);

    for mut span in spans.drain(..) {
        if span.visual_range.end <= replaced_visual_range.start {
            transformed.push(span);
            continue;
        }
        if span.visual_range.start >= replaced_visual_range.end {
            span.visual_range.start = shift_visual_byte(span.visual_range.start, visual_delta);
            span.visual_range.end = shift_visual_byte(span.visual_range.end, visual_delta);
            transformed.push(span);
            continue;
        }
        if span.visual_range.start < replaced_visual_range.start {
            transformed.push(ProjectionSpan {
                source_range: span.source_range.start..replaced_source_range.start,
                visual_range: span.visual_range.start..replaced_visual_range.start,
                kind: span.kind.clone(),
            });
        }
        if span.visual_range.end > replaced_visual_range.end {
            transformed.push(ProjectionSpan {
                source_range: replaced_source_range.end..span.source_range.end,
                visual_range: replaced_visual_range.start + replacement_len
                    ..shift_visual_byte(span.visual_range.end, visual_delta),
                kind: span.kind,
            });
        }
    }

    direct_span.visual_range =
        replaced_visual_range.start..replaced_visual_range.start + replacement_len;
    transformed.push(direct_span);
    transformed.sort_by_key(|span| span.visual_range.start);
    *spans = transformed;
}

fn shift_visual_byte(visual_byte: usize, delta: isize) -> usize {
    visual_byte
        .checked_add_signed(delta)
        .expect("projection visual ranges must remain non-negative")
}

fn grapheme_boundary_anchors(text: &str, char_anchors: &[SourceAnchor]) -> Vec<SourceAnchor> {
    let char_count = text.chars().count();
    assert_eq!(char_anchors.len(), char_count + 1, "char anchors must include one sentinel");
    textora_core::unicode::grapheme_start_indices(text)
        .map(|(ordinal, _)| char_anchors[ordinal])
        .chain(std::iter::once(char_anchors[char_count]))
        .collect()
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "rich-markdown")]
    #[test]
    fn image_replacement_retains_grapheme_boundaries_next_to_combining_marks() {
        let image = "![alt](image.png)";
        let suffix = "\u{0301}next";
        let source = format!("{image}{suffix}");
        let mut builder = super::TextProjectionBuilder::default();
        builder.push_image("[Image: image.png]", 0..image.len(), "image.png");
        builder.push_direct(suffix, image.len()..source.len());
        let mut projected = builder.finish(source.len());
        projected.replace_collapsed_span(0, "\u{FFFC}");
        assert_eq!(projected.text, format!("\u{FFFC}{suffix}"));
        projected.validate(&source).expect("valid visual boundaries after the image token");
    }
    use super::*;
    use crate::layout::types::VisualLineProjection;

    fn shared_boundary_fixture() -> Vec<VisualLineProjection> {
        vec![
            VisualLineProjection {
                owner: ProjectionOwnerId::Block { block_start: 0, logical_line: 0 },
                boundaries: (0..5)
                    .map(|byte| SourceAnchor::downstream(SourceByte::new(byte)))
                    .chain(std::iter::once(SourceAnchor::upstream(SourceByte::new(5))))
                    .collect(),
                source_extent: 0..5,
                collapsed: Vec::new(),
            },
            VisualLineProjection {
                owner: ProjectionOwnerId::Block { block_start: 0, logical_line: 0 },
                boundaries: (5..=9)
                    .map(|byte| SourceAnchor::downstream(SourceByte::new(byte)))
                    .collect(),
                source_extent: 5..9,
                collapsed: Vec::new(),
            },
        ]
    }

    #[test]
    fn visual_navigation_anchor_roundtrips_the_requested_soft_wrap_side() {
        const GENERATION: u32 = 7;
        const REVISION: u64 = 3;
        const WRAP_BYTE: usize = 5;
        let mut lines = shared_boundary_fixture();
        *lines[0].boundaries.last_mut().expect("first fixture row has a sentinel") =
            SourceAnchor::downstream(SourceByte::new(WRAP_BYTE));
        let index = SourceProjectionIndex::build(GENERATION, REVISION, lines)
            .expect("raw shared-boundary fixture is valid");
        let position = VisualPosition {
            layout_revision: REVISION,
            projection_line_idx: ProjectionLineIdx::new(0),
            grapheme_pos: GraphemeIdx::new(WRAP_BYTE),
        };
        let anchor = index.source_anchor_at(GENERATION, position).expect("visual line end anchor");
        assert_eq!(anchor, SourceAnchor::upstream(SourceByte::new(WRAP_BYTE)));
        assert_eq!(index.visual_position_for_source(anchor.byte, anchor.affinity), Some(position));
        assert_eq!(
            index.line_boundary_with_affinity(
                SourceByte::new(2),
                CursorAffinity::Downstream,
                LineBoundary::End
            ),
            Some(anchor)
        );
    }

    #[test]
    fn reverse_index_uses_requested_affinity_at_shared_wrap_boundary() {
        let lines = shared_boundary_fixture();
        let index = SourceProjectionIndex::build(7, 3, lines).expect("fixture is valid");
        assert_eq!(
            index.visual_position_for_source(SourceByte::new(5), CursorAffinity::Upstream),
            Some(VisualPosition {
                layout_revision: 3,
                projection_line_idx: ProjectionLineIdx::new(0),
                grapheme_pos: GraphemeIdx::new(5)
            })
        );
        assert_eq!(
            index.visual_position_for_source(SourceByte::new(5), CursorAffinity::Downstream),
            Some(VisualPosition {
                layout_revision: 3,
                projection_line_idx: ProjectionLineIdx::new(1),
                grapheme_pos: GraphemeIdx::new(0)
            })
        );
    }

    #[test]
    fn index_rejects_stale_generation_queries() {
        let index = SourceProjectionIndex::build(7, 3, shared_boundary_fixture())
            .expect("fixture is valid");
        assert_eq!(
            index.source_anchor_at(
                8,
                VisualPosition {
                    layout_revision: 3,
                    projection_line_idx: ProjectionLineIdx::new(0),
                    grapheme_pos: GraphemeIdx::new(0)
                },
            ),
            Err(ProjectionError::StaleGeneration { expected: 7, actual: 8 })
        );
    }

    #[test]
    fn index_rejects_missing_editable_projection() {
        let index = SourceProjectionIndex::build(
            7,
            3,
            vec![VisualLineProjection {
                owner: ProjectionOwnerId::Block { block_start: 9, logical_line: 0 },
                boundaries: vec![SourceAnchor::downstream(SourceByte::new(9))],
                source_extent: 9..9,
                collapsed: Vec::new(),
            }],
        )
        .expect("fixture is valid");

        assert_eq!(
            index.source_anchor_at(
                7,
                VisualPosition {
                    layout_revision: 3,
                    projection_line_idx: ProjectionLineIdx::new(4),
                    grapheme_pos: GraphemeIdx::new(0)
                },
            ),
            Err(ProjectionError::MissingEditableProjection {
                projection_line_idx: ProjectionLineIdx::new(4),
            })
        );
    }

    #[test]
    fn projection_rejects_an_out_of_range_grapheme_boundary() {
        let index = SourceProjectionIndex::build(7, 3, shared_boundary_fixture())
            .expect("fixture is valid");
        let typed_source_byte = SourceByte::new(5);
        let position = index
            .visual_position_for_source(typed_source_byte, CursorAffinity::Upstream)
            .expect("fixture maps the shared source boundary");
        let missing_boundary = VisualPosition { grapheme_pos: GraphemeIdx::new(6), ..position };

        assert_eq!(
            index.source_anchor_at(7, missing_boundary),
            Err(ProjectionError::MissingEditableProjection {
                projection_line_idx: position.projection_line_idx,
            }),
        );
    }

    #[test]
    fn index_classifies_virtual_preedit_boundaries_for_navigation() {
        let projected = ProjectedText::direct("ab", 10).insert_virtual(
            GraphemeIdx::new(1),
            "中文",
            SourceByte::new(11),
        );
        let virtual_line = projected
            .slice_visual_line(0, 0..projected.text.len())
            .expect("the virtual projection must slice at its visual boundaries");

        assert_eq!(
            virtual_line.owner,
            ProjectionOwnerId::Block { block_start: 10, logical_line: 0 }
        );

        let index = SourceProjectionIndex::build(7, 3, vec![virtual_line])
            .expect("virtual preedit is valid");

        assert_eq!(
            index.move_horizontal(SourceByte::new(11), HorizontalDirection::Previous),
            Some(SourceAnchor::downstream(SourceByte::new(10)))
        );
        assert_eq!(
            index.move_horizontal(SourceByte::new(11), HorizontalDirection::Next),
            Some(SourceAnchor::downstream(SourceByte::new(12)))
        );
        assert_eq!(
            index.line_boundary(SourceByte::new(11), LineBoundary::Start),
            Some(SourceAnchor::downstream(SourceByte::new(10)))
        );
        assert_eq!(
            index.line_boundary(SourceByte::new(11), LineBoundary::End),
            Some(SourceAnchor::downstream(SourceByte::new(12)))
        );
        assert_eq!(
            index.virtual_position_for_source(SourceByte::new(11), 2),
            Some(VisualPosition {
                layout_revision: 3,
                projection_line_idx: ProjectionLineIdx::new(0),
                grapheme_pos: GraphemeIdx::new(3)
            })
        );
    }

    #[test]
    fn virtual_preedit_cursor_uses_second_grapheme_after_soft_wrap() {
        let projected = ProjectedText::direct("ab", 10).insert_virtual(
            GraphemeIdx::new(1),
            "中文",
            SourceByte::new(11),
        );
        let first_line_end = "a中".len();
        let first_line = projected
            .slice_visual_line(0, 0..first_line_end)
            .expect("the first wrapped line must end at a visual boundary");
        let second_line = projected
            .slice_visual_line(1, first_line_end..projected.text.len())
            .expect("the second wrapped line must start at a visual boundary");

        let index = SourceProjectionIndex::build(7, 3, vec![first_line, second_line])
            .expect("wrapped virtual preedit is valid");

        assert_eq!(
            index.virtual_position_for_source(SourceByte::new(11), 2),
            Some(VisualPosition {
                layout_revision: 3,
                projection_line_idx: ProjectionLineIdx::new(1),
                grapheme_pos: GraphemeIdx::new(1)
            }),
            "the second preedit grapheme cursor must be at the visual end, not the next line start"
        );
    }

    #[test]
    fn index_rejects_position_from_same_generation_earlier_layout_revision() {
        let previous = SourceProjectionIndex::build(7, 3, shared_boundary_fixture())
            .expect("fixture is valid");
        let stale_position = previous
            .visual_position_for_source(SourceByte::new(3), CursorAffinity::Downstream)
            .expect("fixture must map source byte 3");
        let reflowed_lines = vec![
            VisualLineProjection {
                owner: ProjectionOwnerId::Block { block_start: 0, logical_line: 0 },
                boundaries: (0..3)
                    .map(|byte| SourceAnchor::downstream(SourceByte::new(byte)))
                    .chain(std::iter::once(SourceAnchor::upstream(SourceByte::new(3))))
                    .collect(),
                source_extent: 0..3,
                collapsed: Vec::new(),
            },
            VisualLineProjection {
                owner: ProjectionOwnerId::Block { block_start: 0, logical_line: 0 },
                boundaries: (3..=9)
                    .map(|byte| SourceAnchor::downstream(SourceByte::new(byte)))
                    .collect(),
                source_extent: 3..9,
                collapsed: Vec::new(),
            },
        ];
        let reflowed =
            SourceProjectionIndex::build(7, 4, reflowed_lines).expect("fixture is valid");

        assert_eq!(
            reflowed.source_anchor_at(7, stale_position),
            Err(ProjectionError::StaleLayoutRevision { expected: 4, actual: 3 })
        );
    }

    #[test]
    fn direct_ascii_projection_has_one_boundary_per_grapheme_plus_sentinel() {
        let projected = ProjectedText::direct("abc", 5);
        assert_eq!(projected.text, "abc");
        assert_eq!(
            projected.boundaries.iter().map(|anchor| anchor.byte.get()).collect::<Vec<_>>(),
            vec![5, 6, 7, 8]
        );
        assert_eq!(projected.validate(".....abc"), Ok(()));
    }

    #[test]
    fn virtual_insertion_splits_direct_projection_spans_without_overlap() {
        let projected = ProjectedText::direct("ab", 10).insert_virtual(
            GraphemeIdx::new(1),
            "中文",
            SourceByte::new(11),
        );

        assert_eq!(projected.text, "a中文b");
        assert_eq!(
            projected.boundaries.iter().map(|anchor| anchor.byte.get()).collect::<Vec<_>>(),
            vec![10, 11, 11, 11, 12]
        );
        assert_eq!(projected.spans.len(), 3);
        assert_eq!(projected.spans[0].visual_range, 0..1);
        assert!(matches!(projected.spans[0].kind, ProjectionSpanKind::Direct));
        assert_eq!(projected.spans[1].visual_range, 1.."a中文".len());
        assert!(matches!(
            projected.spans[1].kind,
            ProjectionSpanKind::Virtual { anchor_byte, .. } if anchor_byte == SourceByte::new(11)
        ));
        assert_eq!(projected.spans[2].visual_range, "a中文".len().."a中文b".len());
        assert!(matches!(projected.spans[2].kind, ProjectionSpanKind::Direct));
    }

    #[test]
    fn validation_rejects_non_monotonic_source_boundaries() {
        let projected = ProjectedText {
            text: "ab".to_string(),
            spans: Vec::new(),
            boundaries: vec![
                SourceAnchor::downstream(SourceByte::new(4)),
                SourceAnchor::downstream(SourceByte::new(3)),
                SourceAnchor::downstream(SourceByte::new(5)),
            ],
        };
        assert_eq!(
            projected.validate("....."),
            Err(ProjectionError::NonMonotonicSourceOrder {
                previous: SourceByte::new(4),
                current: SourceByte::new(3)
            })
        );
    }

    #[test]
    fn validation_rejects_boundary_count_mismatch() {
        let projected = ProjectedText {
            text: "👨\u{200d}👩".to_string(),
            spans: Vec::new(),
            boundaries: vec![SourceAnchor::downstream(SourceByte::new(0))],
        };
        assert!(matches!(
            projected.validate("👨\u{200d}👩"),
            Err(ProjectionError::BoundaryCountMismatch { .. })
        ));
    }
}
