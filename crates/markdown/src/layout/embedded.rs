use crate::selection::GraphemeIdx;
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;

use ui::core::paint::RasterImage;

use crate::builder::{InlineStyle, StyleSpan};
use crate::projection::ProjectedText;

#[derive(Clone, Debug)]
pub(crate) struct EmbeddedImageEntry {
    pub source_range: Range<usize>,
    pub image: Arc<RasterImage>,
    pub baseline: f32,
    pub width: f32,
    pub height: f32,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct EmbeddedRegistry {
    entries: BTreeMap<usize, EmbeddedImageEntry>,
    #[cfg(feature = "rich-markdown")]
    pending_local_images: std::collections::BTreeSet<usize>,
}

impl EmbeddedRegistry {
    pub(crate) fn register(
        &mut self,
        source_range: Range<usize>,
        image: Arc<RasterImage>,
        baseline: f32,
    ) {
        let width = image.width() as f32;
        let height = image.height() as f32;
        self.register_sized(source_range, image, baseline, width, height);
    }

    pub(crate) fn register_sized(
        &mut self,
        source_range: Range<usize>,
        image: Arc<RasterImage>,
        baseline: f32,
        width: f32,
        height: f32,
    ) {
        self.entries.insert(
            source_range.start,
            EmbeddedImageEntry { source_range, image, baseline, width, height },
        );
    }

    pub(crate) fn image_for(&self, source_range: &Range<usize>) -> Option<&EmbeddedImageEntry> {
        self.entries.get(&source_range.start).filter(|entry| entry.source_range == *source_range)
    }

    pub(crate) fn remove_source_range(&mut self, source_range: &Range<usize>) {
        #[cfg(feature = "rich-markdown")]
        self.pending_local_images.retain(|start| !source_range.contains(start));
        if self.entries.is_empty() || source_range.start >= source_range.end {
            return;
        }
        let mut keys = Vec::new();
        for (&key, entry) in self.entries.range(..source_range.end).rev() {
            if entry.source_range.end <= source_range.start {
                break;
            }
            if entry.source_range.start < source_range.end {
                keys.push(key);
            }
        }
        for key in keys {
            self.entries.remove(&key);
        }
    }

    pub(crate) fn extend(&mut self, other: Self) {
        self.entries.extend(other.entries);
        #[cfg(feature = "rich-markdown")]
        self.pending_local_images.extend(other.pending_local_images);
    }

    #[cfg(feature = "rich-markdown")]
    pub(crate) fn take_pending_local_images(&mut self) -> impl Iterator<Item = usize> + use<> {
        std::mem::take(&mut self.pending_local_images).into_iter()
    }
}

#[cfg(feature = "rich-markdown")]
pub(crate) fn prepare_local_images(
    ctx: &mut super::context::LayoutCtx<'_>,
    projected: &mut ProjectedText,
    styles: &mut Vec<StyleSpan>,
    font_size: f32,
    max_width: f32,
) {
    use crate::local_images::{ImageFailure, ImageLoad};
    use crate::projection::ProjectionSpanKind;

    let Some(images) = ctx.local_images else { return };
    if ctx.shaper.is_none() {
        return;
    }
    for index in (0..projected.spans.len()).rev() {
        let span = &projected.spans[index];
        let ProjectionSpanKind::CollapsedImage { destination } = &span.kind else { continue };
        let visual_range = span.visual_range.clone();
        let source_range = span.source_range.clone();
        let (replacement, style) = match images.lookup(destination) {
            ImageLoad::Pending => {
                ctx.embedded_images.pending_local_images.insert(source_range.start);
                ("[图片加载中]", None)
            }
            ImageLoad::Failed(ImageFailure::OutsideResourceDirectory) => continue,
            ImageLoad::Failed(failure) => (failure.placeholder(), None),
            ImageLoad::Ready(image) => {
                let width = (image.width() as f32).min(max_width.max(1.0));
                let height = image.height() as f32 * width / image.width() as f32;
                ctx.embedded_images.register_sized(
                    source_range.clone(),
                    image,
                    font_size,
                    width,
                    height,
                );
                ("\u{FFFC}", Some(InlineStyle::LocalImage))
            }
        };
        projected.replace_collapsed_span(index, replacement);
        resize_placeholder_styles(styles, visual_range, source_range, replacement.len(), style);
    }
}

#[cfg(feature = "rich-markdown")]
fn resize_placeholder_styles(
    styles: &mut Vec<StyleSpan>,
    visual_range: Range<usize>,
    source_range: Range<usize>,
    replacement_len: usize,
    replacement_style: Option<InlineStyle>,
) {
    let delta = replacement_len as isize - visual_range.len() as isize;
    for index in (0..styles.len()).rev() {
        let span = &mut styles[index];
        if span.start >= visual_range.end {
            span.start = span.start.saturating_add_signed(delta);
            continue;
        }
        let span_end = span.start + span.len;
        if span_end <= visual_range.start {
            continue;
        }
        let span = styles.remove(index);
        if span_end > visual_range.end {
            styles.insert(
                index,
                StyleSpan {
                    start: visual_range.start + replacement_len,
                    len: span_end - visual_range.end,
                    ..span.clone()
                },
            );
        }
        if span.start < visual_range.start {
            styles.insert(index, StyleSpan { len: visual_range.start - span.start, ..span });
        }
    }
    if let Some(style) = replacement_style {
        let start = visual_range.start;
        let index = styles.partition_point(|span| span.start < start);
        styles.insert(index, StyleSpan { start, len: replacement_len, style, source_range });
    }
}

#[cfg(all(test, feature = "rich-markdown"))]
#[test]
fn inline_image_keeps_the_surrounding_text_style() {
    let mut styles =
        vec![StyleSpan { start: 0, len: 20, style: InlineStyle::Bold, source_range: 0..30 }];
    resize_placeholder_styles(&mut styles, 7..17, 10..24, 3, Some(InlineStyle::LocalImage));
    assert_eq!(
        styles.into_iter().map(|span| (span.style, span.start, span.len)).collect::<Vec<_>>(),
        [(InlineStyle::Bold, 0, 7), (InlineStyle::LocalImage, 7, 3), (InlineStyle::Bold, 10, 3)],
    );
}

pub(crate) fn color_to_rgba(color: [f32; 4]) -> [u8; 4] {
    color.map(|channel| (channel.clamp(0.0, 1.0) * 255.0).round() as u8)
}

pub(crate) fn register_inline_math(
    images: &mut EmbeddedRegistry,
    document: &dyn textora_core::document::DocView,
    span: &StyleSpan,
    font_size: f32,
    foreground: [f32; 4],
) {
    let original = document.doc_text_in_range(span.source_range.clone());
    let Some(expression) = original.strip_prefix('$').and_then(|body| body.strip_suffix('$'))
    else {
        return;
    };
    let request = crate::embedded::EmbeddedRequest {
        kind: crate::embedded::EmbeddedKind::InlineMath,
        source: expression,
        font_size,
        foreground: color_to_rgba(foreground),
        background: [0, 0, 0, 0],
    };
    if let Ok(image) = crate::embedded::render_embedded(request) {
        images.register(span.source_range.clone(), image.image, image.baseline);
    }
}

pub(crate) fn expose_failed_math(
    projected: &mut ProjectedText,
    styles: &mut Vec<StyleSpan>,
    document: &dyn textora_core::document::DocView,
    font_size: f32,
    foreground: [f32; 4],
    force_source: bool,
    selection_range: Option<&Range<usize>>,
) {
    for index in (0..styles.len()).rev() {
        let span = &styles[index];
        if span.style != InlineStyle::Math {
            continue;
        }
        let spelling = document.doc_text_in_range(span.source_range.clone());
        let expression = spelling.strip_prefix('$').and_then(|body| body.strip_suffix('$'));
        let selected = selection_range.is_some_and(|range| {
            range.start < span.source_range.end && span.source_range.start < range.end
        });
        let renderable = !force_source
            && !selected
            && expression.is_some_and(|expression| {
                crate::embedded::render_embedded(crate::embedded::EmbeddedRequest {
                    kind: crate::embedded::EmbeddedKind::InlineMath,
                    source: expression,
                    font_size,
                    foreground: color_to_rgba(foreground),
                    background: [0, 0, 0, 0],
                })
                .is_ok()
            });
        if renderable {
            continue;
        }
        let span = styles.remove(index);
        let start_grapheme =
            crate::grapheme_map::grapheme_index_at_byte(&projected.text, span.start);
        let end_grapheme =
            crate::grapheme_map::grapheme_index_at_byte(&projected.text, span.start + span.len);
        *projected = projected.clone().replace_graphemes_with_direct(
            GraphemeIdx::new(start_grapheme),
            GraphemeIdx::new(end_grapheme),
            &spelling,
            span.source_range,
        );
        let length_change = spelling.len() as isize - span.len as isize;
        for later_style in styles.iter_mut().filter(|later| later.start > span.start) {
            later_style.start = later_style
                .start
                .checked_add_signed(length_change)
                .expect("source fallback grows or preserves visual style positions");
        }
    }
}
