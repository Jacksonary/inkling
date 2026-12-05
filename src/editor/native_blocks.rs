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

use super::{
    Fenwick, MediaBitmap, MediaProvider,
    blocks::{BlockId, BlockIndex, BlockKind, BlockPayload},
    scrollbar::TABLE_SCROLL_STRIP_HEIGHT,
    table_chrome,
};
use crate::rendering::AssetKind;
use zorite_editor::prose;

const MEDIA_CACHE_LIMIT: usize = 32;
const MEDIA_REQUESTS_PER_PREPARE: usize = 8;
const PREVIEW_PADDING: f32 = 12.;
#[cfg(feature = "harness-observability")]
static LAYOUT_INCREMENTAL_REBASES: AtomicU64 = AtomicU64::new(0);
const MIN_PREVIEW_HEIGHT: f32 = 48.;
const MATH_EM: f32 = 32.;
const MATH_MAX_HEIGHT: f32 = 360.;
const MERMAID_MAX_HEIGHT: f32 = 960.;
const DIAGRAM_MAX_HEIGHT: f32 = 760.;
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
        .min(1.)
        .max(0.001);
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
    let scale = (((content_width * 0.78).max(80.).min(content_width.max(1.))) / width)
        .min((font_size.max(8.) * 3.2) / height)
        .min(1.)
        .max(0.001);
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
    let height_limit = width.map_or(height_limit.min(40.), |_| height_limit);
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
        for cell in &mut row.cells {
            remap_range(cell, &edit, delta);
        }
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
            .min(1.)
            .max(0.001);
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

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct NativeLayout {
    lines: Vec<usize>,
    tops: Vec<f32>,
    leads: Vec<f32>,
    heights: Vec<f32>,
    total_height: f32,
    active_visuals: [Option<BlockId>; 2],
    fold_generation: u64,
    visible_len: usize,
    row_height: f32,
    font_size: f32,
    content_width: f32,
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
        // the leading-blank splice shift both fields together.
        self.tops
            .get(row)
            .map(|top| top + self.leads.get(row).copied().unwrap_or(0.))
            .unwrap_or(self.total_height)
    }

    pub(crate) fn height(&self, row: usize) -> f32 {
        self.heights.get(row).copied().unwrap_or(0.)
    }

    pub(crate) fn total_height(&self) -> f32 {
        self.total_height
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
        if y >= self.total_height {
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
            || self.total_height <= 0.
            || bottom <= 0.
            || top >= self.total_height
        {
            return 0..0;
        }
        let top = top.max(0.);
        let bottom = bottom.max(0.);
        if top >= bottom {
            return 0..0;
        }
        let first = self.first_row_ending_after(top);
        let last = self
            .tops
            .partition_point(|row_top| *row_top < bottom)
            .min(self.lines.len());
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
    tables: HashMap<VisualKey, Arc<PreviewTable>>,
    layout: NativeLayout,
    // Additional height measured for visible wrapped text; keep it when scrolling away.
    wrap_heights: HashMap<usize, f32>,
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
            let table = self.tables.get(&key).cloned();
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
        self.table_row_heights.clear();
        self.dirty = true;
    }

    pub(crate) fn clear_document_cache(&mut self) {
        for (key, media) in self.cache.drain() {
            self.placeholders
                .insert(key, transparent_media_bitmap(&media));
        }
        self.tables.clear();
        for visual in self.visuals.values_mut() {
            visual.diagram_failed = false;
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

    pub(crate) fn wrap_height(&self, line: usize) -> f32 {
        self.wrap_heights.get(&line).copied().unwrap_or(0.)
    }

    pub(crate) fn set_wrap_height(&mut self, line: usize, extra: f32) -> bool {
        if (self.wrap_height(line) - extra).abs() < 0.01 {
            return false;
        }
        if extra > 0. {
            self.wrap_heights.insert(line, extra);
        } else {
            self.wrap_heights.remove(&line);
        }
        self.invalidate_layout();
        true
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

    /// Insert one proven blank prose row without reclassifying the document.
    /// The caller has already proved a single LF/CRLF immediately before an
    /// isolated paragraph. Width, font, folds and active visuals must still be
    /// the ones represented by the current row map; every other shape falls
    /// back to the caller's normal invalidation path.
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
            || !self.layout.total_height.is_finite()
        {
            return false;
        }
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
        self.layout.total_height = suffix_top;
        if !self.layout.total_height.is_finite() {
            return false;
        }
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
        self.wrap_heights = self
            .wrap_heights
            .drain()
            .filter_map(|(line, value)| {
                (!edited_rows.contains(&line)).then(|| (updated_key(line), value))
            })
            .collect();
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

    pub(crate) fn set_table_for_block(&mut self, id: BlockId, table: Arc<PreviewTable>) {
        if let Some(visual) = self.visuals.get_mut(&id) {
            visual.table = Some(table.clone());
            self.tables.insert(visual.key.clone(), table);
            self.dirty = true;
        }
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
            || !self.wrap_heights.is_empty()
    }

    pub(crate) fn has_preview_after_line(&self, line: usize) -> bool {
        self.last_math_line.is_some_and(|last| last >= line)
            || self.last_inline_image_line.is_some_and(|last| last >= line)
            || self.last_visual_line.is_some_and(|last| last > line)
    }

    /// Rebuild the row map only when geometry inputs change. Ordinary same-line
    /// typing leaves the cached map intact.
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
        let row_height = row_height.max(1.);
        let font_size = font_size.max(1.);
        let content_width = content_width.max(1.);
        if !self.dirty
            && self.layout.active_visuals == active_visuals
            && self.layout.fold_generation == fold_generation
            && self.layout.visible_len == visible_len
            && (self.layout.row_height - row_height).abs() < 0.01
            && (self.layout.font_size - font_size).abs() < 0.01
            && (self.layout.content_width - content_width).abs() < 0.01
        {
            return false;
        }

        let mut layout = NativeLayout {
            active_visuals,
            fold_generation,
            visible_len,
            row_height,
            font_size,
            content_width,
            ..NativeLayout::default()
        };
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
            // Match Zorite: keep metadata out of the rendered rows unless a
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
                        let height = if visual.image_caption().is_some() {
                            height + self.wrap_height(line)
                        } else {
                            height
                        };
                        let lead = flow.lead_with_minimum(None, false, font_size, visual_gap);
                        layout.push_with_lead(line, lead, height);
                        flow.advance(None, false, height);
                        previous_visual = current_visual;
                        if visual.lines.end > visual.lines.start.saturating_add(1) {
                            skipped_visual = Some(visual.block_id);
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
                                inline_image_display_size(media, *width, content_width, 160.).1
                                    + 4.,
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
                    let height =
                        text_height.max(math_height).max(image_height) + self.wrap_height(line);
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
                if visual.table.is_none() {
                    let slice = source_of(visual.source_range.clone());
                    let table = Arc::new(parse_table_preview(&slice));
                    self.tables.insert(visual.key.clone(), table.clone());
                    if let Some(visual) = self.visuals.get_mut(&id) {
                        visual.table = Some(table);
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
            if let Some(visual) = self.visuals.get_mut(&id) {
                if let Some(media) = media {
                    visual.footprint = Some((media.width.max(1.), media.height.max(1.)));
                    visual.media = Some(media.clone());
                    self.placeholders.remove(&visual.key);
                    self.cache.insert(visual.key.clone(), media);
                    changed = true;
                }
            }
        }

        // Resolve inline formulas on visible lines and cache them with display
        // math. The row geometry grows for fractions and other tall formulas.
        for id in ids {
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

        self.trim_media_cache();
        if changed {
            self.dirty = true;
        }
        changed
    }

    fn trim_media_cache(&mut self) {
        while self.cache.len() > MEDIA_CACHE_LIMIT {
            let Some(key) = self.cache.keys().next().cloned() else {
                break;
            };
            self.cache.remove(&key);
        }
        while self.tables.len() > MEDIA_CACHE_LIMIT {
            let Some(key) = self.tables.keys().next().cloned() else {
                break;
            };
            self.tables.remove(&key);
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
                && !self.tables.contains_key(&visual.key)
            {
                visual.table = None;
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
                VisualKey {
                    kind: VisualKind::Table,
                    source: String::new(),
                    source_len: table_source.len(),
                    fingerprint: fingerprint(table_source),
                },
                tr!("表格", "Table").into(),
                None,
            ))
        }
        _ => None,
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
        let (editor, cx) = app.add_window_view(|window, cx| crate::editor::Editor::new(window, cx));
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
                .chunks_exact(4)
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
}
