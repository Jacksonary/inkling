//! Native Rich block previews and variable-row geometry.
//!
//! [`blocks::BlockIndex`](super::blocks::BlockIndex) remains the source of
//! truth for ownership and byte ranges. This module turns the visible visual
//! blocks into bounded media/table surfaces and keeps the row map used by the
//! custom editor painter. Indexing and media/table parsing happen on document
//! changes or viewport entry, never in a paint path.
//!
//! A visual block is collapsed while neither selection endpoint reaches it.
//! The block's first source line owns the preview height and its continuation
//! lines have zero height. When the caret or selection anchor enters the block,
//! those source lines expand at the normal row height so Markdown editing and
//! cross-block selection remain visible and exact. Moving both endpoints out
//! collapses it again. At most the two endpoint blocks expand in one layout.

#[cfg(feature = "harness-observability")]
use std::sync::atomic::{AtomicU64, Ordering};
use std::{
    collections::{HashMap, HashSet, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    ops::Range,
    path::Path,
    sync::Arc,
};

use gpui::Font;

use super::prose;
use super::{
    Fenwick, MediaBitmap, MediaProvider, PreciseRows,
    blocks::{BlockId, BlockIndex, BlockKind, BlockPayload},
    scrollbar::TABLE_SCROLL_STRIP_HEIGHT,
    table_chrome,
};
use crate::rendering::AssetKind;
use crate::rendering::media_geometry::{
    DIAGRAM_MAX_HEIGHT, INLINE_IMAGE_WIDTHLESS_MAX_HEIGHT, INLINE_MATH_HEIGHT_EM,
    INLINE_MATH_MIN_WIDTH, INLINE_MATH_WIDTH_SHARE, MATH_EM, MATH_MAX_HEIGHT, MERMAID_MAX_HEIGHT,
    PREVIEW_PADDING,
};

const MEDIA_CACHE_LIMIT: usize = 32;
const MEDIA_REQUESTS_PER_PREPARE: usize = 8;
#[cfg(feature = "harness-observability")]
static LAYOUT_INCREMENTAL_REBASES: AtomicU64 = AtomicU64::new(0);
const MIN_PREVIEW_HEIGHT: f32 = 48.;
fn table_row_height_for(font_size: f32) -> f32 {
    (font_size * prose::TABLE_LINE_RATIO + prose::TABLE_CELL_Y * 2. + 1.).ceil()
}
/// Cached row measurements use the typography's single-line height until a row is
/// shaped. Prefix and inverse lookups stay logarithmic in table length.
#[derive(Default)]
pub(crate) struct TableRowHeights {
    heights: Vec<usize>,
    positions: Fenwick,
    base: usize,
}

impl TableRowHeights {
    fn new(rows: usize, base: f32) -> Self {
        let height = base.ceil() as usize;
        Self {
            heights: vec![height; rows],
            positions: Fenwick::build(std::iter::repeat_n(height, rows)),
            base: height,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.heights.len()
    }

    pub(crate) fn top(&self, row: usize) -> f32 {
        self.positions.prefix(row) as f32
    }

    pub(crate) fn height(&self, row: usize) -> f32 {
        self.heights
            .get(row)
            .copied()
            .map_or(self.base as f32, |height| height as f32)
    }

    pub(crate) fn row_at(&self, y: f32) -> usize {
        self.positions.index_at(y.max(0.).floor() as usize)
    }

    fn set(&mut self, row: usize, height: f32) -> bool {
        let Some(old) = self.heights.get_mut(row) else {
            return false;
        };
        let height = height.max(self.base as f32).ceil() as usize;
        if *old == height {
            return false;
        }
        self.positions.add(row, height as isize - *old as isize);
        *old = height;
        true
    }
}

pub(crate) fn heading_at_line(index: &BlockIndex, line: usize) -> Option<u8> {
    let block = index.block_at_line(line)?;
    match block.kind {
        // Multi-line headings are Setext. Their last source row is only
        // the underline, so every preceding text row takes the heading size.
        BlockKind::Heading(level) if line == block.lines.start || line + 1 < block.lines.end => {
            Some(level)
        }
        _ => None,
    }
}

pub(crate) fn table_row_height(font_size: f32) -> f32 {
    table_row_height_for(font_size)
}

/// Paint size for an inline formula. RaTeX's logical bitmap is based on a
/// 32 px em; scaling by the body font makes it sit in running text without
/// stretching or enlarging short formulas to the full writing column.
/// Display-size formula for math embedded in a prose paragraph. The same
/// 32 px em normalization applies, but a display equation may use the writing
/// column rather than the inline height cap.
pub(crate) fn paragraph_display_math_size(
    media: &MediaBitmap,
    font_size: f32,
    content_width: f32,
    max_height: f32,
) -> (f32, f32) {
    let ratio = font_size.max(8.) / MATH_EM;
    let width = (media.width.max(1.) * ratio).max(1.);
    let height = (media.height.max(1.) * ratio).max(1.);
    let scale = (content_width.max(1.) / width)
        .min(max_height.max(1.) / height)
        .clamp(0.001, 1.);
    ((width * scale).max(1.), (height * scale).max(1.))
}

pub(crate) fn inline_math_display_size(
    media: &MediaBitmap,
    font_size: f32,
    content_width: f32,
) -> (f32, f32) {
    let ratio = font_size.max(8.) / MATH_EM;
    let width = (media.width.max(1.) * ratio).max(1.);
    let height = (media.height.max(1.) * ratio).max(1.);
    let scale = ((content_width * INLINE_MATH_WIDTH_SHARE)
        .max(INLINE_MATH_MIN_WIDTH)
        .min(content_width.max(1.))
        / width)
        .min((font_size.max(8.) * INLINE_MATH_HEIGHT_EM) / height)
        .clamp(0.001, 1.);
    ((width * scale).max(1.), (height * scale).max(1.))
}

pub(crate) fn inline_image_display_size(
    media: &MediaBitmap,
    width: Option<f32>,
    content_width: f32,
    height_limit: f32,
) -> (f32, f32) {
    let natural_width = media.width.max(1.);
    let natural_height = media.height.max(1.);
    let height_limit = width.map_or(height_limit.min(INLINE_IMAGE_WIDTHLESS_MAX_HEIGHT), |_| {
        height_limit
    });
    let width = width.unwrap_or(natural_width);
    let height = natural_height * width / natural_width;
    let scale = (content_width.max(1.) / width)
        .min(height_limit / height)
        .min(1.);
    ((width * scale).max(1.), (height * scale).max(1.))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum VisualKind {
    Mermaid,
    PlantUml,
    Markmap,
    Math,
    Image,
    Table,
    Metadata,
}

impl VisualKind {
    pub(crate) fn asset_kind(self) -> Option<AssetKind> {
        match self {
            Self::Mermaid => Some(AssetKind::Mermaid),
            Self::PlantUml => Some(AssetKind::PlantUml),
            Self::Markmap => Some(AssetKind::Markmap),
            Self::Math => Some(AssetKind::Math),
            Self::Image | Self::Table | Self::Metadata => None,
        }
    }

    pub(crate) fn is_diagram(self) -> bool {
        matches!(self, Self::Mermaid | Self::PlantUml | Self::Markmap)
    }

    fn max_media_height(self) -> f32 {
        match self {
            Self::Mermaid => MERMAID_MAX_HEIGHT,
            Self::PlantUml | Self::Markmap => DIAGRAM_MAX_HEIGHT,
            Self::Math => MATH_MAX_HEIGHT,
            Self::Image => prose::BLOCK_IMAGE_MAX_HEIGHT,
            Self::Table | Self::Metadata => 0.,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct VisualKey {
    kind: VisualKind,
    /// Parsed media source. Tables use their bounded source fingerprint below
    /// so an edit never clones the complete table merely to update its cache key.
    source: String,
    source_len: usize,
    fingerprint: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CellAlignment {
    Left,
    Center,
    Right,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PreviewTable {
    pub columns: usize,
    pub alignments: Vec<CellAlignment>,
    pub column_units: Vec<f32>,
    /// Byte length of the block source this geometry belongs to. A parsed
    /// table records its source length; the cell fast path advances it by the
    /// edit delta and marks the owning cache entry dirty. `sync_index` and
    /// `prepare_visible` only reuse an entry that is clean *and* whose length
    /// matches the block they are about to project, so rewritten geometry left
    /// under a pre-edit key (undo, a net-zero pair of fast-path edits, or a
    /// byte-identical sibling table) is never handed to the wrong source.
    pub source_len: usize,
    /// Header and body rows only. Ranges are relative to the start of the
    /// table block, so cached geometry remains valid when unrelated bytes move
    /// the table in the document.
    pub rows: Vec<PreviewRow>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PreviewRow {
    pub header: bool,
    /// Source line offset from the table's header line. This stays valid when
    /// earlier rows or unrelated document bytes change length.
    pub line_offset: usize,
    /// Cell content columns relative to that source line.
    pub cells: Vec<Range<usize>>,
}

impl PreviewTable {
    pub(crate) fn row_count(&self) -> usize {
        self.rows.len()
    }

    pub(crate) fn cell(&self, row: usize, column: usize) -> Option<&Range<usize>> {
        self.rows.get(row)?.cells.get(column)
    }

    pub(crate) fn rebase_row_edit(&mut self, row: usize, edit: Range<usize>, inserted_len: usize) {
        let delta = inserted_len as isize - edit.end.saturating_sub(edit.start) as isize;
        let Some(row) = self.rows.get_mut(row) else {
            return;
        };
        self.source_len = self.source_len.saturating_add_signed(delta);
        for cell in &mut row.cells {
            remap_range(cell, &edit, delta);
        }
    }
}

/// Cached table geometry plus the provenance of the cache key it is stored
/// under.
///
/// The cell fast path rebases a `PreviewTable` in place while the visual still
/// carries its pre-edit `VisualKey`, so the map key alone no longer proves
/// which source produced the geometry. `dirty` records that: the entry may
/// still be correct for the *active* block (the fast path keeps ranges in
/// sync), but it must never be handed to another block or to an older source
/// that happens to share the key. Both `sync_index` and `prepare_visible`
/// reparse dirty entries before reuse; a clean entry is proven by its key.
#[derive(Clone)]
struct CachedTable {
    table: Arc<PreviewTable>,
    dirty: bool,
}

impl CachedTable {
    fn clean(table: Arc<PreviewTable>) -> Self {
        Self {
            table,
            dirty: false,
        }
    }

    /// Whether this entry is proven to belong to a block of `source_len`.
    fn reusable_for(&self, source_len: usize) -> bool {
        !self.dirty && self.table.source_len == source_len
    }
}

#[derive(Clone)]
pub(crate) struct VisualBlock {
    pub kind: VisualKind,
    pub block_id: BlockId,
    pub lines: Range<usize>,
    pub source_range: Range<usize>,
    pub label: String,
    key: VisualKey,
    /// Safe HTML `width` for a standalone image preview.
    image_width: Option<f32>,
    image_caption: Option<String>,
    media: Option<MediaBitmap>,
    diagram_failed: bool,
    /// Logical dimensions of the last successful media render. Kept across a
    /// theme cache reset so layout keeps its footprint while the new colors
    /// render; the transparent/empty fallback never draws the old bitmap.
    footprint: Option<(f32, f32)>,
    table: Option<Arc<PreviewTable>>,
    /// Per-visual provenance for the table fast path: this geometry was
    /// rebased in place while `key` still names the pre-edit source. A clean
    /// cache entry under the same key (for example, a byte-identical sibling
    /// parsed first) must not clear this flag, so `prepare_visible` reparses
    /// and rekeys this visual instead of trusting a shared key. Fresh parses in
    /// `sync_index` / `prepare_visible` reset it.
    table_dirty: bool,
    pub(super) table_metadata: table_chrome::Metadata,
}

impl VisualBlock {
    pub(crate) fn should_collapse(&self, active_visuals: [Option<BlockId>; 2]) -> bool {
        self.kind == VisualKind::Table
            || (!self.diagram_failed && !active_visuals.contains(&Some(self.block_id)))
    }

    pub(crate) fn media(&self) -> Option<&MediaBitmap> {
        self.media.as_ref()
    }

    pub(crate) fn table(&self) -> Option<&PreviewTable> {
        self.table.as_deref()
    }

    pub(crate) fn image_source(&self) -> Option<&str> {
        (self.kind == VisualKind::Image).then_some(self.key.source.as_str())
    }

    pub(crate) fn image_caption(&self) -> Option<&str> {
        self.image_caption.as_deref()
    }

    /// Same writing column and height caps as a committed image width.
    pub(super) fn image_resize_limits(&self, content_width: f32) -> Option<(f32, f32)> {
        if self.kind != VisualKind::Image {
            return None;
        }
        let media = self.media()?;
        let aspect = media.height.max(1.) / media.width.max(1.);
        Some((
            content_width.min(prose::BLOCK_IMAGE_MAX_HEIGHT / aspect),
            aspect,
        ))
    }

    /// Logical size used to paint this media block. Math rasters are built at
    /// 32 px em and scaled down to the body font; every other asset is already
    /// in logical pixels. Media is fitted to the writing column and is never
    /// enlarged above its intrinsic size unless the image has an explicit width.
    pub(crate) fn displayed_media_size(
        &self,
        font_size: f32,
        content_width: f32,
    ) -> Option<(f32, f32)> {
        if self.kind == VisualKind::Table {
            return None;
        }
        let (media_width, media_height) = self
            .media
            .as_ref()
            .map(|media| (media.width, media.height))
            .or(self.footprint)?;
        if self.kind == VisualKind::Image {
            return Some(prose::block_image_size(
                media_width,
                media_height,
                self.image_width,
                content_width,
            ));
        }
        let mut width = media_width.max(1.);
        let mut height = media_height.max(1.);
        if self.kind == VisualKind::Math {
            let ratio = font_size.max(8.) / MATH_EM;
            width *= ratio;
            height *= ratio;
        }
        let available_width = if self.kind.is_diagram() {
            (content_width - PREVIEW_PADDING * 2.).max(1.)
        } else {
            content_width.max(1.)
        };
        let scale = (available_width / width)
            .min(self.kind.max_media_height() / height)
            .clamp(0.001, 1.);
        Some(((width * scale).max(1.), (height * scale).max(1.)))
    }

    fn table_scroll_strip_height(&self, font_size: f32, content_width: f32) -> f32 {
        self.table.as_ref().map_or(0., |table| {
            let overflows = self
                .table_metadata
                .column_widths(&table.column_units, font_size, content_width)
                .iter()
                .sum::<f32>()
                > content_width + 0.5;
            if overflows {
                TABLE_SCROLL_STRIP_HEIGHT
            } else {
                0.
            }
        })
    }

    pub(crate) fn preview_body_height(&self, font_size: f32, content_width: f32) -> f32 {
        match self.kind {
            VisualKind::Metadata => 40.,
            VisualKind::Table => {
                let rows = self
                    .table
                    .as_ref()
                    .map_or(3, |table| table.row_count().max(1));
                rows as f32 * table_row_height_for(font_size)
                    + self.table_scroll_strip_height(font_size, content_width)
            }
            _ => {
                let Some((_, height)) = self.displayed_media_size(font_size, content_width) else {
                    return MIN_PREVIEW_HEIGHT;
                };
                if self.kind.is_diagram() {
                    height + PREVIEW_PADDING * 2.
                } else {
                    height.max(MIN_PREVIEW_HEIGHT)
                }
            }
        }
    }

    /// Height of the single preview row. Inactive visual source is fully
    /// replaced by its preview, matching Reading; entering the block restores
    /// every exact Markdown line at the normal row height.
    pub(crate) fn surface_height(&self, font_size: f32, content_width: f32) -> f32 {
        if matches!(self.kind, VisualKind::Table | VisualKind::Metadata) {
            self.preview_body_height(font_size, content_width)
                .max(table_row_height_for(font_size))
        } else {
            self.preview_body_height(font_size, content_width)
                .max(MIN_PREVIEW_HEIGHT)
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct NativeLayout {
    lines: Vec<usize>,
    tops: Vec<f32>,
    leads: Vec<f32>,
    heights: Vec<f32>,
    /// Lazy per-row height adjustments from bounded scroll refinement. Kept
    /// out of `tops`/`heights` so one window update costs O(window log rows)
    /// instead of rewriting every later row.
    deltas: HeightDeltas,
    total_height: f32,
    active_visuals: [Option<BlockId>; 2],
    fold_generation: u64,
    visible_len: usize,
    row_height: f32,
    font: Option<Font>,
    font_size: f32,
    content_width: f32,
    /// Rows that received a real estimate in the layout that produced these
    /// heights. A pure scroll moves this window without changing any other
    /// input; newly entered rows still need one bounded refinement.
    precise_rows: PreciseRows,
}

/// Fenwick tree of f64 row-height deltas. It stays empty for a freshly built
/// layout, so the common path reads the original `tops`/`heights` vectors
/// directly; incremental refinement only pays log(rows) per changed row.
#[derive(Clone, Debug, Default)]
struct HeightDeltas {
    tree: Vec<f64>,
    total: f64,
}

impl PartialEq for HeightDeltas {
    fn eq(&self, other: &Self) -> bool {
        (self.total - other.total).abs() < 1e-6 && self.tree == other.tree
    }
}

impl PartialEq for NativeLayout {
    fn eq(&self, other: &Self) -> bool {
        // Compare effective geometry, not the internal storage split between
        // materialized vectors and lazy deltas. Errors below a hundredth of a
        // pixel are irrelevant for row hit testing and scroll geometry.
        self.lines == other.lines
            && self.leads == other.leads
            && (self.total_height() - other.total_height()).abs() < 0.01
            && self.active_visuals == other.active_visuals
            && self.fold_generation == other.fold_generation
            && self.visible_len == other.visible_len
            && (self.row_height - other.row_height).abs() < 0.01
            && self.font == other.font
            && (self.font_size - other.font_size).abs() < 0.01
            && (self.content_width - other.content_width).abs() < 0.01
            && (0..self.lines.len()).all(|row| {
                (self.top(row) - other.top(row)).abs() < 0.01
                    && (self.height(row) - other.height(row)).abs() < 0.01
            })
    }
}
impl HeightDeltas {
    fn is_empty(&self) -> bool {
        self.tree.is_empty() && self.total.abs() < 1e-6
    }

    fn ensure_len(&mut self, len: usize) {
        if self.tree.len() != len + 1 {
            self.tree.resize(len + 1, 0.0);
        }
    }

    fn add(&mut self, len: usize, index: usize, delta: f64) {
        self.ensure_len(len);
        self.total += delta;
        let mut cursor = index + 1;
        while cursor < self.tree.len() {
            self.tree[cursor] += delta;
            cursor += cursor.isolate_lowest_one();
        }
    }

    fn prefix(&self, count: usize) -> f64 {
        let mut cursor = count.min(self.tree.len().saturating_sub(1));
        let mut sum = 0.0;
        while cursor > 0 {
            sum += self.tree[cursor];
            cursor &= cursor - 1;
        }
        sum
    }

    fn at(&self, index: usize) -> f64 {
        self.prefix(index + 1) - self.prefix(index)
    }

    fn clear(&mut self) {
        self.tree.clear();
        self.total = 0.0;
    }
}

impl NativeLayout {
    pub(crate) fn row_count(&self) -> usize {
        self.lines.len()
    }

    pub(crate) fn line_at(&self, row: usize) -> Option<usize> {
        self.lines.get(row).copied()
    }

    pub(crate) fn top(&self, row: usize) -> f32 {
        // `tops` records the end of the previous row. The row's own `lead` is
        // the paragraph/heading gap that precedes it, so the visible top is
        // the stored boundary plus that lead. Keeping the lead separate lets
        // the leading-blank splice shift both fields together. Lazy refinement
        // deltas are added on top without rewriting every later row.
        let Some(top) = self.tops.get(row) else {
            return self.total_height();
        };
        top + self.leads.get(row).copied().unwrap_or(0.) + self.deltas.prefix(row) as f32
    }

    pub(crate) fn height(&self, row: usize) -> f32 {
        self.heights.get(row).copied().unwrap_or(0.) + self.deltas.at(row) as f32
    }

    pub(crate) fn total_height(&self) -> f32 {
        self.total_height + self.deltas.total as f32
    }

    /// Apply one row's refined height without shifting the full `tops` vector.
    fn adjust_height(&mut self, row: usize, delta: f32) {
        if delta.abs() < 1e-6 || row >= self.lines.len() || !delta.is_finite() {
            return;
        }
        // Never let an incremental correction drive a row below zero. Negative
        // heights break top/bottom monotonicity and the scrollbar geometry.
        let current = self.height(row);
        let delta = if current + delta < 0. {
            -current
        } else {
            delta
        };
        self.deltas.add(self.lines.len(), row, f64::from(delta));
    }

    /// Fold pending refinements back into the materialized vectors before an
    /// operation that must splice row indices (currently the leading-blank
    /// incremental rebase).
    fn flush_height_deltas(&mut self) {
        if self.deltas.is_empty() {
            return;
        }
        let mut running = 0.0f64;
        for row in 0..self.lines.len() {
            let delta = self.deltas.at(row);
            running += delta;
            self.heights[row] = (self.heights[row] + delta as f32).max(0.);
            self.tops[row] = (self.tops[row] + running as f32 - delta as f32).max(0.);
        }
        self.total_height = (self.total_height + self.deltas.total as f32).max(0.);
        self.deltas.clear();
    }

    /// Identity of the inputs that determine soft-wrap measurements. Exact
    /// measurements recorded under another font/width/size must not be reused.
    fn wrap_key(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        self.font.hash(&mut hasher);
        self.font_size.to_bits().hash(&mut hasher);
        self.content_width.to_bits().hash(&mut hasher);
        hasher.finish()
    }

    #[cfg(feature = "harness-observability")]
    pub(crate) fn font_size(&self) -> f32 {
        self.font_size
    }

    pub(crate) fn row_of_line(&self, line: usize) -> Option<usize> {
        self.lines.binary_search(&line).ok()
    }

    pub(crate) fn top_of_line(&self, line: usize) -> Option<f32> {
        let row = self.row_of_line(line).or_else(|| {
            let row = self.lines.partition_point(|visible| *visible < line);
            (row < self.lines.len()).then_some(row)
        })?;
        Some(self.top(row))
    }

    pub(crate) fn height_of_line(&self, line: usize) -> Option<f32> {
        self.row_of_line(line).map(|row| self.height(row))
    }

    pub(crate) fn nearest_line(&self, line: usize) -> usize {
        if self.lines.is_empty() {
            return 0;
        }
        self.row_of_line(line)
            .or_else(|| {
                let row = self.lines.partition_point(|visible| *visible < line);
                Some(row.min(self.lines.len() - 1))
            })
            .and_then(|row| self.line_at(row))
            .unwrap_or(0)
    }

    fn row_bottom(&self, row: usize) -> f32 {
        self.top(row) + self.height(row)
    }

    /// First row whose half-open extent ends below `y`. Binary searching the
    /// row ends, rather than their tops, keeps an oversized table surface
    /// visible while the viewport is inside its interior.
    fn first_row_ending_after(&self, y: f32) -> usize {
        let mut low = 0;
        let mut high = self.lines.len();
        while low < high {
            let middle = low + (high - low) / 2;
            if self.row_bottom(middle) <= y {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        low
    }

    /// Row containing a vertical offset. A hit in the lower part of a collapsed
    /// visual surface still belongs to its first source line.
    pub(crate) fn row_at_y(&self, y: f32) -> Option<usize> {
        if self.lines.is_empty() {
            return None;
        }
        let y = y.max(0.);
        if y >= self.total_height() {
            return Some(self.lines.len() - 1);
        }
        let row = self.first_row_ending_after(y);
        (row < self.lines.len()).then_some(row)
    }

    pub(crate) fn line_at_y(&self, y: f32) -> Option<usize> {
        self.row_at_y(y).and_then(|row| self.line_at(row))
    }

    /// Half-open rows whose `[top, bottom)` extent intersects the viewport.
    /// Rows can be far taller than the viewport, so testing only their tops
    /// would skip a table whose start has scrolled off screen.
    pub(crate) fn rows_intersecting(&self, top: f32, bottom: f32) -> Range<usize> {
        if self.lines.is_empty()
            || self.total_height() <= 0.
            || bottom <= 0.
            || top >= self.total_height()
        {
            return 0..0;
        }
        let top = top.max(0.);
        let bottom = bottom.max(0.);
        if top >= bottom {
            return 0..0;
        }
        let first = self.first_row_ending_after(top);
        let last = if self.deltas.is_empty() {
            self.tops
                .partition_point(|row_top| *row_top < bottom)
                .min(self.lines.len())
        } else {
            let mut low = 0;
            let mut high = self.lines.len();
            while low < high {
                let middle = low + (high - low) / 2;
                if self.top(middle) < bottom {
                    low = middle + 1;
                } else {
                    high = middle;
                }
            }
            low.min(self.lines.len())
        };
        if first >= last { 0..0 } else { first..last }
    }

    #[cfg(test)]
    fn push(&mut self, line: usize, height: f32) {
        self.push_with_lead(line, 0., height);
    }

    fn push_with_lead(&mut self, line: usize, lead: f32, height: f32) {
        let top = self.total_height;
        self.lines.push(line);
        self.tops.push(top);
        self.leads.push(lead);
        self.heights.push(height);
        self.total_height += lead;
        self.total_height += height;
    }
}

/// One extra-height measurement for a wrapped Rich line. Estimates come from
/// the same line wrapper the paint pass uses; exact measurements come from the
/// shaped row that was actually painted. `key` ties both to the current
/// font/size/width so a stale cache can never leak across a layout change.
#[derive(Clone, Copy, Debug, PartialEq)]
struct WrapMeasure {
    extra: f32,
    exact: bool,
    /// True for a cheap placeholder computed from byte length instead of the
    /// text system. A provisional measure is replaced by a real estimate as
    /// soon as the line enters the bounded estimate window.
    provisional: bool,
    key: u64,
}

pub(crate) struct NativeBlocks {
    visuals: HashMap<BlockId, VisualBlock>,
    last_visual_line: Option<usize>,
    has_inline_math: bool,
    has_headings: bool,
    has_table_style_comments: bool,
    math_rows: HashMap<usize, Vec<(String, bool)>>,
    last_math_line: Option<usize>,
    image_rows: HashMap<usize, Vec<(String, Option<f32>)>>,
    last_inline_image_line: Option<usize>,
    cache: HashMap<VisualKey, MediaBitmap>,
    /// Transparent rasters that retain the logical size of themed math while
    /// its replacement renders. They keep paragraph rows and caret geometry
    /// still without drawing the previous theme's ink.
    placeholders: HashMap<VisualKey, MediaBitmap>,
    tables: HashMap<VisualKey, CachedTable>,
    layout: NativeLayout,
    // Additional height for wrapped text; estimates cover lines that have not
    // entered the viewport yet, and paint feedback replaces them with exact
    // measurements. Keep both when scrolling away.
    wrap_heights: HashMap<usize, WrapMeasure>,
    /// Number of `wrap_heights` entries with a positive extra. Memoized
    /// single-row estimates are stored as zero so a layout rebuild does not
    /// re-wrap them; this count keeps `has_variable_rows` O(1) instead of
    /// scanning every estimated line.
    positive_wraps: usize,
    /// Number of real (text-system) estimate calls. Test-only proof that a
    /// layout rebuild stays bounded instead of re-wrapping the document.
    #[cfg(test)]
    precise_estimate_calls: usize,
    /// Number of full row-map rebuilds. Test-only proof that scrolling only
    /// refines the window instead of reallocating all visible rows.
    #[cfg(test)]
    full_layout_rebuilds: usize,
    table_row_heights: HashMap<BlockId, TableRowHeights>,
    dirty: bool,
}

impl Default for NativeBlocks {
    fn default() -> Self {
        Self {
            visuals: HashMap::new(),
            last_visual_line: None,
            has_inline_math: false,
            has_headings: false,
            has_table_style_comments: false,
            math_rows: HashMap::new(),
            last_math_line: None,
            image_rows: HashMap::new(),
            last_inline_image_line: None,
            cache: HashMap::new(),
            placeholders: HashMap::new(),
            tables: HashMap::new(),
            layout: NativeLayout::default(),
            wrap_heights: HashMap::new(),
            positive_wraps: 0,
            #[cfg(test)]
            precise_estimate_calls: 0,
            #[cfg(test)]
            full_layout_rebuilds: 0,
            table_row_heights: HashMap::new(),
            dirty: true,
        }
    }
}

impl NativeBlocks {
    /// Reconcile visual payloads with a freshly built block index. Media and
    /// table caches are keyed by source, so an unrelated structural edit does
    /// not discard an already rendered diagram or force a table reparse.
    pub(crate) fn sync_index(&mut self, index: &BlockIndex, source: &str) {
        let mut visuals = HashMap::new();
        let previous_visuals = self
            .visuals
            .values()
            .map(|visual| (&visual.key, visual))
            .collect::<HashMap<_, _>>();
        let mut inline_keys = HashSet::new();
        let render_html = crate::rendering::source_render_html(source);
        self.has_inline_math = false;
        self.has_headings = false;
        self.has_table_style_comments = false;
        self.math_rows.clear();
        self.last_math_line = None;
        self.image_rows.clear();
        self.last_inline_image_line = None;
        for block in index.blocks() {
            self.has_headings |= matches!(block.kind, BlockKind::Heading(_));
            self.has_table_style_comments |= block.kind == BlockKind::TableStyleComment;
            self.has_inline_math |= !block.inline_maths.is_empty();
            for span in &block.inline_maths {
                inline_keys.insert(math_key(&span.latex));
                let line = index.line_of_byte(span.source_range.start);
                let end_line = index.line_of_byte(span.source_range.end.saturating_sub(1));
                self.last_math_line = self.last_math_line.max(Some(end_line));
                self.math_rows
                    .entry(line)
                    .or_default()
                    .push((span.latex.clone(), span.display));
            }
            for span in &block.inline_images {
                let line = index.line_of_byte(span.source_range.start);
                if line == index.line_of_byte(span.source_range.end.saturating_sub(1)) {
                    inline_keys.insert(image_key(&span.image.destination));
                    self.last_inline_image_line = self.last_inline_image_line.max(Some(line));
                    self.image_rows
                        .entry(line)
                        .or_default()
                        .push((span.image.destination.clone(), span.image.width));
                }
            }
            let Some((kind, key, label, image_width)) = visual_identity(block, source) else {
                continue;
            };
            let media = self.cache.get(&key).cloned();
            let previous = previous_visuals.get(&key);
            let footprint = media
                .as_ref()
                .map(|media| (media.width.max(1.), media.height.max(1.)))
                .or_else(|| previous.and_then(|visual| visual.footprint));
            // A cell edit rebases the cached geometry in place but leaves it
            // under the pre-edit key. Reuse it only when the entry is clean and
            // its source length still matches this block; otherwise it belongs
            // to some other source that happened to share the key (the pre-edit
            // text after undo, the net-zero echo of two fast-path edits, or a
            // byte-identical sibling table) and must be reparsed before
            // projection. Reparsing overwrites the entry under the *current*
            // key, so the fresh geometry can never leak back to the stale one.
            let table = match self.tables.get(&key) {
                Some(entry) if entry.reusable_for(block.source_range.len()) => {
                    Some(entry.table.clone())
                }
                Some(_) => {
                    let slice = source.get(block.source_range.clone()).unwrap_or("");
                    let table = Arc::new(parse_table_preview(slice));
                    self.tables
                        .insert(key.clone(), CachedTable::clean(table.clone()));
                    Some(table)
                }
                None => None,
            };
            let table_metadata = if kind == VisualKind::Table {
                table_chrome::Metadata::read(index, source, block, render_html)
            } else {
                table_chrome::Metadata::default()
            };
            let diagram_failed = previous.is_some_and(|visual| visual.diagram_failed);
            let image_caption = match &block.payload {
                BlockPayload::Image { image } => {
                    let alt = image.alt.trim();
                    (!alt.is_empty()).then(|| alt.to_owned())
                }
                _ => None,
            };
            visuals.insert(
                block.id,
                VisualBlock {
                    kind,
                    block_id: block.id,
                    lines: block.lines.clone(),
                    source_range: block.source_range.clone(),
                    label,
                    key,
                    image_width,
                    image_caption,
                    media,
                    diagram_failed,
                    footprint,
                    table,
                    table_dirty: false,
                    table_metadata,
                },
            );
        }
        let visual_keys = visuals
            .values()
            .map(|visual| visual.key.clone())
            .collect::<HashSet<_>>();
        self.last_visual_line = visuals.values().map(|visual| visual.lines.start).max();
        self.visuals = visuals;
        self.placeholders.retain(|key, _| {
            self.cache.contains_key(key) || visual_keys.contains(key) || inline_keys.contains(key)
        });
        self.dirty = true;
    }

    pub(crate) fn clear(&mut self) {
        self.visuals.clear();
        self.last_visual_line = None;
        self.has_inline_math = false;
        self.has_headings = false;
        self.has_table_style_comments = false;
        self.math_rows.clear();
        self.last_math_line = None;
        self.image_rows.clear();
        self.last_inline_image_line = None;
        self.cache.clear();
        self.placeholders.clear();
        self.tables.clear();
        self.layout = NativeLayout::default();
        self.wrap_heights.clear();
        self.positive_wraps = 0;
        self.table_row_heights.clear();
        self.dirty = true;
    }

    pub(crate) fn clear_document_cache(&mut self) {
        for (key, media) in self.cache.drain() {
            self.placeholders
                .insert(key, transparent_media_bitmap(&media));
        }
        // Table geometry does not depend on the theme, but dirty entries only
        // prove their provenance while their cache entry exists. Null those
        // visuals so a later projection reparses instead of trusting geometry
        // the fast path rewrote under a pre-edit key. Clean geometry keeps its
        // handle; its provenance still comes from a clean parse and the key.
        self.tables.clear();
        for visual in self.visuals.values_mut() {
            visual.diagram_failed = false;
            if visual.kind == VisualKind::Table && visual.table_dirty {
                visual.table = None;
                visual.table_dirty = false;
            }
            if let Some(media) = visual.media.take() {
                visual.footprint = Some((media.width.max(1.), media.height.max(1.)));
            }
        }
        self.invalidate_layout();
    }

    /// Drop only the changed local bitmaps, keeping geometry until visible
    /// rows resolve their replacements. Math, diagrams and tables stay warm.
    pub(crate) fn invalidate_images(&mut self, sources: &HashSet<String>) {
        for source in sources {
            let key = image_key(source);
            if let Some(media) = self.cache.remove(&key) {
                self.placeholders
                    .insert(key, transparent_media_bitmap(&media));
            }
        }
        for visual in self.visuals.values_mut() {
            if visual.kind == VisualKind::Image
                && sources.contains(&visual.key.source)
                && let Some(media) = visual.media.take()
            {
                visual.footprint = Some((media.width.max(1.), media.height.max(1.)));
            }
        }
    }

    /// Extra height the current layout uses for `line`: an exact measurement
    /// wins, otherwise the estimate for the current key, otherwise zero.
    pub(crate) fn wrap_height(&self, line: usize) -> f32 {
        let key = self.layout.wrap_key();
        self.wrap_heights
            .get(&line)
            .filter(|measure| measure.key == key)
            .map_or(0., |measure| measure.extra)
    }

    /// Keep `positive_wraps` in sync while storing a measurement. Borrowing
    /// the two fields separately lets callers keep a `visuals` borrow alive.
    fn store_wrap_measure(
        wrap_heights: &mut HashMap<usize, WrapMeasure>,
        positive_wraps: &mut usize,
        line: usize,
        measure: WrapMeasure,
    ) {
        let positive = measure.extra > 0.;
        match wrap_heights.insert(line, measure) {
            Some(previous) => match (previous.extra > 0., positive) {
                (false, true) => *positive_wraps += 1,
                (true, false) => {
                    *positive_wraps = positive_wraps.saturating_sub(1);
                }
                _ => {}
            },
            None if positive => *positive_wraps += 1,
            None => {}
        }
    }

    fn remove_wrap_measure(&mut self, line: usize) -> bool {
        let removed = self.wrap_heights.remove(&line);
        if removed.is_some_and(|measure| measure.extra > 0.) {
            self.positive_wraps = self.positive_wraps.saturating_sub(1);
        }
        removed.is_some()
    }

    /// Paint feedback: record the exact extra for a painted row. A zero value
    /// is pinned so a later layout rebuild cannot resurrect an overestimate.
    /// Callers that want the estimate recomputed (for example after text
    /// changes) use [`Self::clear_line_wrap_height`] instead.
    pub(crate) fn set_wrap_height(&mut self, line: usize, extra: f32) -> bool {
        let key = self.layout.wrap_key();
        let extra = extra.max(0.);
        if let Some(measure) = self
            .wrap_heights
            .get(&line)
            .filter(|measure| measure.key == key)
            && (measure.extra - extra).abs() < 0.01
        {
            if !measure.exact {
                // Paint confirmed the estimate, so no geometry changes and no
                // rebuild is needed. Record the provenance so a later layout
                // keeps this line instead of wrapping it again.
                Self::store_wrap_measure(
                    &mut self.wrap_heights,
                    &mut self.positive_wraps,
                    line,
                    WrapMeasure {
                        extra,
                        exact: true,
                        provisional: false,
                        key,
                    },
                );
            }
            return false;
        }
        Self::store_wrap_measure(
            &mut self.wrap_heights,
            &mut self.positive_wraps,
            line,
            WrapMeasure {
                extra,
                exact: true,
                provisional: false,
                key,
            },
        );
        self.invalidate_layout();
        true
    }

    /// Re-estimate one logical line after a same-line text edit and patch the
    /// existing row map in place. The row's height and every later top shift by
    /// the delta; leads and block flow cannot change for a same-line edit, so
    /// a full rebuild would only recompute the same values in O(rows).
    pub(crate) fn set_estimated_wrap_height(&mut self, line: usize, extra: f32) -> bool {
        let key = self.layout.wrap_key();
        let extra = extra.max(0.);
        let old = self
            .wrap_heights
            .get(&line)
            .filter(|measure| measure.key == key)
            .map_or(0., |measure| measure.extra);
        Self::store_wrap_measure(
            &mut self.wrap_heights,
            &mut self.positive_wraps,
            line,
            WrapMeasure {
                extra,
                exact: false,
                provisional: false,
                key,
            },
        );
        if (extra - old).abs() < 0.01 || self.dirty {
            // A dirty layout rebuilds from the stored estimate.
            return false;
        }
        let Some(row) = self.layout.row_of_line(line) else {
            return false;
        };
        let delta = extra - old;
        self.layout.adjust_height(row, delta);
        true
    }

    /// Whether this block paints as a collapsed presence surface rather than
    /// ordinary prose rows. Such lines do not share the prose wrap estimate.
    pub(crate) fn is_collapsed_visual(&self, id: BlockId) -> bool {
        self.visuals.contains_key(&id)
    }

    /// Whether the line carries display math, whose surface ignores prose
    /// soft-wrap extra height in the layout.
    pub(crate) fn line_has_display_math(&self, line: usize) -> bool {
        self.math_rows
            .get(&line)
            .is_some_and(|rows| rows.iter().any(|(_, display)| *display))
    }

    /// Drop the measurement for one line so the next layout re-estimates it.
    pub(crate) fn clear_line_wrap_height(&mut self, line: usize) {
        if self.remove_wrap_measure(line) {
            self.invalidate_layout();
        }
    }

    /// Drop measurements for a block whose parsed kind or boundaries changed.
    /// A fence opening or closing, for example, changes every following line's
    /// font and container inset; reusing those estimates would keep stale
    /// heights until each row happened to paint.
    pub(crate) fn clear_line_wrap_height_range(&mut self, lines: Range<usize>) {
        if lines.is_empty() {
            return;
        }
        let before = self.wrap_heights.len();
        self.wrap_heights.retain(|line, _| !lines.contains(line));
        if self.wrap_heights.len() != before {
            self.positive_wraps = self
                .wrap_heights
                .values()
                .filter(|measure| measure.extra > 0.)
                .count();
            self.invalidate_layout();
        }
    }

    pub(crate) fn clear_wrap_heights(&mut self) {
        self.clear_line_wrap_heights();
        if !self.table_row_heights.is_empty() {
            self.table_row_heights.clear();
            self.invalidate_layout();
        }
    }

    pub(crate) fn clear_line_wrap_heights(&mut self) {
        if !self.wrap_heights.is_empty() {
            self.wrap_heights.clear();
            self.positive_wraps = 0;
            self.invalidate_layout();
        }
    }

    pub(crate) fn table_row_heights(&self, id: BlockId) -> Option<&TableRowHeights> {
        self.table_row_heights.get(&id)
    }

    pub(crate) fn set_table_row_heights(
        &mut self,
        id: BlockId,
        rows: usize,
        base: f32,
        updates: Vec<(usize, f32)>,
    ) {
        let heights = self
            .table_row_heights
            .entry(id)
            .or_insert_with(|| TableRowHeights::new(rows, base));
        if heights.len() != rows || heights.base != base.ceil() as usize {
            *heights = TableRowHeights::new(rows, base);
        }
        let mut changed = false;
        for (row, height) in updates {
            changed |= heights.set(row, height);
        }
        if changed {
            self.invalidate_layout();
        }
    }

    pub(crate) fn invalidate_layout(&mut self) {
        self.dirty = true;
    }

    pub(super) fn layout_is_current(&self) -> bool {
        !self.dirty
    }

    /// Test-only proof that a layout rebuild only wrapped the bounded window.
    #[cfg(test)]
    pub(crate) fn precise_estimate_calls(&self) -> usize {
        self.precise_estimate_calls
    }

    #[cfg(test)]
    pub(crate) fn full_layout_rebuilds(&self) -> usize {
        self.full_layout_rebuilds
    }

    /// Insert one proven blank prose row without reclassifying the document.
    /// The caller has already proved a single LF/CRLF immediately before an
    /// isolated paragraph. Width, font, folds and active visuals must still be
    /// the ones represented by the current row map; every other shape falls
    /// back to the caller's normal invalidation path.
    #[expect(
        clippy::too_many_arguments,
        reason = "layout compatibility is checked field by field; tests vary one input at a time"
    )]
    pub(super) fn try_rebase_leading_blank_layout(
        &mut self,
        line: usize,
        line_count: usize,
        row_height: f32,
        font_size: f32,
        content_width: f32,
        active_visuals: [Option<BlockId>; 2],
        fold_generation: u64,
        layout_was_current: bool,
    ) -> bool {
        if !layout_was_current
            || self.layout.visible_len.checked_add(1) != Some(line_count)
            || (self.layout.row_height - row_height).abs() >= 0.01
            || (self.layout.font_size - font_size).abs() >= 0.01
            || (self.layout.content_width - content_width).abs() >= 0.01
            || self.layout.active_visuals != active_visuals
            || self.layout.fold_generation != fold_generation
            || font_size <= 0.
            || content_width <= 0.
            || !self.layout.total_height().is_finite()
        {
            return false;
        }
        self.layout.flush_height_deltas();
        let Some(row) = self.layout.row_of_line(line) else {
            return false;
        };
        if self.layout.line_at(row) != Some(line) {
            return false;
        }

        let blank_height = font_size * prose::BODY_LINE_RATIO;
        if !blank_height.is_finite() || blank_height <= 0. {
            return false;
        }
        let blank_top = self.layout.top(row);
        self.layout.lines.insert(row, line);
        self.layout.heights.insert(row, blank_height);
        self.layout.tops.insert(row, blank_top);
        self.layout.leads.insert(row, 0.);
        for line in &mut self.layout.lines[row + 1..] {
            *line += 1;
        }
        let mut suffix_top =
            self.layout.tops[row] + self.layout.leads[row] + self.layout.heights[row];
        for current in row + 1..self.layout.tops.len() {
            self.layout.tops[current] = suffix_top;
            suffix_top += self.layout.leads[current];
            suffix_top += self.layout.heights[current];
        }
        self.layout.visible_len = line_count;
        // The splice changes visible-row coordinates. The next bounded layout
        // recomputes the window; geometry comparison ignores this bookkeeping.
        self.layout.precise_rows = PreciseRows::default();
        self.layout.total_height = suffix_top;
        if !self.layout.total_height.is_finite() {
            return false;
        }
        // The caller already shifted cached soft-wrap estimates through
        // [`Self::rebase_after_plain_paragraph`] before attempting this
        // incremental row splice. Shifting them here too would move every
        // later estimate down a second line.
        self.dirty = false;
        #[cfg(feature = "harness-observability")]
        {
            LAYOUT_INCREMENTAL_REBASES.fetch_add(1, Ordering::Relaxed);
        }
        true
    }

    /// Apply a same-line byte delta to visual ranges after the edited line.
    /// The block index has already rebased when this is called.
    pub(crate) fn rebase_after_line(&mut self, line: usize, delta: isize) {
        if delta == 0 {
            return;
        }
        for visual in self.visuals.values_mut() {
            if visual.lines.start <= line {
                continue;
            }
            visual.source_range.start = visual.source_range.start.saturating_add_signed(delta);
            visual.source_range.end = visual.source_range.end.saturating_add_signed(delta);
        }
    }

    /// Shift cached previews/row measurements after a verified prose splice.
    /// No preview's content changed, so its key and measured table height stay.
    pub(super) fn rebase_after_plain_paragraph(
        &mut self,
        edited_rows: std::ops::Range<usize>,
        line_delta: isize,
        byte_delta: isize,
    ) {
        let after = edited_rows.end;
        let shift_line = |line: usize| line.saturating_add_signed(line_delta);
        for visual in self.visuals.values_mut() {
            if visual.lines.start >= after {
                visual.lines.start = shift_line(visual.lines.start);
                visual.lines.end = shift_line(visual.lines.end);
                visual.source_range.start =
                    visual.source_range.start.saturating_add_signed(byte_delta);
                visual.source_range.end = visual.source_range.end.saturating_add_signed(byte_delta);
            }
        }
        let updated_key = |line| {
            if line >= after {
                shift_line(line)
            } else {
                line
            }
        };
        self.last_visual_line = self.last_visual_line.map(updated_key);
        self.last_math_line = self.last_math_line.map(updated_key);
        self.last_inline_image_line = self.last_inline_image_line.map(updated_key);
        self.math_rows = self
            .math_rows
            .drain()
            .map(|(line, value)| (updated_key(line), value))
            .collect();
        self.image_rows = self
            .image_rows
            .drain()
            .map(|(line, value)| (updated_key(line), value))
            .collect();
        let mut dropped_positive = 0usize;
        self.wrap_heights = self
            .wrap_heights
            .drain()
            .filter_map(|(line, value)| {
                if edited_rows.contains(&line) {
                    if value.extra > 0. {
                        dropped_positive += 1;
                    }
                    None
                } else {
                    Some((updated_key(line), value))
                }
            })
            .collect();
        self.positive_wraps = self.positive_wraps.saturating_sub(dropped_positive);
        self.invalidate_layout();
    }

    /// Shift memoized soft-wrap estimates after one newline was inserted into
    /// `block`. Lines inside the edited block may split or change container
    /// shape, so their estimates are dropped; every later line only moves down
    /// by `line_delta` and keeps its estimate. This keeps a structural Enter
    /// from re-wrapping the whole document on the next layout.
    pub(crate) fn rebase_wrap_estimates_for_newline(
        &mut self,
        block: std::ops::Range<usize>,
        line_delta: isize,
    ) {
        if line_delta <= 0 || block.is_empty() {
            return;
        }
        let mut dropped_positive = 0usize;
        self.wrap_heights = self
            .wrap_heights
            .drain()
            .filter_map(|(line, measure)| {
                if line < block.start {
                    Some((line, measure))
                } else if line >= block.end {
                    Some((line.saturating_add_signed(line_delta), measure))
                } else {
                    dropped_positive += usize::from(measure.extra > 0.);
                    None
                }
            })
            .collect();
        self.positive_wraps = self.positive_wraps.saturating_sub(dropped_positive);
        self.invalidate_layout();
    }

    /// Rebase cached visual ranges after one exact same-line edit. This is used
    /// for table cell edits, where the block index and table geometry advance
    /// without reparsing the complete document.
    pub(crate) fn rebase_after_edit(&mut self, edit: Range<usize>, inserted_len: usize) {
        let delta = inserted_len as isize - edit.end.saturating_sub(edit.start) as isize;
        for visual in self.visuals.values_mut() {
            remap_range(&mut visual.source_range, &edit, delta);
        }
    }

    /// Rebase one table row after a cell edit without copying the whole table.
    /// The inline table editor reads this canonical projection instead of
    /// holding a second snapshot, so dropping the cache handle lets
    /// `Arc::make_mut` update the visual in place in the common single-table
    /// case. A shared visual (two identical table blocks) still clones once,
    /// which keeps copy-on-write semantics correct.
    pub(crate) fn rebase_table_row_edit(
        &mut self,
        id: BlockId,
        row: usize,
        edit: Range<usize>,
        inserted_len: usize,
    ) {
        let Some(visual) = self.visuals.get_mut(&id) else {
            return;
        };
        if visual.table.is_none() {
            return;
        }
        let key = visual.key.clone();
        // Temporarily keep the canonical `Arc` unique; reinsert the cache
        // entry below so later `sync_index` calls reuse the new geometry.
        self.tables.remove(&key);
        let table = visual.table.as_mut().expect("checked table");
        Arc::make_mut(table).rebase_row_edit(row, edit, inserted_len);
        visual.table_dirty = true;
        let updated = table.clone();
        // The geometry now belongs to the edited text, but `key` still names
        // the pre-edit source. Mark the entry dirty (O(1), no rehash) so any
        // lookup from a different source reparses instead of reusing it.
        self.tables.insert(
            key,
            CachedTable {
                table: updated,
                dirty: true,
            },
        );
        // The row map only depends on line count and row heights. Painting
        // reads the updated cell ranges directly; row heights are refreshed by
        // the paint pass. Do not invalidate the whole layout per keystroke.
    }

    pub(crate) fn layout(&self) -> &NativeLayout {
        &self.layout
    }

    #[cfg(test)]
    pub(crate) fn visual_for_block(&self, id: BlockId) -> Option<&VisualBlock> {
        self.visuals.get(&id)
    }

    pub(crate) fn table_for_block(&self, id: BlockId) -> Option<Arc<PreviewTable>> {
        self.visuals.get(&id)?.table.clone()
    }

    /// Inline math bitmap or a temporary stand-in to keep the row geometry.
    /// Display and inline formulas share the cache, so a formula already laid
    /// out as a block is reusable.
    pub(crate) fn inline_math(&self, latex: &str) -> Option<&MediaBitmap> {
        let key = math_key(latex);
        self.cache.get(&key).or_else(|| self.placeholders.get(&key))
    }

    pub(crate) fn inline_image(&self, source: &str) -> Option<&MediaBitmap> {
        let key = image_key(source);
        self.cache.get(&key).or_else(|| self.placeholders.get(&key))
    }

    /// Whether every inline media span starting on `line` is already laid out.
    /// The row's base height then contains `max(text, media)`, so a provisional
    /// estimator must not add the media height a second time.
    pub(crate) fn inline_media_resolved(&self, index: &BlockIndex, line: usize) -> bool {
        let Some(block) = index.block_at_line(line) else {
            return false;
        };
        let mut saw_media = false;
        for span in &block.inline_maths {
            if index.line_of_byte(span.source_range.start) != line {
                continue;
            }
            saw_media = true;
            if self.inline_math(&span.latex).is_none() {
                return false;
            }
        }
        for span in &block.inline_images {
            if index.line_of_byte(span.source_range.start) != line {
                continue;
            }
            saw_media = true;
            if self.inline_image(&span.image.destination).is_none() {
                return false;
            }
        }
        saw_media
    }

    /// Innermost visual block that owns a source line. Fence contents remain
    /// owned by the fence because the block index already excludes tables,
    /// images and math inside code.
    pub(crate) fn visual_for_line(&self, index: &BlockIndex, line: usize) -> Option<&VisualBlock> {
        let id = index.block_at_line(line)?.id;
        self.visuals.get(&id)
    }

    pub(crate) fn needs_media_preview(&self) -> bool {
        self.has_inline_math || !self.image_rows.is_empty() || !self.visuals.is_empty()
    }

    pub(crate) fn has_variable_rows(&self) -> bool {
        self.has_headings
            || self.has_table_style_comments
            || !self.visuals.is_empty()
            || !self.math_rows.is_empty()
            || !self.image_rows.is_empty()
            // Exact zero-height entries are kept to pin a measurement, and
            // single-row estimates are memoized as zero extras, so the map
            // being non-empty is not enough: only multi-row estimates or
            // measurements make the row map variable.
            || self.positive_wraps > 0
    }

    pub(crate) fn has_preview_after_line(&self, line: usize) -> bool {
        self.last_math_line.is_some_and(|last| last >= line)
            || self.last_inline_image_line.is_some_and(|last| last >= line)
            || self.last_visual_line.is_some_and(|last| last > line)
    }

    /// Rebuild the row map only when geometry inputs change. Ordinary same-line
    /// typing leaves the cached map intact. This form is used by host/tests
    /// that do not have a text system; unmeasured wrapped lines stay at one
    /// row. The editor uses [`Self::ensure_layout_with_estimates`].
    #[cfg(test)]
    #[expect(
        clippy::too_many_arguments,
        reason = "test-only layout harness mirrors ensure_layout_inner's explicit inputs"
    )]
    pub(crate) fn ensure_layout(
        &mut self,
        index: &BlockIndex,
        line_count: usize,
        visible_len: usize,
        line_at: impl Fn(usize) -> Option<usize>,
        blank_at: impl Fn(usize) -> bool,
        row_height: f32,
        font_size: f32,
        content_width: f32,
        active_visuals: [Option<BlockId>; 2],
        fold_generation: u64,
    ) -> bool {
        self.ensure_layout_inner(
            index,
            line_count,
            visible_len,
            line_at,
            blank_at,
            row_height,
            font_size,
            content_width,
            active_visuals,
            fold_generation,
            None,
            PreciseRows::from(0..visible_len),
            |_, _| 1,
        )
    }

    /// Rebuild the row map with soft-wrap estimates for lines that have not
    /// been measured yet. Estimates are keyed by the same font/size/width as
    /// exact paint feedback, so a key change invalidates both.
    ///
    /// This form estimates every visible row and exists for tests and callers
    /// without a viewport. The editor uses
    /// [`Self::ensure_layout_with_bounded_estimates`] so a key change (open,
    /// resize, marker edit) cannot wrap a whole large document on the UI
    /// thread.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn ensure_layout_with_estimates(
        &mut self,
        index: &BlockIndex,
        line_count: usize,
        visible_len: usize,
        line_at: impl Fn(usize) -> Option<usize>,
        blank_at: impl Fn(usize) -> bool,
        row_height: f32,
        font_size: f32,
        content_width: f32,
        active_visuals: [Option<BlockId>; 2],
        fold_generation: u64,
        font: Option<&Font>,
        estimate_rows: impl Fn(usize) -> usize,
    ) -> bool {
        self.ensure_layout_inner(
            index,
            line_count,
            visible_len,
            line_at,
            blank_at,
            row_height,
            font_size,
            content_width,
            active_visuals,
            fold_generation,
            font,
            PreciseRows::from(0..visible_len),
            |line, _| estimate_rows(line),
        )
    }

    /// Rebuild the row map with real estimates only for `precise_rows` (the
    /// viewport plus a few screens). Every other unmeasured row receives a
    /// cheap upper-bound placeholder that is refined on a later layout when
    /// it enters the window. `estimate_rows(line, precise)` must return the
    /// same result shape for both modes; `precise == false` must not touch the
    /// text system.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn ensure_layout_with_bounded_estimates(
        &mut self,
        index: &BlockIndex,
        line_count: usize,
        visible_len: usize,
        line_at: impl Fn(usize) -> Option<usize>,
        blank_at: impl Fn(usize) -> bool,
        row_height: f32,
        font_size: f32,
        content_width: f32,
        active_visuals: [Option<BlockId>; 2],
        fold_generation: u64,
        font: Option<&Font>,
        precise_rows: impl Into<PreciseRows>,
        estimate_rows: impl Fn(usize, bool) -> usize,
    ) -> bool {
        self.ensure_layout_inner(
            index,
            line_count,
            visible_len,
            line_at,
            blank_at,
            row_height,
            font_size,
            content_width,
            active_visuals,
            fold_generation,
            font,
            precise_rows.into(),
            estimate_rows,
        )
    }

    /// Extra height for one prose row: an exact paint measurement, a memoized
    /// estimate, a real estimate for a row inside the bounded window, or a
    /// cheap provisional upper bound for everything farther away.
    #[allow(clippy::too_many_arguments)]
    fn wrap_extra_for_line(
        &mut self,
        line: usize,
        row: usize,
        wrap_key: u64,
        text_height: f32,
        blank: bool,
        display_math: bool,
        precise_rows: &PreciseRows,
        estimate_rows: &impl Fn(usize, bool) -> usize,
    ) -> f32 {
        let precise = precise_rows.contains(row);
        // Blank and display-math rows paint no prose wrap. Drop any old prose
        // measurement first so a line that just became display math cannot
        // keep its previous extra through the cache fast path.
        if blank || display_math {
            self.remove_wrap_measure(line);
            return 0.;
        }
        let cached = self
            .wrap_heights
            .get(&line)
            .filter(|measure| measure.key == wrap_key)
            .map(|measure| (measure.extra, measure.provisional));
        let refine = cached.is_some_and(|(_, provisional)| provisional && precise);
        if let Some((extra, _)) = cached.filter(|_| !refine) {
            return extra;
        }
        #[cfg(test)]
        if precise {
            self.precise_estimate_calls += 1;
        }
        let rows = estimate_rows(line, precise).max(1);
        let extra = if rows > 1 {
            text_height * (rows as f32 - 1.)
        } else {
            0.
        };
        Self::store_wrap_measure(
            &mut self.wrap_heights,
            &mut self.positive_wraps,
            line,
            WrapMeasure {
                extra,
                exact: false,
                provisional: !precise,
                key: wrap_key,
            },
        );
        extra
    }

    /// Refine only rows that just entered the precise window, adjusting their
    /// height through the lazy delta tree. No row map is reallocated and no
    /// unrelated row is visited. Returns false when the window contains a
    /// visual surface whose geometry needs the full block-flow pass.
    #[allow(clippy::too_many_arguments)]
    fn refine_precise_window(
        &mut self,
        index: &BlockIndex,
        line_count: usize,
        line_at: &impl Fn(usize) -> Option<usize>,
        blank_at: &impl Fn(usize) -> bool,
        row_height: f32,
        font_size: f32,
        precise_rows: &PreciseRows,
        estimate_rows: &impl Fn(usize, bool) -> usize,
    ) -> bool {
        let key = self.layout.wrap_key();
        let mut rows = precise_rows.rows().collect::<Vec<_>>();
        rows.sort_unstable();
        rows.dedup();
        let mut candidates = Vec::new();
        for row in rows {
            let Some(line) = line_at(row).filter(|line| *line < line_count) else {
                continue;
            };
            let Some(cached) = self
                .wrap_heights
                .get(&line)
                .filter(|measure| measure.key == key && measure.provisional)
            else {
                continue;
            };
            if blank_at(line) {
                // A stale prose measurement on a blank row needs the full pass
                // to drop its old flow height.
                return false;
            }
            if index.block_at_line(line).is_some_and(|block| {
                self.visuals.contains_key(&block.id)
                    && !self.layout.active_visuals.contains(&Some(block.id))
            }) {
                return false;
            }
            let Some(layout_row) = self.layout.row_of_line(line) else {
                return false;
            };
            candidates.push((layout_row, line, cached.extra));
        }
        for (row, line, old_extra) in candidates {
            #[cfg(test)]
            {
                self.precise_estimate_calls += 1;
            }
            let text_height = heading_at_line(index, line).map_or(row_height, |level| {
                font_size * prose::heading_scale(level) * prose::HEADING_LINE_RATIO
            });
            let rows = estimate_rows(line, true).max(1);
            let extra = if rows > 1 {
                text_height * (rows as f32 - 1.)
            } else {
                0.
            };
            Self::store_wrap_measure(
                &mut self.wrap_heights,
                &mut self.positive_wraps,
                line,
                WrapMeasure {
                    extra,
                    exact: false,
                    provisional: false,
                    key,
                },
            );
            self.layout.adjust_height(row, extra - old_extra);
        }
        self.layout.precise_rows = precise_rows.clone();
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn ensure_layout_inner(
        &mut self,
        index: &BlockIndex,
        line_count: usize,
        visible_len: usize,
        line_at: impl Fn(usize) -> Option<usize>,
        blank_at: impl Fn(usize) -> bool,
        row_height: f32,
        font_size: f32,
        content_width: f32,
        active_visuals: [Option<BlockId>; 2],
        fold_generation: u64,
        font: Option<&Font>,
        precise_rows: PreciseRows,
        estimate_rows: impl Fn(usize, bool) -> usize,
    ) -> bool {
        let row_height = row_height.max(1.);
        let font_size = font_size.max(1.);
        let content_width = content_width.max(1.);
        let geometry_current = !self.dirty
            && self.layout.active_visuals == active_visuals
            && self.layout.fold_generation == fold_generation
            && self.layout.visible_len == visible_len
            && (self.layout.row_height - row_height).abs() < 0.01
            && self.layout.font.as_ref() == font
            && (self.layout.font_size - font_size).abs() < 0.01
            && (self.layout.content_width - content_width).abs() < 0.01;
        if geometry_current {
            if self.layout.precise_rows == precise_rows {
                return false;
            }
            let key = self.layout.wrap_key();
            let provisional = precise_rows.rows().any(|row| {
                line_at(row).is_some_and(|line| {
                    self.wrap_heights
                        .get(&line)
                        .is_some_and(|measure| measure.key == key && measure.provisional)
                })
            });
            if !provisional {
                // No row in the new window needs the text system. Remember the
                // window so later calls do not rescan it.
                self.layout.precise_rows = precise_rows;
                return false;
            }
            // Scrolling must not rebuild the row map on every frame. Refine
            // once the viewport window has moved by roughly an eighth of its
            // span (at least four rows); caret-only window changes refine now.
            let stride = (precise_rows.viewport.len() / 8).max(4);
            let viewport_moved = precise_rows.viewport != self.layout.precise_rows.viewport;
            if viewport_moved
                && precise_rows
                    .viewport
                    .start
                    .abs_diff(self.layout.precise_rows.viewport.start)
                    < stride
            {
                return false;
            }
            if self.refine_precise_window(
                index,
                line_count,
                &line_at,
                &blank_at,
                row_height,
                font_size,
                &precise_rows,
                &estimate_rows,
            ) {
                return true;
            }
        }

        #[cfg(test)]
        {
            self.full_layout_rebuilds += 1;
        }
        let mut layout = NativeLayout {
            active_visuals,
            fold_generation,
            visible_len,
            row_height,
            font: font.cloned(),
            font_size,
            content_width,
            precise_rows: precise_rows.clone(),
            ..NativeLayout::default()
        };
        let wrap_key = layout.wrap_key();
        if self.layout.wrap_key() != wrap_key {
            // Estimates and exact measurements are only valid for the exact
            // font family, size and text width that produced them.
            self.wrap_heights
                .retain(|_, measure| measure.key == wrap_key);
            self.positive_wraps = self
                .wrap_heights
                .values()
                .filter(|measure| measure.extra > 0.)
                .count();
        }
        if self.layout.active_visuals != active_visuals {
            // Expanded visual lines paint their raw Markdown while collapsed
            // surfaces paint one preview row (plus a caption). Measurements
            // from the other shape do not describe these lines.
            let visual_lines = self
                .visuals
                .values()
                .map(|visual| visual.lines.clone())
                .collect::<Vec<_>>();
            self.wrap_heights
                .retain(|line, _| !visual_lines.iter().any(|range| range.contains(line)));
            self.positive_wraps = self
                .wrap_heights
                .values()
                .filter(|measure| measure.extra > 0.)
                .count();
        }
        let mut skipped_visual = None;
        let mut flow = prose::Flow::default();
        let mut previous_visual = None;
        let mut previous_list_line = None;
        for row in 0..visible_len {
            let Some(line) = line_at(row).filter(|line| *line < line_count) else {
                continue;
            };
            if let Some(block_id) = skipped_visual
                && line
                    < index.block_at_line(line).map_or(0, |block| {
                        if block.id == block_id {
                            block.lines.end
                        } else {
                            0
                        }
                    })
            {
                continue;
            }
            skipped_visual = None;

            let block = index.block_at_line(line);
            // Match the Reader: keep metadata out of the rendered rows unless a
            // caret or selection endpoint is editing its source line.
            if block.is_some_and(|block| {
                block.kind == BlockKind::TableStyleComment
                    && !active_visuals.contains(&Some(block.id))
            }) {
                continue;
            }
            let visual = block.and_then(|block| self.visuals.get(&block.id));
            // Images and tables interrupt the prose flow even when compact
            // Markdown has no blank row around them. Keep this leading outside
            // their measured rows so cell hit testing and scroll geometry agree.
            let current_visual = visual
                .filter(|visual| matches!(visual.kind, VisualKind::Image | VisualKind::Table))
                .map(|visual| visual.block_id);
            let visual_gap = if current_visual != previous_visual {
                prose::PARAGRAPH_GAP_EM
            } else {
                0.
            };
            let previous_list_item = previous_list_line;
            previous_list_line = index
                .kind_at_line(line, |kind| kind == BlockKind::Item)
                .map(|item| item.id);
            match visual {
                Some(visual) if visual.should_collapse(active_visuals) => {
                    if line == visual.lines.start {
                        // Copy what the row needs after the mutable estimate
                        // call below ends the borrow of `self.visuals`.
                        let visual_lines = visual.lines.clone();
                        let visual_block_id = visual.block_id;
                        let has_caption = visual.image_caption().is_some();
                        let height = self
                            .table_row_heights
                            .get(&visual.block_id)
                            .filter(|rows| {
                                visual
                                    .table()
                                    .is_some_and(|table| table.row_count() == rows.len())
                            })
                            .map_or_else(
                                || visual.surface_height(font_size, content_width.max(1.)),
                                |rows| {
                                    rows.top(rows.len())
                                        + visual.table_scroll_strip_height(
                                            font_size,
                                            content_width.max(1.),
                                        )
                                },
                            );
                        let extra = if has_caption {
                            let caption_height = font_size * prose::BODY_LINE_RATIO;
                            self.wrap_extra_for_line(
                                line,
                                row,
                                wrap_key,
                                caption_height,
                                false,
                                false,
                                &precise_rows,
                                &estimate_rows,
                            )
                        } else {
                            0.
                        };
                        let height = height + extra;
                        let lead = flow.lead_with_minimum(None, false, font_size, visual_gap);
                        layout.push_with_lead(line, lead, height);
                        flow.advance(None, false, height);
                        previous_visual = current_visual;
                        if visual_lines.end > visual_lines.start.saturating_add(1) {
                            skipped_visual = Some(visual_block_id);
                        }
                    }
                }
                _ => {
                    let math_height = self
                        .math_rows
                        .get(&line)
                        .into_iter()
                        .flatten()
                        .filter_map(|(latex, display)| {
                            let media = self.inline_math(latex)?;
                            Some(if *display {
                                paragraph_display_math_size(
                                    media,
                                    font_size,
                                    content_width,
                                    MATH_MAX_HEIGHT,
                                )
                                .1 + 8.
                            } else {
                                inline_math_display_size(media, font_size, content_width).1 + 2.
                            })
                        })
                        .fold(0., f32::max);
                    let image_height = self
                        .image_rows
                        .get(&line)
                        .into_iter()
                        .flatten()
                        .filter_map(|(source, width)| {
                            let media = self.inline_image(source)?;
                            Some(
                                inline_image_display_size(
                                    media,
                                    *width,
                                    content_width,
                                    crate::rendering::media_geometry::INLINE_IMAGE_MAX_HEIGHT,
                                )
                                .1 + 4.,
                            )
                        })
                        .fold(0., f32::max);
                    let heading = heading_at_line(index, line);
                    let top_heading = heading.filter(|_| {
                        block.is_some_and(|block| {
                            block.parent.is_none() && line == block.lines.start
                        })
                    });
                    let blank = line + 1 < line_count
                        && block.is_none_or(|block| !block.kind.is_code())
                        && blank_at(line);
                    let text_height = if let Some(level) = heading {
                        font_size * prose::heading_scale(level) * prose::HEADING_LINE_RATIO
                    } else if blank {
                        flow.blank_row_height(font_size)
                    } else {
                        row_height
                    };
                    // Display math paints its own surface; wrapping the raw
                    // TeX source would inflate the row permanently.
                    let display_math = self
                        .math_rows
                        .get(&line)
                        .into_iter()
                        .flatten()
                        .any(|(_, display)| *display);
                    let extra = self.wrap_extra_for_line(
                        line,
                        row,
                        wrap_key,
                        text_height,
                        blank,
                        display_math,
                        &precise_rows,
                        &estimate_rows,
                    );
                    let height = text_height.max(math_height).max(image_height) + extra;
                    let adjacent_items = previous_list_item
                        .zip(previous_list_line)
                        .is_some_and(|(previous, current)| previous != current);
                    let list_gap = if adjacent_items && !blank && top_heading.is_none() {
                        font_size * prose::LIST_GAP_EM
                    } else {
                        0.
                    };
                    let lead = flow
                        .lead_with_minimum(top_heading, blank, font_size, visual_gap)
                        .max(list_gap);
                    layout.push_with_lead(line, lead, height);
                    flow.advance(top_heading, blank, height);
                    if !blank {
                        previous_visual = current_visual;
                    }
                }
            }
        }
        self.layout = layout;
        self.dirty = false;
        true
    }

    /// Resolve rendered blocks only for lines currently entering the viewport.
    /// Misses are retried at a bounded rate after the provider's async notify.
    #[expect(
        clippy::too_many_arguments,
        reason = "media viewport entry point keeps source, resolver, and visible geometry explicit"
    )]
    pub(crate) fn prepare_visible(
        &mut self,
        index: &BlockIndex,
        source_of: impl Fn(Range<usize>) -> String,
        path: Option<&Path>,
        provider: Option<&dyn MediaProvider>,
        lines: &[usize],
        viewport: Range<f32>,
        active_visuals: [Option<BlockId>; 2],
    ) -> bool {
        let mut ids = Vec::new();
        let mut seen = HashSet::new();
        for line in lines {
            let Some(block) = index.block_at_line(*line) else {
                continue;
            };
            if seen.insert(block.id) {
                ids.push(block.id);
            }
        }

        let mut changed = false;
        let mut requests = 0;
        for id in ids.iter().copied() {
            if active_visuals.contains(&Some(id)) {
                continue;
            }
            let Some(visual) = self.visuals.get(&id) else {
                continue;
            };
            if visual.kind == VisualKind::Table {
                let stale = visual.table_dirty
                    || match visual.table.as_ref() {
                        None => true,
                        Some(table) => {
                            table.source_len != visual.source_range.len()
                                // The fast path rewrote this exact geometry
                                // under a pre-edit key. Reparse unless the
                                // entry was since replaced by a clean
                                // projection.
                                || self.tables.get(&visual.key).is_some_and(|entry| {
                                    entry.dirty && Arc::ptr_eq(&entry.table, table)
                                })
                        }
                    };
                if stale {
                    let slice = source_of(visual.source_range.clone());
                    let table = Arc::new(parse_table_preview(&slice));
                    // The fast path never advances `visual.key`, so it may name
                    // the pre-edit source. Key the reparsed geometry from the
                    // text we just parsed; writing it under the stale key would
                    // hand this block's ranges to a byte-identical sibling.
                    let key = table_key(&slice);
                    self.tables
                        .insert(key.clone(), CachedTable::clean(table.clone()));
                    if let Some(visual) = self.visuals.get_mut(&id) {
                        visual.key = key;
                        visual.table = Some(table);
                        visual.table_dirty = false;
                    }
                    self.dirty = true;
                    changed = true;
                }
                continue;
            }
            if visual.media.is_some() || visual.diagram_failed {
                continue;
            }
            let Some(provider) = provider else {
                continue;
            };
            if requests >= MEDIA_REQUESTS_PER_PREPARE {
                break;
            }
            requests += 1;
            let media = match visual.kind {
                VisualKind::Mermaid | VisualKind::PlantUml | VisualKind::Markmap => {
                    match provider.diagram_preview(
                        visual.kind.asset_kind().expect("diagram asset kind"),
                        &visual.key.source,
                        path,
                    ) {
                        super::DiagramPreview::Ready(media) => Some(media),
                        super::DiagramPreview::Pending(footprint) => {
                            if let Some(footprint) = footprint {
                                let next = (footprint.width.max(1.), footprint.height.max(1.));
                                let visual = self.visuals.get_mut(&id).expect("existing diagram");
                                if visual.footprint != Some(next) {
                                    visual.footprint = Some(next);
                                    changed = true;
                                }
                            }
                            None
                        }
                        super::DiagramPreview::Failed => {
                            let visual = self.visuals.get_mut(&id).expect("existing diagram");
                            visual.diagram_failed = true;
                            visual.footprint = None;
                            changed = true;
                            None
                        }
                    }
                }
                VisualKind::Math => provider.display_math(&visual.key.source, path),
                VisualKind::Image => provider.image(&visual.key.source, path).map(image_bitmap),
                VisualKind::Table | VisualKind::Metadata => None,
            };
            if let Some(visual) = self.visuals.get_mut(&id)
                && let Some(media) = media
            {
                visual.footprint = Some((media.width.max(1.), media.height.max(1.)));
                visual.media = Some(media.clone());
                self.placeholders.remove(&visual.key);
                self.cache.insert(visual.key.clone(), media);
                changed = true;
            }
        }

        // Resolve inline formulas on visible lines and cache them with display
        // math. The row geometry grows for fractions and other tall formulas.
        for &id in &ids {
            let Some(block) = index.block(id) else {
                continue;
            };
            let source_window = if block.kind == BlockKind::Table {
                let Some(top) = self.layout.top_of_line(block.lines.start) else {
                    continue;
                };
                let Some(table) = self.visuals.get(&id).and_then(VisualBlock::table) else {
                    continue;
                };
                let Some(last_row) = table.rows.len().checked_sub(1) else {
                    continue;
                };
                let heights = self
                    .table_row_heights(id)
                    .filter(|heights| heights.len() == table.row_count());
                let row_at = |y: f32| {
                    let offset = (y - top).max(0.);
                    heights
                        .map_or_else(
                            || (offset / table_row_height_for(self.layout.font_size)) as usize,
                            |heights| heights.row_at(offset),
                        )
                        .min(last_row)
                };
                let first_line = block.lines.start + table.rows[row_at(viewport.start)].line_offset;
                let last_line = block.lines.start + table.rows[row_at(viewport.end)].line_offset;
                let first_byte = index.line_source_range(first_line).start;
                let end_byte = index.line_source_range(last_line).end;
                first_byte..end_byte
            } else {
                block.source_range.clone()
            };
            let first = block
                .inline_maths
                .partition_point(|span| span.source_range.start < source_window.start);
            let spans = block.inline_maths[first..]
                .iter()
                .take_while(|span| span.source_range.start < source_window.end);
            for span in spans {
                let key = math_key(&span.latex);
                if self.cache.contains_key(&key) {
                    continue;
                }
                let Some(provider) = provider else {
                    continue;
                };
                if requests >= MEDIA_REQUESTS_PER_PREPARE {
                    break;
                }
                requests += 1;
                if let Some(media) = provider.display_math(&span.latex, path) {
                    self.cache.insert(key.clone(), media);
                    self.placeholders.remove(&key);
                    changed = true;
                }
            }
            let first = block
                .inline_images
                .partition_point(|span| span.source_range.start < source_window.start);
            let spans = block.inline_images[first..]
                .iter()
                .take_while(|span| span.source_range.start < source_window.end);
            for span in spans {
                let key = image_key(&span.image.destination);
                if self.cache.contains_key(&key) {
                    continue;
                }
                let Some(provider) = provider else {
                    continue;
                };
                if requests >= MEDIA_REQUESTS_PER_PREPARE {
                    break;
                }
                requests += 1;
                if let Some(image) = provider.image(&span.image.destination, path) {
                    self.cache.insert(key.clone(), image_bitmap(image));
                    self.placeholders.remove(&key);
                    changed = true;
                }
            }
        }

        self.trim_media_cache(active_visuals, &ids);
        if changed {
            self.dirty = true;
        }
        changed
    }

    fn trim_media_cache(&mut self, active_visuals: [Option<BlockId>; 2], visible: &[BlockId]) {
        while self.cache.len() > MEDIA_CACHE_LIMIT {
            let Some(key) = self.cache.keys().next().cloned() else {
                break;
            };
            self.cache.remove(&key);
        }
        // Clean offscreen table geometry is evictable down to the cache limit;
        // only dirty entries (their `dirty` flag is the provenance that must
        // survive) and the tables the viewport or the active editor is reading
        // are pinned. A table visual reads its geometry through
        // `visual.table`, so an eviction must also drop that handle; the next
        // `prepare_visible` then reparses it from source.
        let protected = self
            .visuals
            .values()
            .filter(|visual| {
                visual.kind == VisualKind::Table
                    && (visual.table_dirty
                        || active_visuals.contains(&Some(visual.block_id))
                        || visible.contains(&visual.block_id))
            })
            .map(|visual| visual.key.clone())
            .collect::<HashSet<_>>();
        let mut evicted = HashSet::new();
        while self.tables.len() > MEDIA_CACHE_LIMIT {
            let Some(key) = self
                .tables
                .keys()
                .find(|key| !protected.contains(*key))
                .cloned()
            else {
                break;
            };
            self.tables.remove(&key);
            evicted.insert(key);
        }
        for visual in self.visuals.values_mut() {
            if visual.kind != VisualKind::Table
                && visual.media.is_some()
                && !self.cache.contains_key(&visual.key)
            {
                if let Some(media) = visual.media.take() {
                    visual.footprint = Some((media.width.max(1.), media.height.max(1.)));
                }
                self.dirty = true;
            }
            if visual.kind == VisualKind::Table
                && visual.table.is_some()
                && evicted.contains(&visual.key)
            {
                visual.table = None;
                visual.table_dirty = false;
                self.dirty = true;
            }
        }
    }
}

#[cfg(feature = "harness-observability")]
pub(super) fn harness_layout_incremental_rebases() -> u64 {
    LAYOUT_INCREMENTAL_REBASES.load(Ordering::Relaxed)
}

fn visual_identity(
    block: &super::blocks::Block,
    source: &str,
) -> Option<(VisualKind, VisualKey, String, Option<f32>)> {
    let plain_key = |kind, text: &str| VisualKey {
        kind,
        source: text.to_owned(),
        source_len: text.len(),
        fingerprint: fingerprint(text),
    };
    if block.kind == BlockKind::Metadata {
        return Some((
            VisualKind::Metadata,
            plain_key(VisualKind::Metadata, ""),
            tr!("文档属性", "Document Properties").into(),
            None,
        ));
    }
    match &block.payload {
        BlockPayload::Mermaid {
            source: mermaid, ..
        } => Some((
            VisualKind::Mermaid,
            plain_key(VisualKind::Mermaid, mermaid),
            "Mermaid".into(),
            None,
        )),
        BlockPayload::PlantUml {
            source: plantuml, ..
        } => Some((
            VisualKind::PlantUml,
            plain_key(VisualKind::PlantUml, plantuml),
            "PlantUML".into(),
            None,
        )),
        BlockPayload::Markmap {
            source: markmap, ..
        } => Some((
            VisualKind::Markmap,
            plain_key(VisualKind::Markmap, markmap),
            "Markmap".into(),
            None,
        )),
        BlockPayload::DisplayMath { latex } => Some((
            VisualKind::Math,
            plain_key(VisualKind::Math, latex),
            tr!("公式", "Formula").into(),
            None,
        )),
        BlockPayload::Image { image } => {
            let label = if image.alt.trim().is_empty() {
                tr!("未命名图片", "Untitled image").into()
            } else {
                image.alt.trim().to_owned()
            };
            Some((
                VisualKind::Image,
                plain_key(VisualKind::Image, &image.destination),
                label,
                image.width,
            ))
        }
        BlockPayload::Table { .. } if block.kind == BlockKind::Table => {
            let table_source = source.get(block.source_range.clone()).unwrap_or("");
            Some((
                VisualKind::Table,
                table_key(table_source),
                tr!("表格", "Table").into(),
                None,
            ))
        }
        _ => None,
    }
}

/// Cache key for one table source. Shared by `visual_identity` and by
/// `prepare_visible`, which may learn the current source before a
/// `sync_index` pass and must not file fresh geometry under a stale key.
fn table_key(source: &str) -> VisualKey {
    VisualKey {
        kind: VisualKind::Table,
        // Tables are keyed only by their bounded fingerprint; the text itself
        // is never retained in the key so typing does not clone the table.
        source: String::new(),
        source_len: source.len(),
        fingerprint: fingerprint(source),
    }
}

fn parse_table_preview(source: &str) -> PreviewTable {
    let fallback_columns = source
        .lines()
        .next()
        .map(|line| line.bytes().filter(|byte| *byte == b'|').count().max(2) - 1)
        .unwrap_or(1)
        .max(1);
    let Ok(layout) = crate::tables::find_table(source, 0) else {
        return PreviewTable {
            columns: fallback_columns,
            alignments: vec![CellAlignment::Left; fallback_columns],
            column_units: vec![1.; fallback_columns],
            source_len: source.len(),
            rows: Vec::new(),
        };
    };
    let alignments = (0..layout.columns)
        .map(|column| match layout.alignment(source, column) {
            Some(crate::tables::Alignment::Center) => CellAlignment::Center,
            Some(crate::tables::Alignment::Right) => CellAlignment::Right,
            _ => CellAlignment::Left,
        })
        .collect();
    let rows = layout
        .rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row.kind != crate::tables::RowKind::Delimiter)
        .map(|(line_offset, row)| PreviewRow {
            header: row.kind == crate::tables::RowKind::Header,
            line_offset,
            cells: row
                .cells
                .iter()
                .map(|cell| {
                    (cell.range.start - row.range.start)..(cell.range.end - row.range.start)
                })
                .collect(),
        })
        .collect();
    let mut column_units = vec![1_f32; layout.columns.max(1)];
    let stride = layout
        .data_row_count()
        .div_ceil(prose::TABLE_SAMPLE_ROWS)
        .max(1);
    for (index, row) in layout.rows.iter().enumerate() {
        if row.kind == crate::tables::RowKind::Delimiter
            || !(index <= 2 || index % stride == 0 || index + 1 == layout.rows.len())
        {
            continue;
        }
        for (column, cell) in row.cells.iter().enumerate().take(column_units.len()) {
            let value = &source[cell.range.clone()];
            let value = &value[..value.floor_char_boundary(value.len().min(4096))];
            let markers = super::native_markup::inline_markers(value, |_| false, true);
            let display = super::html_scripts::project_with_hidden(value, markers);
            let text = display
                .as_ref()
                .map_or(value, |projection| projection.display());
            column_units[column] = column_units[column].max(prose::table_cell_units(text));
        }
    }
    PreviewTable {
        columns: layout.columns.max(1),
        alignments,
        column_units,
        source_len: source.len(),
        rows,
    }
}

fn image_key(source: &str) -> VisualKey {
    VisualKey {
        kind: VisualKind::Image,
        source: source.to_owned(),
        source_len: source.len(),
        fingerprint: fingerprint(source),
    }
}

pub(super) fn image_bitmap(image: Arc<gpui::RenderImage>) -> MediaBitmap {
    let size = image.size(0);
    MediaBitmap {
        width: size.width.0.max(1) as f32,
        height: size.height.0.max(1) as f32,
        image,
    }
}

fn math_key(latex: &str) -> VisualKey {
    VisualKey {
        kind: VisualKind::Math,
        source: latex.to_owned(),
        source_len: latex.len(),
        fingerprint: fingerprint(latex),
    }
}

fn transparent_media_bitmap(media: &MediaBitmap) -> MediaBitmap {
    let frame = image::Frame::new(image::RgbaImage::from_pixel(
        1,
        1,
        image::Rgba([0, 0, 0, 0]),
    ));
    MediaBitmap {
        image: Arc::new(gpui::RenderImage::new(
            std::iter::once(frame).collect::<Vec<_>>(),
        )),
        width: media.width.max(1.),
        height: media.height.max(1.),
    }
}

fn fingerprint(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

fn remap_range(range: &mut Range<usize>, edit: &Range<usize>, delta: isize) {
    range.start = remap_position(range.start, edit, delta, false);
    range.end = remap_position(range.end, edit, delta, true);
    if range.end < range.start {
        range.end = range.start;
    }
}

fn remap_position(position: usize, edit: &Range<usize>, delta: isize, is_end: bool) -> usize {
    if position < edit.start || (!is_end && position == edit.start) {
        position
    } else if position >= edit.end {
        position.saturating_add_signed(delta)
    } else {
        edit.start
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor::blocks::BlockIndex;

    fn folded_rows(count: usize) -> impl Fn(usize) -> Option<usize> {
        move |row| (row < count).then_some(row)
    }

    fn bitmap(width: f32, height: f32) -> MediaBitmap {
        MediaBitmap {
            image: Arc::new(gpui::RenderImage::new(Vec::<image::Frame>::new())),
            width,
            height,
        }
    }

    fn native_layout(
        source: &str,
        active_visuals: [Option<BlockId>; 2],
        fold_generation: u64,
    ) -> NativeBlocks {
        let index = BlockIndex::new(source);
        let mut blocks = NativeBlocks::default();
        blocks.sync_index(&index, source);
        let table_lines = index
            .blocks()
            .iter()
            .filter(|block| block.kind == BlockKind::Table)
            .map(|block| block.lines.start)
            .collect::<Vec<_>>();
        blocks.prepare_visible(
            &index,
            |range| source[range].to_owned(),
            None,
            None,
            &table_lines,
            0.0..10_000.0,
            active_visuals,
        );
        let font_size = 15.;
        blocks.ensure_layout(
            &index,
            index.line_count(),
            index.line_count(),
            folded_rows(index.line_count()),
            |line| source[index.line_content_range(line)].trim().is_empty(),
            font_size * prose::BODY_LINE_RATIO,
            font_size,
            600.,
            active_visuals,
            fold_generation,
        );
        blocks
    }

    #[test]
    fn leading_blank_incremental_layout_matches_fresh_layout_with_following_table() {
        let source = "# 标题\n\n前段\n\n正文 **加粗**\n\n| id | note |\n| --- | --- |\n| 1 | a |\n| 2 | b |\n\n尾段\n";
        let target = source.find("正文").expect("paragraph target");
        let line = source[..target]
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count();
        let mut updated = source.to_owned();
        updated.insert(target, '\n');

        let active_visuals = [None, None];
        let mut incremental = native_layout(source, active_visuals, 7);
        assert!(incremental.layout_is_current());
        incremental.rebase_after_plain_paragraph(line..line, 1, 1);
        assert!(incremental.try_rebase_leading_blank_layout(
            line,
            updated.split('\n').count(),
            15. * prose::BODY_LINE_RATIO,
            15.,
            600.,
            active_visuals,
            7,
            true,
        ));
        assert!(!incremental.dirty);

        let fresh = native_layout(&updated, active_visuals, 7);
        assert!(!fresh.dirty);
        assert_eq!(incremental.layout, fresh.layout);
        let table_line = updated[..updated.find("| id |").expect("table target")]
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count();
        assert_eq!(
            incremental.layout.top_of_line(table_line),
            fresh.layout.top_of_line(table_line),
            "rows and tables after the inserted blank must keep exact tops"
        );
    }

    #[test]
    fn leading_blank_incremental_layout_requires_all_proof_inputs() {
        let source = "# 标题\n\n前段\n\n正文 **加粗**\n\n尾段\n";
        let target = source.find("正文").expect("paragraph target");
        let line = source[..target]
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count();
        let mut blocks = native_layout(source, [None, None], 0);
        let before = blocks.layout.clone();

        assert!(!blocks.try_rebase_leading_blank_layout(
            line,
            source.split('\n').count() + 1,
            15. * prose::BODY_LINE_RATIO,
            15.,
            600.,
            [None, None],
            0,
            false,
        ));
        assert_eq!(blocks.layout, before);
        assert!(!blocks.try_rebase_leading_blank_layout(
            line,
            source.split('\n').count() + 1,
            15. * prose::BODY_LINE_RATIO,
            15.,
            600.,
            [Some(999), None],
            0,
            true,
        ));
        assert_eq!(blocks.layout, before);
        assert!(!blocks.try_rebase_leading_blank_layout(
            line,
            source.split('\n').count() + 1,
            15. * prose::BODY_LINE_RATIO,
            15.,
            600.,
            [None, None],
            1,
            true,
        ));
        assert_eq!(blocks.layout, before);
        assert!(!blocks.try_rebase_leading_blank_layout(
            line,
            source.split('\n').count() + 2,
            15. * prose::BODY_LINE_RATIO,
            15.,
            600.,
            [None, None],
            0,
            true,
        ));
        assert_eq!(blocks.layout, before);
        assert!(!blocks.try_rebase_leading_blank_layout(
            usize::MAX,
            source.split('\n').count() + 1,
            15. * prose::BODY_LINE_RATIO,
            15.,
            600.,
            [None, None],
            0,
            true,
        ));
        assert_eq!(blocks.layout, before);
        assert!(!blocks.try_rebase_leading_blank_layout(
            line,
            source.split('\n').count() + 1,
            15. * prose::BODY_LINE_RATIO,
            16.,
            600.,
            [None, None],
            0,
            true,
        ));
        assert_eq!(blocks.layout, before);
        assert!(!blocks.try_rebase_leading_blank_layout(
            line,
            source.split('\n').count() + 1,
            15. * prose::BODY_LINE_RATIO,
            15.,
            601.,
            [None, None],
            0,
            true,
        ));
        assert_eq!(blocks.layout, before);
    }

    fn visual(kind: VisualKind, width: f32, height: f32) -> VisualBlock {
        VisualBlock {
            kind,
            block_id: 0,
            lines: 0..1,
            source_range: 0..1,
            label: String::new(),
            key: VisualKey {
                kind,
                source: String::new(),
                source_len: 0,
                fingerprint: 0,
            },
            image_width: None,
            image_caption: None,
            media: Some(bitmap(width, height)),
            footprint: Some((width, height)),
            diagram_failed: false,
            table: None,
            table_dirty: false,
            table_metadata: table_chrome::Metadata::default(),
        }
    }

    fn image_visual(width: f32, height: f32, image_width: Option<f32>) -> VisualBlock {
        let mut visual = visual(VisualKind::Image, width, height);
        visual.image_width = image_width;
        visual
    }

    #[test]
    fn theme_cache_clear_keeps_the_last_visual_footprint() {
        let mut blocks = NativeBlocks::default();
        let mut visual = visual(VisualKind::Mermaid, 640., 240.);
        visual.label = "flowchart".into();
        let key = visual.key.clone();
        let media = visual.media.clone().expect("test visual media");
        blocks.cache.insert(key, media);
        blocks.visuals.insert(visual.block_id, visual);

        let before = blocks
            .visuals
            .values()
            .next()
            .unwrap()
            .surface_height(16., 700.);
        blocks.clear_document_cache();
        let after_visual = blocks.visuals.values().next().unwrap();
        let after = after_visual.surface_height(16., 700.);

        assert!(after_visual.media().is_none(), "old theme pixels are gone");
        assert!(
            (after - before).abs() < 0.01,
            "the replacement render must keep the exact reserved height: {before} -> {after}"
        );
        assert!(blocks.layout.total_height() == 0., "layout is marked stale");
        assert!(blocks.dirty);

        let latex = r"\frac{a}{b}";
        let key = math_key(latex);
        blocks.cache.insert(key.clone(), bitmap(320., 160.));
        blocks.clear_document_cache();
        let placeholder = blocks
            .inline_math(latex)
            .expect("display math keeps a transparent footprint");
        assert_eq!((placeholder.width, placeholder.height), (320., 160.));
        assert!(blocks.cache.is_empty());
        assert!(blocks.placeholders.contains_key(&key));
    }

    #[test]
    fn theme_switch_replaces_math_placeholders_with_visible_ink() {
        // The three math forms from the MiaoYan Markdown syntax guide.
        let standalone = r"\phi = \frac{1 + \sqrt{5}}{2} \approx 1.618";
        let inline =
            r"Beauty = \lim_{time \to \infty} \frac{inner\_beauty}{outer\_beauty} = constant";
        let attached = r"\sum_{n=1}^{\infty} \frac{element_n}{time^n} = eternal\_beauty";
        let source = format!(
            "古代数学中的美学比例，如黄金分割：\n\n$${standalone}$$\n\n婴宁的美貌可用数学公式表达：\n\n${inline}$\n\n古人云：\"数学之美，在于：\n$${attached}$$\n"
        );
        let index = BlockIndex::new(&source);
        let mut blocks = NativeBlocks::default();
        blocks.sync_index(&index, &source);
        let mut app = gpui::TestAppContext::single();
        let (editor, cx) = app.add_window_view(crate::editor::Editor::new);
        let provider = cx.update(|_, cx| crate::media::new(editor.downgrade(), cx));
        let lines = (0..index.line_count()).collect::<Vec<_>>();
        let prepare = |blocks: &mut NativeBlocks| {
            blocks.prepare_visible(
                &index,
                |range| source[range].to_owned(),
                None,
                Some(provider.as_ref()),
                &lines,
                0.0..600.0,
                [None, None],
            );
        };
        let ink = |blocks: &NativeBlocks, latex: &str| {
            let bitmap = if latex == standalone {
                blocks
                    .visual_for_line(&index, 2)
                    .and_then(VisualBlock::media)
            } else {
                blocks.inline_math(latex)
            }?;
            bitmap
                .image
                .as_bytes(0)?
                .as_chunks::<4>()
                .0
                .iter()
                .find(|pixel| pixel[3] == 255)
                .map(|pixel| pixel[0])
        };
        let formulas = [attached, standalone, inline];
        prepare(&mut blocks);
        cx.run_until_parked();
        prepare(&mut blocks);
        let light_ink = formulas.map(|latex| ink(&blocks, latex).expect("light formula ink"));

        for theme in [
            crate::rendering::AssetTheme::Dark,
            crate::rendering::AssetTheme::Light,
        ] {
            provider.set_theme(theme);
            blocks.clear_document_cache();
            prepare(&mut blocks);
            assert!(formulas.iter().all(|latex| ink(&blocks, latex).is_none()));
            cx.run_until_parked();
            prepare(&mut blocks);
            for (latex, light_ink) in formulas.into_iter().zip(light_ink) {
                let current_ink = ink(&blocks, latex)
                    .unwrap_or_else(|| panic!("{theme:?} formula has no visible ink: {latex}"));
                if theme == crate::rendering::AssetTheme::Dark {
                    assert!(current_ink > light_ink);
                } else {
                    assert_eq!(current_ink, light_ink);
                }
            }
        }
    }

    #[test]
    fn native_media_uses_logical_sizes_without_enlarging_and_math_scales_to_body_em() {
        let math = visual(VisualKind::Math, 320., 160.);
        assert_eq!(math.displayed_media_size(16., 700.).unwrap(), (160., 80.));

        let small_mermaid = visual(VisualKind::Mermaid, 300., 150.);
        assert_eq!(
            small_mermaid.displayed_media_size(16., 700.).unwrap(),
            (300., 150.)
        );
        let tall_mermaid = visual(VisualKind::Mermaid, 760., 2_000.);
        let (_, mermaid_height) = tall_mermaid.displayed_media_size(16., 700.).unwrap();
        assert!((mermaid_height - MERMAID_MAX_HEIGHT).abs() < 0.1);
        let tall_uml = visual(VisualKind::PlantUml, 760., 2_000.);
        let (_, uml_height) = tall_uml.displayed_media_size(16., 700.).unwrap();
        assert!((uml_height - DIAGRAM_MAX_HEIGHT).abs() < 0.1);
        let wide_uml = visual(VisualKind::Markmap, 2_000., 400.);
        let (uml_width, _) = wide_uml.displayed_media_size(16., 700.).unwrap();
        assert!(uml_width <= 700. - PREVIEW_PADDING * 2. + 0.1);

        let inline = bitmap(320., 160.);
        let (inline_width, inline_height) = inline_math_display_size(&inline, 16., 700.);
        assert!(inline_width <= 546. + 0.1);
        assert!(inline_height <= 16. * 3.2 + 0.1);
        assert!((inline_width / inline_height - 2.).abs() < 0.01);
    }

    #[test]
    fn standalone_html_image_is_an_exact_visual_with_its_width() {
        let source = "## 链接与图片\n\n<img src=\"https://miaoyan.app/assets/notes/liaozhai.jpg\" width=\"500\">\n\n更多蒲松龄作品请访问[古典文学网站](https://www.gushiwen.org)。\n";
        let index = BlockIndex::new(source);
        let image_block = index
            .blocks()
            .iter()
            .find(|block| block.kind == BlockKind::Image)
            .expect("HTML image block");
        assert_eq!(
            &source[image_block.source_range.clone()],
            "<img src=\"https://miaoyan.app/assets/notes/liaozhai.jpg\" width=\"500\">\n"
        );
        match &image_block.payload {
            BlockPayload::Image { image } => {
                assert_eq!(
                    image.destination,
                    "https://miaoyan.app/assets/notes/liaozhai.jpg"
                );
                assert_eq!(image.width, Some(500.0));
            }
            other => panic!("unexpected payload {other:?}"),
        }

        let mut blocks = NativeBlocks::default();
        blocks.sync_index(&index, source);
        assert!(blocks.visual_for_block(image_block.id).is_some());
    }

    #[test]
    fn html_image_width_is_respected_and_bounded_by_the_writing_column() {
        let wide = image_visual(1_000., 500., Some(500.));
        assert_eq!(wide.displayed_media_size(16., 700.).unwrap(), (500., 250.));
        assert_eq!(wide.displayed_media_size(16., 320.).unwrap(), (320., 160.));

        let small = image_visual(200., 100., Some(500.));
        assert_eq!(small.displayed_media_size(16., 700.).unwrap(), (500., 250.));

        let unbounded = image_visual(1_000., 500., None);
        assert_eq!(
            unbounded.displayed_media_size(16., 700.).unwrap(),
            (700., 350.)
        );
    }

    #[test]
    fn diagram_provider_receives_the_semantic_asset_kind() {
        #[derive(Default)]
        struct Provider {
            requested: std::cell::RefCell<Vec<AssetKind>>,
        }
        impl MediaProvider for Provider {
            fn diagram(
                &self,
                kind: AssetKind,
                _source: &str,
                _document_path: Option<&Path>,
            ) -> Option<MediaBitmap> {
                self.requested.borrow_mut().push(kind);
                Some(bitmap(200., 100.))
            }
        }

        let source = "```plantuml\n@startuml\nA --> B\n@enduml\n```\n";
        let index = BlockIndex::new(source);
        let mut blocks = NativeBlocks::default();
        blocks.sync_index(&index, source);
        let provider = Provider::default();
        assert!(blocks.prepare_visible(
            &index,
            |range| source[range].to_owned(),
            None,
            Some(&provider),
            &[0],
            0.0..440.0,
            [None, None],
        ));
        assert_eq!(
            provider.requested.borrow().as_slice(),
            &[AssetKind::PlantUml]
        );
        assert!(
            index
                .block_at_line(0)
                .and_then(|block| blocks.visual_for_block(block.id))
                .and_then(VisualBlock::media)
                .is_some()
        );
    }

    #[test]
    fn visual_blocks_collapse_and_expand_without_changing_source() {
        let source = "intro\n\n```mermaid\ngraph TD; A-->B\n```\n\n![img](a.png)\n\n$$\nx^2\n$$\n";
        let index = BlockIndex::new(source);
        let mut blocks = NativeBlocks::default();
        blocks.sync_index(&index, source);
        assert_eq!(blocks.visuals.len(), 3);

        let rows = folded_rows(index.line_count());
        blocks.ensure_layout(
            &index,
            index.line_count(),
            index.line_count(),
            &rows,
            |line| source[index.line_content_range(line)].trim().is_empty(),
            20.,
            15.,
            700.,
            [None, None],
            0,
        );
        assert_eq!(blocks.layout.line_at(2), Some(2));
        assert_eq!(blocks.layout.line_at(3), Some(5));
        assert_eq!(blocks.layout.line_at(4), Some(6));
        assert_eq!(blocks.layout.line_at(5), Some(7));
        assert_eq!(blocks.layout.line_at(6), Some(8));
        assert_eq!(blocks.layout.line_at(7), Some(11));
        assert!(blocks.layout.height(2) >= MIN_PREVIEW_HEIGHT);

        let mermaid = index.block_at_line(3).unwrap().id;
        blocks.ensure_layout(
            &index,
            index.line_count(),
            index.line_count(),
            &rows,
            |line| source[index.line_content_range(line)].trim().is_empty(),
            20.,
            15.,
            700.,
            [Some(mermaid), None],
            0,
        );
        for line in 2..5 {
            assert!(
                blocks.layout.row_of_line(line).is_some(),
                "active Mermaid source line {line} must remain editable"
            );
        }
        assert_eq!(
            &source[index.block_at_line(3).unwrap().source_range.clone()],
            "```mermaid\ngraph TD; A-->B\n```\n"
        );
    }

    #[test]
    fn rich_prose_keeps_paragraph_margins_and_clickable_blank_rows() {
        let source = "## 需求\n正文\n\n## 分析\n\n另一段\n仍是同一段\n\n下一段";
        let index = BlockIndex::new(source);
        let mut blocks = NativeBlocks::default();
        blocks.sync_index(&index, source);
        assert!(
            blocks.has_variable_rows(),
            "prose alone can need variable heights"
        );
        let font_size = 15.;
        let lines = index.line_count();
        blocks.ensure_layout(
            &index,
            lines,
            lines,
            folded_rows(lines),
            |line| source[index.line_content_range(line)].trim().is_empty(),
            font_size * prose::BODY_LINE_RATIO,
            font_size,
            600.,
            [None, None],
            0,
        );
        let layout = blocks.layout();
        assert_eq!(layout.row_count(), lines);
        let gap = |from, to| layout.top(to) - layout.top(from) - layout.height(from);
        let near = |got: f32, expected: f32| assert!((got - expected).abs() < 0.01);
        near(layout.height(0), 29.61); // H2 at 15 px shares the Reader's size and line height.
        near(gap(0, 1), 8.46);
        near(gap(1, 3), 29.61);
        near(gap(3, 5), 8.46);
        near(gap(5, 6), 0.);
        near(gap(6, 8), 17.25);
        assert_eq!(layout.line_at_y(layout.top(4) + 2.), Some(4));
    }

    #[test]
    fn table_preview_is_aligned_without_adding_rows_to_the_source() {
        let source = "| name | score |\n| :--- | ---: |\n| Ada | 10 |\n| Lin | 9 |\n";
        let table = parse_table_preview(source);
        assert_eq!(table.columns, 2);
        assert_eq!(
            table.alignments,
            vec![CellAlignment::Left, CellAlignment::Right]
        );
        let cells = |row: usize| {
            let line = source.split('\n').nth(table.rows[row].line_offset).unwrap();
            let line = line.strip_suffix('\r').unwrap_or(line);
            table.rows[row]
                .cells
                .iter()
                .map(|range| &line[range.clone()])
                .collect::<Vec<_>>()
        };
        assert!(table.rows[0].header);
        assert_eq!(cells(0), vec!["name", "score"]);
        assert_eq!(cells(2), vec!["Lin", "9"]);
    }

    #[test]
    fn table_preview_keeps_crlf_outside_cells_and_escaped_pipes_intact() {
        let source = "| name | note |\r\n| --- | --- |\r\n| Ada | a\\|b |\r\n";
        let table = parse_table_preview(source);
        assert_eq!(table.row_count(), 2);
        let note = table.cell(1, 1).unwrap();
        let line = source
            .split('\n')
            .nth(table.rows[1].line_offset)
            .unwrap()
            .strip_suffix('\r')
            .unwrap();
        assert_eq!(&line[note.clone()], "a\\|b");
    }

    #[test]
    fn table_cell_rebase_touches_only_the_active_row() {
        let source = "| A | B |\n| --- | --- |\n| one | two |\n| three | four |\n";
        let mut table = parse_table_preview(source);
        let row_two = table.rows[2].cells.clone();
        let row_zero = table.rows[0].cells.clone();
        table.rebase_row_edit(1, 3..3, 2);
        assert_eq!(table.rows[0].cells, row_zero);
        assert_eq!(table.rows[2].cells, row_two);
        assert_ne!(table.rows[1].cells, row_two);
        assert_eq!(table.rows[1].cells[0].start, 2);
        assert_eq!(table.rows[1].cells[0].end, 7);
    }

    fn table_block_ids(index: &BlockIndex) -> Vec<BlockId> {
        index
            .blocks()
            .iter()
            .filter(|block| block.kind == BlockKind::Table)
            .map(|block| block.id)
            .collect()
    }

    fn table_start_line(index: &BlockIndex, id: BlockId) -> usize {
        index
            .blocks()
            .iter()
            .find(|block| block.id == id)
            .expect("table block")
            .lines
            .start
    }

    fn prepare_tables(blocks: &mut NativeBlocks, index: &BlockIndex, source: &str) {
        let lines = table_block_ids(index)
            .into_iter()
            .map(|id| table_start_line(index, id))
            .collect::<Vec<_>>();
        blocks.prepare_visible(
            index,
            |range| source[range].to_owned(),
            None,
            None,
            &lines,
            0.0..480.0,
            [None, None],
        );
    }

    /// Asserts the cached geometry is byte-ranged exactly like a fresh parse
    /// of the block's current source.
    fn assert_table_matches_fresh(
        blocks: &NativeBlocks,
        id: BlockId,
        index: &BlockIndex,
        source: &str,
    ) {
        let block = index
            .blocks()
            .iter()
            .find(|block| block.id == id)
            .expect("table block");
        let fresh = parse_table_preview(&source[block.source_range.clone()]);
        let cached = blocks
            .visual_for_block(id)
            .and_then(VisualBlock::table)
            .expect("cached table geometry");
        assert_eq!(cached.source_len, fresh.source_len);
        assert_eq!(cached.columns, fresh.columns);
        assert_eq!(cached.alignments, fresh.alignments);
        assert_eq!(cached.rows, fresh.rows);
    }

    /// Start of the cell's absolute document range and its end byte, which is
    /// where a fast-path insertion at the cell tail begins.
    fn cell_insertion_point(
        blocks: &NativeBlocks,
        id: BlockId,
        row: usize,
        column: usize,
        index: &BlockIndex,
    ) -> (usize, usize) {
        let table = blocks.table_for_block(id).expect("parsed table");
        let line_start = index
            .line_source_range(table_start_line(index, id) + table.rows[row].line_offset)
            .start;
        let cell = table.cell(row, column).expect("cell");
        (line_start, line_start + cell.end)
    }

    /// Mirrors the editor's table cell fast path: rebase visual ranges and the
    /// cached row geometry in place, without rebuilding the block index.
    fn fast_path_edit(
        blocks: &mut NativeBlocks,
        id: BlockId,
        row: usize,
        line_start: usize,
        edit: Range<usize>,
        inserted_len: usize,
    ) {
        blocks.rebase_after_edit(edit.clone(), inserted_len);
        blocks.rebase_table_row_edit(
            id,
            row,
            (edit.start - line_start)..(edit.end - line_start),
            inserted_len,
        );
    }

    #[test]
    fn table_fast_path_geometry_is_reparsed_after_undo_and_keeps_columns() {
        let original = "| a | b |\n| --- | --- |\n| one | two |\n";
        let index = BlockIndex::new(original);
        let id = table_block_ids(&index)[0];
        let mut blocks = NativeBlocks::default();
        blocks.sync_index(&index, original);
        prepare_tables(&mut blocks, &index, original);
        assert_eq!(blocks.table_for_block(id).expect("table").columns, 2);

        // Type one ordinary character at the end of cell (0, 0).
        let (line_start, insert_at) = cell_insertion_point(&blocks, id, 0, 0, &index);
        fast_path_edit(&mut blocks, id, 0, line_start, insert_at..insert_at, 1);
        let edited = format!("{}Z{}", &original[..insert_at], &original[insert_at..]);
        assert_eq!(edited.matches('|').count(), original.matches('|').count());
        assert_eq!(blocks.table_for_block(id).expect("table").columns, 2);

        // Escape leaves the editor without syncing. One undo restores the
        // original text, whose fingerprint still names the rewritten geometry,
        // so `sync_index` must reject that cache entry and reparse.
        blocks.sync_index(&index, original);
        assert_table_matches_fresh(&blocks, id, &index, original);

        // Type and backspace again at a cell tail: the column structure must
        // stay intact. This is the path that could otherwise escape the real
        // `|` delimiter through `normalize_cell_input`.
        let (line_start, insert_at) = cell_insertion_point(&blocks, id, 1, 0, &index);
        fast_path_edit(&mut blocks, id, 1, line_start, insert_at..insert_at, 1);
        let inserted = format!("{}Z{}", &original[..insert_at], &original[insert_at..]);
        assert_eq!(inserted.matches('|').count(), original.matches('|').count());
        assert_eq!(blocks.table_for_block(id).expect("table").columns, 2);

        fast_path_edit(&mut blocks, id, 1, line_start, insert_at..insert_at + 1, 0);
        let after_backspace = format!("{}{}", &inserted[..insert_at], &inserted[insert_at + 1..]);
        assert_eq!(after_backspace, original);
        assert_eq!(
            after_backspace.matches('|').count(),
            original.matches('|').count()
        );
        assert_eq!(blocks.table_for_block(id).expect("table").columns, 2);
        assert_table_matches_fresh(&blocks, id, &index, original);
    }

    #[test]
    fn byte_identical_sibling_table_is_reparsed_after_a_cell_fast_path_edit() {
        let table = "| a | b |\n| --- | --- |\n| one | two |\n";
        let original = format!("{table}\n{table}");
        let index = BlockIndex::new(&original);
        let ids = table_block_ids(&index);
        assert_eq!(ids.len(), 2);
        let (t1, t2) = (ids[0], ids[1]);
        let mut blocks = NativeBlocks::default();
        blocks.sync_index(&index, &original);
        prepare_tables(&mut blocks, &index, &original);
        assert_eq!(
            blocks.visual_for_block(t1).expect("t1").key,
            blocks.visual_for_block(t2).expect("t2").key,
            "the fixture must produce byte-identical table cache keys"
        );

        // Edit T1 through the fast path; the cache entry keeps the pre-edit
        // key even though its geometry now belongs to the edited source.
        let (line_start, insert_at) = cell_insertion_point(&blocks, t1, 0, 0, &index);
        fast_path_edit(&mut blocks, t1, 0, line_start, insert_at..insert_at, 1);
        let edited = format!("{}Z{}", &original[..insert_at], &original[insert_at..]);
        assert_eq!(edited.matches('|').count(), original.matches('|').count());

        // Any rebuild re-indexes the edited document. T2 still uses the
        // pre-edit key, so it must never inherit T1's rewritten cell ranges.
        let rebuilt = BlockIndex::new(&edited);
        let rebuilt_ids = table_block_ids(&rebuilt);
        blocks.sync_index(&rebuilt, &edited);
        assert_table_matches_fresh(&blocks, rebuilt_ids[1], &rebuilt, &edited);

        // Editing T2 afterwards keeps the source column count unchanged.
        let (line_start, insert_at) = cell_insertion_point(&blocks, rebuilt_ids[1], 0, 0, &rebuilt);
        fast_path_edit(
            &mut blocks,
            rebuilt_ids[1],
            0,
            line_start,
            insert_at..insert_at,
            1,
        );
        let edited_twice = format!("{}Z{}", &edited[..insert_at], &edited[insert_at..]);
        assert_eq!(
            edited_twice.matches('|').count(),
            original.matches('|').count()
        );
        assert_eq!(
            blocks
                .table_for_block(rebuilt_ids[1])
                .expect("t2 table")
                .columns,
            2
        );
    }

    /// Residual H1 ordering: two fast-path cell edits whose byte deltas
    /// cancel. The second rewrite leaves the dirty geometry under the
    /// *original* key with the original length, so a pure `source_len` guard
    /// cannot distinguish it from a fresh parse. `sync_index` must still
    /// reject it, including for a byte-identical sibling sharing the key.
    #[test]
    fn table_fast_path_net_zero_undo_restores_fresh_geometry_for_siblings() {
        let table = "| a | b |\n| --- | --- |\n| one | two |\n";
        let original = format!("{table}\n{table}");
        let index = BlockIndex::new(&original);
        let ids = table_block_ids(&index);
        assert_eq!(ids.len(), 2);
        let (t1, t2) = (ids[0], ids[1]);
        let mut blocks = NativeBlocks::default();
        blocks.sync_index(&index, &original);
        prepare_tables(&mut blocks, &index, &original);

        // Insert in T1's header cell, then delete at the tail of its last
        // cell. Both are fast-path edits, so the visual keeps its original key
        // while its geometry is rewritten twice.
        let (line_start, at) = cell_insertion_point(&blocks, t1, 0, 0, &index);
        fast_path_edit(&mut blocks, t1, 0, line_start, at..at, 1);
        let after_insert = format!("{}Z{}", &original[..at], &original[at..]);
        let insert_index = BlockIndex::new(&after_insert);
        let (line_start, at) = cell_insertion_point(&blocks, t1, 1, 1, &insert_index);
        fast_path_edit(&mut blocks, t1, 1, line_start, at - 1..at, 0);
        let current = format!("{}{}", &after_insert[..at - 1], &after_insert[at..]);
        assert_eq!(current.len(), original.len());
        assert_ne!(current, original);

        // Escape does not rebuild. Undo 1 returns the insert-only text (a
        // different key); undo 2 returns the original text whose key names the
        // dirty entry. Both siblings must project fresh ranges, not the
        // rewritten geometry.
        blocks.sync_index(&insert_index, &after_insert);
        blocks.sync_index(&index, &original);
        assert_table_matches_fresh(&blocks, t1, &index, &original);
        assert_table_matches_fresh(&blocks, t2, &index, &original);

        // A further tail insertion and Backspace must keep the real `|`
        // delimiters and the column count intact.
        let (line_start, at) = cell_insertion_point(&blocks, t1, 0, 0, &index);
        fast_path_edit(&mut blocks, t1, 0, line_start, at..at, 1);
        let typed = format!("{}Z{}", &original[..at], &original[at..]);
        assert_eq!(typed.matches('|').count(), original.matches('|').count());
        assert_eq!(blocks.table_for_block(t1).expect("t1").columns, 2);
        fast_path_edit(&mut blocks, t1, 0, line_start, at..at + 1, 0);
        assert_eq!(blocks.table_for_block(t1).expect("t1").columns, 2);
        assert_table_matches_fresh(&blocks, t1, &index, &original);
    }

    /// Escape does not run `sync_index`. A dirty table seen later by
    /// `prepare_visible` must reparse the current source and re-key the visual
    /// from it, so the fresh geometry is not filed under the stale key where a
    /// byte-identical sibling would pick it up.
    #[test]
    fn table_fast_path_net_zero_prepare_rekeys_without_polluting_sibling() {
        let table = "| a | b |\n| --- | --- |\n| one | two |\n";
        let original = format!("{table}\n{table}");
        let index = BlockIndex::new(&original);
        let ids = table_block_ids(&index);
        assert_eq!(ids.len(), 2);
        let (t1, t2) = (ids[0], ids[1]);
        let mut blocks = NativeBlocks::default();
        blocks.sync_index(&index, &original);
        prepare_tables(&mut blocks, &index, &original);

        let (line_start, at) = cell_insertion_point(&blocks, t1, 0, 0, &index);
        fast_path_edit(&mut blocks, t1, 0, line_start, at..at, 1);
        let after_insert = format!("{}Z{}", &original[..at], &original[at..]);
        let insert_index = BlockIndex::new(&after_insert);
        let (line_start, at) = cell_insertion_point(&blocks, t1, 1, 1, &insert_index);
        fast_path_edit(&mut blocks, t1, 1, line_start, at - 1..at, 0);
        let current = format!("{}{}", &after_insert[..at - 1], &after_insert[at..]);
        let current_index = BlockIndex::new(&current);

        // Simulate Escape plus the next viewport pass. The edited table is
        // reparsed and re-keyed; the untouched sibling keeps its own geometry
        // instead of inheriting the rewritten entry.
        prepare_tables(&mut blocks, &current_index, &current);
        assert_table_matches_fresh(&blocks, t1, &current_index, &current);
        assert_table_matches_fresh(&blocks, t2, &current_index, &current);
        assert_ne!(
            blocks.visual_for_block(t1).expect("t1").key,
            blocks.visual_for_block(t2).expect("t2").key,
            "the re-keyed table must not share the sibling's cache key"
        );
    }

    /// Document-order sibling: an unresolved byte-identical table is visited
    /// before the dirty visual that shares its key. Parsing the sibling writes
    /// a clean entry under that key; the dirty visual's per-visual provenance
    /// must still force its own reparse and rekey.
    #[test]
    fn prepare_parses_unresolved_sibling_first_and_still_rekeys_the_dirty_visual() {
        let table = "| a | b |\n| --- | --- |\n| one | two |\n";
        let original = format!("{table}\n{table}");
        let index = BlockIndex::new(&original);
        let ids = table_block_ids(&index);
        assert_eq!(ids.len(), 2);
        // `unresolved` comes first in the document and is never prepared until
        // after the dirty edit, so `prepare_visible` sees it first.
        let (unresolved, dirty) = (ids[0], ids[1]);
        let mut blocks = NativeBlocks::default();
        blocks.sync_index(&index, &original);

        let dirty_line = table_start_line(&index, dirty);
        blocks.prepare_visible(
            &index,
            |range| original[range].to_owned(),
            None,
            None,
            &[dirty_line],
            0.0..480.0,
            [None, None],
        );
        assert!(blocks.table_for_block(dirty).is_some());
        assert!(blocks.table_for_block(unresolved).is_none());

        // Net-zero fast edits keep `visual.key` at the pre-edit key (which is
        // also the sibling's key) while the geometry is rewritten twice.
        let (line_start, at) = cell_insertion_point(&blocks, dirty, 0, 0, &index);
        fast_path_edit(&mut blocks, dirty, 0, line_start, at..at, 1);
        let after_insert = format!("{}Z{}", &original[..at], &original[at..]);
        let insert_index = BlockIndex::new(&after_insert);
        let (line_start, at) = cell_insertion_point(&blocks, dirty, 1, 1, &insert_index);
        fast_path_edit(&mut blocks, dirty, 1, line_start, at - 1..at, 0);
        let current = format!("{}{}", &after_insert[..at - 1], &after_insert[at..]);
        assert_eq!(current.len(), original.len());
        assert_ne!(current, original);
        assert!(
            blocks
                .visual_for_block(dirty)
                .expect("dirty visual")
                .table_dirty
        );
        let current_index = BlockIndex::new(&current);
        assert_eq!(table_block_ids(&current_index), ids);

        // `prepare_tables` visits the unresolved sibling first, inserts a clean
        // entry under the shared key, and only then reaches the dirty visual.
        prepare_tables(&mut blocks, &current_index, &current);
        assert_table_matches_fresh(&blocks, unresolved, &current_index, &current);
        assert_table_matches_fresh(&blocks, dirty, &current_index, &current);
        assert_ne!(
            blocks.visual_for_block(unresolved).expect("sibling").key,
            blocks.visual_for_block(dirty).expect("dirty").key,
            "the dirty visual must rekey away from the sibling's shared key"
        );
        assert!(
            !blocks
                .visual_for_block(dirty)
                .expect("dirty visual")
                .table_dirty,
            "the reparse clears the per-visual provenance"
        );
    }

    #[test]
    fn trim_evicts_clean_offscreen_tables_but_keeps_dirty_and_visible_geometry() {
        let count = MEDIA_CACHE_LIMIT + 4;
        let mut source = String::new();
        for index in 0..count {
            source.push_str(&format!(
                "| h{index} | b |\n| --- | --- |\n| one | two |\n\n"
            ));
        }
        let index = BlockIndex::new(&source);
        let ids = table_block_ids(&index);
        assert_eq!(ids.len(), count);
        let mut blocks = NativeBlocks::default();
        blocks.sync_index(&index, &source);
        prepare_tables(&mut blocks, &index, &source);
        assert_eq!(blocks.tables.len(), count);
        assert!(ids.iter().all(|id| blocks.table_for_block(*id).is_some()));

        // The last table is offscreen but dirty through the fast path.
        let dirty = *ids.last().expect("last table");
        let (line_start, at) = cell_insertion_point(&blocks, dirty, 0, 0, &index);
        fast_path_edit(&mut blocks, dirty, 0, line_start, at..at, 1);
        let current = format!("{}Z{}", &source[..at], &source[at..]);
        let current_index = BlockIndex::new(&current);
        assert!(blocks.visual_for_block(dirty).expect("dirty").table_dirty);

        // Prepare only the first ten tables. Trim must drop clean offscreen
        // geometry down to the limit instead of pinning every parsed table.
        let visible = ids[..10].to_vec();
        let visible_lines = visible
            .iter()
            .map(|id| table_start_line(&current_index, *id))
            .collect::<Vec<_>>();
        blocks.prepare_visible(
            &current_index,
            |range| current[range].to_owned(),
            None,
            None,
            &visible_lines,
            0.0..480.0,
            [None, None],
        );
        assert_eq!(blocks.tables.len(), MEDIA_CACHE_LIMIT);
        assert_eq!(
            ids.iter()
                .filter(|id| blocks.table_for_block(**id).is_none())
                .count(),
            count - MEDIA_CACHE_LIMIT,
            "clean offscreen tables are evicted and their handles dropped"
        );
        let dirty_visual = blocks.visual_for_block(dirty).expect("dirty visual");
        assert!(dirty_visual.table.is_some(), "dirty geometry is pinned");
        assert!(dirty_visual.table_dirty);
        assert!(
            visible
                .iter()
                .all(|id| blocks.table_for_block(*id).is_some()),
            "visible tables are pinned"
        );

        // Evicted geometry reparses exactly from the current source.
        let evicted = ids
            .iter()
            .copied()
            .find(|id| blocks.table_for_block(*id).is_none())
            .expect("an evicted offscreen table");
        let line = table_start_line(&current_index, evicted);
        blocks.prepare_visible(
            &current_index,
            |range| current[range].to_owned(),
            None,
            None,
            &[line],
            0.0..480.0,
            [None, None],
        );
        assert_table_matches_fresh(&blocks, evicted, &current_index, &current);
        assert!(blocks.tables.len() <= MEDIA_CACHE_LIMIT);
    }

    #[test]
    fn clear_document_cache_drops_only_dirty_table_geometry() {
        let table_a = "| a | b |\n| --- | --- |\n| one | two |\n";
        let table_b = "| c | d |\n| --- | --- |\n| three | four |\n";
        let source = format!("{table_a}\n{table_b}");
        let index = BlockIndex::new(&source);
        let ids = table_block_ids(&index);
        assert_eq!(ids.len(), 2);
        let (dirty, clean) = (ids[0], ids[1]);
        let mut blocks = NativeBlocks::default();
        blocks.sync_index(&index, &source);
        prepare_tables(&mut blocks, &index, &source);

        let (line_start, at) = cell_insertion_point(&blocks, dirty, 0, 0, &index);
        fast_path_edit(&mut blocks, dirty, 0, line_start, at..at, 1);
        assert!(blocks.visual_for_block(dirty).expect("dirty").table_dirty);

        blocks.clear_document_cache();
        assert!(blocks.tables.is_empty());
        let dirty_visual = blocks.visual_for_block(dirty).expect("dirty visual");
        assert!(
            dirty_visual.table.is_none(),
            "dirty geometry is dropped so the next projection reparses"
        );
        assert!(!dirty_visual.table_dirty);
        assert!(
            blocks
                .visual_for_block(clean)
                .expect("clean visual")
                .table
                .is_some(),
            "clean geometry keeps its handle"
        );
    }

    #[test]
    fn large_table_media_preparation_uses_wrapped_row_positions() {
        struct Provider;
        impl MediaProvider for Provider {
            fn display_math(&self, _: &str, _: Option<&Path>) -> Option<MediaBitmap> {
                Some(bitmap(34., 18.))
            }

            fn image(&self, _: &str, _: Option<&Path>) -> Option<Arc<gpui::RenderImage>> {
                Some(bitmap(34., 18.).image)
            }
        }

        let mut source = String::from("| ID | Note |\n| --- | --- |\n");
        for row in 1..100 {
            if row == 60 {
                source.push_str("| 60 | $a+b$ ![diagram](visible.png) |\n");
            } else {
                source.push_str(&format!("| {row} | filler |\n"));
            }
        }
        let index = BlockIndex::new(&source);
        let mut blocks = NativeBlocks::default();
        blocks.sync_index(&index, &source);
        let table_id = index.block_at_line(0).unwrap().id;
        let ensure_layout = |blocks: &mut NativeBlocks| {
            blocks.ensure_layout(
                &index,
                index.line_count(),
                index.line_count(),
                folded_rows(index.line_count()),
                |line| source[index.line_content_range(line)].trim().is_empty(),
                20.,
                15.,
                700.,
                [None, None],
                0,
            );
        };
        let prepare = |blocks: &mut NativeBlocks, range: Range<f32>| {
            blocks.prepare_visible(
                &index,
                |range| source[range].to_owned(),
                None,
                Some(&Provider),
                &[0],
                range,
                [None, None],
            )
        };
        ensure_layout(&mut blocks);
        prepare(&mut blocks, 0.0..300.0);
        assert!(blocks.inline_math("a+b").is_none());
        assert!(blocks.inline_image("visible.png").is_none());

        blocks.set_table_row_heights(
            table_id,
            100,
            table_row_height_for(15.),
            (0..60).map(|row| (row, 66.)).collect(),
        );
        ensure_layout(&mut blocks);
        let visible = blocks.layout().top_of_line(0).unwrap() + 60. * 66.;
        assert!(prepare(&mut blocks, (visible + 1.)..(visible + 12.)));
        assert!(blocks.inline_math("a+b").is_some());
        assert!(blocks.inline_image("visible.png").is_some());
    }

    #[test]
    fn large_table_geometry_is_one_document_row_not_one_row_per_cell() {
        let mut source = String::from("| id | note |\n| --- | --- |\n");
        for row in 0..4_000 {
            source.push_str(&format!("| {row} | large table |\n"));
        }
        source.push_str("\nafter\n");
        let index = BlockIndex::new(&source);
        let mut blocks = NativeBlocks::default();
        blocks.sync_index(&index, &source);
        blocks.prepare_visible(
            &index,
            |range| source[range].to_owned(),
            None,
            None,
            &[0],
            0.0..440.0,
            [None, None],
        );
        blocks.ensure_layout(
            &index,
            index.line_count(),
            index.line_count(),
            folded_rows(index.line_count()),
            |line| source[index.line_content_range(line)].trim().is_empty(),
            20.,
            15.,
            700.,
            [None, None],
            0,
        );
        let table_line = index.block_at_line(0).unwrap().lines.start;
        assert!(blocks.layout.total_height() > 100_000.);
        assert_eq!(blocks.layout.row_of_line(table_line), Some(0));
        assert_eq!(blocks.layout.row_of_line(table_line + 1), None);
        assert_eq!(blocks.layout.row_count(), 4);
    }

    fn timing_budget(strict_ms: u64) -> std::time::Duration {
        // Mirror the editor tests: strict only for a serial release run. The
        // default parallel `cargo test --release` suite can pause a one-shot
        // sample on a shared runner without a real regression.
        let serial = std::env::var("RUST_TEST_THREADS").is_ok_and(|value| value.trim() == "1")
            || std::env::args().any(|arg| arg == "--test-threads=1");
        let strict = !cfg!(debug_assertions) && serial;
        let millis = if strict {
            strict_ms
        } else {
            (strict_ms.saturating_mul(4)).max(200)
        };
        std::time::Duration::from_millis(millis)
    }

    fn layout_with_heights(heights: &[f32]) -> NativeLayout {
        let mut layout = NativeLayout::default();
        for (line, height) in heights.iter().copied().enumerate() {
            layout.push(line, height);
        }
        layout
    }

    #[test]
    fn tall_row_intersection_uses_row_extents_and_stays_bounded() {
        let row_height = 20.;
        let tall_height = 1_300_000.;
        let layout = layout_with_heights(&[row_height, tall_height, row_height, row_height]);
        let tall_top = layout.top(1);
        let tall_bottom = layout.row_bottom(1);

        assert_eq!(layout.row_at_y(tall_top), Some(1));
        assert_eq!(layout.row_at_y(tall_top + tall_height * 0.5), Some(1));
        assert_eq!(layout.row_at_y(tall_bottom - 1.), Some(1));
        assert_eq!(layout.row_at_y(tall_bottom), Some(2));

        let viewport_top = tall_top + tall_height * 0.75;
        let visible = layout.rows_intersecting(viewport_top, viewport_top + 40.);
        assert_eq!(visible, 1..2);
        assert_eq!(
            visible
                .filter_map(|row| layout.line_at(row))
                .collect::<Vec<_>>(),
            vec![1],
            "a viewport inside one tall table row must add only its anchor row"
        );
    }

    #[test]
    fn overscan_intersection_includes_a_giant_row_near_its_end() {
        let row_height = 20.;
        let tall_height = 1_300_000.;
        let layout = layout_with_heights(&[row_height, tall_height, row_height]);
        let tall_top = layout.top(1);
        let tall_bottom = layout.row_bottom(1);
        let overscan = row_height * 3.;

        // Entering the tall row from above must include the preceding source
        // row and the table anchor row.
        assert_eq!(
            layout.rows_intersecting(tall_top - overscan, tall_top + overscan),
            0..2
        );
        // Leaving the tall row at its tail must include the table row and the
        // next bounded source row without expanding the table into cell rows.
        let tail =
            layout.rows_intersecting(tall_bottom - overscan, tall_bottom + row_height + overscan);
        assert_eq!(tail, 1..3);
        assert!(tail.len() <= 2);
    }

    #[test]
    fn row_hit_testing_maps_surface_continuations_to_the_anchor_line() {
        let source = "```mermaid\ngraph TD; A-->B\n```\nafter\n";
        let index = BlockIndex::new(source);
        let mut blocks = NativeBlocks::default();
        blocks.sync_index(&index, source);
        blocks.ensure_layout(
            &index,
            index.line_count(),
            index.line_count(),
            folded_rows(index.line_count()),
            |line| source[index.line_content_range(line)].trim().is_empty(),
            20.,
            15.,
            600.,
            [None, None],
            0,
        );
        let top = blocks.layout.top(0);
        assert_eq!(blocks.layout.line_at_y(top + 1.), Some(0));
        assert_eq!(
            blocks.layout.line_at_y(top + blocks.layout.height(0) + 5.),
            Some(3)
        );
    }

    #[test]
    fn reparse_keeps_the_footprint_of_a_render_replaced_in_the_background() {
        let diagram = "```mermaid\nflowchart LR\nA --> B\n```\n";
        let source = format!("- [ ] task\n\n{diagram}");
        let index = BlockIndex::new(&source);
        let mut blocks = NativeBlocks::default();
        blocks.sync_index(&index, &source);
        let visual = blocks.visuals.values_mut().next().unwrap();
        let bitmap = MediaBitmap {
            image: Arc::new(gpui::RenderImage::new(vec![image::Frame::new(
                image::RgbaImage::new(1, 1),
            )])),
            width: 440.,
            height: 170.,
        };
        blocks.cache.insert(visual.key.clone(), bitmap.clone());
        visual.media = Some(bitmap);
        let height = visual.surface_height(15., 640.);
        blocks.clear_document_cache();

        let edited = format!("- [x] task\n\nAnother paragraph\n\n{diagram}");
        blocks.sync_index(&BlockIndex::new(&edited), &edited);
        let visual = blocks.visuals.values().next().unwrap();
        assert!(
            visual.media().is_none(),
            "new appearance still needs pixels"
        );
        assert_eq!(visual.surface_height(15., 640.), height);
    }

    #[test]
    fn selection_expands_both_endpoint_visual_blocks_only() {
        let source =
            "```mermaid\ngraph TD; A-->B\n```\n\nmiddle\n\n```mermaid\ngraph LR; C-->D\n```\n";
        let index = BlockIndex::new(source);
        let mut blocks = NativeBlocks::default();
        blocks.sync_index(&index, source);
        let first = index.block_at_line(0).unwrap().id;
        let second = index.block_at_line(6).unwrap().id;
        blocks.ensure_layout(
            &index,
            index.line_count(),
            index.line_count(),
            folded_rows(index.line_count()),
            |line| source[index.line_content_range(line)].trim().is_empty(),
            20.,
            15.,
            600.,
            [Some(first), Some(second)],
            0,
        );
        for line in [0, 1, 2, 6, 7, 8] {
            assert!(
                blocks.layout.row_of_line(line).is_some(),
                "both selection endpoints must expose source line {line}"
            );
        }
        assert_eq!(blocks.layout.active_visuals, [Some(first), Some(second)]);
    }

    fn estimated_layout_blocks(source: &str) -> (BlockIndex, NativeBlocks) {
        let index = BlockIndex::new(source);
        let mut blocks = NativeBlocks::default();
        blocks.sync_index(&index, source);
        (index, blocks)
    }

    #[test]
    fn wrap_estimates_are_keyed_by_font_family_and_width() {
        let source = "A long enough paragraph that the estimator can wrap.";
        let (index, mut blocks) = estimated_layout_blocks(source);
        let font_a = gpui::font("Helvetica");
        let font_b = gpui::font("Courier");
        let ensure = |blocks: &mut NativeBlocks,
                      font: &Font,
                      width: f32,
                      rows: usize,
                      calls: &std::cell::Cell<usize>| {
            blocks.ensure_layout_with_estimates(
                &index,
                index.line_count(),
                index.line_count(),
                folded_rows(index.line_count()),
                |_| false,
                20.,
                15.,
                width,
                [None, None],
                0,
                Some(font),
                |_| {
                    calls.set(calls.get() + 1);
                    rows
                },
            )
        };

        let first_calls = std::cell::Cell::new(0);
        assert!(ensure(&mut blocks, &font_a, 300., 4, &first_calls));
        assert_eq!(first_calls.get(), 1);
        // 4 rows of a 20px base row: three extra rows.
        assert_eq!(blocks.wrap_height(0), 60.);
        assert_eq!(blocks.layout.height_of_line(0), Some(80.));
        assert!(blocks.has_variable_rows());

        // Same key: the estimate is cached, not recomputed.
        assert!(!ensure(&mut blocks, &font_a, 300., 4, &first_calls));
        assert_eq!(first_calls.get(), 1);

        // A different family must invalidate the estimate even when size and
        // width are unchanged.
        let second_calls = std::cell::Cell::new(0);
        assert!(ensure(&mut blocks, &font_b, 300., 2, &second_calls));
        assert_eq!(second_calls.get(), 1);
        assert_eq!(blocks.wrap_height(0), 20.);
        assert_eq!(blocks.layout.height_of_line(0), Some(40.));

        // Same for width.
        let third_calls = std::cell::Cell::new(0);
        assert!(ensure(&mut blocks, &font_b, 240., 3, &third_calls));
        assert_eq!(third_calls.get(), 1);
        assert_eq!(blocks.wrap_height(0), 40.);
        assert_eq!(blocks.layout.height_of_line(0), Some(60.));
    }

    #[test]
    fn single_row_estimates_are_memoized_across_layout_rebuilds() {
        let source = "A short paragraph that fits on one row.";
        let (index, mut blocks) = estimated_layout_blocks(source);
        let font = gpui::font("Helvetica");
        let calls = std::cell::Cell::new(0);
        let ensure = |blocks: &mut NativeBlocks, calls: &std::cell::Cell<usize>| {
            blocks.ensure_layout_with_estimates(
                &index,
                index.line_count(),
                index.line_count(),
                folded_rows(index.line_count()),
                |_| false,
                20.,
                15.,
                300.,
                [None, None],
                0,
                Some(&font),
                |_| {
                    calls.set(calls.get() + 1);
                    1
                },
            )
        };

        assert!(ensure(&mut blocks, &calls));
        assert_eq!(calls.get(), 1);
        assert_eq!(blocks.wrap_height(0), 0.);
        assert!(!blocks.has_variable_rows());

        // A structural edit invalidates the row map. The memoized single-row
        // estimate must survive instead of re-wrapping the whole document.
        blocks.invalidate_layout();
        assert!(ensure(&mut blocks, &calls));
        assert_eq!(calls.get(), 1);
        assert_eq!(blocks.layout.height_of_line(0), Some(20.));

        // Only the edited line loses its estimate.
        blocks.clear_line_wrap_height(0);
        assert!(ensure(&mut blocks, &calls));
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn bounded_layout_only_wraps_the_precise_window() {
        let source = (0..1_000)
            .map(|index| format!("paragraph line {index} with several words"))
            .collect::<Vec<_>>()
            .join("\n");
        let (index, mut blocks) = estimated_layout_blocks(&source);
        let font = gpui::font("Helvetica");
        let precise_calls = std::cell::Cell::new(0usize);
        let estimate_calls = std::cell::Cell::new(0usize);
        let ensure = |blocks: &mut NativeBlocks, window: std::ops::Range<usize>| {
            blocks.ensure_layout_with_bounded_estimates(
                &index,
                index.line_count(),
                index.line_count(),
                folded_rows(index.line_count()),
                |_| false,
                20.,
                15.,
                300.,
                [None, None],
                0,
                Some(&font),
                window,
                |_, precise| {
                    estimate_calls.set(estimate_calls.get() + 1);
                    if precise {
                        precise_calls.set(precise_calls.get() + 1);
                        4
                    } else {
                        2
                    }
                },
            )
        };

        assert!(ensure(&mut blocks, 10..20));
        assert_eq!(precise_calls.get(), 10);
        // Every row received a cheap placeholder, but only the window used
        // the text-system estimator.
        assert_eq!(estimate_calls.get(), index.line_count());
        assert_eq!(blocks.wrap_height(0), 20.);
        assert_eq!(blocks.wrap_height(500), 20.);

        // Moving the window refines only the new rows. The old provisional
        // measure is reused instead of being re-wrapped.
        blocks.invalidate_layout();
        assert!(ensure(&mut blocks, 500..510));
        assert_eq!(precise_calls.get(), 20);
        assert_eq!(estimate_calls.get(), index.line_count() + 10);
        assert_eq!(blocks.wrap_height(0), 20.);
        assert_eq!(blocks.wrap_height(500), 60.);
        assert_eq!(blocks.wrap_height(900), 20.);
    }

    #[test]
    fn pure_scrolling_refines_new_window_rows_without_an_explicit_invalidate() {
        let source = (0..1_000)
            .map(|index| format!("paragraph line {index} with several words"))
            .collect::<Vec<_>>()
            .join("\n");
        let (index, mut blocks) = estimated_layout_blocks(&source);
        let font = gpui::font("Helvetica");
        let precise_calls = std::cell::Cell::new(0usize);
        let ensure = |blocks: &mut NativeBlocks, window: std::ops::Range<usize>| {
            blocks.ensure_layout_with_bounded_estimates(
                &index,
                index.line_count(),
                index.line_count(),
                folded_rows(index.line_count()),
                |_| false,
                20.,
                15.,
                300.,
                [None, None],
                0,
                Some(&font),
                window,
                |_, precise| {
                    if precise {
                        precise_calls.set(precise_calls.get() + 1);
                        4
                    } else {
                        2
                    }
                },
            )
        };

        assert!(ensure(&mut blocks, 0..20));
        assert_eq!(precise_calls.get(), 20);
        assert_eq!(blocks.full_layout_rebuilds(), 1);
        assert_eq!(blocks.wrap_height(25), 20.);
        // A one-row scroll stays inside the throttling stride and reuses the
        // cached provisional height.
        assert!(!ensure(&mut blocks, 1..21));
        assert_eq!(precise_calls.get(), 20);
        assert_eq!(blocks.wrap_height(25), 20.);
        // Moving by the stride refines exactly the rows that entered the
        // window; no explicit `invalidate_layout` or full row-map rebuild.
        assert!(ensure(&mut blocks, 6..26));
        assert_eq!(precise_calls.get(), 26);
        assert_eq!(blocks.full_layout_rebuilds(), 1);
        assert_eq!(blocks.wrap_height(25), 60.);
        assert_eq!(blocks.wrap_height(900), 20.);
    }

    #[test]
    fn scroll_refinement_does_not_rebuild_an_eighty_thousand_row_layout() {
        let source = (0..80_000)
            .map(|index| format!("paragraph line {index} with several words"))
            .collect::<Vec<_>>()
            .join("\n");
        let (index, mut blocks) = estimated_layout_blocks(&source);
        let font = gpui::font("Helvetica");
        let ensure = |blocks: &mut NativeBlocks, window: std::ops::Range<usize>| {
            blocks.ensure_layout_with_bounded_estimates(
                &index,
                index.line_count(),
                index.line_count(),
                folded_rows(index.line_count()),
                |_| false,
                20.,
                15.,
                300.,
                [None, None],
                0,
                Some(&font),
                window,
                |_, precise| if precise { 4 } else { 2 },
            )
        };
        assert!(ensure(&mut blocks, 0..20));
        assert_eq!(blocks.full_layout_rebuilds(), 1);
        let started = std::time::Instant::now();
        assert!(ensure(&mut blocks, 40_000..40_020));
        let elapsed = started.elapsed();
        assert_eq!(
            blocks.full_layout_rebuilds(),
            1,
            "a pure scroll must refine the window, not rebuild every row"
        );
        assert!(
            elapsed < timing_budget(100),
            "incremental scroll refinement took {elapsed:?}"
        );
        assert_eq!(blocks.wrap_height(20_000), 20.);
        assert_eq!(blocks.wrap_height(40_010), 60.);
    }

    #[test]
    fn display_math_and_blank_rows_drop_stale_prose_extra_before_cache() {
        let source = "A paragraph line with enough words to wrap in a narrow column.";
        let (index, mut blocks) = estimated_layout_blocks(source);
        let key = blocks.layout.wrap_key();
        blocks.set_estimated_wrap_height(0, 40.);
        assert_eq!(blocks.wrap_height(0), 40.);
        let extra = blocks.wrap_extra_for_line(
            0,
            0,
            key,
            20.,
            false,
            true, // display math
            &PreciseRows::from(0..1),
            &|_, _| 1,
        );
        assert_eq!(extra, 0.);
        assert_eq!(blocks.wrap_height(0), 0.);

        blocks.set_estimated_wrap_height(0, 40.);
        let extra = blocks.wrap_extra_for_line(
            0,
            0,
            key,
            20.,
            true, // blank
            false,
            &PreciseRows::from(0..1),
            &|_, _| 1,
        );
        assert_eq!(extra, 0.);
        assert_eq!(blocks.wrap_height(0), 0.);
        let _ = index;
    }

    #[test]
    fn newline_rebase_drops_only_the_edited_block_and_shifts_later_lines() {
        let source = "first\n\nsecond\n\nthird\n\nfourth\n";
        let (index, mut blocks) = estimated_layout_blocks(source);
        let font = gpui::font("Helvetica");
        blocks.ensure_layout_with_estimates(
            &index,
            index.line_count(),
            index.line_count(),
            folded_rows(index.line_count()),
            |_| false,
            20.,
            15.,
            300.,
            [None, None],
            0,
            Some(&font),
            |line| if line == 0 { 1 } else { 2 },
        );
        assert_eq!(blocks.wrap_height(0), 0.);
        assert_eq!(blocks.wrap_height(2), 20.);
        assert_eq!(blocks.wrap_height(4), 20.);

        // Inserting a newline inside the block on line 2 drops that block's
        // estimate and moves every later estimate down one line.
        blocks.rebase_wrap_estimates_for_newline(2..3, 1);
        assert_eq!(blocks.wrap_height(0), 0.);
        assert_eq!(blocks.wrap_height(2), 0.);
        assert_eq!(blocks.wrap_height(5), 20.);
        assert_eq!(blocks.wrap_height(7), 20.);
    }

    #[test]
    fn paint_confirming_an_estimate_does_not_invalidate_the_layout() {
        let source = "A short paragraph that fits on one row.";
        let (index, mut blocks) = estimated_layout_blocks(source);
        let font = gpui::font("Helvetica");
        blocks.ensure_layout_with_estimates(
            &index,
            index.line_count(),
            index.line_count(),
            folded_rows(index.line_count()),
            |_| false,
            20.,
            15.,
            300.,
            [None, None],
            0,
            Some(&font),
            |_| 1,
        );
        assert!(blocks.layout_is_current());
        // The estimate already says one row; confirming it must not force the
        // next frame to rebuild the whole row map.
        assert!(!blocks.set_wrap_height(0, 0.));
        assert!(blocks.layout_is_current());
        assert_eq!(blocks.wrap_height(0), 0.);
    }

    #[test]
    fn exact_wrap_measurement_overrides_the_estimate() {
        let source = "A long enough paragraph that the estimator can wrap.";
        let (index, mut blocks) = estimated_layout_blocks(source);
        let font = gpui::font("Helvetica");
        blocks.ensure_layout_with_estimates(
            &index,
            index.line_count(),
            index.line_count(),
            folded_rows(index.line_count()),
            |_| false,
            20.,
            15.,
            300.,
            [None, None],
            0,
            Some(&font),
            |_| 4,
        );
        assert_eq!(blocks.layout.height_of_line(0), Some(80.));

        // The paint pass proves the line fits one row. The exact zero must win
        // over the stale multi-row estimate.
        assert!(blocks.set_wrap_height(0, 0.));
        assert_eq!(blocks.wrap_height(0), 0.);
        blocks.ensure_layout_with_estimates(
            &index,
            index.line_count(),
            index.line_count(),
            folded_rows(index.line_count()),
            |_| false,
            20.,
            15.,
            300.,
            [None, None],
            0,
            Some(&font),
            |_| 4,
        );
        assert_eq!(blocks.layout.height_of_line(0), Some(20.));
        assert!(!blocks.has_variable_rows());

        // A text edit clears that pin and lets the estimate apply again.
        blocks.clear_line_wrap_height(0);
        blocks.ensure_layout_with_estimates(
            &index,
            index.line_count(),
            index.line_count(),
            folded_rows(index.line_count()),
            |_| false,
            20.,
            15.,
            300.,
            [None, None],
            0,
            Some(&font),
            |_| 4,
        );
        assert_eq!(blocks.layout.height_of_line(0), Some(80.));
    }
}
