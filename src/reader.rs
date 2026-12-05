//! Native, read-only Markdown Reading view for Inkling.
//!
//! The reader consumes the exact source snapshot and the shared rendering AST.
//! It has no WebView. Rows are laid out by
//! GPUI's variable-height list, so only
//! the visible range plus a bounded overdraw is materialized as elements.
//!
//! Equations, diagrams, and images are decoded on GPUI's background executor and
//! enter a bounded cache. Network images use the shared HTTPS fetcher.

use zorite_editor::{
    inline_script::{InlineScript as Script, script_char},
    list_marker::{UnorderedMarkerShape, unordered_marker_geometry},
};

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet, VecDeque},
    io::Cursor,
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};

#[cfg(test)]
use gpui::Point;
use gpui::{
    AccessibleAction, AnyElement, App, Bounds, Context, Element, ElementId, EventEmitter,
    FontStyle, FontWeight, GlobalElementId, HighlightStyle, Hsla, ImageSource, InspectorElementId,
    InteractiveText, IntoElement, LayoutId, ListAlignment, ListState, ObjectFit, Pixels, Render,
    RenderImage, Rgba, Role, SharedString, StrikethroughStyle, Style, StyledText, TextAlign,
    Toggled, UnderlineStyle, Window, canvas, div, img, list, point, prelude::*, px, size, svg,
};
use image::{DynamicImage, ImageDecoder as _, ImageFormat, RgbaImage};
use pulldown_cmark::Alignment;

use crate::editor::MediaBitmap;
use crate::{
    editor::{
        DOCUMENT_TOP_INSET, FOLD_INDICATOR_SIZE, FindDirection, READING_END_PADDING,
        fold_indicator_bounds, mono_font,
        scrollbar::{TABLE_SCROLL_STRIP_HEIGHT, TableScroll, TableScrollbar, vertical_scrollbar},
        syntax_token_color,
        table_chrome::column_widths,
        theme::{DocumentPalette, ShellPalette},
    },
    media::{LocalImageSource, LocalImageVersion, LocalImageVersions},
    rendering::{
        AssetFormat, AssetKind, AssetTheme, Block, CodeSpan, Document, Inline, ListItem,
        RenderAsset, SemanticDocument, TokenKind, code_language_name, highlight_code,
        image_asset_from_bytes,
        link_target::{self, LinkTarget},
        markdown_targets::TargetId,
        plain_inlines, render_asset_themed,
    },
};

use zorite_editor::prose::{
    self, BODY_LINE_RATIO as READING_LINE_RATIO, HEADING_LINE_RATIO as READING_HEADING_RATIO,
    LIST_GAP_EM, PARAGRAPH_GAP_EM, heading_bottom_gap_em, heading_scale, heading_top_gap_em,
};

mod script_text;

const DEFAULT_FONT_SIZE: f32 = 15.;
const DEFAULT_CONTENT_WIDTH: f32 = 760.;
const LIST_OVERDRAW: f32 = 640.;
const CODE_CHUNK_LINES: usize = 20;
const CODE_CHUNK_BYTES: usize = 8 * 1024;
const CODE_HIGHLIGHT_MAX_BYTES: usize = 256 * 1024;
const CODE_HORIZONTAL_PADDING: f32 = 12.;
const CODE_VERTICAL_PADDING: f32 = 8.;
const CODE_LANGUAGE_BADGE_HEIGHT: f32 = 18.;
const CODE_LANGUAGE_BADGE_GAP: f32 = 4.;
/// Column layout is sampled once per table. The renderer still virtualizes
/// every row, but width discovery never scans a 50k-row table from each
/// visible row.
const MEDIA_CACHE_BYTES: usize = 64 * 1024 * 1024;
const MEDIA_CACHE_PIXELS: u64 = 20_000_000;
const MEDIA_CACHE_ITEMS: usize = 48;
const MEDIA_MAX_JOBS: usize = 4;
const MEDIA_MAX_QUEUE: usize = 12;
const MEDIA_MAX_PIXELS: u64 = 5_000_000;
const MEDIA_MAX_FAILURES: usize = 64;
const MATH_INK_BLACK_MAX: u8 = 16;
const TASK_CHECK_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 12 10"><path d="M1.75 5.15 4.55 7.85 10.25 2.15" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/></svg>"#;

fn reader_math_ink(palette: &DocumentPalette) -> Option<[u8; 3]> {
    let color = Rgba::from(palette.body);
    palette.dark.then(|| {
        [
            (color.r * 255.).round() as u8,
            (color.g * 255.).round() as u8,
            (color.b * 255.).round() as u8,
        ]
    })
}

fn is_keyboard_activation(event: &gpui::KeyDownEvent) -> bool {
    matches!(event.keystroke.key.as_str(), "enter" | "space")
        && !event.keystroke.modifiers.modified()
}

/// What a click or activation is expected to target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReaderTargetKind {
    /// A same-document `#fragment`.
    Anchor,
    /// A relative or absolute local file.
    LocalFile,
    /// An external URL. The reader reports it but never opens or fetches it.
    ExternalUrl,
    /// A local or remote image source.
    Image,
    /// A footnote reference or definition.
    Footnote,
}

/// A request from a control in the Reading view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReaderEvent {
    Activated {
        display_revision: u64,
        /// The exact source string from the Markdown AST.
        source: SharedString,
        kind: ReaderTargetKind,
        /// False only for URL-like external targets.
        local: bool,
        /// Best-effort zero-based source line for the target.
        line: Option<usize>,
        /// Exact Markdown image occurrence and its cached safe raster.
        image_range: Option<Range<usize>>,
        image_media: Option<MediaBitmap>,
    },
    /// A Reading task checkbox asked the host to toggle one exact source byte.
    ///
    /// `line` is the complete source line at activation time. The host must
    /// verify it before editing so a queued click from a stale reader snapshot
    /// cannot modify a different note or a changed line.
    ToggleTask {
        display_revision: u64,
        source_line: usize,
        offset: usize,
        checked: bool,
        line: SharedString,
    },
    /// A Reading heading control requests a change to the shared view fold.
    ToggleHeading {
        display_revision: u64,
        source_line: usize,
        folded: bool,
    },
}

impl ReaderEvent {
    pub(crate) fn display_revision(&self) -> u64 {
        match self {
            Self::Activated {
                display_revision, ..
            }
            | Self::ToggleTask {
                display_revision, ..
            }
            | Self::ToggleHeading {
                display_revision, ..
            } => *display_revision,
        }
    }
}

/// A location that survives a trip through another editor surface.
///
/// First-frame height hint for a variable-height reader row. A positive value is
/// more important than precision: the list replaces it as soon as a row paints.
fn uniform_row_height(font_size: f32) -> f32 {
    // Close to one single-line list row (line height plus the collapsed item
    // margin) so first-frame scrollbar geometry already resembles MiaoYan.
    (font_size * (READING_LINE_RATIO + LIST_GAP_EM) + 2.).clamp(24., 96.)
}

fn unordered_marker(depth: usize) -> &'static str {
    match depth {
        0 => "•",
        1 => "◦",
        _ => "▪",
    }
}

fn superscript_number(number: usize) -> String {
    const DIGITS: [char; 10] = ['⁰', '¹', '²', '³', '⁴', '⁵', '⁶', '⁷', '⁸', '⁹'];
    let mut out = String::new();
    for ch in number.to_string().chars() {
        if let Some(digit) = ch.to_digit(10) {
            out.push(DIGITS[digit as usize]);
        } else {
            out.push(ch);
        }
    }
    if out.is_empty() {
        "⁰".to_owned()
    } else {
        out
    }
}

/// Reading rows are variable height, so a source line alone cannot preserve
/// where in a heading, paragraph, code chunk, table row or media block the
/// viewport started. `intra_row` is the visible fraction of that semantic row
/// scrolled above the viewport. Values are always finite and within `0..=1`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ReaderViewportAnchor {
    /// Zero-based source line at the top edge.
    pub source_line: usize,
    /// Fraction of the semantic row scrolled above the viewport.
    pub intra_row: f32,
}

impl ReaderViewportAnchor {
    pub fn new(source_line: usize, intra_row: f32) -> Self {
        Self {
            source_line,
            intra_row: if intra_row.is_finite() {
                intra_row.clamp(0., 1.)
            } else {
                0.
            },
        }
    }
}

/// A rich, virtualized Reading surface.
pub struct Reader {
    revision: Arc<SemanticDocument>,
    display_revision: u64,
    folded_heads: Vec<usize>,
    document_path: Option<PathBuf>,
    rows: Vec<Arc<Row>>,
    source_order: Vec<(usize, usize)>,
    anchors: HashMap<String, AnchorTarget>,
    anchor_row: Option<usize>,
    find: ReaderFind,
    list: ListState,
    media: MediaCache,
    font_size: f32,
    content_width: f32,
    viewport_width: f32,
    viewport_height: f32,
    /// Heights learned while a row was materialized. These make intra-row
    /// restoration useful when returning through the editor, where GPUI has not
    /// laid the target Reader row out yet. Entries follow their rows on edits.
    known_heights: HashMap<usize, f32>,
    /// Runtime disclosure state keyed by the stable parse-order id. The AST
    /// supplies the initial `<details open>` value; clicks only change this map.
    details_state: HashMap<usize, bool>,
    link_focus_handles: HashMap<(String, usize), gpui::FocusHandle>,
    visible_link_focus_keys: HashSet<(String, usize)>,
    table_scroll: TableScroll,
}

impl Reader {
    /// Construct a reader for a read-only source snapshot.
    ///
    /// `document_path` is used only to resolve local relative media. It does not
    /// authorize writes or sourcing live editor content.
    #[cfg(test)]
    pub fn new(
        text: String,
        document_path: Option<PathBuf>,
        folded_heads: Vec<usize>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::from_semantic(
            Arc::new(SemanticDocument::new(text)),
            document_path,
            folded_heads,
            _window,
            cx,
        )
    }

    pub(crate) fn from_semantic(
        revision: Arc<SemanticDocument>,
        document_path: Option<PathBuf>,
        folded_heads: Vec<usize>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (rows, anchors) = build_rows(&revision, &folded_heads);
        let source_order = make_source_order(&rows);
        let mut reader = Self {
            revision,
            display_revision: 0,
            folded_heads,
            document_path,
            rows,
            source_order,
            anchors,
            anchor_row: None,
            find: ReaderFind::default(),
            list: ListState::new(0, ListAlignment::Top, px(LIST_OVERDRAW)),
            media: MediaCache::default(),
            font_size: DEFAULT_FONT_SIZE,
            content_width: DEFAULT_CONTENT_WIDTH,
            viewport_width: DEFAULT_CONTENT_WIDTH + prose::CONTENT_INSET * 2.,
            viewport_height: 0.,
            known_heights: HashMap::new(),
            details_state: HashMap::new(),
            link_focus_handles: HashMap::new(),
            visible_link_focus_keys: HashSet::new(),
            table_scroll: TableScroll::default(),
        };
        reader.init_details_state();
        reader.reset_list();
        cx.notify();
        reader
    }

    /// Replace the authoritative source snapshot and reparse it.
    #[cfg(test)]
    pub fn load(
        &mut self,
        text: String,
        document_path: Option<PathBuf>,
        folded_heads: Vec<usize>,
        same_document: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let revision = if self.source() == text {
            self.revision.clone()
        } else {
            Arc::new(SemanticDocument::new(text))
        };
        self.load_semantic(revision, document_path, folded_heads, same_document, cx);
    }

    pub(crate) fn load_semantic(
        &mut self,
        revision: Arc<SemanticDocument>,
        document_path: Option<PathBuf>,
        folded_heads: Vec<usize>,
        same_document: bool,
        cx: &mut Context<Self>,
    ) {
        let same_document = same_document && self.document_path == document_path;
        let reparsed = !Arc::ptr_eq(&self.revision, &revision);
        if reparsed || !same_document {
            self.table_scroll.cancel_drag();
            self.display_revision = self.display_revision.wrapping_add(1);
        }
        self.revision = revision;
        self.folded_heads = folded_heads;
        self.document_path = document_path;
        self.rebuild_rows(same_document, reparsed);
        cx.notify();
    }

    pub(crate) fn display_revision(&self) -> u64 {
        self.display_revision
    }

    pub(crate) fn set_table_scroll_state(&mut self, state: TableScroll) {
        self.table_scroll = state;
    }

    #[cfg(test)]
    pub(crate) fn table_viewport_for_test(
        &self,
        viewport: Bounds<Pixels>,
    ) -> (Bounds<Pixels>, Vec<f32>, f32, f32) {
        let (header, bounds, max, _) = self.visible_table_bounds(viewport)[0];
        let row = self
            .rows
            .iter()
            .find(|row| {
                row.source_line == header && matches!(row.kind, RowKind::TableHeader { .. })
            })
            .unwrap();
        let RowKind::TableHeader { metrics, .. } = &row.kind else {
            unreachable!()
        };
        let widths = metrics
            .resolve(self.font_size, self.row_content_width(row))
            .widths;
        (
            bounds,
            widths,
            self.table_scroll.offset(header).clamp(0., max),
            max,
        )
    }

    #[cfg(test)]
    pub(crate) fn table_scrollbar_bounds_for_test(
        &self,
        viewport: Bounds<Pixels>,
    ) -> Option<Bounds<Pixels>> {
        self.visible_table_bounds(viewport)
            .into_iter()
            .next()
            .map(|(_, bounds, _, last)| table_scroll_strip(bounds, last))
    }

    #[cfg(test)]
    pub(crate) fn semantic_snapshot(&self) -> &Arc<SemanticDocument> {
        &self.revision
    }

    /// Apply the same writing typography used by the editor surfaces.
    ///
    /// Font size and column width affect Reading only; they never touch the
    /// source or the shared undo stack. Measured row heights are invalidated
    /// and the current top-line anchor is restored after the relayout.
    pub fn set_typography(&mut self, font_size: f32, content_width: f32, cx: &mut Context<Self>) {
        if !font_size.is_finite() || !content_width.is_finite() {
            return;
        }
        let font_size = font_size.clamp(11., 36.);
        let content_width = content_width.clamp(320., 2400.);
        if (self.font_size - font_size).abs() < f32::EPSILON
            && (self.content_width - content_width).abs() < f32::EPSILON
        {
            return;
        }
        let anchor = self.viewport_anchor();
        self.font_size = font_size;
        self.content_width = content_width;
        self.known_heights.clear();
        self.reset_list();
        if let Some(anchor) = anchor {
            self.scroll_to_anchor_inner(anchor);
        }
        cx.notify();
    }

    /// Apply a new view-only fold set without reparsing or cloning the source.
    pub fn set_folds(&mut self, folded_heads: Vec<usize>, cx: &mut Context<Self>) {
        if self.folded_heads == folded_heads {
            return;
        }
        self.folded_heads = folded_heads;
        self.rebuild_rows(true, false);
        cx.notify();
    }

    /// The exact source snapshot currently displayed.
    pub fn source(&self) -> &str {
        &self.revision.source
    }

    /// The path used for relative local media resolution.
    pub fn document_path(&self) -> Option<&Path> {
        self.document_path.as_deref()
    }

    pub(crate) fn refresh_image_media(&mut self, cx: &mut Context<Self>) {
        self.media
            .failed
            .retain(|key, _| key.kind != MediaKind::Image);
        self.media
            .local_images
            .retain(|key, _| self.media.cache.contains_key(key));
        cx.notify();
    }

    pub(crate) fn collect_local_images(&self, sources: &mut HashSet<LocalImageSource>) {
        sources.extend(
            self.media
                .local_images
                .keys()
                .filter_map(MediaKey::local_image),
        );
    }

    pub(crate) fn apply_local_image_versions(
        &mut self,
        versions: &LocalImageVersions,
        cx: &mut Context<Self>,
    ) {
        if self.media.invalidate_local_images(versions) {
            // Visible rows request the replacement on redraw. Completion
            // will remeasure just those rows and preserve the list anchor.
            cx.notify();
        }
    }

    /// Number of virtualized semantic rows.
    pub fn row_count(&self) -> usize {
        self.rows.len()
    }

    /// Source line represented by a row, if the row exists.
    pub fn source_line(&self, row: usize) -> Option<usize> {
        self.rows.get(row).map(|row| row.source_line)
    }

    #[cfg(test)]
    pub(crate) fn heading_click_point(&self, source_line: usize) -> Option<Point<gpui::Pixels>> {
        let index = self.rows.iter().position(|row| {
            row.source_line == source_line && row.foldable_heading && !self.row_is_hidden(row)
        })?;
        let row = self.rows.get(index)?;
        let RowKind::Heading { level, .. } = row.kind else {
            return None;
        };
        let bounds = self.list.bounds_for_item(index)?;
        let heading_left =
            (f32::from(bounds.size.width) - self.content_width).max(prose::CONTENT_INSET * 2.) / 2.;
        let y = self.row_gap(index) + self.heading_size(level) * READING_HEADING_RATIO * 0.5;
        Some(point(
            bounds.left() + px(heading_left + 24.),
            bounds.top() + px(y),
        ))
    }

    /// Resolve a file drop against the nearest rendered semantic row. Row
    /// bounds are in window coordinates, matching the platform drop position.
    #[cfg(test)]
    pub fn source_line_at_point(&self, position: Point<gpui::Pixels>) -> Option<usize> {
        if self.rows.is_empty() {
            return None;
        }

        let top = self.list.logical_scroll_top().item_ix.saturating_sub(2);
        let end = (top + 256).min(self.rows.len());
        let y = f32::from(position.y);
        let mut nearest: Option<(f32, usize)> = None;
        for index in top..end {
            let Some(bounds) = self.list.bounds_for_item(index) else {
                continue;
            };
            let bounds_top = f32::from(bounds.top());
            let bounds_bottom = f32::from(bounds.bottom());
            if (bounds_top..=bounds_bottom).contains(&y) {
                return self.rows.get(index).map(|row| row.source_line);
            }
            let distance = if y < bounds_top {
                bounds_top - y
            } else {
                y - bounds_bottom
            };
            if nearest.is_none_or(|(best_distance, _)| distance < best_distance) {
                nearest = Some((distance, index));
            }
        }

        nearest.and_then(|(_, index)| self.rows.get(index).map(|row| row.source_line))
    }

    /// Top source-line location, including the fraction of its semantic row
    /// hidden above the viewport. `None` before the first row exists.
    pub fn viewport_anchor(&mut self) -> Option<ReaderViewportAnchor> {
        if self.rows.is_empty() {
            return None;
        }
        self.learn_visible_heights();
        let top = self.list.logical_scroll_top();
        if top.item_ix >= self.rows.len() {
            return self
                .rows
                .last()
                .map(|row| ReaderViewportAnchor::new(row.source_line, 1.));
        }
        let row = self.rows.get(top.item_ix)?;
        let height = self
            .known_heights
            .get(&top.item_ix)
            .copied()
            .or_else(|| self.measured_height(top.item_ix))
            .unwrap_or_else(|| self.estimated_height(top.item_ix));
        let fraction = if height > 0. {
            f32::from(top.offset_in_item) / height
        } else {
            0.
        };
        Some(row_anchor(row, fraction))
    }

    /// Restore a source-line/intra-row location without selecting text or
    /// placing a jump marker. This is the passive continuity path used when a
    /// tab or editor surface is activated.
    pub fn scroll_to_anchor(
        &mut self,
        anchor: ReaderViewportAnchor,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.rows.is_empty() {
            return false;
        }
        self.scroll_to_anchor_inner(anchor);
        cx.notify();
        true
    }

    /// Scroll to the semantic row that contains a zero-based source line.
    pub fn jump_to_line(
        &mut self,
        line: usize,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.rows.is_empty() {
            return false;
        }
        let Some(row) = self.row_at_source_line(line) else {
            return false;
        };
        self.jump_to_row(row, cx);
        true
    }

    pub(crate) fn clear_find(&mut self, cx: &mut Context<Self>) {
        self.find = ReaderFind::default();
        cx.notify();
    }

    pub(crate) fn update_find_query(&mut self, query: &str, cx: &mut Context<Self>) -> usize {
        if self.find.query != query {
            self.find = ReaderFind::new(query, &self.rows);
            cx.notify();
        }
        self.find.hits.len()
    }

    pub(crate) fn find_in_direction(
        &mut self,
        query: &str,
        direction: FindDirection,
        cx: &mut Context<Self>,
    ) -> Option<usize> {
        let count = self.update_find_query(query, cx);
        if count == 0 {
            return None;
        }
        let top = self.list.logical_scroll_top().item_ix;
        let index = if let Some(current) = self.find.active {
            direction.next_index(current, count)
        } else {
            match direction {
                FindDirection::Next => self.find.hits.partition_point(|hit| hit.row < top) % count,
                FindDirection::Previous => self
                    .find
                    .hits
                    .partition_point(|hit| hit.row <= top)
                    .checked_sub(1)
                    .unwrap_or(count - 1),
            }
        };
        self.find.active = Some(index);
        let row = self.find.hits[index].row;
        if top != row || self.row_is_hidden(&self.rows[row]) {
            self.reveal_row(row);
        }
        self.anchor_row = None;
        cx.notify();
        Some(self.rows[row].source_line + 1)
    }

    #[cfg(test)]
    pub(crate) fn active_visible_find_row(&self) -> Option<usize> {
        let row = self.find.hits.get(self.find.active?)?.row;
        let bounds = self.list.bounds_for_item(row)?;
        bounds
            .intersects(&self.list.viewport_bounds())
            .then_some(row)
    }

    /// Scroll to a heading id or footnote anchor. A leading `#` is accepted.
    pub fn jump_to_anchor(&mut self, id: &str, cx: &mut Context<Self>) -> bool {
        let id = anchor_id(id);
        let Some(row) = self.anchors.get(id.as_ref()).and_then(|target| target.row) else {
            return false;
        };
        self.jump_to_row(row, cx);
        true
    }

    /// The source line for a heading id or footnote anchor.
    pub fn anchor_line(&self, id: &str) -> Option<usize> {
        let id = anchor_id(id);
        self.anchors
            .get(id.as_ref())
            .map(|target| target.source_line)
    }

    /// The row currently marked as a jump target.
    pub fn current_anchor_row(&self) -> Option<usize> {
        self.anchor_row
    }

    fn reset_list(&mut self) {
        // Variable-height rows are measured lazily. Seeding every unmeasured
        // row with a positive height keeps the scrollbar honest on the first
        // frame and lets an anchor land on rows the list has never painted.
        // Real measurements replace these hints as rows become visible.
        self.list
            .reset_with_uniform_height(self.rows.len(), px(uniform_row_height(self.font_size)));
    }

    fn rebuild_rows(&mut self, same_document: bool, reparsed: bool) {
        self.find = ReaderFind::default();
        self.link_focus_handles.clear();
        self.visible_link_focus_keys.clear();
        let (rows, anchors) = build_rows(&self.revision, &self.folded_heads);
        let old_rows = std::mem::replace(&mut self.rows, rows);
        let old_details = self.details_state.clone();
        self.source_order = make_source_order(&self.rows);
        self.anchors = anchors;
        if !same_document {
            self.anchor_row = None;
            self.media.reset();
            self.known_heights.clear();
            self.details_state.clear();
            self.init_details_state();
            self.reset_list();
            return;
        }
        if reparsed && !self.details_state.is_empty() {
            // The parse-order id can be reused after inserting or deleting a
            // disclosure. Keep runtime state only for surviving summaries.
            let old_summaries = old_rows
                .iter()
                .filter_map(|row| row.details_summary())
                .collect::<HashMap<_, _>>();
            let summaries = self
                .rows
                .iter()
                .filter_map(|row| row.details_summary())
                .collect::<HashMap<_, _>>();
            self.details_state.retain(|id, _| {
                old_summaries
                    .get(id)
                    .zip(summaries.get(id))
                    .is_some_and(|(old, new)| old == new)
            });
        }
        self.init_details_state();
        let same_layout = |old: &Arc<Row>, new: &Arc<Row>| {
            old.same_layout(new)
                && old.is_hidden(&old_details) == new.is_hidden(&self.details_state)
        };
        let prefix = old_rows
            .iter()
            .zip(&self.rows)
            .take_while(|(old, new)| same_layout(old, new))
            .count();
        let suffix = old_rows[prefix..]
            .iter()
            .rev()
            .zip(self.rows[prefix..].iter().rev())
            .take_while(|(old, new)| same_layout(old, new))
            .count();
        let removed = prefix..old_rows.len() - suffix;
        let inserted = self.rows.len() - suffix - prefix;
        if removed.is_empty() && inserted == 0 {
            return;
        }

        let top = self.list.logical_scroll_top();
        let replaced_top = removed.contains(&top.item_ix);
        let old_top = old_rows.get(top.item_ix).map(|row| row.source_line);
        self.anchor_row = self
            .anchor_row
            .and_then(|row| row_after_splice(row, &removed, inserted));
        self.known_heights = std::mem::take(&mut self.known_heights)
            .into_iter()
            .filter_map(|(row, height)| Some((row_after_splice(row, &removed, inserted)?, height)))
            .collect();
        self.media.rebase_waiters(&removed, inserted);
        if removed.len() == inserted {
            self.list.remeasure_items(removed);
        } else {
            self.list.splice(removed, inserted);
            if replaced_top
                && let Some(row) = old_top.and_then(|line| self.row_at_source_line(line))
            {
                self.list.scroll_to(gpui::ListOffset {
                    item_ix: row,
                    offset_in_item: px(0.),
                });
            }
        }
        // The first retained row's leading margin depends on its predecessor.
        if let Some(successor) =
            (prefix + inserted..self.rows.len()).find(|row| !self.row_is_hidden(&self.rows[*row]))
        {
            self.known_heights.remove(&successor);
            self.list.remeasure_items(successor..successor + 1);
        }
    }

    /// Seed new disclosures without discarding those inside folded headings.
    fn init_details_state(&mut self) {
        for row in &self.rows {
            if let RowKind::DetailsSummary { id, open, .. } = &row.kind {
                self.details_state.entry(*id).or_insert(*open);
            }
        }
    }

    fn details_is_open(&self, id: usize) -> bool {
        self.details_state.get(&id).copied().unwrap_or(true)
    }

    fn row_is_hidden(&self, row: &Row) -> bool {
        row.is_hidden(&self.details_state)
    }

    /// Nearest painted row above `index`, skipping collapsed disclosure bodies.
    fn visible_predecessor(&self, index: usize) -> Option<usize> {
        (0..index).rev().find(|candidate| {
            self.rows
                .get(*candidate)
                .is_some_and(|row| !self.row_is_hidden(row))
        })
    }

    /// Contiguous row range controlled by one disclosure (its body only).
    fn details_body_range(&self, id: usize) -> Range<usize> {
        let mut start = None;
        let mut end = 0;
        for (index, row) in self.rows.iter().enumerate() {
            if row.hidden_by.contains(&id) {
                start.get_or_insert(index);
                end = index + 1;
            }
        }
        start.map(|start| start..end).unwrap_or(0..0)
    }

    fn remeasure_details(&mut self, id: usize) {
        let range = self.details_body_range(id);
        if range.is_empty() {
            return;
        }
        for row in range.clone() {
            self.known_heights.remove(&row);
        }
        self.list.remeasure_items(range);
    }

    /// Toggle one summary row without changing the document source.
    ///
    /// The header row is the scroll anchor: when the body above the user's
    /// current top row collapses, the reader moves back to the summary instead
    /// of leaving the viewport in an empty hidden range. Otherwise the existing
    /// byte/source anchor is restored exactly.
    fn toggle_details(
        &mut self,
        id: usize,
        summary_row: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(open) = self.details_state.get_mut(&id) else {
            return;
        };
        *open = !*open;
        self.remeasure_details(id);
        let top = self.list.logical_scroll_top();
        let top_hidden = self
            .rows
            .get(top.item_ix)
            .is_some_and(|row| self.row_is_hidden(row));
        if top_hidden {
            self.list.scroll_to(gpui::ListOffset {
                item_ix: summary_row.min(self.rows.len().saturating_sub(1)),
                offset_in_item: px(0.),
            });
        } else {
            self.list.scroll_to(top);
        }
        window.refresh();
        cx.notify();
    }

    fn row_at_source_line(&self, line: usize) -> Option<usize> {
        indexed_row_for_line(&self.source_order, line)
    }

    fn table_position(&self, index: usize) -> (usize, usize) {
        match self.rows.get(index).map(|row| &row.kind) {
            Some(RowKind::TableHeader { row_count, .. }) => (1, *row_count),
            Some(RowKind::TableRow {
                row_index,
                row_count,
                ..
            }) => (row_index + 1, *row_count),
            _ => (0, 0),
        }
    }

    fn scroll_to_anchor_inner(&mut self, anchor: ReaderViewportAnchor) {
        let Some(row) = self.row_at_source_line(anchor.source_line) else {
            return;
        };
        let entry = &self.rows[row];
        let anchor = ReaderViewportAnchor::new(anchor.source_line, anchor.intra_row);
        let fraction = row_fraction_for_anchor(entry, anchor);
        let height = self
            .known_heights
            .get(&row)
            .copied()
            .or_else(|| self.measured_height(row))
            .unwrap_or_else(|| self.estimated_height(row));
        let offset = if fraction > 0. && height > 0. {
            px(height * fraction)
        } else {
            px(0.)
        };
        self.list.scroll_to(gpui::ListOffset {
            item_ix: row,
            offset_in_item: offset,
        });
    }

    fn measured_height(&self, row: usize) -> Option<f32> {
        self.list
            .bounds_for_item(row)
            .map(|bounds| f32::from(bounds.size.height))
            .filter(|height| height.is_finite() && *height > 0.)
    }

    fn learn_visible_heights(&mut self) {
        let Some(first) = self.list.logical_scroll_top().item_ix.checked_sub(1) else {
            self.learn_heights_from(0);
            return;
        };
        self.learn_heights_from(first);
    }

    fn learn_heights_from(&mut self, first: usize) {
        // The list only materializes a bounded viewport and overdraw. Recording
        // all materialized rows is cheap and gives the next surface transition
        // an exact fraction for anything the reader is currently showing.
        let limit = (first + 96).min(self.rows.len());
        for row in first..limit {
            let Some(height) = self.measured_height(row) else {
                continue;
            };
            self.known_heights.insert(row, height);
        }
    }

    /// Let GPUI replace the old size while preserving the exact list anchor.
    fn remeasure_media_rows(&mut self, rows: &[usize]) {
        for &row in rows {
            if row < self.rows.len() {
                self.known_heights.remove(&row);
                self.list.remeasure_items(row..row + 1);
            }
        }
    }

    fn heading_size(&self, level: u8) -> f32 {
        self.font_size * heading_scale(level)
    }

    fn footnote_size(&self) -> f32 {
        (self.font_size - 2.).max(12.)
    }

    fn body_size(&self, row: &Row) -> f32 {
        if row.footnote {
            self.footnote_size()
        } else if row.quote_depth > 0 {
            (self.font_size - 1.).max(12.)
        } else {
            self.font_size
        }
    }

    /// MiaoYan collapses block margins. Virtual rows cannot collapse CSS
    /// margins, so encode the collapsed gap as the current row's top leading.
    fn row_gap(&self, index: usize) -> f32 {
        let Some(row) = self.rows.get(index) else {
            return 0.;
        };
        if self.row_is_hidden(row) {
            return 0.;
        }
        let Some(previous_index) = self.visible_predecessor(index) else {
            // Keep the inset inside the first list row so it scrolls away
            // with the document and the painted positions match row bounds.
            return DOCUMENT_TOP_INSET;
        };
        let Some(previous) = self.rows.get(previous_index) else {
            return 0.;
        };
        if matches!(
            row.kind,
            RowKind::TableRow { .. } | RowKind::Code { first: false, .. }
        ) {
            return 0.;
        }
        if row.quote_depth != previous.quote_depth {
            return self.font_size * PARAGRAPH_GAP_EM;
        }
        if let RowKind::Heading { level, .. } = row.kind {
            return self.font_size * heading_top_gap_em(level);
        }
        if let RowKind::Heading { level, .. } = previous.kind {
            return self.font_size * heading_bottom_gap_em(level);
        }
        if matches!(row.kind, RowKind::List { .. }) && matches!(previous.kind, RowKind::List { .. })
        {
            return self.font_size * LIST_GAP_EM;
        }
        if matches!(row.kind, RowKind::Footnote { .. }) && !previous.footnote {
            return self.font_size * 2.2;
        }
        if row.footnote {
            return self.font_size * 0.55;
        }
        if row.quote_depth > 0 {
            return self.font_size * LIST_GAP_EM;
        }
        self.font_size * PARAGRAPH_GAP_EM
    }

    fn estimated_height(&self, row: usize) -> f32 {
        let Some(entry) = self.rows.get(row) else {
            return 0.;
        };
        if self.row_is_hidden(entry) {
            return 0.;
        }
        let size = self.body_size(entry);
        let line_height = size * READING_LINE_RATIO;
        let columns = (self.content_width / size.max(8.)).max(12.);
        match &entry.kind {
            RowKind::Heading { level, text, media } => {
                let heading = self.heading_size(*level);
                let lines = (text.text.chars().count() as f32 / columns).ceil().max(1.);
                heading * READING_HEADING_RATIO * lines + media.len() as f32 * 140.
            }
            RowKind::Paragraph { text, media } | RowKind::DetailsSummary { text, media, .. } => {
                let lines = (text.text.chars().count() as f32 / columns).ceil().max(1.);
                lines * line_height + media.len() as f32 * 140.
            }
            RowKind::List { text, media, .. } => {
                let lines = (text.text.chars().count() as f32 / (columns - 2.))
                    .ceil()
                    .max(1.);
                lines * line_height + media.len() as f32 * 140.
            }
            RowKind::Code {
                language,
                text,
                first,
                last,
                ..
            } => {
                let lines = text.lines().count().max(1) as f32;
                lines * self.code_line_height()
                    + if *first {
                        CODE_VERTICAL_PADDING
                            + if language.as_deref().is_some_and(|value| !value.is_empty()) {
                                CODE_LANGUAGE_BADGE_HEIGHT + CODE_LANGUAGE_BADGE_GAP
                            } else {
                                0.
                            }
                    } else {
                        0.
                    }
                    + if *last { CODE_VERTICAL_PADDING } else { 0. }
            }
            RowKind::TableHeader { .. } | RowKind::TableRow { .. } => self.font_size * 1.42 + 16.,
            RowKind::Rule => 33.,
            RowKind::Footnote { text, media, .. } => {
                let lines = (text.text.chars().count() as f32 / columns).ceil().max(1.);
                lines * line_height + media.len() as f32 * 140.
            }
            RowKind::Media(_) => 180.,
        }
    }

    fn code_line_height(&self) -> f32 {
        self.font_size * zorite_editor::LINE_HEIGHT_RATIO
    }

    fn jump_to_row(&mut self, row: usize, cx: &mut Context<Self>) {
        self.reveal_row(row);
        self.anchor_row = Some(row);
        cx.notify();
    }

    fn reveal_row(&mut self, row: usize) {
        // Explicit navigation into a collapsed disclosure opens its ancestors
        // so the jump target is actually painted.
        if let Some(entry) = self.rows.get(row) {
            let hidden_by = entry.hidden_by.clone();
            for id in hidden_by {
                self.details_state.insert(id, true);
                self.remeasure_details(id);
            }
        }
        self.list.scroll_to(gpui::ListOffset {
            item_ix: row,
            offset_in_item: px(0.),
        });
    }

    fn activate_link(
        &mut self,
        display_revision: u64,
        link: &LinkSpan,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if display_revision != self.display_revision {
            return;
        }
        if matches!(
            link.kind,
            ReaderTargetKind::Anchor | ReaderTargetKind::Footnote
        ) && self.jump_to_anchor(&link.target, cx)
        {
            // The reader handles same-document navigation itself. The event is
            // still emitted so a host can update outline/history state.
        }
        let source = SharedString::from(link.target.clone());
        cx.emit(ReaderEvent::Activated {
            display_revision,
            source,
            kind: link.kind,
            local: link.local,
            line: Some(link.line),
            image_range: None,
            image_media: None,
        });
        window.refresh();
    }

    fn activate_image(
        &mut self,
        display_revision: u64,
        link: &LinkSpan,
        image_range: Option<Range<usize>>,
        image_media: Option<MediaBitmap>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if display_revision != self.display_revision {
            return;
        }
        cx.emit(ReaderEvent::Activated {
            display_revision,
            source: SharedString::from(link.target.clone()),
            kind: ReaderTargetKind::Image,
            local: link.local,
            line: Some(link.line),
            image_range,
            image_media,
        });
        window.refresh();
    }

    fn source_line_text(&self, line: usize) -> Option<&str> {
        let source = self.source();
        source_line_bounds(source, line).map(|range| &source[range])
    }

    fn request_heading_fold(
        &mut self,
        index: usize,
        painted: &Arc<Row>,
        folded: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(row) = self.rows.get(index) else {
            return;
        };
        if !Arc::ptr_eq(row, painted) || !row.foldable_heading || self.row_is_hidden(row) {
            return;
        }
        cx.emit(ReaderEvent::ToggleHeading {
            display_revision: self.display_revision,
            source_line: row.source_line,
            folded,
        });
    }

    /// Emit the exact source byte that a Reading checkbox wants to toggle.
    ///
    /// The parsed AST supplied the task state and the flattener resolved the
    /// source line. Re-checking the byte against the current snapshot keeps a
    /// queued click from reporting an obsolete marker.
    fn toggle_task(
        &mut self,
        display_revision: u64,
        source_line: usize,
        task: TaskTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if display_revision != self.display_revision {
            return;
        }
        let Some(current) = self.source().as_bytes().get(task.offset).copied() else {
            return;
        };
        let matches = if task.checked {
            matches!(current, b'x' | b'X')
        } else {
            current == b' '
        };
        let Some(line) = self.source_line_text(source_line) else {
            return;
        };
        if !matches {
            return;
        }
        cx.emit(ReaderEvent::ToggleTask {
            display_revision,
            source_line,
            offset: task.offset,
            checked: task.checked,
            line: SharedString::from(line.to_owned()),
        });
        window.refresh();
    }

    fn render_row(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let display_revision = self.display_revision;
        let Some(row) = self.rows.get(index).cloned() else {
            return div().into_any_element();
        };
        if self.row_is_hidden(&row) {
            // Collapsed disclosure bodies stay in the list so source mapping
            // and row indices remain stable; they simply measure and paint at
            // zero height until an ancestor opens.
            return div()
                .id(SharedString::from(format!("reader-row-{index}")))
                .w_full()
                .h(px(0.))
                .into_any_element();
        }
        let palette = DocumentPalette::for_window(window);
        let quoted = row.quote_depth > 0;
        let body_size = self.body_size(&row);
        let line_height = body_size * READING_LINE_RATIO;
        let body_color = if quoted {
            palette.quote_text
        } else {
            palette.body
        };
        let marked = self.anchor_row == Some(index);
        let mut outer = div()
            .id(SharedString::from(format!("reader-row-{index}")))
            .w_full()
            .px(px(prose::CONTENT_INSET))
            .bg(if marked {
                palette.anchor_bg
            } else {
                palette.background
            });
        if marked {
            outer = outer.border_l_3().border_color(palette.anchor_border);
        }
        let a11y = window
            .is_a11y_active()
            .then(|| row.accessibility())
            .flatten();
        // Keep centering on the outer frame. A concrete left margin on this
        // element replaces `mx_auto`'s left margin and pins nested rows to the
        // viewport edge instead of the content column.
        let mut frame = div()
            .id(SharedString::from(format!("reader-content-{index}")))
            .w_full()
            .min_w_0()
            .max_w(px(self.content_width))
            .mx_auto();
        let first_footnote = matches!(row.kind, RowKind::Footnote { .. })
            && index
                .checked_sub(1)
                .and_then(|previous| self.rows.get(previous))
                .is_none_or(|previous| !previous.footnote);
        let top_gap = if first_footnote {
            self.font_size * 2.2
        } else {
            self.row_gap(index)
        };
        let mut inner = div()
            .w_full()
            .min_w_0()
            .pt(px(top_gap))
            .when(row.indent > 0, |this| {
                this.pl(px(row.indent as f32 * body_size * 1.35))
            });
        if first_footnote {
            inner = inner.border_t_1().border_color(palette.rule);
        }
        if let Some(label) = row.quote_label {
            inner = inner.child(
                div()
                    .mb(px(2.))
                    .text_size(px(12.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(palette.accent)
                    .child(label),
            );
        }
        if let Some(a11y) = a11y.as_ref() {
            frame = frame.role(a11y.role).aria_label(a11y.label.clone());
            if let Some(level) = a11y.level {
                frame = frame.aria_level(level);
            }
            if matches!(
                row.kind,
                RowKind::TableHeader { .. } | RowKind::TableRow { .. }
            ) {
                let (row_index, row_count) = self.table_position(index);
                frame = frame.aria_row_index(row_index).aria_row_count(row_count);
                if let Some(columns) = row.table_column_count() {
                    frame = frame.aria_column_count(columns);
                }
            }
        }

        let id_prefix = format!("reader-{index}");
        match &row.kind {
            RowKind::Heading { level, text, media } => {
                let size = self.heading_size(*level);
                inner = inner
                    .text_size(px(size))
                    .line_height(px(size * READING_HEADING_RATIO))
                    .font_weight(FontWeight::BOLD)
                    .text_color(body_color);
                let mut body = div().flex_1().min_w_0();
                let inline_media = media
                    .iter()
                    .enumerate()
                    .filter(|(_, media)| media.placement == MediaPlacement::Inline)
                    .collect::<Vec<_>>();
                if inline_media.is_empty() {
                    body =
                        body.child(self.render_rich(&id_prefix, text, window, cx, palette, false));
                } else {
                    body = body.child(self.render_rich_with_inline_media(
                        index,
                        &id_prefix,
                        text,
                        &inline_media,
                        window,
                        cx,
                        palette,
                        false,
                        TextAlign::Left,
                    ));
                }
                for (media_index, media) in media.iter().enumerate() {
                    if media.placement == MediaPlacement::Block {
                        body = body.child(self.render_media(index, media_index, media, window, cx));
                    }
                }
                if row.foldable_heading {
                    let source_line = row.source_line;
                    let folded = self.folded_heads.binary_search(&source_line).is_ok();
                    let reader = cx.entity().downgrade();
                    let accessible_reader = reader.clone();
                    let clicked_row = row.clone();
                    let accessible_row = row.clone();
                    let keyboard_row = row.clone();
                    inner = inner.child(
                        div()
                            .id(SharedString::from(format!(
                                "reader-heading-fold-{source_line}"
                            )))
                            .ml(px(-FOLD_INDICATOR_SIZE))
                            .flex()
                            .items_start()
                            .cursor_pointer()
                            .focusable()
                            .tab_stop(true)
                            .focus_visible(|style| style.border_1().border_color(palette.accent))
                            .role(Role::Button)
                            .aria_label(SharedString::from(text.text.clone()))
                            .aria_description(if folded {
                                tr!("展开章节", "Expand section")
                            } else {
                                tr!("收起章节", "Collapse section")
                            })
                            .aria_expanded(!folded)
                            .hover(|style| style.text_color(palette.accent))
                            .on_click(move |_, _, cx: &mut App| {
                                reader
                                    .update(cx, |this, cx| {
                                        this.request_heading_fold(index, &clicked_row, folded, cx)
                                    })
                                    .ok();
                            })
                            .on_key_down(cx.listener(
                                move |this, event: &gpui::KeyDownEvent, window, cx| {
                                    if !is_keyboard_activation(event) {
                                        return;
                                    }
                                    this.request_heading_fold(index, &keyboard_row, folded, cx);
                                    window.prevent_default();
                                    cx.stop_propagation();
                                },
                            ))
                            .on_a11y_action(AccessibleAction::Click, move |_, _, cx| {
                                accessible_reader
                                    .update(cx, |this, cx| {
                                        this.request_heading_fold(
                                            index,
                                            &accessible_row,
                                            folded,
                                            cx,
                                        )
                                    })
                                    .ok();
                            })
                            .child(reader_fold_indicator(
                                index,
                                window.pixel_snap(px(size * READING_HEADING_RATIO)),
                                !folded,
                                palette.marker,
                            ))
                            .child(body),
                    );
                } else {
                    inner = inner.child(body);
                }
            }
            RowKind::Paragraph { text, media } => {
                inner = inner
                    .text_size(px(body_size))
                    .line_height(px(line_height))
                    .text_color(body_color);
                let inline_media = media
                    .iter()
                    .enumerate()
                    .filter(|(_, media)| media.placement == MediaPlacement::Inline)
                    .collect::<Vec<_>>();
                if inline_media.is_empty() {
                    inner =
                        inner.child(self.render_rich(&id_prefix, text, window, cx, palette, false));
                } else {
                    inner = inner.child(self.render_rich_with_inline_media(
                        index,
                        &id_prefix,
                        text,
                        &inline_media,
                        window,
                        cx,
                        palette,
                        false,
                        TextAlign::Left,
                    ));
                }
                for (media_index, media) in media.iter().enumerate() {
                    if media.placement == MediaPlacement::Block {
                        inner =
                            inner.child(self.render_media(index, media_index, media, window, cx));
                    }
                }
            }
            RowKind::DetailsSummary {
                id, text, media, ..
            } => {
                let open = self.details_is_open(*id);
                let details_id = *id;
                let reader = cx.entity().downgrade();
                let click_reader = reader.clone();
                let inline_media = media
                    .iter()
                    .enumerate()
                    .filter(|(_, media)| media.placement == MediaPlacement::Inline)
                    .collect::<Vec<_>>();
                let mut body = div().flex_1().min_w_0();
                if inline_media.is_empty() {
                    body =
                        body.child(self.render_rich(&id_prefix, text, window, cx, palette, false));
                } else {
                    body = body.child(self.render_rich_with_inline_media(
                        index,
                        &id_prefix,
                        text,
                        &inline_media,
                        window,
                        cx,
                        palette,
                        false,
                        TextAlign::Left,
                    ));
                }
                for (media_index, media) in media.iter().enumerate() {
                    if media.placement == MediaPlacement::Block {
                        body = body.child(self.render_media(index, media_index, media, window, cx));
                    }
                }
                let label = if open {
                    tr!("收起详情", "Collapse details")
                } else {
                    tr!("展开详情", "Expand details")
                };
                let aria_label = if text.text.trim().is_empty() {
                    SharedString::from(label)
                } else {
                    SharedString::from(text.text.clone())
                };
                let header = div()
                    .id(SharedString::from(format!("reader-details-{index}")))
                    .w_full()
                    .flex()
                    .items_start()
                    .gap(px((body_size * 0.35).max(4.)))
                    .text_size(px(body_size))
                    .line_height(px(line_height))
                    .font_weight(FontWeight::BOLD)
                    .text_color(body_color)
                    .cursor_pointer()
                    .focusable()
                    .tab_stop(true)
                    .focus_visible(|style| style.border_1().border_color(palette.accent))
                    .role(Role::Button)
                    .aria_label(aria_label)
                    .aria_description(tr!(
                        "点击展开或收起详情。",
                        "Click to expand or collapse details."
                    ))
                    .aria_expanded(open)
                    .hover(|style| style.text_color(palette.accent))
                    .on_click(move |_, window, cx: &mut App| {
                        click_reader
                            .update(cx, |this, cx| {
                                this.toggle_details(details_id, index, window, cx)
                            })
                            .ok();
                    })
                    .on_key_down(cx.listener(
                        move |this, event: &gpui::KeyDownEvent, window, cx| {
                            if !is_keyboard_activation(event) {
                                return;
                            }
                            this.toggle_details(details_id, index, window, cx);
                            window.prevent_default();
                            cx.stop_propagation();
                        },
                    ))
                    .on_a11y_action(AccessibleAction::Click, move |_, window, cx| {
                        reader
                            .update(cx, |this, cx| {
                                this.toggle_details(details_id, index, window, cx)
                            })
                            .ok();
                    })
                    .child(reader_fold_indicator(
                        index,
                        window.pixel_snap(px(line_height)),
                        open,
                        palette.marker,
                    ))
                    .child(body);
                inner = inner.child(header);
            }
            RowKind::List {
                marker,
                text,
                media,
                checked,
                task,
            } => {
                let checked = *checked == Some(true);
                let icon_gap = (body_size * 0.35).max(4.);
                let ordered = marker.ends_with('.');
                let marker_width = body_size * if ordered { 1.4 } else { 1.15 };
                let line = div()
                    .w_full()
                    .flex()
                    .items_start()
                    .gap(px(icon_gap))
                    .text_size(px(body_size))
                    .line_height(px(line_height))
                    .text_color(body_color);
                let unordered_depth = (!ordered && task.is_none()).then_some(row.indent);
                let marker_element = if let Some(task) = *task {
                    let source_line = row.source_line;
                    let reader = cx.entity().downgrade();
                    let click_reader = reader.clone();
                    let box_size = prose::task_box_size(body_size);
                    let corner_radius = (box_size * 0.28).clamp(3.5, 4.5);
                    let check_size = (box_size * 0.68).clamp(9., 11.);
                    let checkbox = if task.checked {
                        div()
                            .w(px(box_size))
                            .h(px(box_size))
                            .rounded(px(corner_radius))
                            .border_1()
                            .border_color(palette.checkbox_bg)
                            .bg(palette.checkbox_bg)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                svg()
                                    .data(TASK_CHECK_SVG)
                                    .w(px(check_size))
                                    .h(px(check_size * 5. / 6.))
                                    .text_color(palette.checkbox_mark),
                            )
                    } else {
                        div()
                            .w(px(box_size))
                            .h(px(box_size))
                            .rounded(px(corner_radius))
                            .border_1()
                            .border_color(palette.checkbox_border)
                    };
                    div()
                        .id(SharedString::from(format!("reader-task-{index}")))
                        .debug_selector(move || format!("reader-task-{index}"))
                        .w(px(marker_width))
                        .h(px(line_height))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .focusable()
                        .tab_stop(true)
                        .focus_visible(|style| style.border_1().border_color(palette.accent))
                        .role(Role::CheckBox)
                        .aria_label(SharedString::from(trf!(
                            "任务：{text}",
                            "Task: {text}",
                            text = text.text.as_str()
                        )))
                        .aria_toggled(if task.checked {
                            Toggled::True
                        } else {
                            Toggled::False
                        })
                        .child(checkbox)
                        .on_click(move |_, window, cx: &mut App| {
                            click_reader
                                .update(cx, |this, cx| {
                                    this.toggle_task(
                                        display_revision,
                                        source_line,
                                        task,
                                        window,
                                        cx,
                                    )
                                })
                                .ok();
                        })
                        .on_key_down(cx.listener(
                            move |this, event: &gpui::KeyDownEvent, window, cx| {
                                if !is_keyboard_activation(event) {
                                    return;
                                }
                                this.toggle_task(display_revision, source_line, task, window, cx);
                                window.prevent_default();
                                cx.stop_propagation();
                            },
                        ))
                        .on_a11y_action(AccessibleAction::Click, move |_, window, cx| {
                            reader
                                .update(cx, |this, cx| {
                                    this.toggle_task(
                                        display_revision,
                                        source_line,
                                        task,
                                        window,
                                        cx,
                                    )
                                })
                                .ok();
                        })
                } else if let Some(depth) = unordered_depth {
                    let geometry = unordered_marker_geometry(depth, body_size);
                    let shape = match geometry.shape {
                        UnorderedMarkerShape::Disc => div()
                            .w(px(geometry.size))
                            .h(px(geometry.size))
                            .rounded_full()
                            .bg(body_color),
                        UnorderedMarkerShape::Circle => div()
                            .w(px(geometry.size))
                            .h(px(geometry.size))
                            .rounded_full()
                            .border(px(geometry.stroke))
                            .border_color(body_color),
                        UnorderedMarkerShape::Square => div()
                            .w(px(geometry.size))
                            .h(px(geometry.size))
                            .bg(body_color),
                    };
                    div()
                        .id(SharedString::from(format!("reader-marker-{index}")))
                        .w(px(marker_width))
                        .h(px(line_height))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(shape)
                } else {
                    div()
                        .id(SharedString::from(format!("reader-marker-{index}")))
                        .w(px(marker_width))
                        .flex_none()
                        .text_color(body_color)
                        .child(marker.clone())
                };
                let inline_media = media
                    .iter()
                    .enumerate()
                    .filter(|(_, media)| media.placement == MediaPlacement::Inline)
                    .collect::<Vec<_>>();
                let mut body = div().flex_1().min_w_0().text_color(if checked {
                    palette.secondary
                } else {
                    body_color
                });
                if inline_media.is_empty() {
                    body = body
                        .child(self.render_rich(&id_prefix, text, window, cx, palette, checked));
                } else {
                    body = body.child(self.render_rich_with_inline_media(
                        index,
                        &id_prefix,
                        text,
                        &inline_media,
                        window,
                        cx,
                        palette,
                        checked,
                        TextAlign::Left,
                    ));
                }
                for (media_index, media) in media.iter().enumerate() {
                    if media.placement == MediaPlacement::Block {
                        body = body.child(self.render_media(index, media_index, media, window, cx));
                    }
                }
                inner = inner.child(line.child(marker_element).child(body));
            }
            RowKind::Code {
                language,
                text,
                highlights,
                first,
                last,
            } => {
                // One fenced block is split into bounded rows for virtualization,
                // but the fragments share one continuous card: only the first
                // fragment has a top edge and only the last has a bottom edge.
                let mut block = div()
                    .w_full()
                    .bg(palette.code_block_bg)
                    .px(px(CODE_HORIZONTAL_PADDING))
                    .overflow_hidden()
                    .when(*first, |this| {
                        this.pt(px(CODE_VERTICAL_PADDING)).rounded_t_md()
                    })
                    .when(*last, |this| {
                        this.pb(px(CODE_VERTICAL_PADDING)).rounded_b_md()
                    });
                if *first
                    && let Some(language) = language.as_deref().filter(|value| !value.is_empty())
                {
                    block = block.child(
                        div()
                            .flex()
                            .justify_end()
                            .mb(px(CODE_LANGUAGE_BADGE_GAP))
                            .child(
                                div()
                                    .debug_selector(move || format!("reader-code-language-{index}"))
                                    .max_w_full()
                                    .h(px(CODE_LANGUAGE_BADGE_HEIGHT))
                                    .px_2()
                                    .rounded_sm()
                                    .bg(palette.code_inline_bg)
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_size(px(11.))
                                    .line_height(px(CODE_LANGUAGE_BADGE_HEIGHT))
                                    .text_color(palette.secondary)
                                    .child(code_language_name(language).to_owned()),
                            ),
                    );
                }
                let display = code_display_text(text);
                let styles = highlights
                    .iter()
                    .filter_map(|span| {
                        let end = span.range.end.min(display.len());
                        if span.range.start >= end {
                            return None;
                        }
                        let mut highlight = HighlightStyle::default();
                        highlight.color = Some(syntax_token_color(span.kind, palette.dark));
                        if span.kind == TokenKind::Comment {
                            highlight.font_style = Some(FontStyle::Italic);
                        }
                        Some((span.range.start..end, highlight))
                    })
                    .collect();
                let styles = with_find_highlight(styles, self.find.range_for(&id_prefix), palette);
                let mut code = StyledText::new(SharedString::from(display));
                if !styles.is_empty() {
                    code = code.with_highlights(styles);
                }
                inner = inner.child(
                    block.child(
                        div()
                            .debug_selector(move || format!("reader-code-body-{index}"))
                            .font(mono_font())
                            .text_size(px(self.font_size))
                            .line_height(px(self.code_line_height()))
                            .text_color(palette.code_text)
                            .whitespace_normal()
                            .child(code),
                    ),
                );
            }
            RowKind::TableHeader {
                cells,
                cell_media,
                alignments,
                metrics,
                last,
                ..
            } => {
                inner = inner.child(self.render_table_row(
                    index, &id_prefix, cells, cell_media, alignments, metrics, true, *last, window,
                    cx, palette,
                ));
            }
            RowKind::TableRow {
                cells,
                cell_media,
                alignments,
                metrics,
                last,
                ..
            } => {
                inner = inner.child(self.render_table_row(
                    index, &id_prefix, cells, cell_media, alignments, metrics, false, *last,
                    window, cx, palette,
                ));
            }
            RowKind::Rule => {
                inner = inner.child(
                    div()
                        .my(px(self.font_size * 0.5))
                        .h(px(1.))
                        .w_full()
                        .bg(palette.rule),
                );
            }
            RowKind::Footnote {
                number,
                text,
                media,
                backlink,
                ..
            } => {
                let size = self.footnote_size();
                let footnote_line = size * READING_LINE_RATIO;
                let mut line = div()
                    .w_full()
                    .flex()
                    .items_start()
                    .gap(px((size * 0.35).max(4.)))
                    .text_size(px(size))
                    .line_height(px(footnote_line))
                    .text_color(palette.secondary)
                    .child(
                        div()
                            .w(px(size * 1.5))
                            .flex_none()
                            .text_color(palette.marker)
                            .child(format!("{number}.")),
                    );
                let mut body = div().flex_1().min_w_0();
                if !text.text.is_empty() {
                    body =
                        body.child(self.render_rich(&id_prefix, text, window, cx, palette, false));
                }
                for (media_index, media) in media.iter().enumerate() {
                    body = body.child(self.render_media(index, media_index, media, window, cx));
                }
                line = line.child(body);
                if let Some(target) = backlink.clone() {
                    let link = LinkSpan {
                        range: 0..0,
                        target,
                        kind: ReaderTargetKind::Anchor,
                        local: true,
                        line: row.source_line,
                    };
                    let reader = cx.entity().downgrade();
                    line = line.child(
                        div()
                            .id(SharedString::from(format!("reader-footnote-back-{index}")))
                            .flex_none()
                            .cursor_pointer()
                            .text_color(palette.link)
                            .child("↩")
                            .on_click(move |_, window, cx: &mut App| {
                                let link = link.clone();
                                reader
                                    .update(cx, |this, cx| {
                                        this.activate_link(display_revision, &link, window, cx)
                                    })
                                    .ok();
                            }),
                    );
                }
                inner = inner.child(line);
            }
            RowKind::Media(media) => {
                inner = inner.child(self.render_media(index, 0, media, window, cx));
            }
        }
        let content = if row.quote_depth > 0 {
            let mut shell = div().w_full().flex().items_stretch();
            for _ in 0..row.quote_depth {
                shell = shell.child(
                    div()
                        .w(px(3.))
                        .flex_none()
                        .mr(px(9.))
                        .bg(palette.quote_border),
                );
            }
            shell.child(div().flex_1().min_w_0().child(inner))
        } else {
            inner
        };
        outer.child(frame.child(content)).into_any_element()
    }

    fn render_rich(
        &mut self,
        id: &str,
        rich: &RichText,
        window: &mut Window,
        cx: &mut Context<Self>,
        palette: DocumentPalette,
        checked: bool,
    ) -> AnyElement {
        self.render_rich_highlighted(
            id,
            rich,
            window,
            cx,
            palette,
            checked,
            self.find.range_for(id),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_rich_highlighted(
        &mut self,
        id: &str,
        rich: &RichText,
        window: &mut Window,
        cx: &mut Context<Self>,
        palette: DocumentPalette,
        checked: bool,
        search_range: Option<Range<usize>>,
    ) -> AnyElement {
        if rich.text.is_empty() {
            return div().into_any_element();
        }
        let link_focus_handles = rich
            .links
            .iter()
            .enumerate()
            .map(|(index, _)| {
                let key = (id.to_owned(), index);
                self.visible_link_focus_keys.insert(key.clone());
                self.link_focus_handles
                    .entry(key)
                    .or_insert_with(|| cx.focus_handle().tab_stop(true))
                    .clone()
            })
            .collect::<Vec<_>>();
        let mut highlights = rich.highlights_for(palette, checked);
        if !rich.highlights.is_empty() || search_range.is_some() {
            if let Some((link, _)) = rich
                .links
                .iter()
                .zip(&link_focus_handles)
                .find(|(_, handle)| handle.is_focused(window))
            {
                let mut focus_style = HighlightStyle::default();
                focus_style.color = Some(palette.accent);
                focus_style.font_weight = Some(FontWeight::BOLD);
                focus_style.underline = Some(UnderlineStyle {
                    thickness: px(1.),
                    color: Some(palette.accent),
                    wavy: false,
                });
                highlights.push((link.range.clone(), focus_style));
            }
        }
        let highlights = with_find_highlight(highlights, search_range, palette);
        let display_revision = self.display_revision;
        let links = rich.links.clone();
        let reader = cx.entity().downgrade();
        let activate = move |index, window: &mut Window, cx: &mut App| {
            let Some(link) = links.get(index).cloned() else {
                return;
            };
            cx.stop_propagation();
            reader
                .update(cx, |this, cx| {
                    this.activate_link(display_revision, &link, window, cx)
                })
                .ok();
        };
        let body = if !rich.scripts.is_empty() && !zorite_markdown::syntax::contains_rtl(&rich.text)
        {
            ReaderTextBody::Scripted(script_text::ScriptText::new(rich, highlights, activate))
        } else {
            let mut text =
                StyledText::new(SharedString::from(rich.text.clone())).with_highlights(highlights);
            if !rich.code_ranges.is_empty() {
                let family = mono_font().family;
                text = text.with_font_family_overrides(
                    rich.code_ranges
                        .iter()
                        .cloned()
                        .map(|range| (range, family.clone())),
                );
            }
            if rich.links.is_empty() {
                ReaderTextBody::Styled(text)
            } else {
                let ranges = rich.links.iter().map(|link| link.range.clone()).collect();
                ReaderTextBody::Interactive(
                    InteractiveText::new(SharedString::from(id.to_owned()), text)
                        .on_click(ranges, activate),
                )
            }
        };
        let text = ReaderTextElement {
            id: ElementId::Name(SharedString::from(id.to_owned())),
            body,
        }
        .into_any_element();
        if rich.links.is_empty() {
            return text;
        }

        let mut wrapper = div().relative().w_full().min_w_0().child(text);
        for (index, link) in rich.links.iter().enumerate() {
            let target = link.clone();
            let key_target = target.clone();
            let reader = cx.entity().downgrade();
            let focus_handle = link_focus_handles[index].clone();
            wrapper = wrapper.child(
                div()
                    .id(SharedString::from(format!("{id}-a11y-link-{index}")))
                    .accessibility_id(SharedString::from(format!("reader-a11y-link-{id}-{index}")))
                    .role(Role::Link)
                    .aria_label(link_accessibility_name(rich, link))
                    .aria_description(link_description(link))
                    .track_focus(&focus_handle)
                    .tab_stop(true)
                    .absolute()
                    .top_0()
                    .left_0()
                    .w_full()
                    .h_full()
                    .on_mouse_down(gpui::MouseButton::Left, |_, window, _| {
                        window.prevent_default();
                    })
                    .on_key_down(cx.listener(
                        move |this, event: &gpui::KeyDownEvent, window, cx| {
                            if !is_keyboard_activation(event) {
                                return;
                            }
                            this.activate_link(display_revision, &key_target, window, cx);
                            window.prevent_default();
                            cx.stop_propagation();
                        },
                    ))
                    .on_a11y_action(AccessibleAction::Click, move |_, window, cx| {
                        reader
                            .update(cx, |this, cx| {
                                this.activate_link(display_revision, &target, window, cx)
                            })
                            .ok();
                    }),
            );
        }
        wrapper.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_rich_with_inline_media(
        &mut self,
        row_index: usize,
        id: &str,
        rich: &RichText,
        media: &[(usize, &MediaSpec)],
        window: &mut Window,
        cx: &mut Context<Self>,
        palette: DocumentPalette,
        checked: bool,
        align: TextAlign,
    ) -> AnyElement {
        let mut row = div()
            .id(SharedString::from(format!("{id}-inline")))
            .w_full()
            .min_w_0()
            .flex()
            .flex_wrap()
            .items_center();
        row = match align {
            TextAlign::Left => row,
            TextAlign::Center => row.justify_center(),
            TextAlign::Right => row.justify_end(),
        };
        let mut cursor = 0usize;
        let mut segment = 0usize;
        let search_range = self.find.range_for(id);
        let slice_highlight = |start: usize, end: usize| {
            let range = search_range.as_ref()?;
            let from = start.max(range.start);
            let to = end.min(range.end);
            (from < to).then(|| from - start..to - start)
        };
        for (media_index, spec) in media {
            let offset = spec.offset.min(rich.text.len());
            if cursor < offset {
                let part = rich.slice(cursor..offset);
                row = row.child(div().flex_shrink(1.).min_w_0().child(
                    self.render_rich_highlighted(
                        &format!("{id}-inline-{segment}"),
                        &part,
                        window,
                        cx,
                        palette,
                        checked,
                        slice_highlight(cursor, offset),
                    ),
                ));
                segment += 1;
            }
            row = row.child(self.render_media(row_index, *media_index, spec, window, cx));
            cursor = offset;
        }
        if cursor < rich.text.len() {
            let part = rich.slice(cursor..rich.text.len());
            row = row.child(
                div()
                    .flex_shrink(1.)
                    .min_w_0()
                    .child(self.render_rich_highlighted(
                        &format!("{id}-inline-{segment}"),
                        &part,
                        window,
                        cx,
                        palette,
                        checked,
                        slice_highlight(cursor, rich.text.len()),
                    )),
            );
        }
        row.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_table_row(
        &mut self,
        row_index: usize,
        id: &str,
        cells: &[RichText],
        cell_media: &[Vec<MediaSpec>],
        alignments: &[Alignment],
        metrics: &TableMetrics,
        header: bool,
        last: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
        palette: DocumentPalette,
    ) -> AnyElement {
        let available = self.row_content_width(&self.rows[row_index]);
        let layout = metrics.resolve(self.font_size, available);
        let header_line = metrics.header_line;
        let max = (layout.total_width - available).max(0.);
        let horizontal = self.table_scroll.offset(header_line).clamp(0., max);
        let display_revision = self.display_revision;
        let columns = layout.widths.len().max(cells.len()).max(1);
        let empty = RichText::default();
        // Use the reader's stronger structural divider rather than the very
        // faint chrome border. Grid lines remain one pixel and do not turn the
        // table into a card with separate boxes.
        let grid_color = palette.quote_border;
        // Borders are painted on only the first top edge, the last bottom edge,
        // and between cells. Adjacent virtual rows therefore form one grid with
        // no double lines or inter-row gaps.
        let mut row = div()
            .id(SharedString::from(id.to_owned()))
            .w(px(layout.total_width))
            .relative()
            .left(px(-horizontal))
            .flex()
            .items_stretch()
            .bg(if header {
                palette.table_header_bg
            } else {
                palette.table_row_bg
            })
            .border_l_1()
            .border_r_1()
            .border_b_1()
            .border_color(grid_color)
            .when(header, |this| {
                this.border_t_1().mt_2().font_weight(FontWeight::BOLD)
            })
            .when(last, |this| this.mb_2())
            .text_color(if header {
                palette.table_header_text
            } else {
                palette.table_body_text
            })
            .text_size(px(prose::table_font_size(self.font_size)))
            .line_height(px(self.font_size * prose::TABLE_LINE_RATIO))
            .overflow_hidden();
        let mut next_media_index = 0;
        for column in 0..columns {
            let cell = cells.get(column).unwrap_or(&empty);
            let align = match alignments.get(column) {
                Some(Alignment::Center) => TextAlign::Center,
                Some(Alignment::Right) => TextAlign::Right,
                _ => TextAlign::Left,
            };
            let width = layout
                .widths
                .get(column)
                .copied()
                .unwrap_or(available / columns as f32);
            let mut cell_div = div()
                .id(SharedString::from(format!("{id}-cell-{column}")))
                .flex_basis(px(width))
                .flex_grow_0()
                .flex_shrink_0()
                .min_w_0()
                .px(px(prose::TABLE_CELL_X))
                .py(px(prose::TABLE_CELL_Y))
                .border_color(grid_color)
                .when(column + 1 < columns, |this| this.border_r_1())
                .text_align(align)
                .whitespace_normal();
            if window.is_a11y_active() {
                cell_div = cell_div
                    .accessibility_id(SharedString::from(format!("reader-cell-{id}-{column}")))
                    .role(if header {
                        Role::ColumnHeader
                    } else {
                        Role::Cell
                    })
                    .aria_label(normalize_accessibility_text(&cell.text))
                    .aria_column_index(column + 1)
                    .aria_column_count(columns);
            }
            if header {
                cell_div = cell_div.font_weight(FontWeight::BOLD);
            }
            let cell_id = format!("{id}-{column}");
            let media = cell_media.get(column).map_or(&[][..], Vec::as_slice);
            if media.is_empty() {
                cell_div =
                    cell_div.child(self.render_rich(&cell_id, cell, window, cx, palette, false));
            } else {
                let media = media
                    .iter()
                    .enumerate()
                    .map(|(index, spec)| (next_media_index + index, spec))
                    .collect::<Vec<_>>();
                next_media_index += media.len();
                cell_div = cell_div.child(self.render_rich_with_inline_media(
                    row_index, &cell_id, cell, &media, window, cx, palette, false, align,
                ));
            }
            row = row.child(cell_div);
        }
        div()
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .on_scroll(cx.listener(move |reader, event, _, cx| {
                if reader.display_revision == display_revision
                    && reader.table_scroll.scroll_wheel(
                        header_line,
                        max,
                        event,
                        px(reader.font_size * prose::TABLE_LINE_RATIO),
                    )
                {
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .child(row)
            .into_any_element()
    }

    fn row_content_width(&self, row: &Row) -> f32 {
        (prose::content_width(self.viewport_width, self.content_width)
            - row.indent as f32 * self.body_size(row) * 1.35
            - row.quote_depth as f32 * 12.)
            .max(1.)
    }

    fn visible_table_bounds(
        &self,
        viewport: Bounds<Pixels>,
    ) -> Vec<(usize, Bounds<Pixels>, f32, bool)> {
        let mut tables: Vec<(usize, Bounds<Pixels>, f32, bool)> = Vec::new();
        let first = self.list.logical_scroll_top().item_ix;
        for index in first..self.rows.len() {
            let Some(bounds) = self.list.bounds_for_item(index) else {
                break;
            };
            if bounds.top() >= viewport.bottom() {
                break;
            }
            let row = &self.rows[index];
            let (metrics, last) = match &row.kind {
                RowKind::TableHeader { metrics, last, .. }
                | RowKind::TableRow { metrics, last, .. } => (metrics, *last),
                _ => continue,
            };
            if bounds.bottom() <= viewport.top() || bounds.size.height <= px(0.) {
                continue;
            }
            let last_row_visible = last && bounds.bottom() <= viewport.bottom();
            if let Some((header, prior, _, finished)) = tables.last_mut()
                && *header == metrics.header_line
            {
                prior.size.height = bounds.bottom().min(viewport.bottom()) - prior.top();
                *finished = last_row_visible;
                continue;
            }
            let writable = prose::content_width(self.viewport_width, self.content_width);
            let available = self.row_content_width(row);
            let left =
                bounds.left() + (bounds.size.width - px(writable)) / 2. + px(writable - available);
            let region = Bounds::from_corners(
                point(left, bounds.top().max(viewport.top())),
                point(left + px(available), bounds.bottom().min(viewport.bottom())),
            );
            let max = (metrics.resolve(self.font_size, available).total_width - available).max(0.);
            tables.push((metrics.header_line, region, max, last_row_visible));
        }
        tables
    }

    fn render_media(
        &mut self,
        row: usize,
        media_index: usize,
        media: &MediaSpec,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = DocumentPalette::for_window(window);
        let math_ink = if media.kind == MediaKind::Math {
            reader_math_ink(&palette)
        } else {
            None
        };
        let diagram_theme = media.kind.is_diagram().then_some(if palette.dark {
            AssetTheme::Dark
        } else {
            AssetTheme::Light
        });
        let slot = self.media.slot(
            media,
            self.document_path.clone(),
            math_ink,
            diagram_theme,
            row,
            cx,
        );
        let inline = media.placement == MediaPlacement::Inline;
        let media_width = if !inline && media.kind == MediaKind::Image {
            self.row_content_width(&self.rows[row])
        } else {
            self.content_width
        };
        let a11y_active = window.is_a11y_active();
        let ids = MediaElementIds::new(row, media_index);
        let mut wrapper = if inline {
            div().id(ids.wrapper.clone()).flex_none().min_w_0()
        } else {
            div().id(ids.wrapper.clone()).w_full().my_2()
        };
        if a11y_active {
            let role = match media.kind {
                MediaKind::Image => Role::Image,
                MediaKind::Math => Role::Math,
                MediaKind::Mermaid | MediaKind::PlantUml | MediaKind::Markmap => Role::Figure,
            };
            wrapper = wrapper
                .accessibility_id(ids.accessibility.clone())
                .role(role)
                .aria_label(media_accessibility_name(media));
        }
        let mut a11y_description =
            trf!("来源：{source}", "Source: {source}", source = media.source);
        match slot {
            MediaSlot::Ready(decoded) => {
                let (width, height) = media_display_size(
                    media.kind,
                    decoded.width,
                    decoded.height,
                    media_width,
                    self.font_size,
                    media.placement,
                    media.width,
                    decoded.pixel_scale,
                );
                let image = img(ImageSource::Render(decoded.image.clone()))
                    .id(ids.image.clone())
                    .debug_selector(|| format!("reader-media-image-{row}-{media_index}"))
                    .w(px(width))
                    .max_w_full()
                    .aspect_ratio(width / height)
                    .flex_none()
                    .when(media.kind == MediaKind::Image, |image| {
                        image.rounded(px(prose::BLOCK_IMAGE_RADIUS))
                    })
                    .object_fit(ObjectFit::Contain);
                if media.kind == MediaKind::Image {
                    let target = LinkSpan {
                        range: 0..0,
                        target: media.source.clone(),
                        kind: ReaderTargetKind::Image,
                        local: !is_url_like(&media.source),
                        line: media.line,
                    };
                    let reader = cx.entity().downgrade();
                    let display_revision = self.display_revision;
                    let image_range = self.revision.image_range(media.source_id);
                    let image_media = MediaBitmap {
                        image: decoded.image.clone(),
                        width: decoded.width,
                        height: decoded.height,
                    };
                    let activate = move |window: &mut Window, cx: &mut App| {
                        cx.stop_propagation();
                        reader
                            .update(cx, |this, cx| {
                                this.activate_image(
                                    display_revision,
                                    &target,
                                    image_range.clone(),
                                    Some(image_media.clone()),
                                    window,
                                    cx,
                                )
                            })
                            .ok();
                    };
                    let accessible_activate = activate.clone();
                    wrapper = wrapper
                        .on_a11y_action(AccessibleAction::Click, move |_, window, cx| {
                            accessible_activate(window, cx)
                        })
                        .child(
                            div()
                                .id(ids.hit.clone())
                                .w(px(width))
                                .max_w_full()
                                .cursor_pointer()
                                .on_click(move |_, window, cx| activate(window, cx))
                                .child(image),
                        );
                } else if inline {
                    wrapper = wrapper.child(image);
                } else {
                    let framed = if media.kind.is_diagram() {
                        div()
                            .w_full()
                            .min_w_0()
                            .flex()
                            .justify_center()
                            .rounded(px(8.))
                            .bg(palette.code_block_bg)
                            .p_3()
                            .child(image)
                            .into_any_element()
                    } else {
                        image.into_any_element()
                    };
                    wrapper = wrapper.child(div().w_full().flex().justify_center().child(framed));
                }
            }
            MediaSlot::Loading { footprint } => {
                a11y_description = trf!(
                    "来源：{source}；正在加载",
                    "Source: {source}; loading",
                    source = media.source
                );
                let message = match media.kind {
                    MediaKind::Math => tr!("正在排版公式…", "Typesetting formula…"),
                    MediaKind::Mermaid => {
                        tr!("正在绘制 Mermaid 图表…", "Rendering Mermaid diagram…")
                    }
                    MediaKind::PlantUml => {
                        tr!("正在绘制 PlantUML 图表…", "Rendering PlantUML diagram…")
                    }
                    MediaKind::Markmap => {
                        tr!("正在绘制 Markmap 思维导图…", "Rendering Markmap mind map…")
                    }
                    MediaKind::Image => tr!("正在载入图片…", "Loading image…"),
                };
                let footprint = footprint.map(|intrinsic| {
                    media_display_size(
                        media.kind,
                        intrinsic.width,
                        intrinsic.height,
                        media_width,
                        self.font_size,
                        media.placement,
                        media.width,
                        intrinsic.pixel_scale,
                    )
                });
                if inline {
                    wrapper = wrapper.child(match footprint {
                        Some((width, height)) => {
                            sized_media_status(&ids, media, message, false, palette, width, height)
                        }
                        None => div()
                            .text_size(px((self.font_size - 2.).max(11.)))
                            .text_color(palette.secondary)
                            .child("…")
                            .into_any_element(),
                    });
                } else {
                    wrapper = wrapper.child(media_placeholder(
                        &ids, media, message, false, palette, footprint,
                    ));
                }
            }
            MediaSlot::Failed { footprint } => {
                let failure = tr!("无法显示此内容", "This content could not be displayed");
                a11y_description = trf!(
                    "来源：{source}；{failure}",
                    "Source: {source}; {failure}",
                    source = media.source,
                    failure = failure,
                );
                let footprint = footprint.map(|intrinsic| {
                    media_display_size(
                        media.kind,
                        intrinsic.width,
                        intrinsic.height,
                        media_width,
                        self.font_size,
                        media.placement,
                        media.width,
                        intrinsic.pixel_scale,
                    )
                });
                if inline {
                    wrapper = wrapper.child(match footprint {
                        Some((width, height)) => {
                            sized_media_status(&ids, media, failure, true, palette, width, height)
                        }
                        None => div()
                            .text_size(px((self.font_size - 2.).max(11.)))
                            .text_color(palette.error_text)
                            .child("⚠")
                            .into_any_element(),
                    });
                } else {
                    wrapper = wrapper.child(media_placeholder(
                        &ids, media, failure, true, palette, footprint,
                    ));
                }
            }
            MediaSlot::Remote => {
                a11y_description = trf!(
                    "远程来源：{source}；阅读视图仅加载 HTTPS 内容",
                    "Remote source: {source}; reading view only loads HTTPS content",
                    source = media.source
                );
                if inline {
                    wrapper = wrapper.child(
                        div()
                            .text_size(px((self.font_size - 2.).max(11.)))
                            .text_color(palette.error_text)
                            .child("⚠"),
                    );
                } else {
                    wrapper = wrapper.child(media_placeholder(
                        &ids,
                        media,
                        tr!(
                            "远程图片仅支持 HTTPS，已跳过加载",
                            "Remote images require HTTPS; loading was skipped"
                        ),
                        true,
                        palette,
                        None,
                    ));
                }
            }
        }
        if a11y_active {
            wrapper = wrapper.aria_description(SharedString::from(a11y_description));
        }
        if !inline && let Some(caption) = media.caption.as_ref() {
            wrapper = wrapper.child(
                div()
                    .w_full()
                    .mt_1()
                    .text_size(px(12.))
                    .text_color(palette.secondary)
                    .text_align(TextAlign::Center)
                    .child(caption.clone()),
            );
        }
        wrapper.into_any_element()
    }
}

fn reader_fold_indicator(
    index: usize,
    line_height: Pixels,
    expanded: bool,
    ink: Hsla,
) -> impl IntoElement {
    div()
        .id(SharedString::from(format!("reader-fold-indicator-{index}")))
        .debug_selector(move || format!("reader-fold-indicator-{index}"))
        .w(px(FOLD_INDICATOR_SIZE))
        .h(line_height)
        .flex_none()
        .child(
            canvas(
                |_, _, _| (),
                move |bounds, (), window, _| {
                    zorite_editor::icon::paint_filled_disclosure(
                        window,
                        fold_indicator_bounds(bounds),
                        expanded,
                        ink,
                    );
                },
            )
            .size_full(),
        )
}

/// Reader-owned wrapper around GPUI's text elements.
///
/// `InteractiveText` deliberately delegates range hit testing, native mouse
/// activation and painting, but its built-in accessibility node is a generic
/// `Label`. The Reader supplies the enclosing heading, paragraph, list item,
/// code block or table cell name instead, so this wrapper leaves the text
/// itself out of the accessibility tree and avoids duplicate announcements.
struct ReaderTextElement {
    id: ElementId,
    body: ReaderTextBody,
}

enum ReaderTextBody {
    Styled(StyledText),
    Interactive(InteractiveText),
    Scripted(script_text::ScriptText),
}

impl Element for ReaderTextElement {
    type RequestLayoutState = ();
    type PrepaintState = Option<gpui::Hitbox>;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let layout = match &mut self.body {
            ReaderTextBody::Styled(text) => {
                <StyledText as Element>::request_layout(text, id, inspector_id, window, cx)
            }
            ReaderTextBody::Interactive(text) => {
                <InteractiveText as Element>::request_layout(text, id, inspector_id, window, cx)
            }
            ReaderTextBody::Scripted(text) => (text.request_layout(window), ()),
        };
        (layout.0, ())
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<gpui::Pixels>,
        request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        match &mut self.body {
            ReaderTextBody::Styled(text) => {
                <StyledText as Element>::prepaint(
                    text,
                    id,
                    inspector_id,
                    bounds,
                    request_layout,
                    window,
                    cx,
                );
                None
            }
            ReaderTextBody::Interactive(text) => Some(<InteractiveText as Element>::prepaint(
                text,
                id,
                inspector_id,
                bounds,
                request_layout,
                window,
                cx,
            )),
            ReaderTextBody::Scripted(text) => text.prepaint(bounds, window, cx),
        }
    }

    fn paint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<gpui::Pixels>,
        request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        match (&mut self.body, prepaint) {
            (ReaderTextBody::Styled(text), _) => <StyledText as Element>::paint(
                text,
                id,
                inspector_id,
                bounds,
                request_layout,
                &mut (),
                window,
                cx,
            ),
            (ReaderTextBody::Interactive(text), Some(hitbox)) => {
                <InteractiveText as Element>::paint(
                    text,
                    id,
                    inspector_id,
                    bounds,
                    request_layout,
                    hitbox,
                    window,
                    cx,
                )
            }
            (ReaderTextBody::Interactive(_), None) => {}
            (ReaderTextBody::Scripted(text), hitbox) => {
                text.paint(id, bounds, hitbox.as_ref(), window, cx)
            }
        }
    }
}

impl IntoElement for ReaderTextElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl EventEmitter<ReaderEvent> for Reader {}

impl Render for Reader {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The list materializes rows after render builds its root element, so
        // keep one prior visible/overdraw window until this pass repopulates it.
        let visible_link_focus_keys = &self.visible_link_focus_keys;
        self.link_focus_handles.retain(|key, handle| {
            visible_link_focus_keys.contains(key) || handle.is_focused(window)
        });
        self.visible_link_focus_keys.clear();
        let palette = DocumentPalette::for_window(window);
        let processor = cx.processor(|this, index, window, cx| this.render_row(index, window, cx));
        let reader = cx.entity().downgrade();
        let state = self.list.clone();
        let end_padding = READING_END_PADDING.min(self.viewport_height * 0.12);
        div()
            .on_children_prepainted(move |bounds, _, cx| {
                if let Some(bounds) = bounds.first() {
                    let width = f32::from(bounds.size.width);
                    let height = f32::from(bounds.size.height);
                    let _ = reader.update(cx, |reader, cx| {
                        if (reader.viewport_width - width).abs() > 0.5 {
                            reader.viewport_width = width;
                            reader.list.remeasure();
                            cx.notify();
                        }
                        if (height - reader.viewport_height).abs() > 0.5 {
                            reader.viewport_height = height;
                            cx.notify();
                        }
                    });
                }
            })
            .id("native-markdown-reader")
            .accessibility_id("inkling-reader")
            .role(Role::Document)
            .aria_label(tr!("Markdown 阅读视图", "Markdown reading view"))
            .aria_description(tr!(
                "只读文档，仅包含当前可见的内容。",
                "Read-only document; only currently visible content is included."
            ))
            .on_key_down(cx.listener(|_, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key != "tab"
                    || event.keystroke.modifiers.control
                    || event.keystroke.modifiers.alt
                    || event.keystroke.modifiers.platform
                {
                    return;
                }
                if event.keystroke.modifiers.shift {
                    window.focus_prev(cx);
                } else {
                    window.focus_next(cx);
                }
                window.prevent_default();
                cx.stop_propagation();
            }))
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(palette.background)
            .text_color(palette.body)
            .child(
                list(state, move |index, window, cx| processor(index, window, cx))
                    .size_full()
                    .pb(px(end_padding)),
            )
            .child(ReaderTableScrollbars(cx.entity()))
            .child(vertical_scrollbar(
                "inkling-reader-scrollbar",
                cx.entity(),
                palette,
                |reader, _cx| {
                    let max_offset = f32::from(reader.list.max_offset_for_scrollbar().y).max(0.);
                    let offset =
                        (-f32::from(reader.list.scroll_px_offset_for_scrollbar().y)).max(0.);
                    (offset, max_offset)
                },
                |reader, offset, _window, cx| {
                    reader
                        .list
                        .set_offset_from_scrollbar(point(px(0.), -px(offset)));
                    cx.notify();
                },
                |reader, dragging, cx| {
                    if dragging {
                        reader.list.scrollbar_drag_started();
                    } else {
                        reader.list.scrollbar_drag_ended();
                    }
                    cx.notify();
                },
            ))
    }
}

fn table_scroll_strip(bounds: Bounds<Pixels>, last: bool) -> Bounds<Pixels> {
    let strip_height = if last {
        zorite_editor::prose::TABLE_CELL_Y
    } else {
        TABLE_SCROLL_STRIP_HEIGHT
    };
    Bounds::new(
        point(bounds.left(), bounds.bottom() - px(strip_height)),
        size(bounds.size.width, px(strip_height)),
    )
    .intersect(&bounds)
}

struct ReaderTableScrollbars(gpui::Entity<Reader>);

impl IntoElement for ReaderTableScrollbars {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl Element for ReaderTableScrollbars {
    type RequestLayoutState = ();
    type PrepaintState = Vec<TableScrollbar>;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let style = gpui::StyleRefinement::default()
            .absolute()
            .top_0()
            .left_0()
            .size_full();
        let mut layout = Style::default();
        gpui::Refineable::refine(&mut layout, &style);
        (window.request_layout(layout, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let reader = self.0.read(cx);
        reader
            .visible_table_bounds(bounds)
            .into_iter()
            .filter_map(|(header, bounds, max, last)| {
                TableScrollbar::prepaint(
                    header,
                    table_scroll_strip(bounds, last),
                    reader.table_scroll.offset(header),
                    max,
                    window,
                )
            })
            .collect()
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        bars: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let state = &self.0.read(cx).table_scroll;
        let palette = DocumentPalette::for_window(window);
        for bar in bars {
            bar.paint(state, &self.0, palette, window);
        }
    }
}

#[derive(Default)]
struct ReaderFind {
    query: String,
    hits: Vec<ReaderFindHit>,
    active: Option<usize>,
}

struct ReaderFindHit {
    row: usize,
    column: Option<usize>,
    range: Range<usize>,
}

impl ReaderFind {
    fn new(query: &str, rows: &[Arc<Row>]) -> Self {
        let mut find = Self {
            query: query.to_owned(),
            ..Default::default()
        };
        if query.is_empty() {
            return find;
        }
        for (row, entry) in rows.iter().enumerate() {
            let mut search = |column, text: &str| {
                find.hits.extend(
                    text.match_indices(query)
                        .map(|(start, matched)| ReaderFindHit {
                            row,
                            column,
                            range: start..start + matched.len(),
                        }),
                );
            };
            match &entry.kind {
                RowKind::Heading { text, .. }
                | RowKind::Paragraph { text, .. }
                | RowKind::List { text, .. }
                | RowKind::Footnote { text, .. }
                | RowKind::DetailsSummary { text, .. } => search(None, &text.text),
                RowKind::Code { text, .. } => search(None, code_display_text(text)),
                RowKind::TableHeader { cells, .. } | RowKind::TableRow { cells, .. } => {
                    for (column, cell) in cells.iter().enumerate() {
                        search(Some(column), &cell.text);
                    }
                }
                RowKind::Rule | RowKind::Media(_) => {}
            }
        }
        find
    }

    fn range_for(&self, text_id: &str) -> Option<Range<usize>> {
        let active = self.hits.get(self.active?)?;
        let coords = text_id.strip_prefix("reader-")?;
        let (row, column) = coords
            .split_once('-')
            .map_or((coords, None), |(row, col)| (row, Some(col)));
        (row.parse::<usize>().ok()? == active.row
            && column.and_then(|col| col.parse::<usize>().ok()) == active.column)
            .then(|| active.range.clone())
    }
}

fn with_find_highlight(
    base: Vec<(Range<usize>, HighlightStyle)>,
    search: Option<Range<usize>>,
    palette: DocumentPalette,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let Some(search) = search else { return base };
    let shell = ShellPalette::for_document(&palette);
    let highlight = |mut style: HighlightStyle| {
        style.color = Some(gpui::rgb(shell.search_match_text).into());
        style.background_color = Some(gpui::rgb(shell.search_match_bg).into());
        style
    };
    let mut styles = Vec::with_capacity(base.len() + 3);
    let mut next = search.start;
    for (range, style) in base {
        if range.end <= search.start || range.start >= search.end {
            if range.start >= search.end && next < search.end {
                styles.push((next..search.end, highlight(HighlightStyle::default())));
                next = search.end;
            }
            styles.push((range, style));
            continue;
        }
        if range.start < search.start {
            styles.push((range.start..search.start, style));
        }
        let start = range.start.max(search.start);
        let end = range.end.min(search.end);
        if next < start {
            styles.push((next..start, highlight(HighlightStyle::default())));
        }
        styles.push((start..end, highlight(style)));
        next = end;
        if range.end > search.end {
            styles.push((search.end..range.end, style));
        }
    }
    if next < search.end {
        styles.push((next..search.end, highlight(HighlightStyle::default())));
    }
    styles
}

#[derive(Clone)]
struct Row {
    kind: RowKind,
    source_line: usize,
    /// Exclusive end of the source lines represented by this semantic row.
    /// Most rows span one line; code chunks and rendered media can span more.
    source_end_line: usize,
    indent: usize,
    quote_depth: usize,
    quote_label: Option<&'static str>,
    footnote: bool,
    /// This root Markdown heading has a section body and can toggle its fold.
    foldable_heading: bool,
    /// Enclosing disclosure ids that must be open for this row to paint.
    hidden_by: Vec<usize>,
}

impl Row {
    fn details_summary(&self) -> Option<(usize, (bool, &str))> {
        match &self.kind {
            RowKind::DetailsSummary { id, open, text, .. } => Some((*id, (*open, &text.text))),
            _ => None,
        }
    }

    fn is_hidden(&self, details: &HashMap<usize, bool>) -> bool {
        self.hidden_by
            .iter()
            .any(|id| !details.get(id).copied().unwrap_or(true))
    }

    fn same_layout(&self, other: &Self) -> bool {
        self.indent == other.indent
            && self.quote_depth == other.quote_depth
            && self.quote_label == other.quote_label
            && self.footnote == other.footnote
            && self.foldable_heading == other.foldable_heading
            && self.kind.same_layout(&other.kind)
    }

    fn source_line_count(&self) -> usize {
        self.source_end_line.saturating_sub(self.source_line).max(1)
    }

    /// Number of columns exposed for a table row. The header and body rows
    /// share `TableMetrics`, so even a short visible row reports the whole
    /// table width instead of only its own cell count.
    fn table_column_count(&self) -> Option<usize> {
        match &self.kind {
            RowKind::TableHeader { cells, metrics, .. }
            | RowKind::TableRow { cells, metrics, .. } => {
                Some(metrics.column_units.len().max(cells.len()).max(1))
            }
            _ => None,
        }
    }

    fn accessibility(&self) -> Option<RowAccessibility> {
        let semantics = match &self.kind {
            RowKind::Heading { level, text, media } => RowAccessibility {
                role: Role::Heading,
                label: rich_accessibility_label(text, media),
                level: Some(*level as usize),
            },
            RowKind::Paragraph { text, media } => RowAccessibility {
                role: Role::Paragraph,
                label: rich_accessibility_label(text, media),
                level: None,
            },
            RowKind::List {
                marker,
                text,
                media,
                ..
            } => RowAccessibility {
                role: Role::ListItem,
                label: format!(
                    "{} {}",
                    list_marker_accessibility_label(marker),
                    rich_accessibility_label(text, media)
                )
                .trim()
                .to_owned(),
                level: None,
            },
            RowKind::Code {
                language,
                text,
                first,
                ..
            } => {
                let language = first
                    .then(|| language.as_deref())
                    .flatten()
                    .filter(|language| !language.trim().is_empty());
                RowAccessibility {
                    role: Role::Code,
                    label: match language {
                        Some(language) => trf!(
                            "{language} 代码\n{text}",
                            "{language} code\n{text}",
                            language = language,
                            text = text
                        ),
                        None => trf!("代码\n{text}", "Code\n{text}", text = text),
                    },
                    level: None,
                }
            }
            RowKind::TableHeader { cells, .. } => {
                let label = table_row_accessibility_label(cells);
                RowAccessibility {
                    role: Role::Row,
                    label: if label.is_empty() {
                        tr!("表头", "Header").to_owned()
                    } else {
                        trf!("表头：{label}", "Header: {label}", label = label)
                    },
                    level: None,
                }
            }
            RowKind::TableRow { cells, .. } => {
                let label = table_row_accessibility_label(cells);
                RowAccessibility {
                    role: Role::Row,
                    label: if label.is_empty() {
                        tr!("表格行", "Table row").to_owned()
                    } else {
                        label
                    },
                    level: None,
                }
            }
            RowKind::Rule => RowAccessibility {
                role: Role::Label,
                label: tr!("分隔线", "Separator").to_owned(),
                level: None,
            },
            RowKind::Footnote {
                label,
                number,
                text,
                media,
                ..
            } => RowAccessibility {
                role: Role::Note,
                label: if label.trim().is_empty() {
                    trf!(
                        "脚注 {number}：{label}",
                        "Footnote {number}: {label}",
                        number = number,
                        label = rich_accessibility_label(text, media)
                    )
                } else {
                    trf!(
                        "脚注 {number}（{label}）：{text}",
                        "Footnote {number} ({label}): {text}",
                        number = number,
                        label = label,
                        text = rich_accessibility_label(text, media),
                    )
                },
                level: None,
            },
            RowKind::Media(_) => return None,
            // The interactive summary header carries its own button semantics.
            RowKind::DetailsSummary { .. } => return None,
        };
        Some(semantics)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RowAccessibility {
    role: Role,
    label: String,
    level: Option<usize>,
}

fn rich_accessibility_label(text: &RichText, media: &[MediaSpec]) -> String {
    let text = normalize_accessibility_text(&text.text);
    if !text.is_empty() {
        return text;
    }
    media
        .iter()
        .map(media_accessibility_name)
        .filter(|name| !name.is_empty())
        .collect::<Vec<_>>()
        .join("；")
}

fn table_row_accessibility_label(cells: &[RichText]) -> String {
    cells
        .iter()
        .map(|cell| normalize_accessibility_text(&cell.text))
        .collect::<Vec<_>>()
        .join(" | ")
}

fn list_marker_accessibility_label(marker: &str) -> &'static str {
    match marker {
        "☑" => tr!("已完成列表项", "Completed task"),
        "☐" => tr!("未完成列表项", "Incomplete task"),
        "•" | "◦" | "▪" => tr!("列表项", "List item"),
        _ if marker.ends_with('.') => tr!("有序列表项", "Numbered list item"),
        _ => tr!("列表项", "List item"),
    }
}

fn normalize_accessibility_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn media_accessibility_name(media: &MediaSpec) -> String {
    match media.kind {
        MediaKind::Image => media
            .caption
            .as_deref()
            .map(normalize_accessibility_text)
            .filter(|caption| !caption.is_empty())
            .unwrap_or_else(|| trf!("图片：{label}", "Image: {label}", label = media.label())),
        MediaKind::Math => trf!("公式：{label}", "Formula: {label}", label = media.label()),
        MediaKind::Mermaid => trf!(
            "Mermaid 图表：{label}",
            "Mermaid diagram: {label}",
            label = media.label()
        ),
        MediaKind::PlantUml => trf!(
            "PlantUML 图表：{label}",
            "PlantUML diagram: {label}",
            label = media.label()
        ),
        MediaKind::Markmap => trf!(
            "Markmap 思维导图：{label}",
            "Markmap mind map: {label}",
            label = media.label()
        ),
    }
}

fn link_accessibility_name(rich: &RichText, link: &LinkSpan) -> String {
    let name = rich
        .text
        .get(link.range.clone())
        .map(normalize_accessibility_text)
        .unwrap_or_default();
    if name.is_empty() {
        link.target.clone()
    } else {
        name
    }
}

fn link_description(link: &LinkSpan) -> String {
    let kind = match link.kind {
        ReaderTargetKind::Anchor => tr!("文档内链接", "In-document link"),
        ReaderTargetKind::LocalFile => tr!("本地文件链接", "Local file link"),
        ReaderTargetKind::ExternalUrl => tr!("外部链接", "External link"),
        ReaderTargetKind::Image => tr!("图片", "Image"),
        ReaderTargetKind::Footnote => tr!("脚注", "Footnote"),
    };
    format!("{kind}: {}", link.target)
}

#[cfg(test)]
fn is_table_row(kind: &RowKind) -> bool {
    matches!(kind, RowKind::TableHeader { .. } | RowKind::TableRow { .. })
}

#[derive(Clone)]
enum RowKind {
    Heading {
        level: u8,
        text: RichText,
        media: Vec<MediaSpec>,
    },
    Paragraph {
        text: RichText,
        media: Vec<MediaSpec>,
    },
    List {
        marker: String,
        text: RichText,
        media: Vec<MediaSpec>,
        checked: Option<bool>,
        task: Option<TaskTarget>,
    },
    Code {
        language: Option<String>,
        text: String,
        highlights: Vec<CodeSpan>,
        first: bool,
        last: bool,
    },
    TableHeader {
        cells: Vec<RichText>,
        cell_media: Vec<Vec<MediaSpec>>,
        alignments: Vec<Alignment>,
        metrics: Arc<TableMetrics>,
        last: bool,
        row_count: usize,
    },
    TableRow {
        cells: Vec<RichText>,
        cell_media: Vec<Vec<MediaSpec>>,
        alignments: Vec<Alignment>,
        metrics: Arc<TableMetrics>,
        last: bool,
        row_index: usize,
        row_count: usize,
    },
    Rule,
    Footnote {
        label: String,
        number: usize,
        text: RichText,
        media: Vec<MediaSpec>,
        backlink: Option<String>,
    },
    Media(MediaSpec),
    DetailsSummary {
        id: usize,
        open: bool,
        text: RichText,
        media: Vec<MediaSpec>,
    },
}

impl RowKind {
    /// Compare measured content independently of where it occurs in the source.
    /// Links, image ranges and checkbox state may change without resizing a row.
    fn same_layout(&self, other: &Self) -> bool {
        use RowKind::*;

        let same_rich = |a: &RichText, am: &[MediaSpec], b: &RichText, bm: &[MediaSpec]| {
            a.same_layout(b) && same_media_layout(am, bm)
        };
        match (self, other) {
            (
                Heading {
                    level: a,
                    text,
                    media,
                },
                Heading {
                    level: b,
                    text: other,
                    media: other_media,
                },
            ) => a == b && same_rich(text, media, other, other_media),
            (
                Paragraph { text, media },
                Paragraph {
                    text: other,
                    media: other_media,
                },
            )
            | (
                DetailsSummary { text, media, .. },
                DetailsSummary {
                    text: other,
                    media: other_media,
                    ..
                },
            ) => same_rich(text, media, other, other_media),
            (
                List {
                    marker: a,
                    task: at,
                    text,
                    media,
                    ..
                },
                List {
                    marker: b,
                    task: bt,
                    text: other,
                    media: other_media,
                    ..
                },
            ) => {
                (at.is_some() && bt.is_some() || a == b && at.is_some() == bt.is_some())
                    && same_rich(text, media, other, other_media)
            }
            (
                Code {
                    language,
                    text,
                    highlights,
                    first,
                    last,
                },
                Code {
                    language: other_language,
                    text: other,
                    highlights: other_highlights,
                    first: other_first,
                    last: other_last,
                },
            ) => {
                language == other_language
                    && text == other
                    && highlights == other_highlights
                    && first == other_first
                    && last == other_last
            }
            (
                TableHeader {
                    cells,
                    cell_media,
                    metrics,
                    last,
                    ..
                },
                TableHeader {
                    cells: other,
                    cell_media: other_media,
                    metrics: other_metrics,
                    last: other_last,
                    ..
                },
            )
            | (
                TableRow {
                    cells,
                    cell_media,
                    metrics,
                    last,
                    ..
                },
                TableRow {
                    cells: other,
                    cell_media: other_media,
                    metrics: other_metrics,
                    last: other_last,
                    ..
                },
            ) => {
                last == other_last
                    && metrics == other_metrics
                    && cells.len() == other.len()
                    && cells.iter().zip(other).all(|(a, b)| a.same_layout(b))
                    && cell_media.len() == other_media.len()
                    && cell_media
                        .iter()
                        .zip(other_media)
                        .all(|(a, b)| same_media_layout(a, b))
            }
            (
                Footnote {
                    text,
                    media,
                    number,
                    backlink,
                    ..
                },
                Footnote {
                    text: other,
                    media: other_media,
                    number: other_number,
                    backlink: other_backlink,
                    ..
                },
            ) => {
                number == other_number
                    && backlink.is_some() == other_backlink.is_some()
                    && same_rich(text, media, other, other_media)
            }
            (Rule, Rule) => true,
            (Media(a), Media(b)) => a.same_layout(b),
            _ => false,
        }
    }
}

/// Width guidance shared by every row in one GFM table.
///
/// Natural column widths are estimated from the header plus a bounded,
/// evenly-spaced sample of body rows. Every virtual row holds an `Arc` to the
/// same metrics, so materializing a visible row is O(columns), independent of
/// the table's total row count.
#[derive(Clone, Debug, PartialEq)]
struct TableMetrics {
    column_units: Arc<[f32]>,
    header_line: usize,
    committed: Option<Vec<f32>>,
}

#[derive(Clone, Debug, PartialEq)]
struct TableColumnLayout {
    widths: Vec<f32>,
    total_width: f32,
}

impl TableMetrics {
    fn from_table(
        alignments: &[Alignment],
        headers: &[Vec<Inline>],
        rows: &[Vec<Vec<Inline>>],
    ) -> Self {
        let mut columns = alignments
            .len()
            .max(headers.len())
            .max(rows.first().map_or(0, Vec::len))
            .max(1);
        let mut units = vec![1f32; columns];

        for (column, cell) in headers.iter().enumerate() {
            units[column] = units[column].max(table_cell_units(cell));
        }

        if !rows.is_empty() {
            let stride = rows.len().div_ceil(prose::TABLE_SAMPLE_ROWS).max(1);
            for row_index in (0..rows.len()).step_by(stride) {
                let row = &rows[row_index];
                columns = columns.max(row.len());
                for (column, cell) in row.iter().enumerate() {
                    if column >= units.len() {
                        units.resize(column + 1, 1.);
                    }
                    units[column] = units[column].max(table_cell_units(cell));
                }
            }
            // The last row often carries the widest value and is not guaranteed
            // to land on the sampled stride. Including it costs one extra row.
            let row = rows.last().expect("rows is not empty");
            columns = columns.max(row.len());
            for (column, cell) in row.iter().enumerate() {
                if column >= units.len() {
                    units.resize(column + 1, 1.);
                }
                units[column] = units[column].max(table_cell_units(cell));
            }
        }

        units.resize(columns, 1.);
        Self {
            column_units: units.into(),
            header_line: 0,
            committed: None,
        }
    }

    fn resolve(&self, font_size: f32, available_width: f32) -> TableColumnLayout {
        let widths = column_widths(
            &self.column_units,
            font_size,
            available_width,
            self.committed.as_deref(),
        );
        let total_width = widths.iter().sum();
        TableColumnLayout {
            widths,
            total_width,
        }
    }
}

fn table_cell_units(cell: &[Inline]) -> f32 {
    prose::table_cell_units(&plain_inlines(cell))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TaskTarget {
    /// Absolute UTF-8 byte of the state character inside `[ ]`, `[x]`, `[X]`.
    offset: usize,
    checked: bool,
}

#[derive(Clone)]
struct RichText {
    text: String,
    highlights: Vec<(Range<usize>, HighlightStyle)>,
    code_ranges: Vec<Range<usize>>,
    scripts: Vec<(Range<usize>, Script)>,
    links: Vec<LinkSpan>,
    anchors: Vec<String>,
    footnote_refs: Vec<String>,
}

impl Default for RichText {
    fn default() -> Self {
        Self {
            text: String::new(),
            highlights: Vec::new(),
            code_ranges: Vec::new(),
            scripts: Vec::new(),
            links: Vec::new(),
            anchors: Vec::new(),
            footnote_refs: Vec::new(),
        }
    }
}

impl RichText {
    fn same_layout(&self, other: &Self) -> bool {
        self.text == other.text
            && self.highlights == other.highlights
            && self.code_ranges == other.code_ranges
            && self.scripts == other.scripts
    }

    /// Resolve semantic leaf styles against the window palette at paint time.
    /// Rows are built before the window appearance is known, so `highlights`
    /// deliberately holds only typography/decorations plus transparent color
    /// placeholders.
    fn slice(&self, range: Range<usize>) -> RichText {
        let start = range.start.min(self.text.len());
        let end = range.end.min(self.text.len()).max(start);
        let clip = |item: &Range<usize>| {
            let item_start = item.start.max(start);
            let item_end = item.end.min(end);
            (item_start < item_end).then(|| item_start - start..item_end - start)
        };
        let highlights = self
            .highlights
            .iter()
            .filter_map(|(range, style)| clip(range).map(|clipped| (clipped, *style)))
            .collect();
        let code_ranges = self.code_ranges.iter().filter_map(clip).collect();
        let scripts = self
            .scripts
            .iter()
            .filter_map(|(range, script)| clip(range).map(|range| (range, *script)))
            .collect();
        let links = self
            .links
            .iter()
            .filter_map(|link| {
                let clipped = clip(&link.range)?;
                Some(LinkSpan {
                    range: clipped,
                    target: link.target.clone(),
                    kind: link.kind,
                    local: link.local,
                    line: link.line,
                })
            })
            .collect();
        RichText {
            text: self.text[start..end].to_string(),
            highlights,
            code_ranges,
            scripts,
            links,
            anchors: self.anchors.clone(),
            footnote_refs: self.footnote_refs.clone(),
        }
    }

    fn highlights_for(
        &self,
        palette: DocumentPalette,
        checked: bool,
    ) -> Vec<(Range<usize>, HighlightStyle)> {
        self.highlights
            .iter()
            .map(|(range, base)| {
                let mut highlight = *base;
                if self
                    .code_ranges
                    .iter()
                    .any(|code| code.start <= range.start && code.end >= range.end)
                {
                    highlight.color = Some(palette.code_text);
                    highlight.background_color = Some(palette.code_inline_bg);
                }
                if self
                    .links
                    .iter()
                    .any(|link| link.range.start <= range.start && link.range.end >= range.end)
                {
                    highlight.color = Some(palette.link);
                }
                if let Some(strike) = highlight.strikethrough.as_mut() {
                    *strike = palette.strikethrough_style();
                }
                if checked {
                    // Checked tasks are muted, but only an explicit Markdown
                    // strike may cross out the user's text.
                    highlight.color = Some(palette.secondary);
                }
                (range.clone(), highlight)
            })
            .collect()
    }
}

#[derive(Clone)]
struct LinkSpan {
    range: Range<usize>,
    target: String,
    kind: ReaderTargetKind,
    local: bool,
    line: usize,
}

#[derive(Clone, Copy, Debug)]
struct AnchorTarget {
    /// Visible row index, or `None` while the target's source line is folded.
    row: Option<usize>,
    source_line: usize,
}

#[derive(Clone, Copy, Debug)]
struct FoldSpan {
    start: usize,
    end: usize,
}

#[derive(Clone, Copy, Default)]
struct SpanStyle {
    bold: bool,
    italic: bool,
    strike: bool,
    code: bool,
    link: bool,
    footnote: bool,
    script: Option<ScriptStyle>,
}

#[derive(Clone, Copy)]
struct ScriptStyle {
    kind: Script,
    use_unicode_forms: bool,
}

impl ScriptStyle {
    fn new(kind: Script, children: &[Inline]) -> Self {
        Self {
            kind,
            use_unicode_forms: plain_inlines(children)
                .chars()
                .all(|ch| ch.is_whitespace() || script_char(kind, ch).is_some()),
        }
    }
}

fn scripted_text(text: &str, script: Script) -> String {
    text.chars()
        .map(|character| script_char(script, character).unwrap_or(character))
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum MediaKind {
    Image,
    Math,
    Mermaid,
    PlantUml,
    Markmap,
}

impl MediaKind {
    fn as_asset(self) -> AssetKind {
        match self {
            Self::Image => AssetKind::Image,
            Self::Math => AssetKind::Math,
            Self::Mermaid => AssetKind::Mermaid,
            Self::PlantUml => AssetKind::PlantUml,
            Self::Markmap => AssetKind::Markmap,
        }
    }

    fn is_diagram(self) -> bool {
        matches!(self, Self::Mermaid | Self::PlantUml | Self::Markmap)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MediaPlacement {
    Block,
    Inline,
}

#[derive(Clone)]
struct MediaSpec {
    kind: MediaKind,
    source: String,
    caption: Option<String>,
    line: usize,
    placement: MediaPlacement,
    /// Byte offset in the enclosing RichText for inline media.
    offset: usize,
    /// HTML/Markdown display width in logical pixels.
    width: Option<f32>,
    /// Markdown source occurrence in the current Reader revision.
    source_id: Option<TargetId>,
}

impl MediaSpec {
    fn same_layout(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.source == other.source
            && self.caption == other.caption
            && self.placement == other.placement
            && self.offset == other.offset
            && self.width == other.width
    }

    fn label(&self) -> String {
        let mut label = self.source.chars().take(80).collect::<String>();
        if label.is_empty() {
            label.push_str(match self.kind {
                MediaKind::Image => "image",
                MediaKind::Math => "math",
                MediaKind::Mermaid => "mermaid",
                MediaKind::PlantUml => "plantuml",
                MediaKind::Markmap => "markmap",
            });
        }
        label
    }
}

fn same_media_layout(first: &[MediaSpec], second: &[MediaSpec]) -> bool {
    first.len() == second.len() && first.iter().zip(second).all(|(a, b)| a.same_layout(b))
}

fn row_after_splice(row: usize, removed: &Range<usize>, inserted: usize) -> Option<usize> {
    if row < removed.start {
        Some(row)
    } else if row >= removed.end {
        Some(row - removed.len() + inserted)
    } else {
        None
    }
}

/// Every visual media block in one row has a distinct identity.
///
/// Source text, captions and source line numbers are user data and may repeat.
/// They cannot safely distinguish sibling accessibility nodes, so all related
/// GPUI element IDs use the media's position within the row instead.
struct MediaElementIds {
    wrapper: SharedString,
    accessibility: SharedString,
    image: SharedString,
    hit: SharedString,
    placeholder: SharedString,
}

impl MediaElementIds {
    fn new(row: usize, media_index: usize) -> Self {
        let id = |kind: &str| SharedString::from(format!("reader-media-{kind}{row}-{media_index}"));
        Self {
            wrapper: id(""),
            accessibility: id("a11y-"),
            image: id("image-"),
            hit: id("hit-"),
            placeholder: id("placeholder-"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct MediaKey {
    kind: MediaKind,
    source: String,
    document_path: Option<PathBuf>,
    /// Only Reader math on dark appearance gets its default black ink replaced.
    math_ink: Option<[u8; 3]>,
    /// Diagram theme is part of the key so light and dark SVGs cannot collide.
    diagram_theme: Option<AssetTheme>,
}

/// Appearance-independent media identity. Geometry learned from one theme is
/// valid while the same source is rendered for another theme, but pixels are
/// deliberately not shared.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct MediaIdentity {
    kind: MediaKind,
    source: String,
    document_path: Option<PathBuf>,
}

impl MediaKey {
    fn identity(&self) -> MediaIdentity {
        MediaIdentity {
            kind: self.kind,
            source: self.source.clone(),
            document_path: self.document_path.clone(),
        }
    }

    fn local_image(&self) -> Option<LocalImageSource> {
        (self.kind == MediaKind::Image)
            .then(|| LocalImageSource::new(&self.source, self.document_path.as_deref()))
            .flatten()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct MediaIntrinsic {
    width: f32,
    height: f32,
    pixel_scale: f32,
}

#[derive(Clone)]
struct CachedMedia {
    image: Arc<RenderImage>,
    pixel_scale: f32,
    width: f32,
    height: f32,
}

impl CachedMedia {
    fn intrinsic(&self) -> MediaIntrinsic {
        MediaIntrinsic {
            width: self.width,
            height: self.height,
            pixel_scale: self.pixel_scale,
        }
    }
}

enum MediaSlot {
    Ready(CachedMedia),
    Loading {
        /// The previous appearance's raster footprint, used only to reserve
        /// the same display box while the new colors are decoded.
        footprint: Option<MediaIntrinsic>,
    },
    Failed {
        footprint: Option<MediaIntrinsic>,
    },
    Remote,
}

#[derive(Default)]
struct MediaCache {
    generation: u64,
    cache: HashMap<MediaKey, CachedMedia>,
    local_images: HashMap<MediaKey, LocalImageVersion>,
    order: VecDeque<MediaKey>,
    /// Last decoded intrinsic size for each source, independent of theme. This
    /// survives pixel-cache eviction so a theme repaint never falls back to the
    /// much shorter generic loading card.
    footprints: HashMap<MediaIdentity, MediaIntrinsic>,
    footprint_order: VecDeque<MediaIdentity>,
    failed: HashMap<MediaKey, String>,
    pending: HashSet<MediaKey>,
    queue: VecDeque<MediaKey>,
    waiters: HashMap<MediaKey, HashSet<usize>>,
    active: usize,
    bytes: usize,
    pixels: u64,
}

impl MediaCache {
    fn reset(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.cache.clear();
        self.local_images.clear();
        self.order.clear();
        self.footprints.clear();
        self.footprint_order.clear();
        self.failed.clear();
        self.pending.clear();
        self.queue.clear();
        self.waiters.clear();
        self.bytes = 0;
        self.pixels = 0;
    }

    fn rebase_waiters(&mut self, removed: &Range<usize>, inserted: usize) {
        // A queued completion may refer to indices from an older projection.
        // Keep live jobs, remap their unchanged rows and let replaced rows
        // subscribe again when they next lay out.
        for rows in self.waiters.values_mut() {
            *rows = std::mem::take(rows)
                .into_iter()
                .filter_map(|row| row_after_splice(row, removed, inserted))
                .collect();
        }
        self.waiters.retain(|_, rows| !rows.is_empty());
        self.queue.retain(|key| {
            if self.waiters.contains_key(key) {
                true
            } else {
                self.pending.remove(key);
                false
            }
        });
    }

    fn slot(
        &mut self,
        spec: &MediaSpec,
        document_path: Option<PathBuf>,
        math_ink: Option<[u8; 3]>,
        diagram_theme: Option<AssetTheme>,
        row: usize,
        cx: &mut Context<Reader>,
    ) -> MediaSlot {
        if spec.kind == MediaKind::Image
            && is_url_like(&spec.source)
            && !spec.source.trim().starts_with("https://")
        {
            return MediaSlot::Remote;
        }
        let key = MediaKey {
            kind: spec.kind,
            source: spec.source.clone(),
            document_path,
            math_ink,
            diagram_theme,
        };
        if let Some(slot) = self.cached_slot(&key) {
            if matches!(slot, MediaSlot::Ready(_)) {
                self.order.retain(|known| known != &key);
                self.order.push_back(key);
            }
            return slot;
        }
        let footprint = self.source_footprint(&key);
        if self.request(&key, cx) {
            self.waiters.entry(key).or_default().insert(row);
        }
        MediaSlot::Loading { footprint }
    }

    fn cached_slot(&self, key: &MediaKey) -> Option<MediaSlot> {
        if let Some(cached) = self.cache.get(key).cloned() {
            return Some(MediaSlot::Ready(cached));
        }
        self.failed.get(key).map(|_| MediaSlot::Failed {
            footprint: self.source_footprint(key),
        })
    }

    fn source_footprint(&self, key: &MediaKey) -> Option<MediaIntrinsic> {
        self.footprints.get(&key.identity()).copied()
    }

    fn remember_footprint(&mut self, identity: MediaIdentity, intrinsic: MediaIntrinsic) {
        self.footprint_order.retain(|known| known != &identity);
        self.footprint_order.push_back(identity.clone());
        self.footprints.insert(identity, intrinsic);
        while self.footprints.len() > MEDIA_CACHE_ITEMS {
            let Some(oldest) = self.footprint_order.pop_front() else {
                break;
            };
            self.footprints.remove(&oldest);
        }
    }

    fn request(&mut self, key: &MediaKey, cx: &mut Context<Reader>) -> bool {
        if self.pending.contains(key) {
            return true;
        }
        if self.active >= MEDIA_MAX_JOBS && self.queue.len() >= MEDIA_MAX_QUEUE {
            return false;
        }
        self.pending.insert(key.clone());
        if self.active < MEDIA_MAX_JOBS {
            self.launch(key.clone(), cx);
        } else {
            self.queue.push_back(key.clone());
        }
        true
    }

    fn launch(&mut self, key: MediaKey, cx: &mut Context<Reader>) {
        self.active += 1;
        let generation = self.generation;
        let document_path = key.document_path.clone();
        let task_key = key.clone();
        let task = cx.background_spawn(async move {
            let base = document_path.as_deref().and_then(Path::parent);
            let local_version = task_key.local_image().map(|source| source.version());
            let result = decode_media(
                &task_key.source,
                task_key.kind,
                base,
                task_key.math_ink,
                task_key.diagram_theme,
            );
            (result, local_version)
        });
        cx.spawn(async move |reader, cx| {
            let (result, local_version) = task.await;
            reader
                .update(cx, |reader, cx| {
                    let rows = reader
                        .media
                        .finish(generation, key, result, local_version, cx);
                    reader.remeasure_media_rows(&rows);
                })
                .ok();
        })
        .detach();
    }

    fn finish(
        &mut self,
        generation: u64,
        key: MediaKey,
        result: Result<CachedMedia, String>,
        local_version: Option<LocalImageVersion>,
        cx: &mut Context<Reader>,
    ) -> Vec<usize> {
        self.active = self.active.saturating_sub(1);
        let mut rows = Vec::new();
        if generation == self.generation {
            self.pending.remove(&key);
            rows.extend(self.waiters.remove(&key).unwrap_or_default());
            match result {
                Ok(media) => self.insert(key.clone(), media),
                Err(error) => {
                    eprintln!("media render failed: {error}");
                    if self.failed.len() >= MEDIA_MAX_FAILURES {
                        self.failed.clear();
                        self.local_images
                            .retain(|key, _| self.cache.contains_key(key));
                    }
                    self.failed.insert(key.clone(), error);
                }
            }
            if let Some(version) = local_version
                && (self.cache.contains_key(&key) || self.failed.contains_key(&key))
            {
                self.local_images.insert(key, version);
            }
        }
        while self.active < MEDIA_MAX_JOBS {
            let Some(next) = self.queue.pop_front() else {
                break;
            };
            self.launch(next, cx);
        }
        rows.sort_unstable();
        cx.notify();
        rows
    }

    fn insert(&mut self, key: MediaKey, media: CachedMedia) {
        self.remove_cached(&key);
        self.order.retain(|cached| cached != &key);
        let (bytes, pixels) = cached_cost(&media);
        self.bytes = self.bytes.saturating_add(bytes);
        self.pixels = self.pixels.saturating_add(pixels);
        self.remember_footprint(key.identity(), media.intrinsic());
        self.cache.insert(key.clone(), media);
        self.order.push_back(key);
        while self.cache.len() > MEDIA_CACHE_ITEMS
            || self.bytes > MEDIA_CACHE_BYTES
            || self.pixels > MEDIA_CACHE_PIXELS
        {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.remove_cached(&oldest);
        }
    }

    fn remove_cached(&mut self, key: &MediaKey) {
        self.local_images.remove(key);
        if let Some(media) = self.cache.remove(key) {
            let (bytes, pixels) = cached_cost(&media);
            self.bytes = self.bytes.saturating_sub(bytes);
            self.pixels = self.pixels.saturating_sub(pixels);
        }
    }

    fn invalidate_local_images(&mut self, versions: &LocalImageVersions) -> bool {
        let stale = self
            .local_images
            .iter()
            .filter_map(|(key, version)| {
                let observed = versions.get(&key.local_image()?)?;
                version.changed_by(*observed).then(|| key.clone())
            })
            .collect::<Vec<_>>();
        for key in &stale {
            self.remove_cached(key);
            self.order.retain(|cached| cached != key);
            self.failed.remove(key);
        }
        !stale.is_empty()
    }
}

fn decode_media(
    source: &str,
    kind: MediaKind,
    base_dir: Option<&Path>,
    math_ink: Option<[u8; 3]>,
    diagram_theme: Option<AssetTheme>,
) -> Result<CachedMedia, String> {
    let asset = if kind == MediaKind::Image && source.trim().starts_with("https://") {
        let bytes =
            crate::media_remote::fetch_https_image(source).map_err(|error| error.to_string())?;
        image_asset_from_bytes(bytes).map_err(|error| error.to_string())?
    } else {
        render_asset_themed(
            source,
            kind.as_asset(),
            base_dir,
            AssetFormat::Png,
            diagram_theme.unwrap_or(AssetTheme::Light),
        )
        .map_err(|error| error.to_string())?
    };
    decode_asset(asset, MEDIA_MAX_PIXELS, math_ink)
}

fn decode_asset(
    asset: RenderAsset,
    max_pixels: u64,
    math_ink: Option<[u8; 3]>,
) -> Result<CachedMedia, String> {
    let original_width = asset.width.max(1);
    let source_scale = asset.pixel_scale;
    let format = image::guess_format(&asset.bytes).map_err(|error| error.to_string())?;
    if !matches!(format, ImageFormat::Png | ImageFormat::Jpeg) {
        return Err(trf!(
            "不支持的媒体格式：{format}",
            "Unsupported media format: {format}",
            format = format!("{format:?}"),
        ));
    }
    let mut decoder = image::ImageReader::with_format(Cursor::new(asset.bytes), format)
        .into_decoder()
        .map_err(|error| error.to_string())?;
    let orientation = decoder.orientation().map_err(|error| error.to_string())?;
    let mut decoded = DynamicImage::from_decoder(decoder).map_err(|error| error.to_string())?;
    decoded.apply_orientation(orientation);
    let decoded = bound_media_pixels(decoded, max_pixels);
    let (width, height) = (decoded.width(), decoded.height());
    let mut rgba = decoded.into_rgba8();
    if let Some(ink) = math_ink {
        recolor_math_ink(&mut rgba, ink);
    }
    for pixel in rgba.chunks_exact_mut(4) {
        // GPUI RenderImage uses BGRA bytes.
        pixel.swap(0, 2);
    }
    let frame = image::Frame::new(rgba);
    let image = Arc::new(RenderImage::new(std::iter::once(frame).collect::<Vec<_>>()));
    Ok(CachedMedia {
        image,
        pixel_scale: source_scale * width as f32 / original_width as f32,
        width: width as f32,
        height: height as f32,
    })
}

fn recolor_math_ink(rgba: &mut RgbaImage, ink: [u8; 3]) {
    for pixel in rgba.pixels_mut() {
        let [red, green, blue, alpha] = pixel.0;
        if alpha > 0
            && red <= MATH_INK_BLACK_MAX
            && green <= MATH_INK_BLACK_MAX
            && blue <= MATH_INK_BLACK_MAX
        {
            pixel.0 = [ink[0], ink[1], ink[2], alpha];
        }
    }
}

fn bound_media_pixels(mut image: DynamicImage, max_pixels: u64) -> DynamicImage {
    let (width, height) = (image.width(), image.height());
    let pixels = u64::from(width) * u64::from(height);
    if pixels > max_pixels && width > 0 && height > 0 {
        let scale = (max_pixels as f64 / pixels as f64).sqrt();
        let target_width = ((f64::from(width) * scale).floor() as u32).max(1);
        let target_height = ((f64::from(height) * scale).floor() as u32).max(1);
        image = image.resize_exact(
            target_width,
            target_height,
            image::imageops::FilterType::Triangle,
        );
    }
    image
}

fn cached_cost(media: &CachedMedia) -> (usize, u64) {
    let bytes = media.image.as_bytes(0).map(<[u8]>::len).unwrap_or(0);
    let pixels = u64::from(media.width.max(0.) as u32) * u64::from(media.height.max(0.) as u32);
    (bytes, pixels)
}

fn media_display_size(
    kind: MediaKind,
    width: f32,
    height: f32,
    content_width: f32,
    font_size: f32,
    placement: MediaPlacement,
    width_attr: Option<f32>,
    pixel_scale: f32,
) -> (f32, f32) {
    if width <= 0. || height <= 0. {
        return (240., 80.);
    }
    let max_width = (content_width - 64.).max(120.);
    let inline = placement == MediaPlacement::Inline;
    let base_width = width / pixel_scale.max(0.01);
    let base_height = height / pixel_scale.max(0.01);
    if kind == MediaKind::Image && !inline {
        return prose::block_image_size(base_width, base_height, width_attr, content_width);
    }
    let (natural_width, natural_height, max_height) = match kind {
        MediaKind::Math => {
            // RaTeX builds a 32 px formula and resvg normally rasterizes it at
            // 2x. Divide that raster back to CSS pixels, then scale the glyphs
            // to the Reader's body font. Short formulas therefore keep their
            // intrinsic size instead of growing to the paragraph width.
            let ratio = font_size.max(8.) / 32.0;
            let natural_scale = ratio;
            (
                base_width * natural_scale,
                base_height * natural_scale,
                if inline { font_size * 3.2 } else { 360. },
            )
        }
        MediaKind::Mermaid => (base_width, base_height, 960.),
        MediaKind::PlantUml | MediaKind::Markmap => (base_width, base_height, 760.),
        MediaKind::Image => (base_width, base_height, prose::BLOCK_IMAGE_MAX_HEIGHT),
    };
    let width_limit = if inline {
        (content_width * 0.78).max(80.)
    } else {
        max_width
    };
    let scale = (width_limit / natural_width.max(1.))
        .min(max_height / natural_height.max(1.))
        .min(1.0)
        .max(0.01);
    let display_width = (natural_width * scale).max(1.);
    let display_height = (natural_height * scale).max(1.);
    (display_width, display_height)
}

fn media_placeholder_title(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Image => tr!("图片", "Image"),
        MediaKind::Math => tr!("公式", "Formula"),
        MediaKind::Mermaid => tr!("Mermaid 图表", "Mermaid diagram"),
        MediaKind::PlantUml => tr!("PlantUML 图表", "PlantUML diagram"),
        MediaKind::Markmap => tr!("Markmap 思维导图", "Markmap mind map"),
    }
}

fn media_placeholder(
    ids: &MediaElementIds,
    media: &MediaSpec,
    message: &str,
    error: bool,
    palette: DocumentPalette,
    footprint: Option<(f32, f32)>,
) -> AnyElement {
    let Some((width, height)) = footprint else {
        let title = media_placeholder_title(media.kind);
        return div()
            .id(ids.placeholder.clone())
            .w_full()
            .px_3()
            .py_3()
            .rounded_sm()
            .bg(if error {
                palette.error_bg
            } else {
                palette.code_block_bg
            })
            .border_1()
            .border_color(palette.table_border)
            .text_size(px(13.))
            .text_color(if error {
                palette.error_text
            } else {
                palette.secondary
            })
            .child(format!("{title} · {message}"))
            .into_any_element();
    };

    let visual = sized_media_status(ids, media, message, error, palette, width, height);
    if media.kind.is_diagram() {
        div()
            .w_full()
            .min_w_0()
            .flex()
            .justify_center()
            .rounded(px(8.))
            .bg(palette.code_block_bg)
            .p_3()
            .child(visual)
            .into_any_element()
    } else {
        div()
            .w_full()
            .flex()
            .when(media.kind != MediaKind::Image, |this| this.justify_center())
            .child(visual)
            .into_any_element()
    }
}

/// Reserve the same box the previous themed raster occupied. This keeps the
/// list's measured row height stable while a differently colored raster is
/// decoded; it intentionally never reuses the previous raster itself.
fn sized_media_status(
    ids: &MediaElementIds,
    media: &MediaSpec,
    message: &str,
    error: bool,
    palette: DocumentPalette,
    width: f32,
    height: f32,
) -> AnyElement {
    let title = media_placeholder_title(media.kind);
    let compact = width < 96. || height < 28.;
    div()
        .id(ids.placeholder.clone())
        .w(px(width.max(1.)))
        .max_w_full()
        .aspect_ratio(width.max(1.) / height.max(1.))
        .flex()
        .items_center()
        .justify_center()
        .overflow_hidden()
        .rounded_sm()
        .bg(if error {
            palette.error_bg
        } else {
            palette.code_block_bg
        })
        .text_size(px(12.))
        .text_color(if error {
            palette.error_text
        } else {
            palette.secondary
        })
        .child(if compact {
            "…".to_owned()
        } else {
            format!("{title} · {message}")
        })
        .into_any_element()
}

fn code_display_text(text: &str) -> &str {
    // GPUI paints a line after every newline, including the one that merely
    // terminates each virtualized fragment. Keep any actual blank lines.
    text.strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(text)
}

fn is_url_like(source: &str) -> bool {
    link_target::classify(source) == LinkTarget::External
}

fn anchor_id(source: &str) -> Cow<'_, str> {
    let source = source.trim();
    match source.strip_prefix('#') {
        Some(fragment) if fragment.contains('%') => {
            Cow::Owned(link_target::percent_decode(fragment))
        }
        Some(fragment) => Cow::Borrowed(fragment),
        None => Cow::Borrowed(source),
    }
}

fn classify_link(source: &str) -> (ReaderTargetKind, bool) {
    match link_target::classify(source) {
        LinkTarget::Anchor => (ReaderTargetKind::Anchor, true),
        LinkTarget::LocalFile => (ReaderTargetKind::LocalFile, true),
        LinkTarget::External => (ReaderTargetKind::ExternalUrl, false),
    }
}

fn make_source_order(rows: &[Arc<Row>]) -> Vec<(usize, usize)> {
    let mut index = rows
        .iter()
        .enumerate()
        .map(|(index, row)| (row.source_line, index))
        .collect::<Vec<_>>();
    // Footnote definitions are painted after the body, even when they were
    // written in the middle. Source jumps still use an ordered lookup.
    if !index.is_sorted() {
        index.sort_unstable();
    }
    index
}

fn indexed_row_for_line(index: &[(usize, usize)], line: usize) -> Option<usize> {
    let (last_line, _) = *index.last()?;
    if line > last_line {
        return Some(index.len() - 1);
    }
    let next = index.partition_point(|(source, _)| *source <= line);
    Some(index[next.saturating_sub(1)].1)
}

#[cfg(test)]
fn semantic_row_for_line(rows: &[Arc<Row>], line: usize) -> Option<usize> {
    indexed_row_for_line(&make_source_order(rows), line)
}

fn row_anchor(row: &Row, row_fraction: f32) -> ReaderViewportAnchor {
    let lines = row.source_line_count();
    let fraction = if row_fraction.is_finite() {
        row_fraction.clamp(0., 0.999)
    } else {
        0.
    };
    if lines <= 1 {
        return ReaderViewportAnchor::new(row.source_line, fraction);
    }
    let position = fraction * lines as f32;
    let offset = (position.floor() as usize).min(lines - 1);
    let within = if position >= lines as f32 {
        1.
    } else {
        position - position.floor()
    };
    ReaderViewportAnchor::new(row.source_line.saturating_add(offset), within)
}

fn row_fraction_for_anchor(row: &Row, anchor: ReaderViewportAnchor) -> f32 {
    let lines = row.source_line_count();
    let inside = anchor
        .source_line
        .saturating_sub(row.source_line)
        .min(lines.saturating_sub(1));
    ((inside as f32 + anchor.intra_row.clamp(0., 0.999)) / lines.max(1) as f32).clamp(0., 0.999)
}

fn build_rows(
    revision: &SemanticDocument,
    folded_heads: &[usize],
) -> (Vec<Arc<Row>>, HashMap<String, AnchorTarget>) {
    let document = &revision.document;
    let footnotes = footnote_numbers(document);
    let mut flattener = Flattener::new(revision, footnotes);
    // Footnotes read as a compact section after the body even when the source
    // places a definition between ordinary paragraphs.
    for block in document
        .blocks
        .iter()
        .filter(|block| !matches!(block, Block::Footnote { .. }))
    {
        flattener.block(block, 0, 0, None);
    }
    for block in document
        .blocks
        .iter()
        .filter(|block| matches!(block, Block::Footnote { .. }))
    {
        flattener.block(block, 0, 0, None);
    }
    if !flattener.rows.is_empty() {
        let last = flattener.rows.len() - 1;
        for row in flattener.anchors.values_mut() {
            *row = (*row).min(last);
        }
    }

    let mut all_rows = flattener.rows;
    let spans = fold_spans(&all_rows, folded_heads);
    let mut next_row = None::<(usize, Option<u8>)>;
    for row in all_rows.iter_mut().rev().filter(|row| !row.footnote) {
        let level = match row.kind {
            RowKind::Heading { level, .. } if row.foldable_heading => Some(level),
            _ => None,
        };
        if let Some(level) = level {
            let has_body = next_row.is_some_and(|(next_line, next_level)| {
                next_line > row.source_line
                    && next_level.is_none_or(|next_level| next_level > level)
            });
            Arc::make_mut(row).foldable_heading = has_body;
        }
        next_row = Some((row.source_line, level));
    }
    let mut visible = Vec::with_capacity(all_rows.len());
    let mut row_map = vec![None; all_rows.len()];
    for (original, row) in all_rows.iter().enumerate() {
        let span = spans.partition_point(|span| span.end <= row.source_line);
        if spans
            .get(span)
            .is_some_and(|span| span.start <= row.source_line)
        {
            continue;
        }
        row_map[original] = Some(visible.len());
        visible.push(row.clone());
    }

    let anchor_count = flattener.anchors.len();
    let anchors = flattener
        .anchors
        .into_iter()
        .map(|(id, original_row)| {
            let source_line = all_rows.get(original_row).map_or(0, |row| row.source_line);
            let row = row_map.get(original_row).copied().flatten();
            (id, AnchorTarget { row, source_line })
        })
        .collect::<HashMap<_, _>>();
    debug_assert_eq!(anchors.len(), anchor_count);
    (visible, anchors)
}

fn fold_spans(rows: &[Arc<Row>], folded_heads: &[usize]) -> Vec<FoldSpan> {
    if folded_heads.is_empty() {
        return Vec::new();
    }
    let folded = folded_heads.iter().copied().collect::<HashSet<_>>();
    let mut spans = Vec::new();
    let mut stack: Vec<(usize, u8, usize)> = Vec::new();
    let close = |heading: usize, body_start: usize, end: usize, spans: &mut Vec<_>| {
        if folded.contains(&heading) && body_start < end {
            spans.push(FoldSpan {
                start: body_start,
                end,
            });
        }
    };

    for row in rows.iter().filter(|row| row.foldable_heading) {
        let RowKind::Heading { level, .. } = &row.kind else {
            continue;
        };
        let line = row.source_line;
        while stack
            .last()
            .is_some_and(|(_, open_level, _)| *open_level >= *level)
        {
            let (heading, _, body_start) = stack.pop().expect("checked heading stack");
            close(heading, body_start, line, &mut spans);
        }
        stack.push((line, *level, line.saturating_add(1)));
    }
    while let Some((heading, _, body_start)) = stack.pop() {
        close(heading, body_start, usize::MAX, &mut spans);
    }
    spans.sort_unstable_by_key(|span| (span.start, span.end));
    let mut merged: Vec<FoldSpan> = Vec::with_capacity(spans.len());
    for span in spans {
        if let Some(last) = merged.last_mut()
            && span.start <= last.end
        {
            last.end = last.end.max(span.end);
        } else {
            merged.push(span);
        }
    }
    merged
}

fn footnote_numbers(document: &Document) -> HashMap<String, usize> {
    let mut numbers = HashMap::new();
    collect_footnote_numbers(&document.blocks, &mut numbers);
    numbers
}

fn collect_footnote_numbers(blocks: &[Block], numbers: &mut HashMap<String, usize>) {
    for block in blocks {
        match block {
            Block::Heading { inlines, .. } | Block::Paragraph(inlines) => {
                collect_inline_footnotes(inlines, numbers)
            }
            Block::Quote { blocks, .. } | Block::Footnote { blocks, .. } => {
                collect_footnote_numbers(blocks, numbers)
            }
            Block::List { items, .. } => {
                for item in items {
                    collect_footnote_numbers(&item.blocks, numbers);
                }
            }
            Block::Table { headers, rows, .. } => {
                for cell in headers {
                    collect_inline_footnotes(cell, numbers);
                }
                for row in rows {
                    for cell in row {
                        collect_inline_footnotes(cell, numbers);
                    }
                }
            }
            Block::Details {
                summary, blocks, ..
            } => {
                collect_inline_footnotes(summary, numbers);
                collect_footnote_numbers(blocks, numbers);
            }
            Block::CodeBlock { .. } | Block::Rule => {}
        }
    }
}

fn collect_inline_footnotes(inlines: &[Inline], numbers: &mut HashMap<String, usize>) {
    for inline in inlines {
        match inline {
            Inline::Footnote(label) => {
                let next = numbers.len() + 1;
                numbers.entry(label.clone()).or_insert(next);
            }
            Inline::Emphasis(children)
            | Inline::Strong(children)
            | Inline::Strikethrough(children)
            | Inline::Subscript(children)
            | Inline::Superscript(children)
            | Inline::Link { children, .. } => collect_inline_footnotes(children, numbers),
            Inline::Anchor(_) => {}
            _ => {}
        }
    }
}

struct Flattener<'a> {
    revision: &'a SemanticDocument,
    source: &'a str,
    body_start: usize,
    cursor: usize,
    line_starts: Vec<usize>,
    footnotes: HashMap<String, usize>,
    rows: Vec<Arc<Row>>,
    anchors: HashMap<String, usize>,
    footnote: bool,
    details_stack: Vec<usize>,
    next_details_id: usize,
}

impl<'a> Flattener<'a> {
    fn new(revision: &'a SemanticDocument, footnotes: HashMap<String, usize>) -> Self {
        let source = revision.source.as_ref();
        let body_start = revision.body_start;
        let mut line_starts = vec![0];
        for (index, byte) in source.bytes().enumerate() {
            if byte == b'\n' && index + 1 < source.len() {
                line_starts.push(index + 1);
            }
        }
        Self {
            revision,
            source,
            body_start,
            cursor: body_start,
            line_starts,
            footnotes,
            rows: Vec::new(),
            anchors: HashMap::new(),
            footnote: false,
            details_stack: Vec::new(),
            next_details_id: 0,
        }
    }

    fn line_near(&mut self, anchor: &str) -> usize {
        let anchor = anchor.trim();
        if anchor.is_empty() {
            return self.line_at(self.cursor);
        }
        let search = &self.source[self.cursor.min(self.source.len())..];
        if let Some(relative) = search.find(anchor) {
            let absolute = self.cursor + relative;
            self.cursor = (absolute + anchor.len()).min(self.source.len());
            self.line_at(absolute)
        } else {
            self.line_at(self.cursor)
        }
    }

    fn line_at(&self, byte: usize) -> usize {
        self.line_starts
            .partition_point(|start| *start <= byte)
            .saturating_sub(1)
    }

    fn line_from(&mut self, line: usize, anchor: &str) -> usize {
        if let Some(start) = self.line_starts.get(line).copied() {
            self.cursor = start;
        }
        self.line_near(anchor)
    }

    fn line_global(&self, anchor: &str) -> usize {
        let start = self.body_start;
        self.source[start..]
            .find(anchor)
            .map(|relative| self.line_at(start + relative))
            .unwrap_or_else(|| self.line_at(self.cursor))
    }

    fn line_text(&self, line: usize) -> &'a str {
        source_line_bounds(self.source, line)
            .map(|range| &self.source[range])
            .unwrap_or("")
    }

    fn task_target(&self, line: usize, checked: bool) -> Option<TaskTarget> {
        let text = self.line_text(line);
        let state = task_state_offset(text)?;
        let current = *text.as_bytes().get(state)?;
        let actual = matches!(current, b'x' | b'X');
        if actual != checked {
            return None;
        }
        Some(TaskTarget {
            offset: self.line_starts.get(line)?.saturating_add(state),
            checked,
        })
    }

    fn push(
        &mut self,
        kind: RowKind,
        source_line: usize,
        indent: usize,
        quote_depth: usize,
        quote_label: Option<&'static str>,
    ) -> usize {
        self.push_range(
            kind,
            source_line,
            source_line.saturating_add(1),
            indent,
            quote_depth,
            quote_label,
        )
    }

    fn push_range(
        &mut self,
        kind: RowKind,
        source_line: usize,
        source_end_line: usize,
        indent: usize,
        quote_depth: usize,
        quote_label: Option<&'static str>,
    ) -> usize {
        let index = self.rows.len();
        self.rows.push(Arc::new(Row {
            kind,
            source_line,
            source_end_line: source_end_line.max(source_line.saturating_add(1)),
            indent,
            quote_depth,
            quote_label,
            footnote: self.footnote,
            foldable_heading: false,
            hidden_by: self.details_stack.clone(),
        }));
        index
    }

    fn insert_rich_anchors(&mut self, row: usize, anchors: &[String], footnote_refs: &[String]) {
        for anchor in anchors {
            self.anchors.insert(anchor.clone(), row);
            self.anchors.entry(format!("#{anchor}")).or_insert(row);
        }
        for label in footnote_refs {
            self.anchors
                .entry(format!("footnote-ref-{label}"))
                .or_insert(row);
        }
    }

    fn block(
        &mut self,
        block: &Block,
        indent: usize,
        quote_depth: usize,
        quote_label: Option<&'static str>,
    ) {
        match block {
            Block::Heading {
                level,
                inlines,
                id,
                source_range,
                ..
            } => {
                let line = if let Some(range) = source_range {
                    self.cursor = self.cursor.max(range.end);
                    self.line_at(range.start)
                } else {
                    self.line_near(&plain_inlines(inlines))
                };
                let (text, media) = rich_from_inlines(inlines, line, &self.footnotes);
                let inline_anchors = text.anchors.clone();
                let footnote_refs = text.footnote_refs.clone();
                let row = self.push(
                    RowKind::Heading {
                        level: *level,
                        text,
                        media,
                    },
                    line,
                    indent,
                    quote_depth,
                    quote_label,
                );
                Arc::make_mut(&mut self.rows[row]).foldable_heading = source_range.is_some()
                    && !self.footnote
                    && self.details_stack.is_empty()
                    && indent == 0
                    && quote_depth == 0;
                self.anchors.insert(id.clone(), row);
                self.anchors.entry(format!("#{id}")).or_insert(row);
                self.insert_rich_anchors(row, &inline_anchors, &footnote_refs);
            }
            Block::Paragraph(inlines) => {
                let line = if let [Inline::Image { source_id, .. }] = inlines.as_slice()
                    && let Some(range) = self.revision.image_range(*source_id)
                {
                    self.cursor = self.cursor.max(range.end);
                    self.line_at(range.start)
                } else {
                    self.line_near(&inline_anchor(inlines))
                };
                let (text, media) = rich_from_inlines(inlines, line, &self.footnotes);
                let inline_anchors = text.anchors.clone();
                let footnote_refs = text.footnote_refs.clone();
                let row = if text.text.trim().is_empty()
                    && media.is_empty()
                    && !inline_anchors.is_empty()
                {
                    self.rows.len()
                } else {
                    self.push(
                        RowKind::Paragraph { text, media },
                        line,
                        indent,
                        quote_depth,
                        quote_label,
                    )
                };
                self.insert_rich_anchors(row, &inline_anchors, &footnote_refs);
            }
            Block::CodeBlock { language, text } => {
                let first_line = text
                    .lines()
                    .find(|line| !line.trim().is_empty())
                    .unwrap_or(text.as_str());
                let line = self.line_near(first_line);
                match language.as_deref() {
                    Some("mermaid" | "math" | "plantuml" | "markmap") => {
                        let kind = match language.as_deref() {
                            Some("mermaid") => MediaKind::Mermaid,
                            Some("plantuml") => MediaKind::PlantUml,
                            Some("markmap") => MediaKind::Markmap,
                            _ => MediaKind::Math,
                        };
                        let lines = text.lines().count().max(1);
                        self.push_range(
                            RowKind::Media(MediaSpec {
                                kind,
                                source: text.trim().to_owned(),
                                caption: None,
                                line,
                                placement: MediaPlacement::Block,
                                offset: 0,
                                width: None,
                                source_id: None,
                            }),
                            line,
                            line.saturating_add(lines),
                            indent,
                            quote_depth,
                            quote_label,
                        );
                    }
                    _ => self.code_rows(language, text, line, indent, quote_depth, quote_label),
                }
            }
            Block::Quote { kind, blocks } => {
                let label = quote_label.or(*kind);
                if blocks.is_empty() {
                    self.push(
                        RowKind::Paragraph {
                            text: RichText::default(),
                            media: Vec::new(),
                        },
                        self.line_at(self.cursor),
                        indent,
                        quote_depth + 1,
                        label,
                    );
                }
                for (index, child) in blocks.iter().enumerate() {
                    self.block(
                        child,
                        indent,
                        quote_depth + 1,
                        if index == 0 { label } else { None },
                    );
                }
            }
            Block::List {
                ordered,
                start,
                items,
            } => {
                for (item_index, item) in items.iter().enumerate() {
                    self.list_item(item, *ordered, *start, item_index, indent, quote_depth);
                }
            }
            Block::Table {
                alignments,
                headers,
                rows,
                source_range,
                column_widths,
            } => {
                let line = if let Some(range) = source_range {
                    self.cursor = self.cursor.max(range.end);
                    self.line_at(range.start)
                } else {
                    self.line_at(self.cursor)
                };
                let metrics = Arc::new(TableMetrics {
                    header_line: line,
                    committed: column_widths.clone(),
                    ..TableMetrics::from_table(alignments, headers, rows)
                });
                let (header_cells, header_media): (Vec<_>, Vec<_>) = headers
                    .iter()
                    .map(|cell| rich_from_cell(cell, line, &self.footnotes))
                    .unzip();
                let table_anchors = header_cells
                    .iter()
                    .flat_map(|cell| cell.anchors.iter().cloned())
                    .collect::<Vec<_>>();
                let table_refs = header_cells
                    .iter()
                    .flat_map(|cell| cell.footnote_refs.iter().cloned())
                    .collect::<Vec<_>>();
                let row_count = rows.len().saturating_add(1);
                let row = self.push(
                    RowKind::TableHeader {
                        cells: header_cells,
                        cell_media: header_media,
                        alignments: alignments.clone(),
                        metrics: metrics.clone(),
                        last: rows.is_empty(),
                        row_count,
                    },
                    line,
                    indent,
                    quote_depth,
                    quote_label,
                );
                self.insert_rich_anchors(row, &table_anchors, &table_refs);
                let last_row = rows.len().saturating_sub(1);
                for (row_index, row) in rows.iter().enumerate() {
                    // The first two source lines are the header and delimiter.
                    let row_line = line + row_index + 2;
                    let (cells, cell_media): (Vec<_>, Vec<_>) = row
                        .iter()
                        .map(|cell| rich_from_cell(cell, row_line, &self.footnotes))
                        .unzip();
                    let row_anchors = cells
                        .iter()
                        .flat_map(|cell| cell.anchors.iter().cloned())
                        .collect::<Vec<_>>();
                    let row_refs = cells
                        .iter()
                        .flat_map(|cell| cell.footnote_refs.iter().cloned())
                        .collect::<Vec<_>>();
                    let row = self.push(
                        RowKind::TableRow {
                            cells,
                            cell_media,
                            alignments: alignments.clone(),
                            metrics: metrics.clone(),
                            last: row_index == last_row,
                            row_index: row_index + 1,
                            row_count,
                        },
                        row_line,
                        indent,
                        quote_depth,
                        None,
                    );
                    self.insert_rich_anchors(row, &row_anchors, &row_refs);
                }
            }
            Block::Rule => {
                let line = self.line_near("---");
                self.push(RowKind::Rule, line, indent, quote_depth, quote_label);
            }
            Block::Footnote { label, blocks } => {
                let next_number = self.footnotes.len() + 1;
                let number = *self.footnotes.entry(label.clone()).or_insert(next_number);
                let target = format!("footnote-ref-{label}");
                let backlink = self.anchors.contains_key(&target).then_some(target);
                let definition = format!("[^{label}]:");
                let definition_line = self.line_global(&definition);
                let saved = self.footnote;
                self.footnote = true;
                let mut children = blocks.as_slice();
                let (line, text, media) = if let Some(Block::Paragraph(inlines)) = blocks.first() {
                    let line = self.line_from(definition_line, &inline_anchor(inlines));
                    let (text, media) = rich_from_inlines(inlines, line, &self.footnotes);
                    children = &blocks[1..];
                    (line, text, media)
                } else {
                    self.cursor = self
                        .line_starts
                        .get(definition_line)
                        .copied()
                        .unwrap_or(self.cursor);
                    (definition_line, RichText::default(), Vec::new())
                };
                let anchors = text.anchors.clone();
                let refs = text.footnote_refs.clone();
                let row = self.push(
                    RowKind::Footnote {
                        label: label.clone(),
                        number,
                        text,
                        media,
                        backlink,
                    },
                    line,
                    indent,
                    quote_depth,
                    quote_label,
                );
                self.anchors.insert(format!("footnote-{label}"), row);
                self.insert_rich_anchors(row, &anchors, &refs);
                for child in children {
                    self.block(child, indent + 1, quote_depth, None);
                }
                self.footnote = saved;
            }
            Block::Details {
                open,
                summary,
                blocks,
            } => {
                let id = self.next_details_id;
                self.next_details_id = self.next_details_id.saturating_add(1);
                let anchor = inline_anchor(summary);
                let line = self.line_near(&anchor);
                let (text, media) = rich_from_inlines(summary, line, &self.footnotes);
                let inline_anchors = text.anchors.clone();
                let footnote_refs = text.footnote_refs.clone();
                let row = self.push(
                    RowKind::DetailsSummary {
                        id,
                        open: *open,
                        text,
                        media,
                    },
                    line,
                    indent,
                    quote_depth,
                    quote_label,
                );
                self.insert_rich_anchors(row, &inline_anchors, &footnote_refs);
                self.details_stack.push(id);
                for child in blocks {
                    self.block(child, indent + 1, quote_depth, None);
                }
                self.details_stack.pop();
            }
        }
    }

    fn list_item(
        &mut self,
        item: &ListItem,
        ordered: bool,
        start: u64,
        item_index: usize,
        indent: usize,
        quote_depth: usize,
    ) {
        let marker = if let Some(checked) = item.checked {
            if checked { "☑" } else { "☐" }.to_owned()
        } else if ordered {
            format!("{}.", start.saturating_add(item_index as u64))
        } else {
            unordered_marker(indent).to_owned()
        };
        if item.blocks.is_empty() {
            let line = self.line_at(self.cursor);
            let task = item
                .checked
                .and_then(|checked| self.task_target(line, checked));
            self.push(
                RowKind::List {
                    marker,
                    text: RichText::default(),
                    media: Vec::new(),
                    checked: item.checked,
                    task,
                },
                line,
                indent,
                quote_depth,
                None,
            );
            return;
        }

        let mut first = true;
        for child in &item.blocks {
            if let Block::Paragraph(inlines) = child
                && first
            {
                let anchor = inline_anchor(inlines);
                let line = self.line_near(&anchor);
                let task = item
                    .checked
                    .and_then(|checked| self.task_target(line, checked));
                let (text, media) = rich_from_inlines(inlines, line, &self.footnotes);
                let anchors = text.anchors.clone();
                let refs = text.footnote_refs.clone();
                let row = self.push(
                    RowKind::List {
                        marker: marker.clone(),
                        text,
                        media,
                        checked: item.checked,
                        task,
                    },
                    line,
                    indent,
                    quote_depth,
                    None,
                );
                self.insert_rich_anchors(row, &anchors, &refs);
                first = false;
            } else {
                if first {
                    let line = self.line_at(self.cursor);
                    let task = item
                        .checked
                        .and_then(|checked| self.task_target(line, checked));
                    self.push(
                        RowKind::List {
                            marker: marker.clone(),
                            text: RichText::default(),
                            media: Vec::new(),
                            checked: item.checked,
                            task,
                        },
                        line,
                        indent,
                        quote_depth,
                        None,
                    );
                    first = false;
                }
                self.block(child, indent + 1, quote_depth, None);
            }
        }
    }

    fn code_rows(
        &mut self,
        language: &Option<String>,
        text: &str,
        line: usize,
        indent: usize,
        quote_depth: usize,
        quote_label: Option<&'static str>,
    ) {
        let chunks = split_code(text);
        let spans = if text.len() <= CODE_HIGHLIGHT_MAX_BYTES {
            highlight_code(language.as_deref(), text)
        } else {
            Vec::new()
        };
        let last = chunks.len().saturating_sub(1);
        let mut offset = 0;
        let mut span_cursor = 0;
        for (chunk_index, chunk) in chunks.into_iter().enumerate() {
            let end = offset + chunk.len();
            let highlights = chunk_highlights(&spans, offset, chunk.len(), &mut span_cursor);
            let chunk_line = line + chunk_index * CODE_CHUNK_LINES;
            let chunk_lines = chunk.lines().count().max(1);
            self.push_range(
                RowKind::Code {
                    language: language.clone(),
                    text: chunk,
                    highlights,
                    first: chunk_index == 0,
                    last: chunk_index == last,
                },
                chunk_line,
                chunk_line.saturating_add(chunk_lines),
                indent,
                quote_depth,
                if chunk_index == 0 { quote_label } else { None },
            );
            offset = end;
        }
    }
}

fn chunk_highlights(
    spans: &[CodeSpan],
    base: usize,
    len: usize,
    cursor: &mut usize,
) -> Vec<CodeSpan> {
    let end = base.saturating_add(len);
    while *cursor < spans.len() && spans[*cursor].range.end <= base {
        *cursor += 1;
    }
    let mut highlights = Vec::new();
    let mut at = *cursor;
    while at < spans.len() && spans[at].range.start < end {
        let span = &spans[at];
        if span.range.end > base {
            let range = span.range.start.saturating_sub(base).min(len)
                ..span.range.end.saturating_sub(base).min(len);
            if range.start < range.end {
                highlights.push(CodeSpan {
                    range,
                    kind: span.kind,
                });
            }
        }
        at += 1;
    }
    highlights
}

fn split_code(text: &str) -> Vec<String> {
    fn flush(chunks: &mut Vec<String>, current: &mut String, lines: &mut usize) {
        if !current.is_empty() {
            chunks.push(std::mem::take(current));
            *lines = 0;
        }
    }

    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut lines = 0;
    for line in text.split_inclusive('\n') {
        if line.len() > CODE_CHUNK_BYTES {
            flush(&mut chunks, &mut current, &mut lines);
            let mut start = 0;
            for (index, _) in line.char_indices() {
                if index - start >= CODE_CHUNK_BYTES {
                    chunks.push(line[start..index].to_owned());
                    start = index;
                }
            }
            if start < line.len() {
                chunks.push(line[start..].to_owned());
            }
            continue;
        }
        if lines >= CODE_CHUNK_LINES
            || (!current.is_empty() && current.len() + line.len() > CODE_CHUNK_BYTES)
        {
            flush(&mut chunks, &mut current, &mut lines);
        }
        current.push_str(line);
        lines += 1;
    }
    if !current.is_empty() || chunks.is_empty() {
        chunks.push(current);
    }
    chunks
}

fn source_line_bounds(source: &str, line: usize) -> Option<Range<usize>> {
    let start = if line == 0 {
        0
    } else {
        source
            .match_indices('\n')
            .nth(line - 1)
            .map(|(index, _)| index + 1)?
    };
    if start > source.len() {
        return None;
    }
    let end = source[start..]
        .find('\n')
        .map(|offset| start + offset)
        .unwrap_or(source.len());
    Some(start..end)
}

fn task_state_offset(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut offset = 0;
    while matches!(bytes.get(offset), Some(b' ' | b'\t')) {
        offset += 1;
    }
    loop {
        if bytes.get(offset) != Some(&b'>') {
            break;
        }
        offset += 1;
        while matches!(bytes.get(offset), Some(b' ' | b'\t')) {
            offset += 1;
        }
    }
    match bytes.get(offset).copied()? {
        b'-' | b'*' | b'+' => offset += 1,
        b'0'..=b'9' => {
            while matches!(bytes.get(offset), Some(b'0'..=b'9')) {
                offset += 1;
            }
            if !matches!(bytes.get(offset), Some(b'.' | b')')) {
                return None;
            }
            offset += 1;
        }
        _ => return None,
    }
    if !matches!(bytes.get(offset), Some(b' ' | b'\t')) {
        return None;
    }
    while matches!(bytes.get(offset), Some(b' ' | b'\t')) {
        offset += 1;
    }
    if bytes.get(offset) == Some(&b'[')
        && bytes.get(offset + 2) == Some(&b']')
        && matches!(bytes.get(offset + 1), Some(b' ' | b'x' | b'X'))
    {
        Some(offset + 1)
    } else {
        None
    }
}

fn inline_anchor(inlines: &[Inline]) -> String {
    // The flattener uses this text to find the block's first source line.
    // Stop at a source break: joining visual lines with spaces can turn an
    // otherwise exact multi-line paragraph into a failed search.
    fn append(inlines: &[Inline], out: &mut String) -> bool {
        for inline in inlines {
            if out.len() >= 160 {
                return false;
            }
            match inline {
                Inline::Text(text) | Inline::Code(text) => out.push_str(text),
                Inline::Emphasis(children)
                | Inline::Strong(children)
                | Inline::Strikethrough(children)
                | Inline::Subscript(children)
                | Inline::Superscript(children)
                | Inline::Link { children, .. } => {
                    if !append(children, out) {
                        return false;
                    }
                }
                Inline::Image { alt, .. } => out.push_str(alt),
                Inline::Math { source, .. } => out.push_str(source),
                Inline::Footnote(label) | Inline::Anchor(label) => out.push_str(label),
                Inline::SoftBreak | Inline::HardBreak => return false,
            }
        }
        true
    }
    let mut out = String::new();
    append(inlines, &mut out);
    out.trim().chars().take(160).collect()
}

fn rich_from_inlines(
    inlines: &[Inline],
    line: usize,
    footnotes: &HashMap<String, usize>,
) -> (RichText, Vec<MediaSpec>) {
    let mut rich = RichText::default();
    let mut media = Vec::new();
    append_inlines(
        inlines,
        SpanStyle::default(),
        line,
        footnotes,
        &mut rich,
        &mut media,
    );
    (rich, media)
}

fn rich_from_cell(
    inlines: &[Inline],
    line: usize,
    footnotes: &HashMap<String, usize>,
) -> (RichText, Vec<MediaSpec>) {
    let (rich, mut media) = rich_from_inlines(inlines, line, footnotes);
    for spec in &mut media {
        // Cell media flows beside its text instead of stretching across the table.
        spec.placement = MediaPlacement::Inline;
    }
    (rich, media)
}

fn append_inlines(
    inlines: &[Inline],
    style: SpanStyle,
    line: usize,
    footnotes: &HashMap<String, usize>,
    rich: &mut RichText,
    media: &mut Vec<MediaSpec>,
) {
    for inline in inlines {
        match inline {
            Inline::Text(text) => {
                append_leaf(rich, text, style);
            }
            Inline::Code(text) => {
                let mut code = style;
                code.code = true;
                append_leaf(rich, text, code);
            }
            Inline::Emphasis(children) => {
                let mut emphasis = style;
                emphasis.italic = true;
                append_inlines(children, emphasis, line, footnotes, rich, media);
            }
            Inline::Strong(children) => {
                let mut strong = style;
                strong.bold = true;
                append_inlines(children, strong, line, footnotes, rich, media);
            }
            Inline::Strikethrough(children) => {
                let mut strike = style;
                strike.strike = true;
                append_inlines(children, strike, line, footnotes, rich, media);
            }
            Inline::Subscript(children) => {
                let mut subscript = style;
                subscript.script = Some(ScriptStyle::new(Script::Sub, children));
                append_inlines(children, subscript, line, footnotes, rich, media);
            }
            Inline::Superscript(children) => {
                let mut superscript = style;
                superscript.script = Some(ScriptStyle::new(Script::Sup, children));
                append_inlines(children, superscript, line, footnotes, rich, media);
            }
            Inline::Link {
                url,
                title: _,
                children,
            } => {
                let start = rich.text.len();
                let mut linked = style;
                linked.link = true;
                append_inlines(children, linked, line, footnotes, rich, media);
                let end = rich.text.len();
                if start < end {
                    let (kind, local) = classify_link(url);
                    rich.links.push(LinkSpan {
                        range: start..end,
                        target: url.clone(),
                        kind,
                        local,
                        line,
                    });
                }
            }
            Inline::Image {
                url,
                title,
                alt,
                width,
                source_id,
            } => {
                media.push(MediaSpec {
                    kind: MediaKind::Image,
                    source: url.clone(),
                    caption: if alt.trim().is_empty() {
                        (!title.trim().is_empty()).then(|| title.clone())
                    } else {
                        Some(alt.clone())
                    },
                    line,
                    placement: MediaPlacement::Block,
                    offset: rich.text.len(),
                    width: *width,
                    source_id: *source_id,
                });
            }
            Inline::Math { source, display } => {
                media.push(MediaSpec {
                    kind: MediaKind::Math,
                    source: source.clone(),
                    caption: None,
                    line,
                    placement: if *display {
                        MediaPlacement::Block
                    } else {
                        MediaPlacement::Inline
                    },
                    offset: rich.text.len(),
                    width: None,
                    source_id: None,
                });
            }
            Inline::Footnote(label) => {
                let number = *footnotes.get(label).unwrap_or(&1);
                // GPUI's HighlightStyle has no baseline shift or per-run size.
                // Unicode superscript digits provide the visual superscript at
                // the normal reading size on every platform.
                let shown = superscript_number(number);
                let start = rich.text.len();
                append_leaf(
                    rich,
                    &shown,
                    SpanStyle {
                        link: true,
                        footnote: true,
                        ..style
                    },
                );
                rich.footnote_refs.push(label.clone());
                rich.links.push(LinkSpan {
                    range: start..rich.text.len(),
                    target: format!("footnote-{label}"),
                    kind: ReaderTargetKind::Footnote,
                    local: true,
                    line,
                });
            }
            Inline::Anchor(id) => rich.anchors.push(id.clone()),
            Inline::SoftBreak => append_leaf(rich, "\n", style),
            Inline::HardBreak => append_leaf(rich, "\n", style),
        }
    }
}

fn append_leaf(rich: &mut RichText, text: &str, style: SpanStyle) {
    if text.is_empty() {
        return;
    }
    let mut shaped_script = None;
    let text = if let Some(script) = style.script {
        if script.use_unicode_forms {
            Cow::Owned(scripted_text(text, script.kind))
        } else {
            shaped_script = Some(script.kind);
            Cow::Borrowed(text)
        }
    } else {
        Cow::Borrowed(text)
    };
    let start = rich.text.len();
    rich.text.push_str(&text);
    let end = rich.text.len();
    if let Some(script) = shaped_script {
        if let Some((range, previous)) = rich.scripts.last_mut()
            && *previous == script
            && range.end == start
        {
            range.end = end;
        } else {
            rich.scripts.push((start..end, script));
        }
    }
    if style.code {
        rich.code_ranges.push(start..end);
    }
    let mut highlight = HighlightStyle::default();
    if style.bold {
        highlight.font_weight = Some(FontWeight::BOLD);
    }
    if style.italic {
        highlight.font_style = Some(FontStyle::Italic);
    }
    if style.strike {
        highlight.strikethrough = Some(StrikethroughStyle::default());
    }
    if style.code {
        // Appearance colors are resolved when the row is rendered.
        highlight.background_color = Some(Hsla::default());
        highlight.color = Some(Hsla::default());
    }
    if style.link || style.footnote {
        // Reading links use the link ink only. A permanent underline makes
        // paragraphs busy and differs from MiaoYan's renderer.
        highlight.color = Some(Hsla::default());
    }
    if highlight != HighlightStyle::default() {
        rich.highlights.push((start..end, highlight));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rendering::{markdown_targets::TargetKind, parse_document};
    use gpui::TestAppContext;

    fn rows_with_folds(
        markdown: &str,
        folded_heads: &[usize],
    ) -> (Vec<Arc<Row>>, HashMap<String, AnchorTarget>, Document) {
        let revision = SemanticDocument::new(markdown.to_owned());
        let (rows, anchors) = build_rows(&revision, folded_heads);
        (rows, anchors, revision.document)
    }

    fn rows(markdown: &str) -> (Vec<Arc<Row>>, HashMap<String, AnchorTarget>, Document) {
        rows_with_folds(markdown, &[])
    }

    #[test]
    fn duplicate_inline_images_keep_distinct_source_ranges() {
        let source = "![first](same.png) and ![second](same.png)";
        let revision = SemanticDocument::new(source.to_owned());
        let (rows, _) = build_rows(&revision, &[]);
        let RowKind::Paragraph { media, .. } = &rows[0].kind else {
            panic!("expected paragraph row");
        };
        assert_eq!(media.len(), 2);
        let first = revision
            .image_range(media[0].source_id)
            .expect("first image range");
        let second = revision
            .image_range(media[1].source_id)
            .expect("second image range");
        assert_ne!(first, second);
        assert_eq!(&source[first.clone()], "![first](same.png)");
        assert_eq!(&source[second.clone()], "![second](same.png)");
    }

    #[test]
    fn obsidian_embeds_and_wiki_links_share_exact_reading_ranges() {
        let source = concat!(
            "# Heading\n\n",
            "[[#Heading|jump]] [[Note#Heading]] [[Other|Alias]]\n\n",
            "![[asset.png|240px]]\n\n",
            "![[asset.png]]\n",
        );
        let revision = SemanticDocument::new(source.to_owned());
        let (rows, _) = build_rows(&revision, &[]);
        let paragraph = rows
            .iter()
            .find_map(|row| match &row.kind {
                RowKind::Paragraph { text, .. } if text.text.contains("Alias") => Some(text),
                _ => None,
            })
            .expect("wiki link paragraph");
        assert!(paragraph.text.starts_with("jump Note → Heading Alias"));
        assert_eq!(paragraph.links.len(), 3);
        assert_eq!(paragraph.links[0].target, "#Heading");
        assert_eq!(paragraph.links[0].kind, ReaderTargetKind::Anchor);
        assert_eq!(paragraph.links[1].target, "Note#Heading");
        assert_eq!(paragraph.links[1].kind, ReaderTargetKind::LocalFile);
        assert_eq!(paragraph.links[1].local, true);
        assert_eq!(paragraph.links[2].target, "Other");

        let images = rows
            .iter()
            .filter_map(|row| match &row.kind {
                RowKind::Paragraph { media, .. } => Some(media),
                _ => None,
            })
            .flatten()
            .filter(|media| media.kind == MediaKind::Image)
            .collect::<Vec<_>>();
        assert_eq!(images.len(), 2);
        assert_eq!(images[0].width, Some(240.));
        assert_eq!(images[1].width, None);
        assert_eq!(
            &source[revision.image_range(images[0].source_id).unwrap()],
            "![[asset.png|240px]]"
        );
        assert_eq!(
            &source[revision.image_range(images[1].source_id).unwrap()],
            "![[asset.png]]"
        );
        let image_lines = rows
            .iter()
            .filter(|row| matches!(&row.kind, RowKind::Paragraph { media, .. } if media.iter().any(|media| media.kind == MediaKind::Image)))
            .map(|row| row.source_line)
            .collect::<Vec<_>>();
        assert_eq!(image_lines, [4, 6]);
    }

    #[test]
    fn standalone_image_and_implicit_table_keep_reading_order() {
        for (attribute, width) in [("{width=760}", Some(760.)), ("", None)] {
            let source = format!(
                "# Test\r\n\r\n![](asset.png){attribute}\r\nDescription\r\n\r\nDistribution\r\nHead | Tail\r\n-|-\r\n1|2\r\nAfter\r\n"
            );
            let revision = SemanticDocument::new(source.clone());
            let (rows, _) = build_rows(&revision, &[]);
            let [_, image, description, distribution, header, data, after] = rows.as_slice() else {
                panic!("expected distinct rows in source order, got {}", rows.len());
            };
            let RowKind::Paragraph { text, media } = &image.kind else {
                panic!("expected the image row");
            };
            assert!(text.text.is_empty());
            let [image_spec] = media.as_slice() else {
                panic!("expected one image");
            };
            assert_eq!(image_spec.width, width);
            assert_eq!(image_spec.line, 2);
            assert_eq!(image.source_line, 2);
            assert_eq!(
                &source[revision.image_range(image_spec.source_id).unwrap()],
                "![](asset.png)"
            );
            for (row, expected, line) in [
                (description, "Description", 3),
                (distribution, "Distribution", 5),
                (after, "After", 9),
            ] {
                assert!(matches!(&row.kind, RowKind::Paragraph { text, media }
                    if text.text == expected && media.is_empty()));
                assert_eq!(row.source_line, line);
            }
            assert!(matches!(&header.kind, RowKind::TableHeader { cells, .. } if cells.len() == 2));
            assert!(matches!(&data.kind, RowKind::TableRow { cells, .. } if cells.len() == 2));
            assert_eq!((header.source_line, data.source_line), (6, 8));
        }
    }

    fn paragraph_and_summary_images<'a>(
        revision: &'a SemanticDocument,
        rows: &'a [Arc<Row>],
    ) -> Vec<(&'a str, Option<&'a str>)> {
        rows.iter()
            .flat_map(|row| match &row.kind {
                RowKind::Paragraph { media, .. } | RowKind::DetailsSummary { media, .. } => {
                    media.as_slice()
                }
                _ => &[],
            })
            .filter(|media| media.kind == MediaKind::Image)
            .map(|media| {
                (
                    media.caption.as_deref().unwrap_or_default(),
                    revision
                        .image_range(media.source_id)
                        .map(|span| &revision.source[span]),
                )
            })
            .collect()
    }

    #[test]
    fn c2_reading_disclosure_matches_its_original_html_after_sanitizing() {
        use crate::rendering::markdown_input::PositionedMarkdown;

        let source: Arc<str> = concat!(
            "\u{feff}---\r\ntitle: 原文\r\n---\r\n\r\n",
            "<div><h2>Safe synthetic heading</h2></div>\r\n\r\n",
            "<details open>\r\n<summary>原文标题</summary>\r\n\r\n",
            "正文\r\n\r\n</details>\r\n\r\n",
            "\x60\x60\x60html\r\n<details> Fenced example </details>\r\n\x60\x60\x60\r\n",
        )
        .into();
        let input = PositionedMarkdown::new(source.clone());
        let snapshot = SemanticDocument::from_positioned(&input);
        let [pair] = input.source_disclosures() else {
            panic!("only the real standalone HTML disclosure has source bounds");
        };
        assert_eq!(pair.opener.start, source.find("<details open>").unwrap());
        assert_eq!(pair.closer.start, source.find("</details>").unwrap());
        assert_eq!(source[pair.closer.clone()].trim(), "</details>");
        assert!(source[pair.opener.clone()].contains("<summary>原文标题</summary>"));
        assert!(pair.open);
        let (rows, _) = build_rows(&snapshot, &[]);
        let summaries = rows
            .iter()
            .filter(|row| matches!(row.kind, RowKind::DetailsSummary { open: true, .. }))
            .collect::<Vec<_>>();
        let summary_line = source[..source.find("<summary>").unwrap()]
            .bytes()
            .filter(|&byte| byte == b'\n')
            .count();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].source_line, summary_line);
    }

    #[test]
    fn markdown_image_ids_survive_html_expansion_and_synthetic_summary() {
        let source = concat!(
            "![first](same.png) <img src=\"same.png\" alt=\"literal\"> ![sibling](same.png)\n\n",
            "<div><b>safe</b> <em>format</em></div>\n\n",
            "<details>\n<summary>![summary](same.png)</summary>\n\n",
            "[![body\nref][pic]](target.md)\n\n</details>\n\n",
            "![after](same.png)\n\n[pic]: same.png\n",
        );
        let revision = SemanticDocument::new(source.to_owned());
        let (rows, _) = build_rows(&revision, &[]);
        assert_eq!(
            paragraph_and_summary_images(&revision, &rows),
            [
                ("first", Some("![first](same.png)")),
                ("literal", None),
                ("sibling", Some("![sibling](same.png)")),
                ("summary", None),
                ("bodyref", Some("![body\nref][pic]")),
                ("after", Some("![after](same.png)")),
            ]
        );
        assert_eq!(
            revision
                .references
                .targets()
                .iter()
                .filter(|target| target.kind == TargetKind::Image)
                .count(),
            4
        );
    }

    #[test]
    fn disabled_or_unsafe_html_never_uses_a_markdown_image_identity() {
        for enabled in [false, true] {
            let source = format!(
                "---\nrender_html: {enabled}\n---\n\n![a](same.png) <img src=\"javascript:bad()\" alt=\"unsafe\"> <img src=\"same.png\" alt=\"raw\"> ![b](same.png)\n"
            );
            let revision = SemanticDocument::new(source);
            let (rows, _) = build_rows(&revision, &[]);
            let mut expected = vec![("a", Some("![a](same.png)"))];
            if enabled {
                expected.push(("raw", None));
            }
            expected.push(("b", Some("![b](same.png)")));
            assert_eq!(paragraph_and_summary_images(&revision, &rows), expected);
        }
    }

    #[test]
    fn reader_reuses_reference_facts_for_folds_and_replaces_them_on_edit() {
        let source = "# First\n\n![a](same.png)\n\n# Second\n\n![b](same.png)\n";
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(|window, cx| {
            Reader::new(source.to_owned(), None, Vec::new(), window, cx)
        });
        cx.update_window_entity(&view, |reader, window, cx| {
            let initial = reader.revision.references.targets().as_ptr();
            reader.set_folds(vec![0], cx);
            assert_eq!(reader.revision.references.targets().as_ptr(), initial);
            assert_eq!(
                paragraph_and_summary_images(&reader.revision, &reader.rows),
                [("b", Some("![b](same.png)"))]
            );
            reader.load(source.to_owned(), None, Vec::new(), true, window, cx);
            assert_eq!(reader.revision.references.targets().as_ptr(), initial);
            assert_eq!(
                paragraph_and_summary_images(&reader.revision, &reader.rows).len(),
                2
            );

            let edited = format!("New intro.\n\n{source}");
            reader.load(edited, None, Vec::new(), true, window, cx);
            let target = &reader.revision.references.targets()[0];
            assert_eq!(target.range.start, reader.source().find("![a]").unwrap());
            assert_eq!(target.line, 5);
            assert_eq!(
                paragraph_and_summary_images(&reader.revision, &reader.rows),
                [("a", Some("![a](same.png)")), ("b", Some("![b](same.png)"))]
            );
        });
    }

    #[test]
    fn external_drop_geometry_selects_the_rendered_reading_row() {
        let source = "# Title\n\ncaret paragraph\n\n| A |\n| --- |\n| target |\n";
        let target_line = 6;
        let mut app = TestAppContext::single();
        let (reader, cx) = app.add_window_view(|window, cx| {
            Reader::new(source.to_owned(), None, Vec::new(), window, cx)
        });
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });

        let position = reader.read_with(&cx.cx, |reader, _| {
            let row = reader
                .rows
                .iter()
                .position(|row| row.source_line == target_line)
                .expect("target source line has a rendered row");
            let bounds = reader
                .list
                .bounds_for_item(row)
                .expect("visible row has window bounds");
            point(
                bounds.left() + px(10.),
                bounds.top() + px(f32::from(bounds.size.height) / 2.),
            )
        });
        assert_eq!(
            reader.read_with(&cx.cx, |reader, _| reader.source_line_at_point(position)),
            Some(target_line)
        );
    }

    #[test]
    fn source_anchor_maps_blank_and_following_lines_to_semantic_rows() {
        let markdown = "# Head\n\nparagraph\ncontinues\n\n```rust\nfn pivot() {}\n```\n\n| A |\n| --- |\n| v |\n";
        let (rows, _, _) = rows(markdown);
        let heading = rows
            .iter()
            .position(|row| matches!(row.kind, RowKind::Heading { .. }))
            .unwrap();
        let paragraph = rows
            .iter()
            .position(|row| matches!(row.kind, RowKind::Paragraph { .. }))
            .unwrap();
        let code = rows
            .iter()
            .position(|row| matches!(row.kind, RowKind::Code { .. }))
            .unwrap();
        let table = rows
            .iter()
            .position(|row| matches!(row.kind, RowKind::TableHeader { .. }))
            .unwrap();
        assert_eq!(semantic_row_for_line(&rows, 0), Some(heading));
        assert_eq!(
            semantic_row_for_line(&rows, 1),
            Some(heading),
            "a blank line stays on the preceding block"
        );
        assert_eq!(semantic_row_for_line(&rows, 2), Some(paragraph));
        assert_eq!(semantic_row_for_line(&rows, 3), Some(paragraph));
        assert_eq!(semantic_row_for_line(&rows, 6), Some(code));
        assert_eq!(
            semantic_row_for_line(&rows, rows[table].source_line),
            Some(table)
        );
        let table_row = rows
            .iter()
            .position(|row| matches!(row.kind, RowKind::TableRow { .. }))
            .expect("table body row");
        assert_eq!(rows[table].source_line, 9);
        assert_eq!(rows[table_row].source_line, 11);
        assert_eq!(semantic_row_for_line(&rows, 999), Some(rows.len() - 1));
    }

    #[test]
    fn tab_and_space_activate_reading_heading_fold() {
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(|window, cx| {
            Reader::new(
                "# First\n\nBody\n\n## Second\n\nBody".to_owned(),
                None,
                Vec::new(),
                window,
                cx,
            )
        });
        let (sender, receiver) = std::sync::mpsc::channel();
        let _subscription = cx.update(|window, cx| {
            window.subscribe(&view, cx, move |_, event, _, _| {
                let _ = sender.send(event.clone());
            })
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));

        cx.update(|window, cx| window.focus_next(cx));
        cx.simulate_keystrokes("tab");
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_keystrokes("space");
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let event = receiver.try_recv();
        assert!(
            matches!(
                &event,
                Ok(ReaderEvent::ToggleHeading {
                    source_line: 4,
                    folded: false,
                    ..
                })
            ),
            "unexpected keyboard event: {event:?}"
        );
    }

    #[test]
    fn tab_and_enter_activate_reading_link() {
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(|window, cx| {
            Reader::new(
                "[first](first.md) and [second](second.md)".to_owned(),
                None,
                Vec::new(),
                window,
                cx,
            )
        });
        let (sender, receiver) = std::sync::mpsc::channel();
        let _subscription = cx.update(|window, cx| {
            window.subscribe(&view, cx, move |_, event, _, _| {
                let _ = sender.send(event.clone());
            })
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));

        cx.update(|window, cx| window.focus_next(cx));
        cx.simulate_keystrokes("tab");
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let focused_link_handles = cx.update(|window, cx| {
            view.read_with(cx, |reader, _| {
                reader
                    .link_focus_handles
                    .iter()
                    .filter(|(_, handle)| handle.is_focused(window))
                    .map(|(key, _)| key.clone())
                    .collect::<Vec<_>>()
            })
        });
        assert_eq!(
            focused_link_handles,
            vec![("reader-0".to_owned(), 1)],
            "window focus: {:?}; handles: {:?}",
            cx.update(|window, cx| window.focused(cx)),
            cx.read(|cx| view.read_with(cx, |reader, _| {
                reader
                    .link_focus_handles
                    .iter()
                    .map(|(key, handle)| (key.clone(), handle.tab_index, handle.tab_stop))
                    .collect::<Vec<_>>()
            }))
        );
        cx.simulate_keystrokes("enter");
        cx.update(|window, cx| window.draw(cx).clear(cx));

        assert!(matches!(
            receiver.try_recv(),
            Ok(ReaderEvent::Activated {
                source,
                kind: ReaderTargetKind::LocalFile,
                ..
            }) if source.as_ref() == "second.md"
        ));
    }

    #[test]
    fn clicking_reader_link_through_focus_overlay_preserves_text_hit_testing() {
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(|window, cx| {
            Reader::new(
                "[first](first.md) and [second](second.md)".to_owned(),
                None,
                Vec::new(),
                window,
                cx,
            )
        });
        let (sender, receiver) = std::sync::mpsc::channel();
        let _subscription = cx.update(|window, cx| {
            window.subscribe(&view, cx, move |_, event, _, _| {
                let _ = sender.send(event.clone());
            })
        });
        cx.simulate_resize(gpui::size(px(740.), px(480.)));
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let first_link_point = view.read_with(&cx.cx, |reader, _| {
            let bounds = reader.list.bounds_for_item(0).unwrap();
            let text_left =
                (f32::from(bounds.size.width) - prose::CONTENT_INSET * 2. - reader.content_width)
                    .max(0.)
                    / 2.
                    + prose::CONTENT_INSET;
            let y =
                reader.row_gap(0) + reader.body_size(&reader.rows[0]) * READING_LINE_RATIO * 0.5;
            point(bounds.left() + px(text_left + 14.), bounds.top() + px(y))
        });
        cx.simulate_mouse_move(first_link_point, None, Default::default());
        cx.simulate_click(first_link_point, Default::default());
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let event = receiver.try_recv();
        assert!(
            matches!(
                &event,
                Ok(ReaderEvent::Activated {
                    source,
                    kind: ReaderTargetKind::LocalFile,
                    ..
                }) if source.as_ref() == "first.md"
            ),
            "unexpected mouse link activation at {first_link_point:?}: {event:?}"
        );
    }

    #[test]
    fn reader_link_focus_handles_stay_with_the_virtualized_window() {
        let source = (0..120)
            .map(|index| format!("[link {index}](file-{index}.md)"))
            .collect::<Vec<_>>()
            .join("\n\n");
        let mut app = TestAppContext::single();
        let (view, mut cx) = app.add_window_view(|window, cx| {
            Reader::new(source.clone(), None, Vec::new(), window, cx)
        });
        cx.simulate_resize(gpui::size(px(740.), px(360.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, app| {
                window.activate_window();
                window.draw(app).clear(app);
            });
        };
        draw(&mut cx);

        for row in [30, 60, 90] {
            view.update(&mut cx.cx, |reader, cx| {
                reader.list.scroll_to(gpui::ListOffset {
                    item_ix: row,
                    offset_in_item: px(0.),
                });
                cx.notify();
            });
            draw(&mut cx);
            draw(&mut cx);

            view.read_with(&cx.cx, |reader, _| {
                assert_eq!(
                    reader.link_focus_handles.len(),
                    reader.visible_link_focus_keys.len(),
                    "only the latest visible and overdrawn links remain"
                );
                assert!(
                    reader.link_focus_handles.len() < 60,
                    "focus handles must not accumulate across the document"
                );
            });
        }
    }

    #[test]
    fn tab_and_space_activate_reading_task_checkbox() {
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(|window, cx| {
            Reader::new(
                "- [ ] First\n- [ ] Second".to_owned(),
                None,
                Vec::new(),
                window,
                cx,
            )
        });
        let (sender, receiver) = std::sync::mpsc::channel();
        let _subscription = cx.update(|window, cx| {
            window.subscribe(&view, cx, move |_, event, _, _| {
                let _ = sender.send(event.clone());
            })
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));

        cx.update(|window, cx| window.focus_next(cx));
        cx.simulate_keystrokes("tab");
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_keystrokes("space");
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let event = receiver.try_recv();
        assert!(
            matches!(
                &event,
                Ok(ReaderEvent::ToggleTask {
                    source_line: 1,
                    checked: false,
                    ..
                })
            ),
            "unexpected keyboard event: {event:?}"
        );
    }

    #[test]
    fn tab_and_enter_toggle_reading_details() {
        let source = "<details open>\n<summary>First</summary>\n\nBody\n\n</details>\n\n<details open>\n<summary>Second</summary>\n\nBody\n\n</details>";
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(|window, cx| {
            Reader::new(source.to_owned(), None, Vec::new(), window, cx)
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));

        cx.update(|window, cx| window.focus_next(cx));
        cx.simulate_keystrokes("tab");
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_keystrokes("enter");
        cx.update(|window, cx| window.draw(cx).clear(cx));

        view.read_with(&cx.cx, |reader, _| {
            let summary = reader
                .rows
                .iter()
                .filter_map(|row| row.details_summary().map(|(id, _)| id))
                .nth(1)
                .expect("details summary row");
            assert!(
                !reader.details_is_open(summary),
                "details state: {:?}",
                reader.details_state
            );
        });
    }

    #[test]
    fn viewport_anchor_clamps_invalid_fractions() {
        assert_eq!(ReaderViewportAnchor::new(7, 0.25).intra_row, 0.25);
        assert_eq!(ReaderViewportAnchor::new(7, -2.).intra_row, 0.);
        assert_eq!(ReaderViewportAnchor::new(7, 3.).intra_row, 1.);
        assert_eq!(ReaderViewportAnchor::new(7, f32::NAN).intra_row, 0.);
    }

    #[test]
    fn multi_line_code_rows_map_inside_the_chunk_both_ways() {
        let markdown =
            "# H\n\n```rust\nfn one() {}\nfn two() {}\nfn three() {}\nfn four() {}\n```\n";
        let (rows, _, _) = rows(markdown);
        let row = rows
            .iter()
            .find(|row| matches!(row.kind, RowKind::Code { .. }))
            .expect("code row");
        assert_eq!(row.source_line_count(), 4);
        let middle = row_anchor(row, 0.5);
        assert_eq!(middle.source_line, row.source_line + 2);
        assert_eq!(middle.intra_row, 0.);
        assert!((row_fraction_for_anchor(row, middle) - 0.5).abs() < 0.001);
        let almost_end = row_anchor(row, 0.99);
        assert_eq!(almost_end.source_line, row.source_line + 3);
        assert!((row_fraction_for_anchor(row, almost_end) - 0.99).abs() < 0.02);
    }

    #[test]
    fn nested_ordered_and_unordered_lists_keep_their_indentation() {
        let markdown = "- parent with a deliberately long line that must stay in the centered content column\n  - child bullet\n    1. ordered grandchild\n       - deep bullet\n    2. second ordered item\n";
        let (rows, _, _) = rows(markdown);
        let lists = rows
            .iter()
            .filter_map(|row| match &row.kind {
                RowKind::List { marker, .. } => Some((row.indent, marker.as_str())),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            lists,
            vec![(0, "•"), (1, "◦"), (2, "1."), (3, "▪"), (2, "2.")]
        );
        assert!(
            rows.iter().any(|row| matches!(
                &row.kind,
                RowKind::List { text, .. } if text.text.contains("deliberately long line")
            )),
            "long list text must remain available to the width-constrained renderer"
        );
    }

    #[test]
    fn list_rhythm_matches_the_miaoyan_retina_measurement() {
        // MiaoYan's 65 px Retina list-row delta is 32.5 logical px. Its CSS
        // uses 1.64 line-height plus a 0.4em collapsed item margin.
        let logical = 16. * (READING_LINE_RATIO + LIST_GAP_EM);
        assert!(logical >= 32.0 && logical <= 33.0, "{logical}");
        assert!((logical * 2. - 65.).abs() <= 1.0);
    }

    #[test]
    fn nested_quotes_expose_each_thin_bar_level() {
        let markdown = "> outer\n>\n> > inner\n> > > deepest\n";
        let (rows, _, _) = rows(markdown);
        let depths = rows
            .iter()
            .filter(|row| row.quote_depth > 0)
            .map(|row| row.quote_depth)
            .collect::<Vec<_>>();
        assert!(depths.contains(&1), "{depths:?}");
        assert!(depths.contains(&2), "{depths:?}");
        assert!(depths.contains(&3), "{depths:?}");
    }

    #[test]
    fn task_rows_carry_exact_state_offsets() {
        let markdown = "- [x] done\n  - [ ] todo\n";
        let (rows, _, _) = rows(markdown);
        let tasks = rows
            .iter()
            .filter_map(|row| match &row.kind {
                RowKind::List {
                    task: Some(task),
                    checked,
                    ..
                } => Some((task.offset, task.checked, *checked, row.source_line)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(tasks.len(), 2);
        assert_eq!(markdown.as_bytes()[tasks[0].0], b'x');
        assert!(tasks[0].1);
        assert_eq!(tasks[0].2, Some(true));
        assert_eq!(markdown.as_bytes()[tasks[1].0], b' ');
        assert!(!tasks[1].1);
        assert_eq!(tasks[1].2, Some(false));
        assert_ne!(tasks[0].3, tasks[1].3);
    }

    #[test]
    fn loose_task_rows_keep_continuation_and_target_their_own_markers() {
        let markdown = "- [x] Same\n\n  Continuation.\n\n- [ ] Same\n";
        let (rows, _, _) = rows(markdown);
        let [first, continuation, second] = rows.as_slice() else {
            panic!("expected two tasks and their continuation row");
        };
        assert!(matches!(
            &continuation.kind,
            RowKind::Paragraph { text, .. } if text.text == "Continuation."
        ));
        for (row, line, checked, marker) in [(first, 0, true, b'x'), (second, 4, false, b' ')] {
            assert!(matches!(
                &row.kind,
                RowKind::List { text, task: Some(task), .. }
                    if text.text == "Same"
                        && task.checked == checked
                        && markdown.as_bytes()[task.offset] == marker
            ));
            assert_eq!(row.source_line, line);
        }
    }

    #[test]
    fn footnote_references_are_superscript_and_definitions_follow_the_body() {
        let markdown =
            "Body[^1] and more[^note].\n\n[^1]: one\n[^note]: two\n\nAfter the definitions.\n";
        let (rows, anchors, _) = rows(markdown);
        let body = rows
            .iter()
            .find_map(|row| match &row.kind {
                RowKind::Paragraph { text, .. } if text.text.contains("Body") => Some(text),
                _ => None,
            })
            .expect("body paragraph");
        assert!(body.text.contains('¹'), "{}", body.text);
        assert!(body.text.contains('²'), "{}", body.text);
        assert!(!body.text.contains("[1]"));
        assert!(
            body.highlights
                .iter()
                .all(|(_, highlight)| { highlight.underline.is_none() })
        );
        assert!(anchors.contains_key("footnote-ref-1"));
        assert!(anchors.contains_key("footnote-ref-note"));

        let last = rows.last().expect("footnote rows");
        assert!(matches!(&last.kind, RowKind::Footnote { .. }));
        let after = rows
            .iter()
            .position(|row| {
                matches!(
                    &row.kind,
                    RowKind::Paragraph { text, .. }
                        if text.text.contains("After the definitions")
                )
            })
            .expect("body after footnote definitions");
        let first_footnote = rows
            .iter()
            .position(|row| matches!(row.kind, RowKind::Footnote { .. }))
            .expect("footnote row");
        assert!(
            after < first_footnote,
            "footnotes must be moved after body content"
        );
        let RowKind::Footnote {
            number,
            text,
            backlink,
            ..
        } = &rows[first_footnote].kind
        else {
            unreachable!();
        };
        assert_eq!(*number, 1);
        assert_eq!(text.text, "one");
        assert_eq!(backlink.as_deref(), Some("footnote-ref-1"));
        assert_eq!(
            semantic_row_for_line(&rows, rows[first_footnote].source_line),
            Some(first_footnote),
            "moved footnote rows still resolve from their source line"
        );
        assert_eq!(
            semantic_row_for_line(&rows, rows[after].source_line),
            Some(after),
            "body rows after a moved definition keep their source mapping"
        );
    }

    #[test]
    fn builds_semantic_virtual_rows_for_every_ast_surface() {
        let markdown = r#"---
title: Hidden metadata title
---
<a id="custom-anchor"></a>

# Title

A **strong** *em* [link](https://example.com) and footnote[^n].

> [!NOTE]
> quoted text

- [x] task
  - nested

| A | B |
| :- | -: |
| 1 | 2 |

```rust
fn main() {}
```

![local](image.png)

$x^2$

```mermaid
flowchart LR
A --> B
```

[^n]: note body
"#;
        let (rows, anchors, document) = rows(markdown);
        assert!(rows.len() >= 12, "rendered only {} rows", rows.len());
        assert!(
            document
                .blocks
                .iter()
                .any(|b| matches!(b, Block::Table { .. }))
        );
        assert!(
            rows.iter()
                .any(|r| matches!(r.kind, RowKind::Heading { .. }))
        );
        assert!(rows.iter().any(|r| matches!(r.kind, RowKind::List { .. })));
        assert!(rows.iter().any(|r| matches!(r.kind, RowKind::Code { .. })));
        assert!(
            rows.iter()
                .any(|r| matches!(r.kind, RowKind::TableHeader { .. }))
        );
        assert!(rows.iter().any(|r| matches!(r.kind, RowKind::Media(_))));
        assert!(anchors.contains_key("title"));
        assert!(anchors.contains_key("custom-anchor"));
        assert!(anchors.contains_key("footnote-n"));
    }

    #[test]
    fn large_code_and_tables_do_not_become_single_huge_visual_nodes() {
        let code = (0..75)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        let table = {
            let mut table = String::from("| A | B |\n| --- | --- |\n");
            for row in 0..80 {
                table.push_str(&format!("| {row} | x |\n"));
            }
            table
        };
        let markdown = format!("```text\n{code}\n```\n\n{table}");
        let (rows, _, _) = rows(&markdown);
        assert_eq!(
            rows.iter()
                .filter(|row| matches!(row.kind, RowKind::Code { .. }))
                .count(),
            4
        );
        assert_eq!(
            rows.iter()
                .filter(|row| matches!(row.kind, RowKind::TableRow { .. }))
                .count(),
            80
        );
    }

    #[test]
    fn table_header_and_shared_width_metrics_survive_virtual_rows() {
        let markdown =
            "| Kind | Detail |\n| :--- | ---: |\n| A | short |\n| B | a much longer value |\n";
        let (rows, _, document) = rows(markdown);
        let Block::Table {
            alignments,
            headers,
            rows: data_rows,
            ..
        } = &document.blocks[0]
        else {
            panic!("table block");
        };
        assert_eq!(headers.len(), 2);
        assert_eq!(plain_inlines(&headers[0]), "Kind");
        assert_eq!(plain_inlines(&headers[1]), "Detail");
        assert_eq!(data_rows.len(), 2);
        assert_eq!(alignments, &[Alignment::Left, Alignment::Right]);

        let (header, header_metrics) = rows
            .iter()
            .find_map(|row| match &row.kind {
                RowKind::TableHeader {
                    cells,
                    metrics,
                    last,
                    row_count,
                    ..
                } => Some((cells, (metrics.clone(), *last, *row_count))),
                _ => None,
            })
            .expect("semantic table header");
        assert_eq!(header.len(), 2);
        assert_eq!(header[0].text, "Kind");
        assert_eq!(header[1].text, "Detail");
        assert!(
            !header_metrics.1,
            "header is not the last row of a table with data"
        );
        assert_eq!(header_metrics.2, 3);

        let body = rows
            .iter()
            .filter_map(|row| match &row.kind {
                RowKind::TableRow {
                    metrics,
                    last,
                    row_index,
                    row_count,
                    ..
                } => Some((metrics.clone(), *last, *row_index, *row_count)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(body.len(), 2);
        assert!(Arc::ptr_eq(&header_metrics.0, &body[0].0));
        assert!(Arc::ptr_eq(&header_metrics.0, &body[1].0));
        assert_eq!(
            body.iter()
                .map(|(_, _, row_index, row_count)| (*row_index, *row_count))
                .collect::<Vec<_>>(),
            vec![(1, 3), (2, 3)],
            "each row carries O(1) table position metadata for accessibility"
        );
        assert_eq!(
            body.iter().filter(|(_, last, ..)| *last).count(),
            1,
            "exactly the final virtual row closes the table's bottom edge"
        );

        let layout = header_metrics
            .0
            .resolve(DEFAULT_FONT_SIZE, DEFAULT_CONTENT_WIDTH);
        assert_eq!(layout.widths.len(), 2);
        assert!(
            layout.widths[1] > layout.widths[0],
            "columns should follow content instead of splitting equally: {:?}",
            layout.widths
        );
        assert_eq!(layout.total_width, DEFAULT_CONTENT_WIDTH);
        assert!((layout.widths.iter().sum::<f32>() - layout.total_width).abs() < 0.01);

        let narrow = header_metrics.0.resolve(DEFAULT_FONT_SIZE, 180.);
        assert!(narrow.total_width <= 180.);
        assert!(narrow.widths.iter().all(|width| *width > 0.));
        assert!((narrow.widths.iter().sum::<f32>() - narrow.total_width).abs() < 0.01);
    }

    #[test]
    fn table_width_sampling_includes_wide_values_far_from_the_head() {
        let header = vec![
            vec![Inline::Text("Key".into())],
            vec![Inline::Text("Value".into())],
        ];
        let rows = (0..50_000)
            .map(|index| {
                let value = if index == 49_999 {
                    "a deliberately wide final value that should size the column".to_owned()
                } else {
                    index.to_string()
                };
                vec![
                    vec![Inline::Text(format!("k{index}"))],
                    vec![Inline::Text(value)],
                ]
            })
            .collect::<Vec<_>>();
        let metrics = TableMetrics::from_table(&[Alignment::Left, Alignment::Left], &header, &rows);
        assert_eq!(metrics.column_units.len(), 2);
        assert!(
            metrics.column_units[1] >= 50.,
            "the bounded sample must include the last row: {:?}",
            metrics.column_units
        );
    }

    #[test]
    fn chunked_code_preserves_blank_lines_and_exact_source() {
        let mut code = String::from("def long_function():\n\n");
        for index in 0..45 {
            if index % 7 == 0 {
                code.push('\n');
            }
            code.push_str(&format!("    value_{index} = {index}\n"));
        }
        let markdown = format!("```python\n{code}```");
        let document = parse_document(&markdown);
        let expected = document
            .blocks
            .iter()
            .find_map(|block| match block {
                Block::CodeBlock { language, text } => {
                    assert_eq!(language.as_deref(), Some("python"));
                    Some(text.clone())
                }
                _ => None,
            })
            .expect("code block");
        assert!(expected.contains("\n\n"));

        let (rows, _, _) = rows(&markdown);
        let chunks = rows
            .iter()
            .filter_map(|row| match &row.kind {
                RowKind::Code {
                    language,
                    text,
                    first,
                    last,
                    highlights,
                    ..
                } => Some((
                    language.as_deref(),
                    text.as_str(),
                    *first,
                    *last,
                    highlights.len(),
                )),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(
            chunks.len() > 1,
            "long code must stay split for virtualization"
        );
        assert_eq!(
            chunks.iter().map(|(_, text, ..)| *text).collect::<String>(),
            expected,
            "chunk boundaries must not add, remove, or rewrite any source bytes"
        );
        assert_eq!(chunks.iter().filter(|(_, _, first, ..)| *first).count(), 1);
        assert_eq!(chunks.iter().filter(|(_, _, _, last, _)| *last).count(), 1);
        assert_eq!(chunks.first().unwrap().0, Some("python"));
        assert!(
            chunks[0].4 > 0,
            "Python syntax highlighting must reach the first chunk"
        );
        assert!(chunks[1..].iter().any(|(_, _, _, _, spans)| *spans > 0));
    }

    #[test]
    fn dark_code_tokens_stay_distinct_from_the_neutral_card() {
        use gpui::Rgba;

        fn luminance(color: Hsla) -> f32 {
            let rgba = Rgba::from(color);
            let channel = |value: f32| {
                if value <= 0.04045 {
                    value / 12.92
                } else {
                    ((value + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * channel(rgba.r) + 0.7152 * channel(rgba.g) + 0.0722 * channel(rgba.b)
        }

        fn contrast(a: Hsla, b: Hsla) -> f32 {
            let (a, b) = (luminance(a), luminance(b));
            (a.max(b) + 0.05) / (a.min(b) + 0.05)
        }

        let palette = DocumentPalette::for_dark(true);
        let kinds = [
            TokenKind::Keyword,
            TokenKind::Type,
            TokenKind::Function,
            TokenKind::String,
            TokenKind::Number,
            TokenKind::Comment,
            TokenKind::Property,
            TokenKind::Deleted,
        ];
        for kind in kinds {
            assert!(contrast(syntax_token_color(kind, true), palette.code_block_bg) >= 4.5);
        }
    }

    #[test]
    fn code_rows_carry_highlights_without_rewriting_source() {
        let markdown = "```rust\nfn main() {\n    let value: u32 = 42;\n}\n```";
        let (rows, _, _) = rows(markdown);
        let RowKind::Code {
            text, highlights, ..
        } = &rows[0].kind
        else {
            panic!("code row");
        };
        assert!(text.contains("fn main()"));
        assert!(
            highlights
                .iter()
                .any(|span| span.kind == TokenKind::Keyword)
        );
        assert!(
            highlights
                .iter()
                .any(|span| span.kind == TokenKind::Function)
        );
        assert!(highlights.iter().any(|span| span.kind == TokenKind::Number));
        for span in highlights {
            assert!(span.range.end <= text.len());
            assert!(text.is_char_boundary(span.range.start));
            assert!(text.is_char_boundary(span.range.end));
        }
    }

    #[test]
    #[cfg(debug_assertions)]
    fn reader_code_language_occupies_a_separate_header_above_the_body() {
        let source = "```go\ns\n```\n\n```\ns\n```\n";
        let mut app = TestAppContext::single();
        let (reader, cx) = app.add_window_view(|window, cx| {
            Reader::new(source.to_owned(), None, Vec::new(), window, cx)
        });
        cx.simulate_resize(gpui::size(px(650.), px(460.)));
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let label = cx
            .debug_bounds("reader-code-language-0")
            .expect("Go language label");
        let body = cx.debug_bounds("reader-code-body-0").expect("Go code body");
        assert!(label.left() > body.center().x);
        assert!(label.right() <= body.right());
        assert!(label.bottom() < body.top());
        assert!(cx.debug_bounds("reader-code-body-1").is_some());
        assert!(cx.debug_bounds("reader-code-language-1").is_none());

        reader.read_with(&cx.cx, |reader, _| {
            let RowKind::Code { text, .. } = &reader.rows[0].kind else {
                panic!("Go code body");
            };
            assert_eq!(text, "s\n");
        });
    }

    #[test]
    #[cfg(debug_assertions)]
    fn reader_code_chunks_only_reserve_height_for_source_lines() {
        // Both fragments end in a newline; the first also has an intentional
        // blank source line before the boundary.
        let source = format!(
            "```json\n{}\n  \"last\": true\n```\n",
            "  \"key\": true,\n".repeat(CODE_CHUNK_LINES - 1),
        );
        let mut app = TestAppContext::single();
        let (reader, cx) = app.add_window_view(|window, cx| {
            Reader::new(source.clone(), None, Vec::new(), window, cx)
        });
        cx.simulate_resize(gpui::size(px(650.), px(750.)));
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let first = cx
            .debug_bounds("reader-code-body-0")
            .expect("first code fragment body");
        let last = cx
            .debug_bounds("reader-code-body-1")
            .expect("last code fragment body");
        let line_height = cx.update(|window, cx| {
            f32::from(window.pixel_snap(px(reader.read(cx).code_line_height())))
        });
        assert!(
            (f32::from(first.size.height) - CODE_CHUNK_LINES as f32 * line_height).abs() < 1.,
            "first code fragment: {first:?}, line height: {line_height}"
        );
        assert!(
            (f32::from(last.size.height) - line_height).abs() < 1.,
            "last code fragment: {last:?}, line height: {line_height}"
        );
        assert!((f32::from(last.top() - first.bottom())).abs() < 1.);
        reader.read_with(&cx.cx, |reader, _| assert_eq!(reader.source(), source));
    }

    #[test]
    fn long_code_chunks_keep_source_and_relative_highlight_ranges() {
        let line = "let value = 42; ".repeat(700);
        let markdown = format!("```rust\n{line}\n```");
        let (rows, _, _) = rows(&markdown);
        let code_rows = rows
            .iter()
            .filter_map(|row| match &row.kind {
                RowKind::Code {
                    text, highlights, ..
                } => Some((text, highlights)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(code_rows.len() > 1);
        let rebuilt = code_rows
            .iter()
            .map(|(text, _)| text.as_str())
            .collect::<String>();
        assert_eq!(rebuilt, format!("{line}\n"));
        for (text, highlights) in code_rows {
            assert!(highlights.iter().any(|span| span.kind == TokenKind::Number));
            for span in highlights {
                assert!(span.range.end <= text.len());
                assert!(text.is_char_boundary(span.range.start));
                assert!(text.is_char_boundary(span.range.end));
            }
        }
    }

    #[test]
    fn oversized_code_keeps_exact_text_and_skips_highlight_storage() {
        let line = "fn main() { let value = 42; }\n";
        let code = line.repeat(CODE_HIGHLIGHT_MAX_BYTES / line.len() + 1);
        assert!(code.len() > CODE_HIGHLIGHT_MAX_BYTES);
        let markdown = format!("```rust\n{code}```");
        let (rows, _, _) = rows(&markdown);
        let code_rows = rows
            .iter()
            .filter_map(|row| match &row.kind {
                RowKind::Code {
                    text, highlights, ..
                } => Some((text, highlights)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(code_rows.len() > 1);
        assert_eq!(
            code_rows
                .iter()
                .map(|(text, _)| text.as_str())
                .collect::<String>(),
            code
        );
        assert!(
            code_rows
                .iter()
                .all(|(_, highlights)| highlights.is_empty())
        );
    }

    #[test]
    fn rows_fold_after_parsing_and_keep_hidden_link_and_footnote_targets() {
        let markdown = "\
# Visible\n\
\n\
[reference][note] and footnote[^note].\n\
\n\
## Folded\n\
\n\
secret body\n\
\n\
[note]: reader-target.md#目标标题\n\
[^note]: hidden definition\n\
\n\
### Target\n\
target body\n\
\n\
## Other\n\
\n\
tail\n";
        let folded_heading = 4;
        let (rows, anchors, document) = rows_with_folds(markdown, &[folded_heading]);

        assert!(
            document
                .blocks
                .iter()
                .any(|block| { matches!(block, Block::Footnote { label, .. } if label == "note") })
        );
        let visible = rows
            .iter()
            .find_map(|row| match &row.kind {
                RowKind::Paragraph { text, .. } if text.text.contains("reference") => Some(text),
                _ => None,
            })
            .expect("visible paragraph");
        assert_eq!(visible.links.len(), 2);
        assert_eq!(visible.links[0].target, "reader-target.md#目标标题");
        assert_eq!(visible.links[1].target, "footnote-note");
        assert_eq!(visible.links[1].kind, ReaderTargetKind::Footnote);

        let other = anchors.get("other").expect("heading after folded section");
        assert_eq!(other.source_line, 14);
        assert!(other.row.is_some());
        let target = anchors
            .get("target")
            .expect("heading inside folded section");
        assert_eq!(target.source_line, 11);
        assert!(target.row.is_none());
        let footnote = anchors
            .get("footnote-note")
            .expect("definition moved to the compact footnote section");
        assert_eq!(footnote.source_line, 9);
        assert!(footnote.row.is_none());
        assert!(
            rows.iter()
                .all(|row| !(folded_heading + 1..14).contains(&row.source_line)),
            "a moved footnote retains its source fold membership"
        );
    }

    #[test]
    fn rich_text_tracks_emphasis_links_and_footnotes() {
        let notes = HashMap::from([("n".to_owned(), 1)]);
        let (rich, media) = rich_from_inlines(
            &parse_document("**bold** and [link](notes.md) and note[^n]\n\n[^n]: footnote")
                .blocks
                .into_iter()
                .find_map(|block| match block {
                    Block::Paragraph(inlines) => Some(inlines),
                    _ => None,
                })
                .unwrap(),
            12,
            &notes,
        );
        assert!(rich.text.contains("bold"));
        assert!(
            rich.highlights
                .iter()
                .any(|(_, style)| style.font_weight == Some(FontWeight::BOLD))
        );
        assert_eq!(rich.links.len(), 2);
        assert_eq!(rich.links[0].kind, ReaderTargetKind::LocalFile);
        assert_eq!(rich.links[1].kind, ReaderTargetKind::Footnote);
        assert!(media.is_empty());
    }

    #[test]
    fn html_subscript_and_superscript_render_as_readable_visual_glyphs() {
        let markdown = "H<sub>**2**</sub>O, x<sup>2</sup>, a<sup>b+c</sup>, a<sub>m-e</sub>, [read<sub>me</sub>](https://example.com), q<sup>Q</sup>.\n";
        let (rich, media) = rich_from_inlines(
            &parse_document(markdown)
                .blocks
                .into_iter()
                .find_map(|block| match block {
                    Block::Paragraph(inlines) => Some(inlines),
                    _ => None,
                })
                .unwrap(),
            0,
            &HashMap::new(),
        );
        assert_eq!(
            rich.text,
            "H\u{2082}O, x\u{00b2}, a\u{1d47}\u{207a}\u{1d9c}, a\u{2098}\u{208b}\u{2091}, read\u{2098}\u{2091}, qQ."
        );
        assert!(media.is_empty());
        assert_eq!(rich.links.len(), 1);
        assert_eq!(
            rich.text.get(rich.links[0].range.clone()),
            Some("read\u{2098}\u{2091}")
        );
        assert_eq!(rich.links[0].target, "https://example.com");
        let bold = rich
            .highlights
            .iter()
            .find(|(_, style)| style.font_weight == Some(FontWeight::BOLD))
            .and_then(|(range, _)| rich.text.get(range.clone()));
        assert_eq!(bold, Some("\u{2082}"));
        assert!(rich.highlights.iter().all(|(range, _)| {
            rich.text.is_char_boundary(range.start) && rich.text.is_char_boundary(range.end)
        }));
        let mixed = scripted_text("Q2+-", Script::Sup);
        assert_eq!(mixed.chars().count(), 4);
        assert!(mixed.starts_with('Q'), "unsupported glyphs stay readable");
    }

    #[test]
    fn reader_script_text_paints_scaled_chinese_and_keeps_find_and_links_aligned() {
        let source = "世纪 普通，16[<sup>世纪</sup>](note.md)末期，H<sub>世纪</sub>O。";
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(|window, cx| {
            Reader::new(source.to_owned(), None, Vec::new(), window, cx)
        });
        cx.simulate_resize(gpui::size(px(600.), px(320.)));
        let (sender, receiver) = std::sync::mpsc::channel();
        let _subscription = cx.update(|window, cx| {
            window.subscribe(&view, cx, move |_, event, _, _| {
                let _ = sender.send(event.clone());
            })
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.update_window_entity(&view, |reader, _, cx| {
            assert_eq!(reader.update_find_query("世纪", cx), 3);
            assert_eq!(
                reader.rows[0].accessibility().unwrap().label.as_str(),
                "世纪 普通，16世纪末期，H世纪O。"
            );
        });

        let mut active_bounds = |expected| {
            cx.update_window_entity(&view, |reader, _, cx| {
                assert_eq!(
                    reader.find_in_direction("世纪", FindDirection::Next, cx),
                    Some(1)
                );
                assert_eq!(reader.find.active, Some(expected));
            });
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
                let palette = DocumentPalette::for_window(window);
                let color = gpui::rgb(ShellPalette::for_document(&palette).search_match_bg).into();
                let bounds = window
                    .painted_quads()
                    .into_iter()
                    .find(|quad| quad.background.as_solid() == Some(color))
                    .expect("Find paint follows the shaped text")
                    .bounds;
                let scale = window.scale_factor();
                Bounds::new(
                    point(
                        px(bounds.left().as_f32() / scale),
                        px(bounds.top().as_f32() / scale),
                    ),
                    gpui::size(
                        px(bounds.size.width.as_f32() / scale),
                        px(bounds.size.height.as_f32() / scale),
                    ),
                )
            })
        };
        let regular = active_bounds(0);
        let raised = active_bounds(1);
        let lowered = active_bounds(2);
        assert!(raised.top() < regular.top());
        assert!(lowered.top() > regular.top());
        for script in [raised, lowered] {
            assert!(script.size.width < regular.size.width * 0.8);
        }
        let click = point(raised.center().x, regular.center().y);
        cx.simulate_mouse_move(click, None, Default::default());
        cx.simulate_click(click, Default::default());
        assert!(
            matches!(receiver.try_recv(), Ok(ReaderEvent::Activated { source, .. }) if source.as_ref() == "note.md")
        );
    }

    #[test]
    #[cfg(debug_assertions)]
    fn reading_fold_triangle_stays_with_the_first_painted_heading_line() {
        let source = "# `First heading line` 后面有很多中文内容用来让标题在窄窗自动换行\n\nBody.";
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(|window, cx| {
            Reader::new(source.to_owned(), None, Vec::new(), window, cx)
        });
        cx.simulate_resize(gpui::size(px(315.), px(480.)));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let gutter = cx.debug_bounds("reader-fold-indicator-0").unwrap();
        let (first_line_center, scale) = cx.update(|window, _| {
            let palette = DocumentPalette::for_window(window);
            let first = window
                .painted_quads()
                .into_iter()
                .find(|quad| quad.background.as_solid() == Some(palette.code_inline_bg))
                .unwrap();
            (first.bounds.center().y.as_f32(), window.scale_factor())
        });
        assert_eq!(gutter.size.width, px(16.));
        assert!((f32::from(gutter.center().y) * scale - first_line_center).abs() <= 1.);
        assert!(view.read_with(&cx.cx, |reader, _| {
            reader.list.bounds_for_item(0).unwrap().size.height > gutter.size.height * 2.
        }));
        cx.update_window_entity(&view, |reader, _, cx| reader.set_folds(vec![0], cx));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(cx.debug_bounds("reader-fold-indicator-0"), Some(gutter));
    }

    #[test]
    fn html_scripts_respect_disabled_html_and_code_literals() {
        let enabled = "H<sub>2</sub>O and `x<sup>2</sup>` and x<sup>2</sup>.\n";
        let (rich, _) = rich_from_inlines(
            &parse_document(enabled)
                .blocks
                .into_iter()
                .find_map(|block| match block {
                    Block::Paragraph(inlines) => Some(inlines),
                    _ => None,
                })
                .unwrap(),
            0,
            &HashMap::new(),
        );
        assert_eq!(rich.text, "H\u{2082}O and x<sup>2</sup> and x\u{00b2}.");

        let disabled = "---\nrender_html: false\n---\n\nH<sub>2</sub>O and x<sup>2</sup>.\n";
        let (rich, _) = rich_from_inlines(
            &parse_document(disabled)
                .blocks
                .into_iter()
                .find_map(|block| match block {
                    Block::Paragraph(inlines) => Some(inlines),
                    _ => None,
                })
                .unwrap(),
            0,
            &HashMap::new(),
        );
        assert_eq!(rich.text, "H<sub>2</sub>O and x<sup>2</sup>.");
        assert!(rich.links.is_empty());
    }

    #[test]
    fn task_checkboxes_use_the_filled_accent_and_neutral_border_roles() {
        // The Reading checkbox is a custom vector control rather than a bare
        // glyph or the surface-colored block used before. Keep its fill on the
        // shared jade accent and its unchecked edge independent of that fill.
        for dark in [false, true] {
            let palette = DocumentPalette::for_dark(dark);
            let same = |a: Hsla, b: Hsla| Rgba::from(a) == Rgba::from(b);
            assert!(same(palette.checkbox_bg, palette.accent), "dark={dark}");
            assert!(
                !same(palette.checkbox_bg, palette.background),
                "dark={dark}"
            );
            assert!(
                !same(palette.checkbox_bg, palette.table_header_bg),
                "dark={dark}"
            );
            assert!(
                !same(palette.checkbox_border, palette.checkbox_bg),
                "dark={dark}"
            );
            assert!(
                !same(palette.checkbox_mark, palette.checkbox_bg),
                "dark={dark}"
            );
        }
    }

    #[test]
    fn fixture_emoji_lines_preserve_hard_breaks_without_paragraph_gaps() {
        let markdown = concat!(
            "## 表情符号与特殊字符\n\n",
            "婴宁的情感表达：\n\n",
            "😊 终日笑容满面，如春花绽放  \n",
            "😍 对王子服一见钟情  \n",
            "🤔 对人世间的好奇与疑惑  \n",
            "😢 离别时的不舍眼泪  \n",
            "😴 安详沉睡的美丽  \n",
            "💕 真挚纯洁的爱情\n",
        );
        let (rows, _, _) = rows(markdown);
        let emoji_rows = rows
            .iter()
            .filter_map(|row| match &row.kind {
                RowKind::Paragraph { text, .. } if text.text.starts_with("😊") => Some(text),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(emoji_rows.len(), 1, "the six lines stay one paragraph");
        assert_eq!(
            emoji_rows[0].text,
            concat!(
                "😊 终日笑容满面，如春花绽放\n",
                "😍 对王子服一见钟情\n",
                "🤔 对人世间的好奇与疑惑\n",
                "😢 离别时的不舍眼泪\n",
                "😴 安详沉睡的美丽\n",
                "💕 真挚纯洁的爱情",
            )
        );
        assert_eq!(emoji_rows[0].text.matches('\n').count(), 5);
        assert!(!emoji_rows[0].text.contains("\n\n"));
    }

    #[test]
    fn soft_breaks_stay_literal_newlines_inside_emphasis_and_link_spans() {
        let markdown = "*first\nsecond* and [third\nfourth](notes.md)\n";
        let (rich, media) = rich_from_inlines(
            &parse_document(markdown)
                .blocks
                .into_iter()
                .find_map(|block| match block {
                    Block::Paragraph(inlines) => Some(inlines),
                    _ => None,
                })
                .unwrap(),
            0,
            &HashMap::new(),
        );
        assert_eq!(rich.text, "first\nsecond and third\nfourth");
        assert!(media.is_empty());
        let italic_spans = rich
            .highlights
            .iter()
            .filter(|(_, style)| style.font_style == Some(FontStyle::Italic))
            .filter_map(|(range, _)| rich.text.get(range.clone()))
            .collect::<String>();
        assert_eq!(italic_spans, "first\nsecond");
        assert_eq!(rich.links.len(), 1);
        assert_eq!(
            rich.text.get(rich.links[0].range.clone()),
            Some("third\nfourth")
        );
        assert_eq!(rich.links[0].target, "notes.md");
    }

    #[test]
    fn rich_highlights_resolve_against_the_live_dark_palette() {
        use gpui::Rgba;

        let (rich, _) = rich_from_inlines(
            &parse_document("A `code` and [link](https://example.com).")
                .blocks
                .into_iter()
                .find_map(|block| match block {
                    Block::Paragraph(inlines) => Some(inlines),
                    _ => None,
                })
                .unwrap(),
            0,
            &HashMap::new(),
        );
        let palette = DocumentPalette::for_dark(true);
        let highlights = rich.highlights_for(palette, false);
        let same = |a: Hsla, b: Hsla| Rgba::from(a) == Rgba::from(b);
        assert!(highlights.iter().any(|(_, highlight)| {
            highlight
                .background_color
                .is_some_and(|background| same(background, palette.code_inline_bg))
                && highlight
                    .color
                    .is_some_and(|color| same(color, palette.code_text))
        }));
        assert!(highlights.iter().any(|(_, highlight)| {
            highlight
                .color
                .is_some_and(|color| same(color, palette.link))
                && highlight.underline.is_none()
        }));
        assert!(highlights.iter().all(|(_, highlight)| {
            !highlight
                .color
                .is_some_and(|color| same(color, Hsla::default()))
        }));
    }

    #[test]
    fn checked_tasks_keep_their_state_and_use_secondary_text() {
        let (rows, _, _) = rows("- [x] done\n- [ ] todo\n");
        let checked = rows
            .iter()
            .filter_map(|row| match &row.kind {
                RowKind::List { checked, .. } => Some(*checked),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(checked, vec![Some(true), Some(false)]);

        let (rich, _) = rich_from_inlines(
            &parse_document("done")
                .blocks
                .into_iter()
                .find_map(|block| match block {
                    Block::Paragraph(inlines) => Some(inlines),
                    _ => None,
                })
                .unwrap(),
            0,
            &HashMap::new(),
        );
        let palette = DocumentPalette::for_dark(true);
        let highlights = rich.highlights_for(palette, true);
        assert!(highlights.iter().all(|(_, highlight)| {
            highlight.color.is_some()
                && highlight
                    .strikethrough
                    .is_some_and(|strike| strike.color.is_some())
        }));
    }

    #[test]
    fn single_tilde_strike_matches_native_and_zorite_line_style() {
        let source = "~过期 scenarioSet暂时下个周期清理（过期9.5KW，共1.6亿）~";
        let inlines = parse_document(source)
            .blocks
            .into_iter()
            .find_map(|block| match block {
                Block::Paragraph(inlines) => Some(inlines),
                _ => None,
            })
            .unwrap();
        let (rich, _) = rich_from_inlines(&inlines, 0, &HashMap::new());
        let palette = DocumentPalette::for_dark(true);
        let strike = rich
            .highlights_for(palette, true)
            .into_iter()
            .find_map(|(_, highlight)| highlight.strikethrough)
            .expect("single-tilde text must create a strike highlight");
        assert_eq!(strike, palette.strikethrough_style());
    }

    #[test]
    fn double_tilde_strike_inherits_text_color_and_nested_weight() {
        let inlines = parse_document("~~plain **bold** *italic*~~")
            .blocks
            .into_iter()
            .find_map(|block| match block {
                Block::Paragraph(inlines) => Some(inlines),
                _ => None,
            })
            .unwrap();
        let (rich, _) = rich_from_inlines(&inlines, 0, &HashMap::new());
        let palette = DocumentPalette::for_dark(true);
        let highlights = rich.highlights_for(palette, false);
        assert!(highlights.iter().any(|(_, highlight)| {
            highlight.strikethrough == Some(palette.strikethrough_style())
                && highlight.font_weight.is_none()
                && highlight.color.is_none()
        }));
        assert!(highlights.iter().any(|(_, highlight)| {
            highlight.strikethrough == Some(palette.strikethrough_style())
                && highlight.font_weight == Some(FontWeight::BOLD)
                && highlight.color.is_none()
        }));
        assert!(highlights.iter().any(|(_, highlight)| {
            highlight.strikethrough == Some(palette.strikethrough_style())
                && highlight.font_style == Some(FontStyle::Italic)
                && highlight.color.is_none()
        }));
    }

    #[test]
    fn accessibility_semantics_name_visible_rows_without_rewriting_text() {
        let markdown = r#"# Title

A [visible link](https://example.com) and `code`.

- [ ] task

| A | B |
| --- | --- |
| 1 | 2 |

```rust
fn main() {}
```

![本地图片](image.png)
"#;
        let (rows, _, _) = rows(markdown);

        let heading = rows
            .iter()
            .find(|row| matches!(row.kind, RowKind::Heading { .. }))
            .expect("heading");
        assert_eq!(
            heading.accessibility(),
            Some(RowAccessibility {
                role: Role::Heading,
                label: "Title".to_owned(),
                level: Some(1),
            })
        );

        let paragraph = rows
            .iter()
            .find_map(|row| match &row.kind {
                RowKind::Paragraph { text, .. } if text.text.contains("visible link") => {
                    Some((row, text))
                }
                _ => None,
            })
            .expect("paragraph with a link");
        assert_eq!(paragraph.0.accessibility().unwrap().role, Role::Paragraph);
        assert_eq!(
            paragraph.0.accessibility().unwrap().label,
            "A visible link and code."
        );
        assert_eq!(paragraph.1.text, "A visible link and code.");
        assert_eq!(
            link_accessibility_name(paragraph.1, &paragraph.1.links[0]),
            "visible link"
        );
        assert_eq!(
            link_description(&paragraph.1.links[0]),
            "外部链接: https://example.com"
        );

        let list = rows
            .iter()
            .find(|row| matches!(row.kind, RowKind::List { .. }))
            .expect("list row");
        let list = list.accessibility().expect("list semantics");
        assert_eq!(list.role, Role::ListItem);
        assert!(list.label.starts_with("未完成列表项"));
        assert!(list.label.contains("task"));

        let table_rows = rows
            .iter()
            .filter(|row| is_table_row(&row.kind))
            .map(|row| row.accessibility().expect("table row semantics"))
            .collect::<Vec<_>>();
        assert_eq!(table_rows.len(), 2);
        assert_eq!(table_rows[0].role, Role::Row);
        assert!(table_rows[0].label.starts_with("表头"));
        assert_eq!(table_rows[1].label, "1 | 2");

        let code = rows
            .iter()
            .find(|row| matches!(row.kind, RowKind::Code { .. }))
            .expect("code row")
            .accessibility()
            .expect("code semantics");
        assert_eq!(code.role, Role::Code);
        assert!(code.label.contains("fn main() {}"));

        let image = rows
            .iter()
            .find_map(|row| match &row.kind {
                RowKind::Paragraph { media, .. } if !media.is_empty() => media.first(),
                _ => None,
            })
            .expect("inline image");
        assert_eq!(media_accessibility_name(image), "本地图片");
    }

    #[test]
    fn repeated_media_in_one_row_get_distinct_element_identities() {
        let (rows, _, _) = rows("![same](same-image.png) and ![same](same-image.png)\n");
        let (row_index, media) = rows
            .iter()
            .enumerate()
            .find_map(|(index, row)| match &row.kind {
                RowKind::Paragraph { media, .. } if media.len() == 2 => Some((index, media)),
                _ => None,
            })
            .expect("one row with two media blocks");
        assert_eq!(media[0].label(), media[1].label());

        let first_ids = MediaElementIds::new(row_index, 0);
        let second_ids = MediaElementIds::new(row_index, 1);
        let first_elements = [
            &first_ids.wrapper,
            &first_ids.accessibility,
            &first_ids.image,
            &first_ids.hit,
            &first_ids.placeholder,
        ];
        let second_elements = [
            &second_ids.wrapper,
            &second_ids.accessibility,
            &second_ids.image,
            &second_ids.hit,
            &second_ids.placeholder,
        ];
        let all = first_elements
            .into_iter()
            .chain(second_elements)
            .map(ToString::to_string)
            .collect::<HashSet<_>>();
        assert_eq!(
            all.len(),
            10,
            "row siblings and their nested media elements need unique IDs"
        );
        assert!(all.iter().all(|id| id.starts_with("reader-media-")));
    }

    #[test]
    fn front_matter_is_excluded_from_source_anchor_scanning() {
        let source = "\u{feff}---\ntitle: title\n---\n\n# title\n";
        let revision = SemanticDocument::new(source.to_owned());
        let body = &source[revision.body_start..];
        assert!(body.starts_with("\n# title"));
    }

    #[test]
    fn classifies_targets_without_network_or_path_confusion() {
        assert_eq!(classify_link("#part"), (ReaderTargetKind::Anchor, true));
        assert_eq!(
            classify_link("https://example.com/a"),
            (ReaderTargetKind::ExternalUrl, false)
        );
        assert_eq!(
            classify_link("mailto:a@example.com").0,
            ReaderTargetKind::ExternalUrl
        );
        assert_eq!(
            classify_link("images/a.png"),
            (ReaderTargetKind::LocalFile, true)
        );
        assert!(!is_url_like("notes/part:1.md"));
        assert!(is_url_like("//cdn.example/a.png"));
    }

    #[test]
    fn image_source_ranges_restore_paths_with_literal_spaces() {
        let source = "![shot](/Users/alice/Library/Application Support/app/shot.png)\n";
        let revision = SemanticDocument::new(source.to_owned());
        let (rows, _) = build_rows(&revision, &[]);
        let RowKind::Paragraph { media, .. } = &rows[0].kind else {
            panic!("expected paragraph");
        };
        assert_eq!(
            media[0].source,
            "/Users/alice/Library/Application%20Support/app/shot.png"
        );
        let found = revision
            .image_range(media[0].source_id)
            .expect("space-containing source range");
        assert_eq!(
            &source[found.clone()],
            "![shot](/Users/alice/Library/Application Support/app/shot.png)"
        );
    }

    #[test]
    fn decodes_real_math_and_rejects_remote_images() {
        let math =
            decode_media(r"\frac{1}{2}", MediaKind::Math, None, None, None).expect("math bitmap");
        assert!(math.width > 0. && math.height > 0.);
        assert!(
            decode_media(
                "http://example.com/a.png",
                MediaKind::Image,
                None,
                None,
                None
            )
            .is_err()
        );
    }

    #[test]
    fn dark_math_ink_is_visible_and_preserves_alpha_and_explicit_colors() {
        let palette = DocumentPalette::for_dark(true);
        let ink = reader_math_ink(&palette).expect("dark Reader math ink");
        assert_eq!(ink, [0xd6, 0xd1, 0xc6]);
        assert_eq!(reader_math_ink(&DocumentPalette::for_dark(false)), None);

        let mut image = RgbaImage::from_raw(
            4,
            1,
            vec![
                0, 0, 0, 255, // default black glyph
                0, 0, 0, 96, // antialiased default glyph edge
                210, 32, 48, 128, // explicit colored math
                255, 255, 255, 0, // transparent padding
            ],
        )
        .expect("synthetic math raster");
        recolor_math_ink(&mut image, ink);
        assert_eq!(
            image.as_raw(),
            &[
                0xd6, 0xd1, 0xc6, 255, 0xd6, 0xd1, 0xc6, 96, 210, 32, 48, 128, 255, 255, 255, 0
            ]
        );

        let source = r"\frac{1}{2}";
        let light = decode_media(source, MediaKind::Math, None, None, None).expect("light math");
        let dark = decode_media(source, MediaKind::Math, None, Some(ink), None).expect("dark math");
        let light = light.image.as_bytes(0).expect("light pixels");
        let dark = dark.image.as_bytes(0).expect("dark pixels");
        assert_eq!(light.len(), dark.len());
        let mut recolored = 0;
        for (light, dark) in light.chunks_exact(4).zip(dark.chunks_exact(4)) {
            // RenderImage pixels are BGRA.
            assert_eq!(light[3], dark[3], "math alpha must survive recoloring");
            if light[3] > 0
                && light[0] <= MATH_INK_BLACK_MAX
                && light[1] <= MATH_INK_BLACK_MAX
                && light[2] <= MATH_INK_BLACK_MAX
            {
                assert_eq!(&dark[..3], &[ink[2], ink[1], ink[0]]);
                recolored += 1;
            } else {
                assert_eq!(light, dark, "non-black math pixels must stay unchanged");
            }
        }
        assert!(
            recolored > 0,
            "the rendered equation must contain black glyph pixels"
        );
    }

    #[test]
    fn dark_math_has_an_independent_media_cache_key() {
        let light = MediaKey {
            kind: MediaKind::Math,
            source: r"x^2".into(),
            document_path: None,
            math_ink: None,
            diagram_theme: None,
        };
        let dark = MediaKey {
            math_ink: reader_math_ink(&DocumentPalette::for_dark(true)),
            ..light.clone()
        };
        assert_ne!(light, dark);
        assert_eq!(
            light.document_path, dark.document_path,
            "theme variants must identify the same source document"
        );
    }

    #[test]
    fn code_and_media_sources_have_hard_size_bounds() {
        let chunks = split_code(&"x".repeat((CODE_CHUNK_BYTES * 2) + 1));
        assert_eq!(chunks.len(), 3);
        let (width, height) = media_display_size(
            MediaKind::Mermaid,
            4000.,
            2000.,
            820.,
            17.,
            MediaPlacement::Block,
            None,
            2.0,
        );
        assert!(width <= 788.);
        assert!(height <= 520.);
    }

    #[test]
    fn uniform_row_hint_is_always_positive_and_bounded() {
        assert!(uniform_row_height(11.) >= 24.);
        assert!(uniform_row_height(17.) > 24.);
        assert!(uniform_row_height(10_000.) <= 96.);
    }

    #[test]
    fn seeded_reader_list_reaches_unmeasured_offscreen_rows() {
        // Reader::reset_list uses this exact seeding contract. Before any row
        // paints, the hint must still yield a positive scrollbar range and a
        // negative GPUI scroll offset, or the last page cannot be reached.
        let list = ListState::new(0, ListAlignment::Top, px(LIST_OVERDRAW));
        list.reset_with_uniform_height(1_000, px(40.));
        assert!(list.bounds_for_item(990).is_none());

        list.scroll_to(gpui::ListOffset {
            item_ix: 990,
            offset_in_item: px(0.),
        });
        let scrollbar_offset = list.scroll_px_offset_for_scrollbar().y;
        assert!(scrollbar_offset < px(0.));
        assert_eq!(-f32::from(scrollbar_offset), 39_600.);
    }

    #[test]
    fn sanitized_html_img_becomes_an_image_with_width_and_no_raw_label() {
        let markdown = r#"<img src="/i/architecture.png" alt="Architecture" width="500">"#;
        let (rows, _, _) = rows(markdown);
        let (text, media) = rows
            .iter()
            .find_map(|row| match &row.kind {
                RowKind::Paragraph { text, media } if !media.is_empty() => Some((text, media)),
                _ => None,
            })
            .expect("paragraph image");
        assert_eq!(media.len(), 1);
        assert_eq!(media[0].kind, MediaKind::Image);
        assert_eq!(media[0].source, "/i/architecture.png");
        assert_eq!(media[0].width, Some(500.0));
        assert_eq!(media[0].placement, MediaPlacement::Block);
        assert!(
            text.text.is_empty(),
            "the image must not leave a duplicate HTML/alt label"
        );
        let (width, height) = media_display_size(
            MediaKind::Image,
            100.,
            50.,
            820.,
            17.,
            MediaPlacement::Block,
            Some(500.),
            1.0,
        );
        assert_eq!(width, 500.0);
        assert_eq!(height, 250.0);
    }

    #[test]
    #[cfg(debug_assertions)]
    fn reading_block_image_fits_its_actual_writing_column() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("note.md");
        RgbaImage::from_pixel(400, 60, image::Rgba([25, 70, 100, 255]))
            .save(directory.path().join("picture.png"))
            .unwrap();
        let mut app = TestAppContext::single();
        let (reader, cx) = app.add_window_view(|window, cx| {
            Reader::new(
                "## Section\n\n![](picture.png){width=760}\nContext next.".into(),
                Some(path),
                Vec::new(),
                window,
                cx,
            )
        });
        cx.update_window_entity(&reader, |reader, window, cx| {
            window.activate_window();
            reader.set_typography(16., 760., cx);
        });
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        cx.simulate_resize(gpui::size(px(900.), px(620.)));
        draw(cx);
        cx.run_until_parked();
        draw(cx);
        let large = cx.debug_bounds("reader-media-image-1-0").unwrap();
        assert!((large.size.width - px(760.)).abs() < px(1.));
        assert!((large.size.height - px(114.)).abs() < px(1.));

        cx.simulate_resize(gpui::size(px(500.), px(620.)));
        draw(cx);
        draw(cx);
        let narrow = cx.debug_bounds("reader-media-image-1-0").unwrap();
        assert!((narrow.size.width - px(396.)).abs() < px(1.));
        assert!((narrow.size.height - px(59.4)).abs() < px(1.));
    }

    #[test]
    fn unsafe_img_markup_stays_plain_text() {
        let (rows, _, _) = rows(r#"<img src="javascript:alert(1)" alt="bad">"#);
        assert!(rows.iter().all(|row| match &row.kind {
            RowKind::Paragraph { media, .. } => media.is_empty(),
            _ => true,
        }));
        let text = rows
            .iter()
            .find_map(|row| match &row.kind {
                RowKind::Paragraph { text, .. } => Some(text.text.clone()),
                _ => None,
            })
            .unwrap_or_default();
        assert!(text.contains("javascript:alert(1)"));
    }

    #[test]
    fn inline_math_is_not_duplicated_as_raw_latex() {
        let markdown = "Energy $E = mc^2$ stays constant.";
        let (rows, _, _) = rows(markdown);
        let (text, media) = rows
            .iter()
            .find_map(|row| match &row.kind {
                RowKind::Paragraph { text, media } if !media.is_empty() => Some((text, media)),
                _ => None,
            })
            .expect("inline math row");
        assert_eq!(media[0].kind, MediaKind::Math);
        assert_eq!(media[0].placement, MediaPlacement::Inline);
        assert!(!text.text.contains("E = mc^2"), "raw LaTeX was appended");
        assert!(text.text.contains("Energy") && text.text.contains("stays constant."));
        assert!(media[0].offset <= text.text.len());
        let part_before = text.slice(0..media[0].offset);
        assert!(part_before.text.contains("Energy"));
    }

    #[test]
    fn table_math_and_images_remain_at_their_inline_offsets() {
        let (rows, _, _) = rows(
            "| Before $x$ after | logo ![sample](a.png) tail |\n| --- | --- |\n| A $$y^2$$ B | $z$ |\n",
        );
        let (header, media) = rows
            .iter()
            .find_map(|row| match &row.kind {
                RowKind::TableHeader {
                    cells, cell_media, ..
                } => Some((cells, cell_media)),
                _ => None,
            })
            .expect("table header");
        for (column, before, kind) in [
            (0, "Before ", MediaKind::Math),
            (1, "logo ", MediaKind::Image),
        ] {
            let spec = &media[column][0];
            assert_eq!(spec.kind, kind);
            assert_eq!(spec.placement, MediaPlacement::Inline);
            assert_eq!(&header[column].text[..spec.offset], before);
        }
        let media = rows
            .iter()
            .find_map(|row| match &row.kind {
                RowKind::TableRow { cell_media, .. } => Some(cell_media),
                _ => None,
            })
            .expect("table body");
        assert_eq!(media[0][0].source, "y^2");
        assert_eq!(media[0][0].offset, "A ".len());
        assert_eq!(media[0][0].placement, MediaPlacement::Inline);
        assert_eq!(media[1][0].source, "z");
    }

    #[test]
    fn display_math_is_centered_metadata_and_never_upscales() {
        let (rows, _, _) = rows("$$\nE = mc^2\n$$");
        let media = rows
            .iter()
            .find_map(|row| match &row.kind {
                RowKind::Paragraph { text, media }
                    if media.iter().any(|m| m.kind == MediaKind::Math) =>
                {
                    let _ = text;
                    media.iter().find(|m| m.kind == MediaKind::Math)
                }
                RowKind::Media(media) if media.kind == MediaKind::Math => Some(media),
                _ => None,
            })
            .expect("display math");
        assert_eq!(media.placement, MediaPlacement::Block);

        let (small_width, small_height) = media_display_size(
            MediaKind::Math,
            120.,
            48.,
            820.,
            17.,
            MediaPlacement::Block,
            None,
            2.0,
        );
        assert!(small_width < 40., "short math must keep its intrinsic font");
        assert!(small_height < 30.);
        let (wide_width, _) = media_display_size(
            MediaKind::Math,
            6_000.,
            480.,
            820.,
            17.,
            MediaPlacement::Block,
            None,
            2.0,
        );
        assert!(
            wide_width <= 756. + 0.1,
            "wide math fits the writing column"
        );
    }

    #[test]
    fn plantuml_and_markmap_fences_use_their_own_native_renderers() {
        let markdown = "```plantuml\n@startuml\nclass A\nA <|-- B\n@enduml\n```\n\n```markmap\n# Topic\n## Branch\n- Item\n```";
        let (rows, _, _) = rows(markdown);
        let kinds = rows
            .iter()
            .filter_map(|row| match &row.kind {
                RowKind::Media(media) => Some(media.kind),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(kinds, vec![MediaKind::PlantUml, MediaKind::Markmap]);
        assert_eq!(MediaKind::PlantUml.as_asset(), AssetKind::PlantUml);
        assert_eq!(MediaKind::Markmap.as_asset(), AssetKind::Markmap);
    }

    fn test_cached_media(width: f32, height: f32, pixel_scale: f32) -> CachedMedia {
        let rgba = RgbaImage::from_pixel(1, 1, image::Rgba([0, 0, 0, 255]));
        let frame = image::Frame::new(rgba);
        CachedMedia {
            image: Arc::new(RenderImage::new(vec![frame])),
            pixel_scale,
            width,
            height,
        }
    }

    #[test]
    fn reading_task_clicks_keep_diagrams_math_images_and_viewport_stable() {
        // The task list, flowchart, and golden ratio are from the MiaoYan guide.
        let source = r#"# 先看看效果

一份待办清单，预览里点一下复选框就能勾上：

- [x] 打开妙言
- [ ] 写下第一篇笔记
- [ ] 看完把这份指南收起来

一张流程图：

```mermaid
graph LR
A[写下想法] --> B[预览排版]
B --> C[分享或演示]
```

一个公式，黄金分割：

$$\phi = \frac{1 + \sqrt{5}}{2} \approx 1.618$$

![配图](guide.png)

```markmap
# Topic
## Branch
```

## 下一节

这里还有正文，使前面的段落可以滚动。
"#
        .to_owned()
            + &(0..25)
                .map(|index| format!("Trailing paragraph {index}.\n\n"))
                .collect::<String>();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("介绍妙言.md");
        RgbaImage::from_pixel(120, 90, image::Rgba([64, 128, 32, 255]))
            .save(directory.path().join("guide.png"))
            .unwrap();
        let mut app = TestAppContext::single();
        let (view, mut cx) = app.add_window_view(|window, cx| {
            Reader::new(source.clone(), Some(path.clone()), Vec::new(), window, cx)
        });
        let _subscription = cx.update(|window, cx| {
            window.subscribe(&view, cx, |entity, event, window, cx| {
                let ReaderEvent::ToggleTask {
                    offset, checked, ..
                } = event
                else {
                    return;
                };
                entity.update(cx, |reader, cx| {
                    let mut source = reader.source().to_owned();
                    source.replace_range(*offset..*offset + 1, if *checked { " " } else { "x" });
                    reader.load(
                        source,
                        reader.document_path.clone(),
                        Vec::new(),
                        true,
                        window,
                        cx,
                    );
                });
            })
        });
        cx.simulate_resize(gpui::size(px(740.), px(540.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, app| {
                window.activate_window();
                window.draw(app).clear(app);
            });
        };
        draw(&mut cx);
        let task_row = view.read_with(&cx.cx, |reader, _| {
            reader
                .rows
                .iter()
                .position(|row| {
                    matches!(&row.kind, RowKind::List { text, task: Some(_), .. }
                         if text.text == "写下第一篇笔记")
                })
                .unwrap()
        });
        view.update(&mut cx.cx, |reader, cx| {
            reader.list.scroll_to(gpui::ListOffset {
                item_ix: task_row - 1,
                offset_in_item: px(7.),
            });
            cx.notify();
        });
        draw(&mut cx);
        cx.run_until_parked();
        draw(&mut cx);
        cx.run_until_parked();
        draw(&mut cx);
        let (click, top, media_rows, rasters) = view.read_with(&cx.cx, |reader, _| {
            let task_bounds = reader.list.bounds_for_item(task_row).unwrap();
            let click = point(
                task_bounds.left() + px(prose::CONTENT_INSET + 8.),
                task_bounds.top() + px(reader.row_gap(task_row) + 11.),
            );
            let media_rows = reader
                .rows
                .iter()
                .enumerate()
                .filter(|(_, row)| matches!(&row.kind, RowKind::Media(_)))
                .filter_map(|(idx, _)| Some((idx, reader.list.bounds_for_item(idx)?)))
                .collect::<Vec<_>>();
            let rasters = reader
                .media
                .cache
                .iter()
                .map(|(key, raster)| (key.clone(), raster.image.clone()))
                .collect::<HashMap<_, _>>();
            (click, reader.list.logical_scroll_top(), media_rows, rasters)
        });
        for kind in [
            MediaKind::Mermaid,
            MediaKind::Math,
            MediaKind::Image,
            MediaKind::Markmap,
        ] {
            assert!(
                rasters.keys().any(|key| key.kind == kind),
                "missing {kind:?} raster"
            );
        }
        assert!(!media_rows.is_empty());
        for checked in [true, false, true, false, true, false] {
            cx.simulate_mouse_move(click, None, Default::default());
            cx.simulate_click(click, Default::default());
            draw(&mut cx);
            view.read_with(&cx.cx, |reader, _| {
                let expected = if checked {
                    "- [x] 写下第一篇笔记"
                } else {
                    "- [ ] 写下第一篇笔记"
                };
                assert!(
                    reader.source().contains(expected),
                    "rendered checkbox must accept each click"
                );
                assert_eq!(reader.list.logical_scroll_top(), top);
                for (row, bounds) in &media_rows {
                    assert_eq!(reader.list.bounds_for_item(*row), Some(*bounds));
                }
                for (key, raster) in &rasters {
                    let cached = reader
                        .media
                        .cache
                        .get(key)
                        .expect("media must remain ready");
                    assert!(
                        Arc::ptr_eq(&cached.image, raster),
                        "media must not be decoded again"
                    );
                }
            });
        }

        cx.update(|window, cx| {
            view.update(cx, |reader, cx| {
                let edited = reader
                    .source()
                    .replace("一张流程图：", "补充一行。\n\n一张流程图：");
                reader.load(edited, Some(path.clone()), Vec::new(), true, window, cx);
                reader.set_folds(vec![0], cx);
                reader.set_folds(Vec::new(), cx);
            });
        });
        draw(&mut cx);
        view.read_with(&cx.cx, |reader, _| {
            for (key, raster) in &rasters {
                let cached = reader
                    .media
                    .cache
                    .get(key)
                    .expect("media must survive text edits and folds");
                assert!(Arc::ptr_eq(&cached.image, raster));
            }
        });
    }

    #[test]
    fn local_image_poll_replaces_reader_pixels_without_reloading_the_note() {
        let temp = tempfile::tempdir().unwrap();
        let image = temp.path().join("picture.png");
        let write_image = |height, color| {
            RgbaImage::from_pixel(4, height, image::Rgba(color))
                .save(&image)
                .unwrap();
        };
        let note = "![picture](picture.png)\n";
        let path = temp.path().join("note.md");
        let key = MediaKey {
            kind: MediaKind::Image,
            source: "picture.png".into(),
            document_path: Some(path.clone()),
            math_ink: None,
            diagram_theme: None,
        };
        write_image(3, [50, 35, 20, 255]);
        let mut app = TestAppContext::single();
        let (view, mut cx) = app.add_window_view(|window, cx| {
            Reader::new(note.into(), Some(path), Vec::new(), window, cx)
        });
        let settle = |cx: &mut gpui::VisualTestContext| {
            for _ in 0..3 {
                cx.update(|window, cx| window.draw(cx).clear(cx));
                cx.run_until_parked();
            }
        };
        let bitmap = |cx: &gpui::VisualTestContext| {
            view.read_with(&cx.cx, |reader, _| reader.media.cache.get(&key).cloned())
        };
        let poll = |cx: &mut gpui::VisualTestContext| {
            let mut sources = HashSet::new();
            view.read_with(&cx.cx, |reader, _| {
                reader.collect_local_images(&mut sources)
            });
            assert_eq!(sources.len(), 1);
            let versions = crate::media::poll_local_images(sources);
            cx.update_window_entity(&view, |reader, _, cx| {
                reader.apply_local_image_versions(&versions, cx);
            });
        };
        settle(&mut cx);
        let before = bitmap(&cx).expect("initial Reading image");
        assert_eq!(&before.image.as_bytes(0).unwrap()[..4], &[20, 35, 50, 255]);
        poll(&mut cx);
        assert!(Arc::ptr_eq(&before.image, &bitmap(&cx).unwrap().image));

        write_image(9, [8, 19, 110, 255]);
        poll(&mut cx);
        assert!(bitmap(&cx).is_none(), "changed bitmap was evicted");
        settle(&mut cx);
        let after = bitmap(&cx).expect("replacement Reading image");
        assert_eq!(after.height, 9.);
        assert_eq!(&after.image.as_bytes(0).unwrap()[..4], &[110, 19, 8, 255]);
        assert_eq!(
            view.read_with(&cx.cx, |reader, _| reader.source().to_owned()),
            note
        );
    }

    fn diagram_key(theme: AssetTheme) -> MediaKey {
        MediaKey {
            kind: MediaKind::Mermaid,
            source: "flowchart LR\nA --> B".into(),
            document_path: None,
            math_ink: None,
            diagram_theme: Some(theme),
        }
    }

    #[test]
    fn theme_repaint_reuses_geometry_but_never_finishes_with_old_pixels() {
        let light = diagram_key(AssetTheme::Light);
        let dark = diagram_key(AssetTheme::Dark);
        let mut cache = MediaCache::default();
        cache.insert(light.clone(), test_cached_media(1_200., 600., 2.));

        assert!(matches!(
            cache.cached_slot(&light),
            Some(MediaSlot::Ready(_))
        ));
        assert!(
            cache.cached_slot(&dark).is_none(),
            "a light raster must not be rendered as finished dark media"
        );
        assert_eq!(
            cache.source_footprint(&dark),
            Some(MediaIntrinsic {
                width: 1_200.,
                height: 600.,
                pixel_scale: 2.,
            }),
            "the dark loading placeholder should reserve the light raster's box"
        );

        cache.insert(dark.clone(), test_cached_media(900., 450., 2.));
        let Some(MediaSlot::Ready(dark_media)) = cache.cached_slot(&dark) else {
            panic!("the dark raster should finish independently");
        };
        assert_eq!((dark_media.width, dark_media.height), (900., 450.));
        assert!(matches!(
            cache.cached_slot(&light),
            Some(MediaSlot::Ready(_))
        ));
    }

    #[test]
    fn remeasure_above_the_viewport_keeps_the_reader_list_anchor() {
        // This is the path used when a freshly themed media row above the
        // viewport changes size. The semantic source anchor remains the same
        // when the list keeps its item/offset anchor instead of rebinding.
        let list = ListState::new(0, ListAlignment::Top, px(0.));
        list.reset_with_uniform_height(40, px(100.));
        list.scroll_to(gpui::ListOffset {
            item_ix: 12,
            offset_in_item: px(37.),
        });
        let anchor = list.logical_scroll_top();

        list.remeasure_items(3..4);

        assert_eq!(list.logical_scroll_top(), anchor);
    }

    #[test]
    fn diagram_theme_is_part_of_the_reader_cache_key() {
        let light = MediaKey {
            kind: MediaKind::Mermaid,
            source: "flowchart LR\nA --> B".into(),
            document_path: None,
            math_ink: None,
            diagram_theme: Some(AssetTheme::Light),
        };
        let dark = MediaKey {
            diagram_theme: Some(AssetTheme::Dark),
            ..light.clone()
        };
        assert_ne!(light, dark);
    }

    #[test]
    fn closed_details_body_rows_are_parsed_hidden_under_the_summary() {
        let markdown = "# Before\n\n<details>\n<summary>Mac 上的快捷键</summary>\n\ninside disclosure\n\n</details>\n\nafter\n";
        let (rows, _, _) = rows(markdown);
        let summary = rows
            .iter()
            .position(|row| matches!(&row.kind, RowKind::DetailsSummary { .. }))
            .expect("details summary row");
        let id = match &rows[summary].kind {
            RowKind::DetailsSummary { id, open, text, .. } => {
                assert!(!open, "missing open attribute stays collapsed");
                assert_eq!(text.text, "Mac 上的快捷键");
                *id
            }
            _ => unreachable!(),
        };
        assert_eq!(rows[summary].source_line, 3);
        let inside = rows
            .iter()
            .position(|row| {
                matches!(&row.kind, RowKind::Paragraph { text, .. } if text.text.contains("inside disclosure"))
            })
            .expect("body row exists in the virtual list");
        assert_eq!(rows[inside].hidden_by, vec![id]);
        let after = rows
            .iter()
            .position(|row| {
                matches!(&row.kind, RowKind::Paragraph { text, .. } if text.text.contains("after"))
            })
            .expect("following paragraph");
        assert!(rows[after].hidden_by.is_empty());
        assert!(inside < after);
    }

    #[test]
    fn caret_bottom_scroll_reader_has_small_tail_after_its_last_row() {
        let mut app = TestAppContext::single();
        let (view, mut cx) = app.add_window_view(|window, cx| {
            Reader::new(
                "Reading paragraph\n\n".repeat(50),
                None,
                Vec::new(),
                window,
                cx,
            )
        });
        cx.simulate_resize(gpui::size(px(550.), px(420.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        draw(&mut cx);
        draw(&mut cx);
        cx.update_window_entity(&view, |reader, _, _| reader.list.scroll_to_end());
        draw(&mut cx);
        cx.simulate_event(gpui::ScrollEvent {
            position: point(px(250.), px(280.)),
            delta: gpui::ScrollDelta::Pixels(point(px(0.), -px(10000.))),
            modifiers: gpui::Modifiers::default(),
            touch_phase: gpui::TouchPhase::Moved,
            source: gpui::ScrollSource::Pointer,
        });
        draw(&mut cx);
        let height = cx.update(|window, _| window.viewport_size().height);
        let last_row = view.read_with(&cx.cx, |reader, _| {
            reader.list.bounds_for_item(reader.rows.len() - 1).unwrap()
        });
        let gap = f32::from(height - last_row.bottom());
        assert!((35. ..60.).contains(&gap), "reader tail: {gap}px");
        cx.simulate_click(last_row.center(), gpui::Modifiers::default());
        draw(&mut cx);
        let current = view.read_with(&cx.cx, |reader, _| {
            reader.list.bounds_for_item(reader.rows.len() - 1).unwrap()
        });
        assert_eq!(current, last_row, "reading clicks must not move the pane");
    }

    #[test]
    fn clicking_details_summary_toggles_the_painted_body() {
        let source = "Before\n\n<details>\n<summary>More</summary>\n\nHidden paragraph\n\n</details>\n\nAfter";
        let mut app = TestAppContext::single();
        let (view, mut cx) = app.add_window_view(|window, cx| {
            Reader::new(source.to_owned(), None, Vec::new(), window, cx)
        });
        cx.simulate_resize(gpui::size(px(650.), px(460.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, app| {
                window.activate_window();
                window.draw(app).clear(app);
            });
        };
        draw(&mut cx);
        let (header, body) = view.read_with(&cx.cx, |reader, _| {
            let header = reader.rows.iter().position(|row| {
                matches!(&row.kind, RowKind::DetailsSummary { .. })
            }).unwrap();
            let body = reader.rows.iter().position(|row| {
                matches!(&row.kind, RowKind::Paragraph { text, .. } if text.text == "Hidden paragraph")
            }).unwrap();
            (header, body)
        });
        let height = |cx: &gpui::VisualTestContext| {
            view.read_with(&cx.cx, |reader, _| {
                reader
                    .list
                    .bounds_for_item(body)
                    .map_or(px(0.), |bounds| bounds.size.height)
            })
        };
        let header_bounds = |cx: &gpui::VisualTestContext| {
            view.read_with(&cx.cx, |reader, _| {
                reader.list.bounds_for_item(header).unwrap()
            })
        };
        assert_eq!(height(&cx), px(0.));
        let bounds = header_bounds(&cx);
        let click = point(bounds.center().x, bounds.bottom() - px(10.));
        cx.simulate_mouse_move(click, None, Default::default());
        cx.simulate_click(click, Default::default());
        draw(&mut cx);
        assert!(height(&cx) > px(10.));
        assert_eq!(header_bounds(&cx), bounds);
        cx.simulate_click(click, Default::default());
        draw(&mut cx);
        assert_eq!(height(&cx), px(0.));
        view.read_with(&cx.cx, |reader, _| assert_eq!(reader.source(), source));
    }

    #[test]
    fn offscreen_details_toggle_keeps_the_reader_scroll_anchor() {
        let tail = (0..80)
            .map(|index| format!("trailing paragraph {index}"))
            .collect::<Vec<_>>()
            .join("\n\n");
        let source = format!(
            "# Top\n\n<details open>\n<summary>Alpha summary</summary>\n\ninside body paragraph\n\n</details>\n\n{tail}\n"
        );
        let mut app = TestAppContext::single();
        let (reader, cx) = app.add_window_view(|window, cx| {
            Reader::new(source.clone(), None, Vec::new(), window, cx)
        });
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });

        let (summary_row, id) = reader.read_with(&cx.cx, |reader, _| {
            reader
                .rows
                .iter()
                .enumerate()
                .find_map(|(index, row)| match &row.kind {
                    RowKind::DetailsSummary { id, .. } => Some((index, *id)),
                    _ => None,
                })
                .expect("details summary row")
        });
        let last_line = source.lines().count().saturating_sub(1);
        cx.update_window_entity(&reader, |reader, window, cx| {
            reader.jump_to_line(last_line, window, cx);
        });
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
        let before = cx
            .update_window_entity(&reader, |reader, _, _| reader.viewport_anchor())
            .expect("viewport anchor before toggle");
        assert!(
            before.source_line > summary_row,
            "the disclosure header must be offscreen for this regression"
        );
        assert!(
            cx.update_window_entity(&reader, |reader, _, _| {
                reader.rows.iter().all(|row| !reader.row_is_hidden(row))
            }),
            "the open disclosure body starts visible"
        );

        cx.update_window_entity(&reader, |reader, window, cx| {
            reader.toggle_details(id, summary_row, window, cx);
        });
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });

        let after = cx
            .update_window_entity(&reader, |reader, _, _| reader.viewport_anchor())
            .expect("viewport anchor after toggle");
        assert_eq!(after.source_line, before.source_line);
        assert!(
            (after.intra_row - before.intra_row).abs() < 0.02,
            "offscreen disclosure toggle must not move the reading position: {before:?} -> {after:?}"
        );
        assert!(
            cx.update_window_entity(&reader, |reader, _, _| {
                reader.rows.iter().any(|row| reader.row_is_hidden(row))
            }),
            "closing the disclosure hides its parsed body rows"
        );
        assert!(
            !cx.update_window_entity(&reader, |reader, _, _| {
                let top = reader.list.logical_scroll_top();
                reader
                    .rows
                    .get(top.item_ix)
                    .is_some_and(|row| reader.row_is_hidden(row))
            }),
            "the visible anchor row must remain painted"
        );
    }

    #[derive(Debug, PartialEq, Eq)]
    struct ReaderAxCell {
        role: Role,
        label: String,
        column_index: Option<usize>,
        column_count: Option<usize>,
    }

    #[derive(Debug)]
    struct ReaderAxRow {
        role: Role,
        label: String,
        level: Option<usize>,
        row_index: Option<usize>,
        row_count: Option<usize>,
        column_count: Option<usize>,
        cells: Vec<ReaderAxCell>,
    }

    fn reader_ax_rect(bounds: Bounds<Pixels>, scale_factor: f32) -> gpui::accesskit::Rect {
        gpui::accesskit::Rect {
            x0: f64::from(f32::from(bounds.left()) * scale_factor),
            y0: f64::from(f32::from(bounds.top()) * scale_factor),
            x1: f64::from(f32::from(bounds.right()) * scale_factor),
            y1: f64::from(f32::from(bounds.bottom()) * scale_factor),
        }
    }

    /// Build the bounded AccessKit record from the Reader's production row
    /// semantics (`Row::accessibility` and `table_position`). This mirrors the
    /// role/label/level mapping in `render_row` inside the offscreen harness:
    /// one read-only Document containing only painted rows that intersect the
    /// viewport. Offscreen rows remain represented by the virtual list and the
    /// document outline, never by synthetic copies in this record.
    fn reader_ax_update(
        reader: &Reader,
        scale_factor: f32,
    ) -> (gpui::accesskit::TreeUpdate, Vec<ReaderAxRow>) {
        use gpui::accesskit::{Node as AxNode, NodeId, Tree, TreeId, TreeUpdate};

        const ROOT_ID: NodeId = NodeId(1);
        let viewport = reader.list.viewport_bounds();
        let mut root = AxNode::new(Role::Document);
        root.set_label("Markdown reading view".to_owned());
        root.set_read_only();
        root.set_bounds(reader_ax_rect(viewport, scale_factor));

        let visible = reader
            .rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| {
                if reader.row_is_hidden(row) {
                    return None;
                }
                let bounds = reader.list.bounds_for_item(index)?;
                if !bounds.intersects(&viewport) {
                    return None;
                }
                let a11y = row.accessibility()?;
                Some((index, bounds, row, a11y))
            })
            .collect::<Vec<_>>();

        let mut child_ids = Vec::new();
        let mut nodes = Vec::new();
        let mut rows = Vec::new();
        let mut index = 0;
        while index < visible.len() {
            let (row_index_source, bounds, row, a11y) = &visible[index];
            if !is_table_row(&row.kind) {
                let id = NodeId(*row_index_source as u64 + 2);
                let mut node = AxNode::new(a11y.role);
                node.set_label(a11y.label.clone());
                if let Some(level) = a11y.level {
                    node.set_level(level);
                }
                node.set_bounds(reader_ax_rect(*bounds, scale_factor));
                child_ids.push(id);
                nodes.push((id, node));
                rows.push(ReaderAxRow {
                    role: a11y.role,
                    label: a11y.label.clone(),
                    level: a11y.level,
                    row_index: None,
                    row_count: None,
                    column_count: None,
                    cells: Vec::new(),
                });
                index += 1;
                continue;
            }

            let start = index;
            while index < visible.len() && is_table_row(&visible[index].2.kind) {
                index += 1;
            }
            let table_rows = &visible[start..index];
            let column_count = table_rows
                .iter()
                .filter_map(|(_, _, row, _)| row.table_column_count())
                .max()
                .unwrap_or(1);
            let row_count = table_rows
                .iter()
                .map(|(source, _, _, _)| reader.table_position(*source).1)
                .max()
                .unwrap_or(0);
            let table_id = NodeId(1_000_000 + table_rows[0].0 as u64);
            let mut table_bounds = reader_ax_rect(table_rows[0].1, scale_factor);
            let mut row_ids = Vec::new();
            let mut row_nodes = Vec::new();
            let mut cell_nodes = Vec::new();
            for (source, row_bounds, row, a11y) in table_rows {
                let (row_index, total_rows) = reader.table_position(*source);
                let row_id = NodeId(*source as u64 + 2);
                let header = matches!(row.kind, RowKind::TableHeader { .. });
                let cells: &[RichText] = match &row.kind {
                    RowKind::TableHeader { cells, .. } | RowKind::TableRow { cells, .. } => cells,
                    _ => &[],
                };
                let mut cell_ids = Vec::with_capacity(cells.len());
                let mut cell_records = Vec::with_capacity(cells.len());
                for (column, cell) in cells.iter().enumerate() {
                    let cell_id = NodeId(2_000_000 + *source as u64 * 1_000 + column as u64);
                    let mut cell_node = AxNode::new(if header {
                        Role::ColumnHeader
                    } else {
                        Role::Cell
                    });
                    let label = normalize_accessibility_text(&cell.text);
                    cell_node.set_label(label.clone());
                    cell_node.set_column_index(column + 1);
                    cell_node.set_column_count(column_count);
                    cell_node.set_row_index(row_index);
                    cell_node.set_row_count(total_rows);
                    cell_ids.push(cell_id);
                    cell_nodes.push((cell_id, cell_node));
                    cell_records.push(ReaderAxCell {
                        role: if header {
                            Role::ColumnHeader
                        } else {
                            Role::Cell
                        },
                        label,
                        column_index: Some(column + 1),
                        column_count: Some(column_count),
                    });
                }
                let mut row_node = AxNode::new(Role::Row);
                row_node.set_label(a11y.label.clone());
                row_node.set_row_index(row_index);
                row_node.set_row_count(total_rows);
                row_node.set_column_count(column_count);
                row_node.set_bounds(reader_ax_rect(*row_bounds, scale_factor));
                row_node.set_children(cell_ids);
                row_ids.push(row_id);
                row_nodes.push((row_id, row_node));
                rows.push(ReaderAxRow {
                    role: Role::Row,
                    label: a11y.label.clone(),
                    level: None,
                    row_index: Some(row_index),
                    row_count: Some(total_rows),
                    column_count: Some(column_count),
                    cells: cell_records,
                });
                let next_bounds = reader_ax_rect(*row_bounds, scale_factor);
                table_bounds.x0 = table_bounds.x0.min(next_bounds.x0);
                table_bounds.y0 = table_bounds.y0.min(next_bounds.y0);
                table_bounds.x1 = table_bounds.x1.max(next_bounds.x1);
                table_bounds.y1 = table_bounds.y1.max(next_bounds.y1);
            }
            let mut table_node = AxNode::new(Role::Table);
            table_node.set_row_count(row_count);
            table_node.set_column_count(column_count);
            table_node.set_bounds(table_bounds);
            table_node.set_children(row_ids);
            child_ids.push(table_id);
            nodes.push((table_id, table_node));
            nodes.extend(row_nodes);
            nodes.extend(cell_nodes);
        }
        root.set_children(child_ids);
        nodes.insert(0, (ROOT_ID, root));

        (
            TreeUpdate {
                nodes,
                tree: Some(Tree::new(ROOT_ID)),
                tree_id: TreeId::ROOT,
                focus: ROOT_ID,
            },
            rows,
        )
    }

    fn reader_ax_record(update: &gpui::accesskit::TreeUpdate) -> Vec<String> {
        let nodes: HashMap<_, _> = update.nodes.iter().map(|(id, node)| (*id, node)).collect();
        let Some(root) = update.tree.as_ref().map(|tree| tree.root) else {
            return Vec::new();
        };
        let mut record = Vec::new();
        let mut pending = vec![(root, 0usize)];
        while let Some((id, depth)) = pending.pop() {
            let Some(node) = nodes.get(&id) else {
                continue;
            };
            let level = node
                .level()
                .map(|level| format!(" level={level}"))
                .unwrap_or_default();
            let table = node
                .row_index()
                .zip(node.row_count())
                .map(|(index, count)| format!(" row={index}/{count}"))
                .unwrap_or_default();
            let read_only = if node.is_read_only() {
                " (read-only)"
            } else {
                ""
            };
            record.push(format!(
                "{}{:?} \"{}\"{read_only}{level}{table}",
                "  ".repeat(depth),
                node.role(),
                node.label().unwrap_or_default()
            ));
            pending.extend(
                node.children()
                    .iter()
                    .rev()
                    .map(|child| (*child, depth + 1)),
            );
        }
        record
    }

    fn rects_overlap(a: gpui::accesskit::Rect, b: gpui::accesskit::Rect) -> bool {
        a.x0 < b.x1 && b.x0 < a.x1 && a.y0 < b.y1 && b.y0 < a.y1
    }

    #[test]
    fn accesskit_table_exposes_headers_dimensions_and_cell_text() {
        let source = "# Data\n\nIntro paragraph.\n\n| Alpha | Beta |\n| --- | --- |\n| One | Two |\n| Three | Four |\n";
        let mut app = TestAppContext::single();
        let (reader, mut cx) = app.add_window_view(|window, cx| {
            Reader::new(source.to_owned(), None, Vec::new(), window, cx)
        });
        cx.simulate_resize(size(px(600.), px(500.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        draw(&mut cx);
        draw(&mut cx);

        let scale_factor = cx.update(|window, _| window.scale_factor());
        let (update, rows) =
            reader.read_with(&cx.cx, |reader, _| reader_ax_update(reader, scale_factor));

        assert_eq!(update.nodes[0].1.role(), Role::Document);
        let heading = update
            .nodes
            .iter()
            .find(|(_, node)| node.role() == Role::Heading)
            .expect("document heading");
        assert_eq!(heading.1.label(), Some("Data"));
        assert_eq!(heading.1.level(), Some(1));
        let paragraph = update
            .nodes
            .iter()
            .find(|(_, node)| node.role() == Role::Paragraph)
            .expect("document paragraph");
        assert_eq!(paragraph.1.label(), Some("Intro paragraph."));

        let table = update
            .nodes
            .iter()
            .find(|(_, node)| node.role() == Role::Table)
            .expect("table node");
        assert_eq!(table.1.row_count(), Some(3));
        assert_eq!(table.1.column_count(), Some(2));
        assert_eq!(table.1.children().len(), 3, "one child per table row");

        let read_only_nodes: HashMap<_, _> =
            update.nodes.iter().map(|(id, node)| (*id, node)).collect();
        let header_row = table
            .1
            .children()
            .iter()
            .filter_map(|id| read_only_nodes.get(id))
            .find(|node| node.role() == Role::Row && node.row_index() == Some(1))
            .expect("header row");
        assert!(
            header_row
                .label()
                .is_some_and(|label| label.ends_with("Alpha | Beta")),
            "header row keeps its cell text: {:?}",
            header_row.label()
        );
        assert_eq!(header_row.column_count(), Some(2));
        let header_cells: Vec<_> = header_row
            .children()
            .iter()
            .filter_map(|id| read_only_nodes.get(id))
            .collect();
        assert_eq!(header_cells.len(), 2);
        assert!(
            header_cells
                .iter()
                .all(|cell| cell.role() == Role::ColumnHeader)
        );
        assert_eq!(header_cells[0].label(), Some("Alpha"));
        assert_eq!(header_cells[0].column_index(), Some(1));
        assert_eq!(header_cells[0].column_count(), Some(2));
        assert_eq!(header_cells[0].row_index(), Some(1));
        assert_eq!(header_cells[0].row_count(), Some(3));
        assert_eq!(header_cells[1].label(), Some("Beta"));
        assert_eq!(header_cells[1].column_index(), Some(2));

        let body_rows: Vec<_> = rows.iter().filter(|row| row.role == Role::Row).collect();
        assert_eq!(body_rows.len(), 3);
        assert_eq!(
            body_rows
                .iter()
                .map(|row| row.row_index)
                .collect::<Vec<_>>(),
            vec![Some(1), Some(2), Some(3)]
        );
        assert_eq!(
            body_rows[1].cells,
            vec![
                ReaderAxCell {
                    role: Role::Cell,
                    label: "One".into(),
                    column_index: Some(1),
                    column_count: Some(2),
                },
                ReaderAxCell {
                    role: Role::Cell,
                    label: "Two".into(),
                    column_index: Some(2),
                    column_count: Some(2),
                },
            ]
        );
        assert_eq!(
            body_rows[2]
                .cells
                .iter()
                .map(|cell| cell.label.as_str())
                .collect::<Vec<_>>(),
            vec!["Three", "Four"]
        );
        assert!(
            body_rows[1].column_count == Some(2),
            "the body rows expose the full table width"
        );
    }

    #[test]
    fn accesskit_outline_jump_and_scroll_reach_bounded_offscreen_rows() {
        let mut source = String::from("# Opening\n\n");
        for index in 0..180 {
            source.push_str(&format!("Padding paragraph {index}.\n\n"));
        }
        source.push_str("## Far chapter\n\n");
        for index in 0..40 {
            source.push_str(&format!("Chapter paragraph {index}.\n\n"));
        }
        source.push_str(
            "Offscreen paragraph announced after scrolling.\n\n| Alpha | Beta |\n| --- | --- |\n| One | Two |\n",
        );

        let far_heading_line = source[..source.find("## Far chapter").unwrap()]
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count();
        let far_paragraph_line = source[..source.find("Offscreen paragraph").unwrap()]
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count();
        let table_body_line = source[..source.find("| One | Two |").unwrap()]
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count();

        let mut app = TestAppContext::single();
        let (reader, mut cx) = app.add_window_view(|window, cx| {
            Reader::new(source.clone(), None, Vec::new(), window, cx)
        });
        cx.simulate_resize(size(px(600.), px(320.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        draw(&mut cx);
        draw(&mut cx);

        let scale_factor = cx.update(|window, _| window.scale_factor());
        let far_heading_row = reader.read_with(&cx.cx, |reader, _| {
            reader
                .rows
                .iter()
                .position(|row| {
                    matches!(&row.kind, RowKind::Heading { text, .. } if text.text == "Far chapter")
                })
                .expect("far heading row")
        });
        let total_rows = reader.read_with(&cx.cx, |reader, _| reader.rows.len());
        assert!(
            total_rows > 200,
            "the document must be genuinely virtualized"
        );

        let (before_update, before_rows) =
            reader.read_with(&cx.cx, |reader, _| reader_ax_update(reader, scale_factor));
        assert!(
            before_update.nodes.len() < 64,
            "AX update must stay bounded"
        );
        assert_eq!(before_update.nodes[0].1.role(), Role::Document);
        assert!(before_update.nodes[0].1.is_read_only());
        assert_eq!(
            before_update.nodes[0].1.children().len(),
            before_rows.len(),
            "the Document links exactly the visible row nodes"
        );
        let node_ids: HashSet<_> = before_update.nodes.iter().map(|(id, _)| *id).collect();
        assert_eq!(node_ids.len(), before_update.nodes.len());
        assert!(
            before_update
                .nodes
                .iter()
                .all(|(_, node)| { node.children().iter().all(|child| node_ids.contains(child)) })
        );
        assert!(
            before_rows.iter().all(|row| row.label != "Far chapter"),
            "the far heading starts offscreen"
        );
        assert!(reader.read_with(&cx.cx, |reader, _| {
            reader
                .list
                .bounds_for_item(far_heading_row)
                .is_none_or(|bounds| !bounds.intersects(&reader.list.viewport_bounds()))
        }));
        println!(
            "AccessKit before outline jump:\n{}",
            reader_ax_record(&before_update).join("\n")
        );

        // This is the Reader entry point the document outline reaches after
        // Inkling maps a heading line through `jump_active_to_line`.
        cx.update_window_entity(&reader, |reader, window, cx| {
            assert!(reader.jump_to_line(far_heading_line, window, cx));
        });
        draw(&mut cx);
        draw(&mut cx);

        let (heading_update, heading_rows) =
            reader.read_with(&cx.cx, |reader, _| reader_ax_update(reader, scale_factor));
        let heading = heading_rows
            .iter()
            .find(|row| row.label == "Far chapter")
            .expect("outline jump announces the far heading");
        assert_eq!(heading.role, Role::Heading);
        assert_eq!(heading.level, Some(2));
        assert!(heading_update.nodes.len() < 64);
        let root_bounds = heading_update.nodes[0].1.bounds().expect("document bounds");
        let heading_bounds = heading_update
            .nodes
            .iter()
            .find_map(|(_, node)| {
                (node.label() == Some("Far chapter"))
                    .then(|| node.bounds())
                    .flatten()
            })
            .expect("heading node bounds");
        assert!(rects_overlap(root_bounds, heading_bounds));
        let viewport_anchor =
            cx.update_window_entity(&reader, |reader, _, _| reader.viewport_anchor());
        assert_eq!(
            viewport_anchor.map(|anchor| anchor.source_line),
            Some(far_heading_line)
        );
        println!(
            "AccessKit after outline jump:\n{}",
            reader_ax_record(&heading_update).join("\n")
        );

        // Scrolling is the same list operation used by the scrollbar/wheel;
        // the viewport must re-materialize rows instead of growing the tree.
        cx.update_window_entity(&reader, |reader, _, cx| {
            assert!(reader.scroll_to_anchor(ReaderViewportAnchor::new(far_paragraph_line, 0.), cx));
        });
        draw(&mut cx);
        draw(&mut cx);

        let (scroll_update, scroll_rows) =
            reader.read_with(&cx.cx, |reader, _| reader_ax_update(reader, scale_factor));
        assert!(scroll_update.nodes.len() < 64);
        assert!(
            scroll_rows.len() < 40,
            "only the viewport window is exposed"
        );
        assert!(
            scroll_rows.iter().all(|row| row.label != "Far chapter"),
            "the old viewport row leaves the bounded AX tree"
        );
        let paragraph = scroll_rows
            .iter()
            .find(|row| row.label == "Offscreen paragraph announced after scrolling.")
            .expect("scroll announces the offscreen paragraph");
        assert_eq!(paragraph.role, Role::Paragraph);
        println!(
            "AccessKit after scroll:\n{}",
            reader_ax_record(&scroll_update).join("\n")
        );

        cx.update_window_entity(&reader, |reader, _, cx| {
            assert!(reader.scroll_to_anchor(ReaderViewportAnchor::new(0, 0.), cx));
        });
        draw(&mut cx);
        draw(&mut cx);
        let (_, top_rows) =
            reader.read_with(&cx.cx, |reader, _| reader_ax_update(reader, scale_factor));
        assert!(
            top_rows.iter().all(|row| row.label != "One | Two"),
            "the table starts offscreen again"
        );

        cx.update_window_entity(&reader, |reader, window, cx| {
            assert!(reader.jump_to_line(table_body_line, window, cx));
        });
        draw(&mut cx);
        draw(&mut cx);
        let (table_update, table_rows) =
            reader.read_with(&cx.cx, |reader, _| reader_ax_update(reader, scale_factor));
        assert!(table_update.nodes.len() < 64);
        let body = table_rows
            .iter()
            .find(|row| row.label == "One | Two")
            .expect("table body row is announced");
        assert_eq!(body.role, Role::Row);
        assert_eq!(body.row_index, Some(2));
        assert_eq!(body.row_count, Some(2));
        println!(
            "AccessKit after table jump:\n{}",
            reader_ax_record(&table_update).join("\n")
        );
    }
}
