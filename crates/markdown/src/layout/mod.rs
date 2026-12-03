//! Layout pass — computes positions and sizes for all blocks.
//!
//! This module is organized into submodules:
//! - `types`: All layout output types and `LazyLayout` implementation
//! - `context`: `LayoutCtx` and text wrapping/width estimation helpers
//! - `block`: Block-level layout functions (`layout_doc`, `layout_block`, etc.)
//! - `shaping`: Shaping helpers (`shape_line`, `compute_style_segments`, etc.)

pub(crate) mod ascii_diagram;
pub mod block;
pub(crate) mod code_viewport;
pub mod context;
pub(crate) mod embedded;
pub(crate) mod reconcile;
pub mod shaping;
pub mod source_line_map;
pub(crate) mod spacing;
pub mod types;

// ===== Re-exports for external callers =====
#[allow(unused_imports)]
pub(crate) use ascii_diagram::{
    AsciiDiagram, AsciiDiagramRegistry, AsciiDiagramRow, BoxConnections, detect_ascii_diagram,
};
pub use block::{
    MarkdownLayout, layout_doc, layout_doc_for_rendering, layout_doc_with_shaper,
    layout_doc_with_shaper_for_rendering,
};
pub use context::{LayoutCtx, is_cjk_or_fullwidth};
pub use types::{
    FlatLine, LaidOutBlock, LaidOutBlockKind, LaidOutDoc, LaidOutLine, LazyLayout, StyleSegment,
};

// ===== BlockSource trait =====

/// A single heading entry for the table of contents.
#[derive(Clone, Debug, Default)]
pub struct HeadingEntry {
    pub text: String,
    pub level: u8,
    pub y_offset: f32,
}

/// LazyLayout 通过此 trait 查询文档结构，而不直接依赖 MarkdownDoc。
/// Phase 3 将引入 NovelStructure 作为轻量级替代实现。
pub trait BlockSource {
    /// 返回顶层文档 block 树，供树遍历使用（build_flat_lines、line_byte_offsets 等）。
    fn blocks(&self) -> &[crate::builder::BlockNode];

    /// 若标题预先提取，按标题块在文档中的原始顺序返回完整列表。
    /// MarkdownDoc 返回空切片，直接从标题块的文本收集目录。
    fn headings(&self) -> &[HeadingEntry];
}

// pub(crate) re-exports needed by other modules in this crate
pub(crate) use context::{grapheme_at_x, grapheme_x};

// ===== Top-level functions =====

/// Batch-propagate height deltas into y_delta array.
/// `height_deltas` must be sorted by block_idx ascending.
/// A block's own height change only shifts blocks i+1 and beyond.
pub fn apply_deltas(y_delta: &mut [f32], height_deltas: &[(usize, f32)]) {
    if height_deltas.is_empty() {
        return;
    }
    let start = height_deltas[0].0 + 1;
    if start >= y_delta.len() {
        return;
    }
    let mut cum: f32 = 0.0;
    let mut di = 0usize;
    for (offset, delta) in y_delta[start..].iter_mut().enumerate() {
        let i = start + offset;
        while di < height_deltas.len() && height_deltas[di].0 < i {
            cum += height_deltas[di].1;
            di += 1;
        }
        *delta += cum;
    }
}

/// Scale heading top spacing by level: H1 keeps full, H2-H3 80%, H4-H6 65%.
pub(crate) fn heading_spacing_scale(level: u8) -> f32 {
    if level <= 1 {
        1.0
    } else if level <= 3 {
        0.8
    } else {
        0.65
    }
}

/// Flatten a list of block nodes by recursively expanding Container blocks.
/// This produces a 1:1 correspondence with the output of layout_doc.
/// Count how many laid-out blocks a Container's children will produce.
///
/// 展开规则必须镜像 `layout_block` 的输出基数：Container 与到达顶层的
/// TableRow_/TableCell_ 都会把子块直接排进输出流。
pub(crate) fn count_laid_out_blocks(blocks: &[crate::builder::BlockNode]) -> usize {
    let mut count = 0;
    for block in blocks {
        match block.kind {
            crate::builder::BlockKind::Container
            | crate::builder::BlockKind::TableRow_
            | crate::builder::BlockKind::TableCell_ { .. } => {
                count += count_laid_out_blocks(&block.children);
            }
            _ => count += 1,
        }
    }
    count
}

pub(crate) fn flatten_blocks(blocks: &[crate::builder::BlockNode]) -> Vec<usize> {
    let mut result = Vec::new();
    for (i, block) in blocks.iter().enumerate() {
        match block.kind {
            crate::builder::BlockKind::Container
            | crate::builder::BlockKind::TableRow_
            | crate::builder::BlockKind::TableCell_ { .. } => {
                let n = count_laid_out_blocks(&block.children);
                result.extend(std::iter::repeat_n(i, n));
            }
            _ => {
                result.push(i);
            }
        }
    }
    result
}
