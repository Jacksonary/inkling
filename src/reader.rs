//! Native Markdown Reading view for Inkling.
//!
//! The document itself is a source snapshot and is not editable here, but task
//! list checkboxes remain interactive and write their toggled state back
//! through the host editor.
//!
//! The reader consumes the exact source snapshot and the shared rendering AST.
//! It has no WebView. Rows are laid out by
//! GPUI's variable-height list, so only
//! the visible range plus a bounded overdraw is materialized as elements.
//!
//! Equations, diagrams, and images are decoded on GPUI's background executor and
//! enter a bounded cache. Network images use the shared HTTPS fetcher.

use crate::editor::{
    inline_script::{InlineScript as Script, script_char},
    list_marker::{UnorderedMarkerShape, unordered_marker_geometry},
};

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet, VecDeque},
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};

#[cfg(test)]
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(test)]
use gpui::Point;
use gpui::{
    AccessibleAction, AnyElement, App, Bounds, Context, Element, ElementId, EventEmitter,
    FontStyle, FontWeight, GlobalElementId, HighlightStyle, Hsla, ImageSource, InspectorElementId,
    InteractiveText, IntoElement, LayoutId, ListAlignment, ListState, ObjectFit, Pixels, Render,
    RenderImage, Rgba, Role, SharedString, StrikethroughStyle, Style, StyledText, TextAlign,
    Toggled, UnderlineStyle, Window, canvas, div, img, list, point, prelude::*, px, size, svg,
};
#[cfg(test)]
use image::RgbaImage;
use pulldown_cmark::Alignment;

use crate::editor::MediaBitmap;
#[cfg(test)]
use crate::rendering::Document;
use crate::{
    editor::{
        DOCUMENT_TOP_INSET, FOLD_INDICATOR_SIZE, FindDirection, FindOptions, READING_END_PADDING,
        find_ranges_with_options, fold_indicator_bounds, mono_font,
        scrollbar::{TABLE_SCROLL_STRIP_HEIGHT, TableScroll, TableScrollbar, vertical_scrollbar},
        syntax_token_color,
        table_chrome::column_widths,
        theme::{DocumentPalette, ShellPalette},
    },
    media::{LocalImageSource, LocalImageVersion, LocalImageVersions},
    rendering::{
        AssetFormat, AssetKind, AssetTheme, Block, CodeSpan, Inline, ListItem, RenderAsset,
        SemanticDocument, TokenKind, code_language_name, footnotes, highlight_code,
        image_asset_from_bytes,
        link_target::{self, LinkTarget},
        markdown_targets::TargetId,
        plain_inlines, render_asset_themed,
    },
};

use crate::editor::prose::{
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
// Unmeasured-row estimates deliberately lean high: a slightly long scrollbar
// is recoverable, while an underestimated list cannot reach the real bottom.
// The advance table and safety factor live in `text_metrics` so Reading and
// the editor cannot drift.
//
// Media geometry is shared with the native Rich preview so both views reserve
// the same block/inline box and caption height.
use crate::rendering::media_geometry::{
    self, MEDIA_BLOCK_MARGIN, MEDIA_CAPTION_FONT_SIZE, MEDIA_CAPTION_LINE, MEDIA_DIAGRAM_PADDING,
};
/// An inline media box wider than this share of its row is treated as an
/// own-line box by the test helper that documents the painted wide-media
/// fixture; production packing now decides by the actual line width.
#[cfg(test)]
const INLINE_MEDIA_SHARE_LIMIT: f32 = 0.5;
const TABLE_BORDER: f32 = 1.;
const TABLE_HEADER_MARGIN: f32 = 8.;
const TABLE_LAST_MARGIN: f32 = 8.;
/// A scroll-to-anchor placement is re-projected for a bounded number of
/// painted frames after lazy measurement changes the target row height.
const PENDING_ANCHOR_FRAMES: u8 = 4;
const PENDING_ANCHOR_TOLERANCE: f32 = 0.05;
/// Stable-width frames required before a resize drag pays the O(document)
/// soft-wrap estimate pass. Three frames keeps a drag that alternates between
/// width changes and idle frames from re-estimating the whole document.
const ESTIMATE_SETTLE_FRAMES: u8 = 3;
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
#[cfg(test)]
const MATH_INK_BLACK_MAX: u8 = 16;
const TASK_CHECK_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 12 10"><path d="M1.75 5.15 4.55 7.85 10.25 2.15" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/></svg>"#;

#[cfg(test)]
static PANIC_NEXT_MEDIA_DECODE: AtomicBool = AtomicBool::new(false);

/// Case-insensitive HTTPS scheme check shared by Reading's media slot and the
/// background decoder. Rich media uses the same rule in `media.rs`.
fn is_https_url(source: &str) -> bool {
    source
        .trim()
        .get(..8)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
}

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
    /// Which byte chunk of an overlong source line the viewport starts in.
    /// Byte-split code fragments share `source_line`, so the chunk index is the
    /// only way to restore a viewport parked in the middle of one line.
    pub chunk_index: Option<u32>,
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
            chunk_index: None,
        }
    }

    fn with_chunk(mut self, chunk_index: Option<u32>) -> Self {
        self.chunk_index = chunk_index;
        self
    }
}

/// An anchor that still needs to be checked against the row's real measured
/// height. The list resolves `offset_in_item` against the estimate used when
/// the scroll was requested, so a lazily measured tall row can otherwise land
/// at a different intra-row fraction.
#[derive(Clone, Copy, Debug)]
struct PendingAnchor {
    target: ReaderViewportAnchor,
    frames_left: u8,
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
    /// Per-row soft-wrap estimates for the `(font_size, effective content
    /// width, media footprint revision)` triple in `estimate_key`, plus their
    /// total. Only the average feeds the virtual list's uniform height hint, so
    /// the cache lets `reset_list` reuse an O(document) pass instead of
    /// repeating it. Localized changes (disclosure visibility, one resolved
    /// media footprint) update only the affected rows in place.
    row_estimates: Vec<f32>,
    estimate_total: f32,
    estimate_key: Option<(u32, u32, u64)>,
    /// Remaining stable-width frames before the deferred O(document) estimate
    /// refresh runs. Non-zero while a resize drag is in progress, so a drag
    /// that changes width every frame (or nearly every frame) never rescans
    /// the whole document.
    defer_estimate_frames: u8,
    /// Set when the deferral countdown finishes. The estimate pass and list
    /// reset run at the start of the next `render`, before the virtual list is
    /// laid out, so the reset rows are measured in the same frame instead of
    /// leaving one frame without row bounds.
    apply_deferred_estimates: Option<Option<ReaderViewportAnchor>>,
    #[cfg(test)]
    estimate_passes: usize,
    /// Test-only count of O(rows) list resets. A width drag must not rebuild
    /// the whole virtual list on every frame.
    #[cfg(test)]
    reset_list_calls: usize,
    /// Test-only count of rows whose estimate was recomputed by an incremental
    /// localization update. Proves a disclosure toggle or media resolve does
    /// not fall back to an O(document) pass.
    #[cfg(test)]
    estimate_rows_scanned: usize,
    /// Scroll target whose intra-row fraction has not yet been verified against
    /// an actually measured row height.
    pending_anchor: Option<PendingAnchor>,
    /// Last semantic viewport position observed with the current layout. The
    /// virtual list reflows at the new width before `on_children_prepainted`
    /// runs, so this pre-change snapshot is what survives a resize.
    last_anchor: Option<ReaderViewportAnchor>,
    /// Runtime disclosure state keyed by the stable parse-order id. The AST
    /// supplies the initial `<details open>` value; clicks only change this map.
    details_state: HashMap<usize, bool>,
    link_focus_handles: HashMap<(String, usize), gpui::FocusHandle>,
    visible_link_focus_keys: HashSet<(String, usize)>,
    /// Painted link keys for each `(row, target)` pair, rebuilt on every
    /// render. A jump back from a footnote definition resolves the reference
    /// link's focus handle through this map. Keying by row keeps duplicate
    /// references from resolving to the last painted one, and the value keeps
    /// the segment id produced when inline media split a rich text row.
    link_focus_targets: HashMap<(usize, String), Vec<(String, usize)>>,
    /// One focus handle per painted footnote backlink (↩). Keyed by row index
    /// so a jump can move keyboard focus onto the link the user just returned
    /// to. Pruned like the link handles so the map stays bounded by the
    /// virtualized window.
    footnote_back_focus_handles: HashMap<usize, gpui::FocusHandle>,
    visible_footnote_back_rows: HashSet<usize>,
    /// Footnote row whose ↩ backlink should receive keyboard focus after the
    /// next layout, set when a footnote reference is activated. Bounded like
    /// `pending_anchor` so a target the virtual list never paints cannot steal
    /// focus long after the jump.
    pending_footnote_back_focus: Option<(usize, u8)>,
    /// Link that should receive keyboard focus after a same-document jump
    /// lands on another row (for example the `[^n]` reference reached from a
    /// definition's ↩). Stored as `(row, target, frames_left)` and resolved
    /// through `link_focus_targets` once the virtualized row paints it.
    pending_link_focus: Option<(usize, String, u8)>,
    /// Focus handles for row containers that had to receive focus because the
    /// ↩ destination row could not resolve a painted reference link.
    row_focus_handles: HashMap<usize, gpui::FocusHandle>,
    /// Row container that should receive keyboard focus after the next layout
    /// when no reference link could be located. Stored as `(row, frames_left)`.
    pending_row_focus: Option<(usize, u8)>,
    table_scroll: TableScroll,
}

struct RichRow<'a> {
    row: usize,
    id: &'a str,
    rich: &'a RichText,
    checked: bool,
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
            row_estimates: Vec::new(),
            estimate_total: 0.,
            estimate_key: None,
            defer_estimate_frames: 0,
            apply_deferred_estimates: None,
            #[cfg(test)]
            estimate_passes: 0,
            #[cfg(test)]
            reset_list_calls: 0,
            #[cfg(test)]
            estimate_rows_scanned: 0,
            pending_anchor: None,
            last_anchor: None,
            details_state: HashMap::new(),
            link_focus_handles: HashMap::new(),
            visible_link_focus_keys: HashSet::new(),
            link_focus_targets: HashMap::new(),
            footnote_back_focus_handles: HashMap::new(),
            visible_footnote_back_rows: HashSet::new(),
            pending_footnote_back_focus: None,
            pending_link_focus: None,
            row_focus_handles: HashMap::new(),
            pending_row_focus: None,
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
        // The Reader inherits the writing font family from its host element and
        // is not told when that family changes. Every typography application is
        // therefore treated as a potential family change: keep the anchor, but
        // invalidate measured heights instead of returning early.
        let anchor = self.viewport_anchor();
        self.font_size = font_size;
        self.content_width = content_width;
        self.invalidate_measurements(anchor);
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
        let anchor = self.anchor_snapshot();
        self.last_anchor = anchor;
        anchor
    }

    /// Cheap version of [`Self::viewport_anchor`] for per-frame bookkeeping:
    /// it does not scan the overdraw or mutate measured hints.
    fn anchor_snapshot(&self) -> Option<ReaderViewportAnchor> {
        if self.rows.is_empty() {
            return None;
        }
        let top = self.list.logical_scroll_top();
        if top.item_ix >= self.rows.len() {
            return self
                .rows
                .last()
                .map(|row| ReaderViewportAnchor::new(row.source_line, 1.));
        }
        let row = self.rows.get(top.item_ix)?;
        // A materialized row is ground truth. `known_heights` can lag behind a
        // width/typography change, so it is only a fallback for rows that are no
        // longer painted.
        let height = self
            .measured_height(top.item_ix)
            .or_else(|| self.known_heights.get(&top.item_ix).copied())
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

    pub(crate) fn update_find_query(
        &mut self,
        query: &str,
        options: FindOptions,
        cx: &mut Context<Self>,
    ) -> usize {
        let options_changed = self.find.options != options;
        if self.find.query != query || options_changed {
            let previous = (options_changed && self.find.query == query)
                .then(|| {
                    self.find
                        .active
                        .and_then(|active| self.find.hits.get(active).cloned())
                })
                .flatten();
            self.find = ReaderFind::new(query, options, &self.rows);
            if let Some(previous) = previous
                && !self.find.hits.is_empty()
            {
                let index = self.find.hits.partition_point(|hit| {
                    (hit.row, hit.column, hit.range.start)
                        < (previous.row, previous.column, previous.range.start)
                });
                self.find.active = Some(index.min(self.find.hits.len() - 1));
            }
            cx.notify();
        }
        self.find.hits.len()
    }

    pub(crate) fn find_in_direction(
        &mut self,
        query: &str,
        options: FindOptions,
        direction: FindDirection,
        cx: &mut Context<Self>,
    ) -> Option<usize> {
        let count = self.update_find_query(query, options, cx);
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
        // A find hit is explicit user navigation, even when the row already
        // sits at the visible top. An older programmatic anchor must never pull
        // the viewport away after the highlight moved.
        self.pending_anchor = None;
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

    fn current_estimate_key(&self) -> (u32, u32, u64) {
        (
            self.font_size.to_bits(),
            // Rows wrap to the *effective* column width. Construction seeds a
            // placeholder viewport (864px) whose inset-adjusted width equals
            // the preferred default (760px), so keying on the raw viewport and
            // preferred width reran the same O(document) pass when typography
            // was applied. Keying on the resolved width dedupes identical
            // layouts and still catches a real first-layout width change.
            prose::content_width(self.viewport_width, self.content_width).to_bits(),
            self.media.footprint_revision,
        )
    }

    /// Drop the per-row estimate cache. Row content or layout changed, so the
    /// next `reset_list` must not reuse the previous average.
    fn invalidate_estimate_cache(&mut self) {
        self.row_estimates.clear();
        self.estimate_total = 0.;
        self.estimate_key = None;
        self.defer_estimate_frames = 0;
        self.apply_deferred_estimates = None;
    }

    /// Refresh the per-row estimates and their total for the current width and
    /// typography. This is the only O(document) pass in the reset path; it is
    /// skipped while a viewport resize is still settling
    /// (`defer_estimate_frames > 0`).
    fn refresh_row_estimates(&mut self) {
        let key = self.current_estimate_key();
        if self.estimate_key == Some(key) && self.row_estimates.len() == self.rows.len() {
            return;
        }
        if self.defer_estimate_frames > 0 {
            return;
        }
        self.estimate_key = Some(key);
        self.row_estimates.clear();
        self.row_estimates.reserve(self.rows.len());
        let mut total = 0.;
        for row in 0..self.rows.len() {
            let height = self.estimated_height(row);
            self.row_estimates.push(height);
            total += height;
        }
        self.estimate_total = total;
        #[cfg(test)]
        {
            self.estimate_passes += 1;
        }
    }

    /// Recompute the estimates for `range` in place and keep the cached total
    /// in sync. This is the localized alternative to an O(document) pass: a
    /// disclosure toggle or one resolved media footprint only changes a handful
    /// of rows. No-op when the cache is stale (`reset_list` will rebuild it) or
    /// still deferred during a width change.
    fn refresh_row_estimate_range(&mut self, range: Range<usize>) {
        if self.estimate_key != Some(self.current_estimate_key())
            || self.row_estimates.len() != self.rows.len()
        {
            return;
        }
        let range = range.start.min(self.rows.len())..range.end.min(self.rows.len());
        for row in range {
            let height = self.estimated_height(row);
            self.estimate_total += height - self.row_estimates[row];
            self.row_estimates[row] = height;
            #[cfg(test)]
            {
                self.estimate_rows_scanned += 1;
            }
        }
    }

    /// The rows whose estimate changes when one disclosure opens or closes: its
    /// whole body plus the first painted row after it, whose collapsed block
    /// gap is derived from whatever visible row now precedes it.
    fn refresh_details_estimates(&mut self, id: usize) {
        let range = self.details_body_range(id);
        if range.is_empty() {
            return;
        }
        let successor = self.rows.get(range.end..).and_then(|rows| {
            rows.iter()
                .position(|row| !self.row_is_hidden(row))
                .map(|offset| range.end + offset)
        });
        let end = successor.map_or(range.end, |row| row + 1);
        self.refresh_row_estimate_range(range.start..end);
    }

    /// Media intrinsics changed. Only the rows that use the resolved media can
    /// change height, so update those estimates in place instead of dropping
    /// the whole cache and resetting the list (which would discard every
    /// measured row height and make the scrollbar jump on each decode).
    ///
    /// Returns whether the estimate key was advanced. Rows are always
    /// remeasured by the caller; a cached footprint only feeds the estimates of
    /// still-unmeasured rows.
    fn sync_media_estimates(&mut self, rows: &[usize]) -> bool {
        let Some(key) = self.estimate_key else {
            return false;
        };
        let current = self.current_estimate_key();
        if key.2 == current.2 {
            return false;
        }
        if key.0 != current.0 || key.1 != current.1 {
            // Typography/column width changed at the same time: the per-row
            // cache is stale for unrelated reasons and the next `reset_list`
            // performs the required full pass.
            return false;
        }
        self.estimate_key = Some(current);
        for &row in rows {
            self.refresh_row_estimate_range(row..row + 1);
        }
        true
    }

    /// Reseed the virtual list from the cached per-row estimates.
    ///
    /// GPUI's `reset_with_uniform_height` replaces every item with the uniform
    /// hint, so this discards measured heights by design. It must only run when
    /// all measurements are invalid anyway: a new document/row set, a
    /// typography or column-width change, or a settled resize. Localized
    /// changes (a disclosure toggle, one resolved media footprint) call
    /// [`Self::refresh_row_estimate_range`] + [`Self::remeasure_media_rows`] /
    /// `remeasure_items` instead, preserving the measured viewport.
    fn reset_list(&mut self) {
        #[cfg(test)]
        {
            self.reset_list_calls += 1;
        }
        // Variable-height rows are measured lazily. Seeding every unmeasured
        // row with the average estimated height makes the first frame's total
        // content height match the sum of the per-row estimates instead of
        // under-reporting wide or tall blocks. Real measurements replace the
        // hint as rows become visible.
        if self.rows.is_empty() {
            self.list
                .reset_with_uniform_height(0, px(uniform_row_height(self.font_size)));
            return;
        }
        self.refresh_row_estimates();
        let hint = if self.row_estimates.len() == self.rows.len() {
            (self.estimate_total / self.rows.len() as f32).max(1.)
        } else {
            // The resize is still settling and there is no usable cached
            // average. A uniform O(1) hint keeps the scrollbar functional
            // until the deferred pass runs.
            uniform_row_height(self.font_size)
        };
        self.list
            .reset_with_uniform_height(self.rows.len(), px(hint));
    }

    /// Drop every measured height and reseed the list from the current
    /// typography/column estimates, restoring `anchor` once the new estimates
    /// are in place.
    fn invalidate_measurements(&mut self, anchor: Option<ReaderViewportAnchor>) {
        self.defer_estimate_frames = 0;
        self.apply_deferred_estimates = None;
        self.known_heights.clear();
        self.reset_list();
        // A programmatic navigation may still be waiting for the target row's
        // first real measurement. The viewport snapshot taken a moment later
        // reflects the clamped estimate offset, so re-applying it would lock in
        // the wrong intra-row fraction; the pending semantic target wins.
        let anchor = self.pending_anchor.map(|pending| pending.target).or(anchor);
        match anchor {
            Some(anchor) => self.scroll_to_anchor_inner(anchor),
            None => self.pending_anchor = None,
        }
    }

    /// Width-change variant of [`Self::invalidate_measurements`]. The list is
    /// reseeded from the last cached average immediately, but the full
    /// O(document) estimate pass waits until the width has been stable for
    /// [`ESTIMATE_SETTLE_FRAMES`] frames.
    fn invalidate_measurements_deferred(&mut self, anchor: Option<ReaderViewportAnchor>) {
        self.defer_estimate_frames = ESTIMATE_SETTLE_FRAMES;
        // Another width change supersedes any countdown that already finished.
        self.apply_deferred_estimates = None;
        self.known_heights.clear();
        // GPUI's list already treats a width change as invalidating every
        // cached item height (see `List::prepaint`), so rebuilding the whole
        // item tree here would duplicate that O(rows) work on every drag frame.
        // Keep the existing list and only restore the semantic anchor; the
        // settled-width pass seeds the new uniform height hint once.
        match anchor {
            Some(anchor) => self.scroll_to_anchor_inner(anchor),
            None => self.pending_anchor = None,
        }
    }

    fn rebuild_rows(&mut self, same_document: bool, reparsed: bool) {
        self.pending_anchor = None;
        self.last_anchor = None;
        self.find = ReaderFind::default();
        self.link_focus_handles.clear();
        self.visible_link_focus_keys.clear();
        self.link_focus_targets.clear();
        self.footnote_back_focus_handles.clear();
        self.visible_footnote_back_rows.clear();
        // Row indices do not survive a rebuild, so a deferred focus request
        // would point at a stale row. The next activation re-arms it.
        self.pending_footnote_back_focus = None;
        self.pending_link_focus = None;
        self.row_focus_handles.clear();
        self.pending_row_focus = None;
        // Row kinds, text, and disclosure visibility all feed the estimates;
        // any rebuild invalidates the cached per-row heights.
        self.invalidate_estimate_cache();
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

    /// Row semantics plus the live folding/disclosure state that `RowKind`
    /// cannot carry on its own. Shared by production painting and the offline
    /// accessibility harness.
    fn row_a11y_spec(&self, row: &Row) -> Option<RowA11ySpec> {
        let folded =
            row.foldable_heading && self.folded_heads.binary_search(&row.source_line).is_ok();
        let details_open = match &row.kind {
            RowKind::DetailsSummary { id, .. } => self.details_is_open(*id),
            _ => false,
        };
        row_accessibility_spec(row, folded, details_open)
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
        self.list.remeasure_items(range.clone());
        // The first painted row after the body derives its collapsed block gap
        // from the new visible predecessor, so it must be measured again too.
        if let Some(successor) = self.rows.get(range.end..).and_then(|rows| {
            rows.iter()
                .position(|row| !self.row_is_hidden(row))
                .map(|offset| range.end + offset)
        }) {
            self.known_heights.remove(&successor);
            self.list.remeasure_items(successor..successor + 1);
        }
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
        let Some(open) = self.details_state.get(&id).copied() else {
            return;
        };
        let top = self.list.logical_scroll_top();
        let anchor = self.anchor_snapshot();
        self.details_state.insert(id, !open);
        self.remeasure_details(id);
        let top_hidden = self
            .rows
            .get(top.item_ix)
            .is_some_and(|row| self.row_is_hidden(row));
        // Only the body rows (and the first visible row after them) change
        // height. Update those estimates in place and keep every measured row
        // height; resetting the list here scanned the whole document and threw
        // away the measured viewport on every click.
        self.refresh_details_estimates(id);
        if top_hidden {
            self.list.scroll_to(gpui::ListOffset {
                item_ix: summary_row.min(self.rows.len().saturating_sub(1)),
                offset_in_item: px(0.),
            });
            self.pending_anchor = None;
        } else if let Some(anchor) = anchor {
            self.scroll_to_anchor_inner(anchor);
        } else {
            self.pending_anchor = None;
        }
        window.refresh();
        cx.notify();
    }

    fn row_at_source_line(&self, line: usize) -> Option<usize> {
        indexed_row_for_line(&self.source_order, line)
    }

    /// Resolve an anchor that may name one byte chunk of an overlong source
    /// line. The chunk-free path keeps the historical "first row containing the
    /// line" behavior for line jumps and editor-driven anchors.
    fn row_at_anchor(&self, anchor: ReaderViewportAnchor) -> Option<usize> {
        let Some(chunk_index) = anchor.chunk_index else {
            return self.row_at_source_line(anchor.source_line);
        };
        let start = self
            .source_order
            .partition_point(|(source, _)| *source < anchor.source_line);
        self.source_order[start..]
            .iter()
            .take_while(|(source, _)| *source == anchor.source_line)
            .find_map(|(_, row)| match &self.rows[*row].kind {
                RowKind::Code {
                    chunk_index: index, ..
                } if *index == chunk_index as usize => Some(*row),
                _ => None,
            })
            .or_else(|| self.row_at_source_line(anchor.source_line))
    }

    fn table_position(&self, index: usize) -> (usize, usize) {
        match self.rows.get(index).map(|row| &row.kind) {
            Some(RowKind::TableHeader { row_count, .. }) => (0, *row_count),
            Some(RowKind::TableRow {
                row_index,
                row_count,
                ..
            }) => (*row_index, *row_count),
            _ => (0, 0),
        }
    }

    fn scroll_to_anchor_inner(&mut self, anchor: ReaderViewportAnchor) {
        self.pending_anchor = None;
        let Some(row) = self.row_at_anchor(anchor) else {
            return;
        };
        let anchor = ReaderViewportAnchor::new(anchor.source_line, anchor.intra_row)
            .with_chunk(anchor.chunk_index);
        let fraction = row_fraction_for_anchor(&self.rows[row], anchor);
        self.scroll_row_fraction(row, fraction);
        // The list stored a pixel offset computed from the estimate available
        // at this moment. If the target row is measured for the first time in
        // the next layout, re-project the same semantic anchor once the real
        // height is known.
        self.pending_anchor = Some(PendingAnchor {
            target: anchor,
            frames_left: PENDING_ANCHOR_FRAMES,
        });
        self.last_anchor = Some(anchor);
    }

    fn scroll_row_fraction(&mut self, row: usize, fraction: f32) {
        let height = self
            .measured_height(row)
            .or_else(|| self.known_heights.get(&row).copied())
            .unwrap_or_else(|| self.estimated_height(row));
        let offset = if fraction > 0. && height > 0. {
            px(height * fraction.clamp(0., 1.))
        } else {
            px(0.)
        };
        self.list.scroll_to(gpui::ListOffset {
            item_ix: row,
            offset_in_item: offset,
        });
    }

    /// Check the pending anchor against real measured heights after a layout.
    /// Returns true when the list was moved and another frame is needed.
    fn reconcile_pending_anchor(&mut self) -> bool {
        let Some(mut pending) = self.pending_anchor else {
            return false;
        };
        pending.frames_left = pending.frames_left.saturating_sub(1);
        let Some(row) = self.row_at_anchor(pending.target) else {
            self.pending_anchor = None;
            return false;
        };
        let target_fraction = row_fraction_for_anchor(&self.rows[row], pending.target);
        let top = self.list.logical_scroll_top();
        let measurement = self.measured_height(row);
        let Some(height) = measurement.or_else(|| self.known_heights.get(&row).copied()) else {
            // The target row has not been painted yet. Keep the pending anchor
            // until the bounded frame budget runs out.
            self.pending_anchor = (pending.frames_left > 0).then_some(pending);
            return false;
        };
        if height <= 0. {
            self.pending_anchor = None;
            return false;
        }
        let actual_fraction = if top.item_ix == row {
            (f32::from(top.offset_in_item) / height).clamp(0., 1.)
        } else if top.item_ix > row {
            1.
        } else {
            0.
        };
        let deviation = (actual_fraction - target_fraction).abs();
        if deviation <= PENDING_ANCHOR_TOLERANCE || pending.frames_left == 0 {
            self.pending_anchor = None;
            return false;
        }
        self.scroll_row_fraction(row, target_fraction);
        self.pending_anchor = Some(pending);
        true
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

    /// Top leading painted inside a row. Mirrors `render_row`; the first
    /// footnote definition also carries the section divider gap.
    fn estimated_top_gap(&self, row: usize) -> f32 {
        let Some(entry) = self.rows.get(row) else {
            return 0.;
        };
        let first_footnote = matches!(entry.kind, RowKind::Footnote { .. })
            && row
                .checked_sub(1)
                .and_then(|previous| self.rows.get(previous))
                .is_none_or(|previous| !previous.footnote);
        if first_footnote {
            // `render_row` also paints the footnote section's top rule.
            self.font_size * 2.2 + 1.
        } else {
            self.row_gap(row)
        }
    }

    fn estimated_height(&self, row: usize) -> f32 {
        let Some(entry) = self.rows.get(row) else {
            return 0.;
        };
        if self.row_is_hidden(entry) {
            return 0.;
        }
        let top_gap = self.estimated_top_gap(row);
        // The centered content column is narrower than the preferred width in
        // a narrow window, and indentation/quotes consume more of it. Both must
        // participate or wrapped rows are systematically underestimated.
        let width = self.row_content_width(entry);
        let size = self.body_size(entry);
        let line_height = size * READING_LINE_RATIO;
        match &entry.kind {
            RowKind::Heading { level, text, media } => {
                let heading = self.heading_size(*level);
                let heading_line = heading * READING_HEADING_RATIO;
                // The fold triangle is positioned in the left gutter with a
                // negative margin, so the heading body still occupies the full
                // row width. Subtracting the indicator here widened the height
                // estimate for wrapped text and block images.
                let text_width = width;
                let lines = estimated_text_lines_for_media(text, media, heading, text_width);
                top_gap
                    + estimated_marker_row_height(
                        lines,
                        heading_line,
                        self.estimated_media_span(text, media, text_width, heading, heading_line),
                    )
            }
            RowKind::Paragraph { text, media } => {
                // A row with no prose that only carries block media paints the
                // media boxes directly (standalone images and display
                // formulas). `estimated_wrapped_lines` clamps empty text to one
                // line, which would charge a text row the row never paints.
                let lines = estimated_text_lines_for_media(text, media, size, width);
                top_gap
                    + lines * line_height
                    + self.estimated_media_span(text, media, width, size, line_height)
            }
            RowKind::DetailsSummary { text, media, .. } => {
                let gap = (size * 0.35).max(4.);
                let text_width = (width - FOLD_INDICATOR_SIZE - gap).max(1.);
                let lines = estimated_text_lines_for_media(text, media, size, text_width);
                top_gap
                    + estimated_marker_row_height(
                        lines,
                        line_height,
                        self.estimated_media_span(text, media, text_width, size, line_height),
                    )
            }
            RowKind::List {
                marker,
                text,
                media,
                ..
            } => {
                let icon_gap = (size * 0.35).max(4.);
                let marker_width = list_marker_width(marker, size);
                let text_width = (width - marker_width - icon_gap).max(1.);
                let lines = estimated_text_lines_for_media(text, media, size, text_width);
                top_gap
                    + estimated_marker_row_height(
                        lines,
                        line_height,
                        self.estimated_media_span(text, media, text_width, size, line_height),
                    )
            }
            RowKind::Code {
                language,
                text,
                first,
                last,
                ..
            } => {
                let code_width = (width - 2. * CODE_HORIZONTAL_PADDING).max(1.);
                // Code is painted with `whitespace_normal()`, so a long source
                // line soft-wraps. Counting source lines would still report one
                // visual row.
                let lines = estimated_code_lines(text, self.font_size, code_width);
                top_gap
                    + lines * self.code_line_height()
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
            RowKind::TableHeader {
                cells,
                cell_media,
                metrics,
                last,
                ..
            } => {
                top_gap
                    + self.estimated_table_height(cells, cell_media, metrics, true, *last, width)
            }
            RowKind::TableRow {
                cells,
                cell_media,
                metrics,
                last,
                ..
            } => {
                top_gap
                    + self.estimated_table_height(cells, cell_media, metrics, false, *last, width)
            }
            RowKind::Rule => top_gap + self.font_size * 0.5 * 2. + 1.,
            RowKind::Footnote {
                text,
                media,
                backlink,
                ..
            } => {
                let marker_width = size * 1.5;
                let gap = (size * 0.35).max(4.);
                // The painted flex row places the backlink in its own
                // `flex_none` cell after a second gap, so the body's wrapping
                // width shrinks by both the gap and the ↩ glyph (~1em).
                let backlink_width = if backlink.is_some() { gap + size } else { 0. };
                let text_width = (width - marker_width - gap - backlink_width).max(1.);
                let lines = estimated_text_lines_for_media(text, media, size, text_width);
                top_gap
                    + estimated_marker_row_height(
                        lines,
                        line_height,
                        self.estimated_media_span(text, media, text_width, size, line_height),
                    )
            }
            RowKind::Media(media) => {
                top_gap + self.estimated_media_height(media, width, line_height)
            }
        }
    }

    /// Height contribution of media beyond the row's plain text line count.
    ///
    /// `render_rich_with_inline_media` lays text segments and media out as
    /// wrapping flex children. Text segments size to their max-content width,
    /// so they consume part of the flex line before the next media box is
    /// placed, and a text segment that does not fit beside the preceding boxes
    /// wraps to a fresh flex line. The full flex-row height is modelled by
    /// [`Self::estimated_rich_flex_height`]; this method subtracts the text
    /// lines the caller already charges separately.
    fn estimated_media_span(
        &self,
        text: &RichText,
        media: &[MediaSpec],
        width: f32,
        font_size: f32,
        line_height: f32,
    ) -> f32 {
        // Without inline media there is no flex row to pack: block media paint
        // below the prose, so their heights add independently of the text
        // wrapping. The common plain-prose case has no media at all and returns
        // zero without any text scan.
        if !media
            .iter()
            .any(|media| media.placement == MediaPlacement::Inline)
        {
            return media
                .iter()
                .filter(|media| media.placement != MediaPlacement::Inline)
                .map(|media| self.estimated_media_height(media, width.max(1.), line_height))
                .sum();
        }
        let flex = self.estimated_rich_flex_height(text, media, font_size, width, line_height);
        let text_lines = estimated_text_lines_for_media(text, media, font_size, width);
        (flex - text_lines * line_height).max(0.)
    }

    /// Painted height of a wrapping text-plus-media row, packing text runs and
    /// media boxes as the renderer's flex items.
    ///
    /// The renderer splits text at every inline media offset, so text before,
    /// between, and after media boxes are separate max-content flex items. A
    /// run that does not fit beside the previous item wraps to a new line, and
    /// a run wider than the row shrinks to the row width and wraps internally.
    /// Block media paint after the flex row. This matches table cells and is
    /// also the correct model for headings, lists, footnotes, and paragraphs;
    /// summing the concatenated text line count with media widths alone missed
    /// runs pushed onto their own flex line.
    fn estimated_rich_flex_height(
        &self,
        text: &RichText,
        media: &[MediaSpec],
        font_size: f32,
        width: f32,
        line_height: f32,
    ) -> f32 {
        let width = width.max(1.);
        // Block media never join the wrapping row, so without inline media the
        // painted height is just the wrapped prose plus the independently
        // stacked block media. Skip the greedy flex packing pass (and its
        // repeated text scans) for this common case.
        if !media
            .iter()
            .any(|media| media.placement == MediaPlacement::Inline)
        {
            let text_height = if text.text.is_empty() {
                0.
            } else {
                estimated_rich_wrapped_lines(text, font_size, width) * line_height
            };
            let block_height = media
                .iter()
                .filter(|media| media.placement != MediaPlacement::Inline)
                .map(|media| self.estimated_media_height(media, width, line_height))
                .sum::<f32>();
            return text_height + block_height;
        }
        #[cfg(test)]
        FLEX_PACK_RUNS.with(|runs| runs.set(runs.get() + 1));
        let text_len = text.text.len();
        let mut total = 0.;
        let mut line = FlexLine::default();
        let mut cursor = 0usize;
        // The renderer builds the wrapping row from inline media only and
        // appends block media afterwards, so block offsets never split text
        // runs and their heights come after the flex row.
        for media in media
            .iter()
            .filter(|media| media.placement == MediaPlacement::Inline)
        {
            let offset = media.offset.min(text_len);
            let segment_start = cursor.min(offset);
            if segment_start < offset {
                let segment = &text.text[segment_start..offset];
                let base = estimated_text_max_width_in(
                    segment,
                    segment_start,
                    &text.code_ranges,
                    font_size,
                );
                let height = estimated_wrapped_lines_in(
                    segment,
                    segment_start,
                    &text.code_ranges,
                    font_size,
                    width,
                ) * line_height;
                line.place(width, base, height, &mut total);
            }
            cursor = offset.max(segment_start);
            let base = self
                .media_display_size_for_row(media, width)
                .map(|(display_width, _)| display_width)
                .unwrap_or(width);
            let height = self.estimated_media_height(media, width, line_height);
            line.place(width, base, height, &mut total);
        }
        if cursor < text_len {
            let segment = &text.text[cursor..];
            let base = estimated_text_max_width_in(segment, cursor, &text.code_ranges, font_size);
            let height =
                estimated_wrapped_lines_in(segment, cursor, &text.code_ranges, font_size, width)
                    * line_height;
            line.place(width, base, height, &mut total);
        }
        line.finish(&mut total);
        for media in media
            .iter()
            .filter(|media| media.placement != MediaPlacement::Inline)
        {
            total += self.estimated_media_height(media, width, line_height);
        }
        total
    }

    /// Inline media wider than half the row cannot share a flex line with
    /// meaningful text (or another wide media), so it adds a full line. An
    /// unresolved footprint has no width bound to prove overlap, so it is
    /// treated conservatively as its own line.
    #[cfg(test)]
    fn inline_media_occupies_own_line(&self, media: &MediaSpec, row_width: f32) -> bool {
        match self.media_display_size_for_row(media, row_width) {
            Some((width, _)) => width > row_width * INLINE_MEDIA_SHARE_LIMIT,
            None => true,
        }
    }

    /// Display height of one media block, using a previously decoded intrinsic
    /// size when available and a generous kind-specific bound otherwise.
    fn estimated_media_height(&self, media: &MediaSpec, row_width: f32, line_height: f32) -> f32 {
        let inline = media.placement == MediaPlacement::Inline;
        let display = self
            .media_display_height(media, row_width)
            .unwrap_or(match media.kind {
                MediaKind::Math => {
                    if inline {
                        self.font_size * media_geometry::INLINE_MATH_HEIGHT_EM
                    } else {
                        media_geometry::MATH_MAX_HEIGHT
                    }
                }
                MediaKind::Mermaid => media_geometry::MERMAID_MAX_HEIGHT,
                MediaKind::PlantUml | MediaKind::Markmap => media_geometry::DIAGRAM_MAX_HEIGHT,
                MediaKind::Image => prose::BLOCK_IMAGE_MAX_HEIGHT,
            });
        if inline {
            return display.max(line_height);
        }
        let caption =
            media_geometry::caption_height(media.caption.as_deref().unwrap_or_default(), row_width);
        let diagram_padding = if media.kind.is_diagram() {
            MEDIA_DIAGRAM_PADDING
        } else {
            0.
        };
        display + MEDIA_BLOCK_MARGIN + diagram_padding + caption
    }

    fn media_display_height(&self, media: &MediaSpec, row_width: f32) -> Option<f32> {
        self.media_display_size_for_row(media, row_width)
            .map(|(_, height)| height.max(1.))
    }

    /// Painted display size of one media block for the current reader layout.
    /// Mirrors the `media_display_size` call in `render_media` so estimates can
    /// reuse the exact width/height a decoded footprint produces.
    fn media_display_size_for_row(&self, media: &MediaSpec, row_width: f32) -> Option<(f32, f32)> {
        let identity = MediaIdentity {
            kind: media.kind,
            source: media.source.clone(),
            document_path: self.document_path.clone(),
        };
        let intrinsic = self.media.footprints.get(&identity)?;
        let media_width =
            if media.placement != MediaPlacement::Inline && media.kind == MediaKind::Image {
                row_width
            } else {
                self.content_width
            };
        Some(media_display_size(
            media.kind,
            IntrinsicMediaSize {
                width: intrinsic.width,
                height: intrinsic.height,
                pixel_scale: intrinsic.pixel_scale,
            },
            media_width,
            self.font_size,
            media.placement,
            media.width,
        ))
    }

    fn estimated_table_height(
        &self,
        cells: &[RichText],
        cell_media: &[Vec<MediaSpec>],
        metrics: &TableMetrics,
        header: bool,
        last: bool,
        available: f32,
    ) -> f32 {
        let layout = metrics.resolve(self.font_size, available);
        // The painted line height uses the body font size, not the smaller
        // table font, so use it as the conservative row unit.
        let line = self.font_size * prose::TABLE_LINE_RATIO;
        let table_size = prose::table_font_size(self.font_size);
        let columns = layout.widths.len().max(cells.len()).max(1);
        let empty = RichText::default();
        // An all-empty row paints only cell padding and borders. Every non-zero
        // value here would add a phantom text line to such rows.
        let mut content_height: f32 = 0.;
        for column in 0..columns {
            let cell = cells.get(column).unwrap_or(&empty);
            let column_width = layout
                .widths
                .get(column)
                .copied()
                .unwrap_or(available / columns as f32);
            let cell_width = media_geometry::table_cell_content_width(column_width);
            let media = cell_media.get(column).map_or(&[][..], Vec::as_slice);
            // Cell media always renders inline in the same flex-wrap row as the
            // text (rich_from_cell forces `MediaPlacement::Inline`), so pack
            // text runs and media boxes as flex items exactly as the renderer
            // does. A text run between two boxes is its own item; a wide box
            // pushed onto a later flex line also pushes the trailing run onto
            // another line, which the previous text-lines + media-span sum
            // missed.
            content_height = content_height
                .max(self.estimated_cell_flex_height(cell, media, table_size, cell_width, line));
        }
        content_height
            + 2. * prose::TABLE_CELL_Y
            + TABLE_BORDER
            + if header { TABLE_HEADER_MARGIN } else { 0. }
            + if last { TABLE_LAST_MARGIN } else { 0. }
    }

    /// Painted content height of one table cell, using the same greedy
    /// flex-wrap model as [`Self::estimated_media_span`] but packing text runs
    /// as flex items too.
    ///
    /// The renderer splits a cell at every inline media offset, so text before,
    /// between, and after media boxes are separate max-content flex items. A
    /// text run that does not fit beside the previous box wraps to a new line.
    /// When a media box is wider than the cell it occupies a whole line, which
    /// pushes the trailing run onto yet another line. Summing the concatenated
    /// text line count and the media spans missed that trailing/preceding text
    /// line and let the virtual list end above the painted bottom.
    fn estimated_cell_flex_height(
        &self,
        text: &RichText,
        media: &[MediaSpec],
        font_size: f32,
        width: f32,
        line_height: f32,
    ) -> f32 {
        if media.is_empty() {
            // An empty cell paints no text row: a block image renders on its
            // own, and an inline image is the only child of the flex row.
            return if text.text.is_empty() {
                0.
            } else {
                estimated_text_lines_for_media(text, media, font_size, width) * line_height
            };
        }
        self.estimated_rich_flex_height(text, media, font_size, width, line_height)
    }

    fn code_line_height(&self) -> f32 {
        self.font_size * crate::editor::LINE_HEIGHT_RATIO
    }

    fn jump_to_row(&mut self, row: usize, cx: &mut Context<Self>) {
        self.reveal_row(row);
        self.anchor_row = Some(row);
        cx.notify();
    }

    /// Consume the pending ↩ focus request once its handle has been painted.
    /// Called from `on_children_prepainted`, where `Window` is available and
    /// the virtualized row has produced its focus handle. The request expires
    /// after a bounded number of frames.
    fn take_painted_footnote_back_focus(&mut self) -> Option<gpui::FocusHandle> {
        let (row, frames_left) = self.pending_footnote_back_focus?;
        if let Some(handle) = self.footnote_back_focus_handles.get(&row).cloned() {
            self.pending_footnote_back_focus = None;
            return Some(handle);
        }
        self.pending_footnote_back_focus =
            frames_left.checked_sub(1).map(|remaining| (row, remaining));
        None
    }

    /// Consume the pending link focus request once the target row has painted.
    /// Resolves the link's painted key through `link_focus_targets`, which is
    /// keyed by the destination row and keeps the per-segment element ids used
    /// when inline media split a rich text row.
    fn take_painted_link_focus(&mut self) -> Option<gpui::FocusHandle> {
        let (row, target, frames_left) = self.pending_link_focus.as_ref()?;
        if let Some(key) = self
            .link_focus_targets
            .get(&(*row, target.clone()))
            .and_then(|keys| keys.first())
        {
            let handle = self.link_focus_handles.get(key).cloned();
            self.pending_link_focus = None;
            return handle;
        }
        self.pending_link_focus = frames_left
            .checked_sub(1)
            .map(|remaining| (*row, target.clone(), remaining));
        None
    }

    /// Consume the fallback request that focuses a row container when the ↩
    /// destination row has no locatable reference link to highlight.
    fn take_painted_row_focus(&mut self) -> Option<gpui::FocusHandle> {
        let (row, frames_left) = self.pending_row_focus?;
        if let Some(handle) = self.row_focus_handles.get(&row).cloned() {
            self.pending_row_focus = None;
            return Some(handle);
        }
        self.pending_row_focus = frames_left.checked_sub(1).map(|left| (row, left));
        None
    }

    fn reveal_row(&mut self, row: usize) {
        // An explicit navigation supersedes any programmatic anchor still
        // waiting for the next layout. Without this, `reconcile_pending_anchor`
        // could scroll back to the previous link/find/outline target.
        self.pending_anchor = None;
        // Any previous focus request belongs to navigation that already
        // happened; `activate_link` re-arms the destination-specific request.
        self.pending_footnote_back_focus = None;
        self.pending_link_focus = None;
        self.pending_row_focus = None;
        // Explicit navigation into a collapsed disclosure opens its ancestors
        // so the jump target is actually painted.
        let hidden_by = self
            .rows
            .get(row)
            .map(|entry| entry.hidden_by.clone())
            .unwrap_or_default();
        let mut opened = Vec::new();
        for id in hidden_by {
            if !self.details_is_open(id) {
                self.details_state.insert(id, true);
                opened.push(id);
            }
        }
        for id in opened {
            // The newly visible body previously contributed zero height. Update
            // only that range instead of re-estimating the whole document and
            // resetting the list (which discards every measured height).
            self.remeasure_details(id);
            self.refresh_details_estimates(id);
        }
        self.list.scroll_to(gpui::ListOffset {
            item_ix: row,
            offset_in_item: px(0.),
        });
        // Navigation changes the semantic top immediately, before the next
        // layout. Record it so a deferred resize-estimate pass restores the
        // new location instead of scrolling back to the pre-navigation top.
        if let Some(entry) = self.rows.get(row) {
            self.last_anchor = Some(row_anchor(entry, 0.));
        }
    }

    /// Target string of the link in `row` that points back at `anchor`, if any.
    /// Footnote references are stored in the anchor map as `footnote-ref-*`
    /// while their own link target is `footnote-*`, so both spellings map to
    /// the same reference.
    fn anchor_link_target(&self, row: usize, anchor: &str) -> Option<String> {
        let entry = self.rows.get(row)?;
        let target = anchor_id(anchor);
        let footnote_label = target.strip_prefix("footnote-ref-");
        let find = |text: &RichText| {
            text.links.iter().find_map(|link| {
                let is_footnote_reference = link.kind == ReaderTargetKind::Footnote
                    && footnote_label
                        .is_some_and(|label| link.target == format!("footnote-{label}"));
                (is_footnote_reference || anchor_id(&link.target) == target)
                    .then(|| link.target.clone())
            })
        };
        match &entry.kind {
            RowKind::Heading { text, .. }
            | RowKind::Paragraph { text, .. }
            | RowKind::DetailsSummary { text, .. }
            | RowKind::List { text, .. }
            | RowKind::Footnote { text, .. } => find(text),
            // A reference can live in any table cell, including a header. The
            // destination row is the whole table row, so search every cell.
            RowKind::TableHeader { cells, .. } | RowKind::TableRow { cells, .. } => {
                cells.iter().find_map(find)
            }
            RowKind::Code { .. } | RowKind::Rule | RowKind::Media(_) => None,
        }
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
            //
            // Focus follows the jump, but only for links that move it between
            // a reference and its definition:
            // - a footnote reference lands on the definition's ↩ backlink;
            // - the ↩ backlink lands on the reference link in the body.
            let destination = self
                .anchors
                .get(anchor_id(&link.target).as_ref())
                .and_then(|target| target.row);
            match link.kind {
                ReaderTargetKind::Footnote => {
                    self.pending_footnote_back_focus = destination
                        .filter(|row| {
                            self.rows.get(*row).is_some_and(|entry| {
                                matches!(
                                    entry.kind,
                                    RowKind::Footnote {
                                        backlink: Some(_),
                                        ..
                                    }
                                )
                            })
                        })
                        .map(|row| (row, PENDING_ANCHOR_FRAMES));
                }
                ReaderTargetKind::Anchor => {
                    if let Some(row) = destination {
                        match self.anchor_link_target(row, &link.target) {
                            Some(target) => {
                                self.pending_link_focus =
                                    Some((row, target, PENDING_ANCHOR_FRAMES));
                            }
                            // A footnote backlink whose reference row is
                            // painted but whose link could not be identified
                            // still moves focus to that row instead of
                            // stranding it on the ↩.
                            None if anchor_id(&link.target).starts_with("footnote-ref-") => {
                                self.pending_row_focus = Some((row, PENDING_ANCHOR_FRAMES));
                            }
                            None => {}
                        }
                    }
                }
                _ => {}
            }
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
            .then(|| self.row_a11y_spec(&row))
            .flatten();
        // A `<details>` summary paints its own Button header inside the row;
        // giving the frame the same role would duplicate that node.
        let frame_a11y = a11y
            .as_ref()
            .filter(|_| !matches!(row.kind, RowKind::DetailsSummary { .. }));
        // Keep centering on the outer frame. A concrete left margin on this
        // element replaces `mx_auto`'s left margin and pins nested rows to the
        // viewport edge instead of the content column.
        let mut frame = div()
            .id(SharedString::from(format!("reader-content-{index}")))
            .w_full()
            .min_w_0()
            .max_w(px(self.content_width))
            .mx_auto();
        // A ↩ backlink normally focuses the painted reference link. When that
        // link cannot be located the row container itself receives focus, so
        // it needs a tracked handle. Create the handle lazily and keep it for
        // the lifetime of this row projection.
        let row_focus_handle = self.row_focus_handles.get(&index).cloned().or_else(|| {
            self.pending_row_focus
                .is_some_and(|(row, _)| row == index)
                .then(|| {
                    let handle = cx.focus_handle();
                    self.row_focus_handles.insert(index, handle.clone());
                    handle
                })
        });
        if let Some(handle) = row_focus_handle.as_ref() {
            frame = frame.track_focus(handle);
        }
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
        if let Some(a11y) = frame_a11y {
            frame = frame.role(a11y.role).aria_label(a11y.label.clone());
            if let Some(level) = a11y.level {
                frame = frame.aria_level(level);
            }
            if let Some(row_index) = a11y.row_index {
                frame = frame.aria_row_index(row_index);
            }
            if let Some(row_count) = a11y.row_count {
                frame = frame.aria_row_count(row_count);
            }
            if let Some(column_count) = a11y.column_count {
                frame = frame.aria_column_count(column_count);
            }
            if let Some(description) = a11y.description.as_deref() {
                frame = frame.aria_description(SharedString::from(description));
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
                    body = body.child(self.render_rich(
                        RichRow {
                            row: index,
                            id: &id_prefix,
                            rich: text,
                            checked: false,
                        },
                        window,
                        cx,
                        palette,
                    ));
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
                    let toggle = heading_fold_a11y_toggle(folded, &text.text);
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
                            .role(toggle.role)
                            .aria_label(SharedString::from(toggle.label))
                            .aria_description(toggle.description.unwrap_or_default())
                            .aria_expanded(toggle.expanded.unwrap_or(!folded))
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
                    inner = inner.child(self.render_rich(
                        RichRow {
                            row: index,
                            id: &id_prefix,
                            rich: text,
                            checked: false,
                        },
                        window,
                        cx,
                        palette,
                    ));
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
                    body = body.child(self.render_rich(
                        RichRow {
                            row: index,
                            id: &id_prefix,
                            rich: text,
                            checked: false,
                        },
                        window,
                        cx,
                        palette,
                    ));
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
                let toggle = details_summary_a11y_toggle(open, &text.text);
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
                    .role(toggle.role)
                    .aria_label(SharedString::from(toggle.label))
                    .aria_description(toggle.description.unwrap_or_default())
                    .aria_expanded(toggle.expanded.unwrap_or(open))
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
                let marker_width = list_marker_width(marker, body_size);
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
                        .aria_label(SharedString::from(task_checkbox_accessibility_label(
                            &text.text,
                        )))
                        .aria_toggled(task_checkbox_toggled(task.checked))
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
                    body = body.child(self.render_rich(
                        RichRow {
                            row: index,
                            id: &id_prefix,
                            rich: text,
                            checked,
                        },
                        window,
                        cx,
                        palette,
                    ));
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
                ..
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
                let display = crate::rendering::text_metrics::code_display_text(text);
                let styles = highlights
                    .iter()
                    .filter_map(|span| {
                        let end = span.range.end.min(display.len());
                        if span.range.start >= end {
                            return None;
                        }
                        let highlight = HighlightStyle {
                            color: Some(syntax_token_color(span.kind, palette.dark)),
                            font_style: (span.kind == TokenKind::Comment)
                                .then_some(FontStyle::Italic),
                            ..Default::default()
                        };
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
                let inline_media = media
                    .iter()
                    .enumerate()
                    .filter(|(_, media)| media.placement == MediaPlacement::Inline)
                    .collect::<Vec<_>>();
                if inline_media.is_empty() {
                    if !text.text.is_empty() {
                        body = body.child(self.render_rich(
                            RichRow {
                                row: index,
                                id: &id_prefix,
                                rich: text,
                                checked: false,
                            },
                            window,
                            cx,
                            palette,
                        ));
                    }
                } else {
                    // Inline media must paint inside the definition sentence,
                    // matching the flex-line model in `estimated_media_span`.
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
                line = line.child(body);
                if let Some(target) = backlink.clone() {
                    let link = LinkSpan {
                        range: 0..0,
                        target,
                        kind: ReaderTargetKind::Anchor,
                        local: true,
                        line: row.source_line,
                    };
                    let key_link = link.clone();
                    let accessible_link = link.clone();
                    let focus_handle = self
                        .footnote_back_focus_handles
                        .entry(index)
                        .or_insert_with(|| cx.focus_handle().tab_stop(true))
                        .clone();
                    self.visible_footnote_back_rows.insert(index);
                    let backlink_a11y = footnote_backlink_a11y_spec();
                    let reader = cx.entity().downgrade();
                    let accessible_reader = reader.clone();
                    line = line.child(
                        div()
                            .id(SharedString::from(format!("reader-footnote-back-{index}")))
                            .flex_none()
                            .cursor_pointer()
                            .focusable()
                            .tab_stop(true)
                            .track_focus(&focus_handle)
                            .focus_visible(|style| style.border_1().border_color(palette.accent))
                            .role(Role::Link)
                            .aria_label(SharedString::from(backlink_a11y.label))
                            .text_color(palette.link)
                            .child("↩")
                            .on_click(move |_, window, cx: &mut App| {
                                let link = link.clone();
                                reader
                                    .update(cx, |this, cx| {
                                        this.activate_link(display_revision, &link, window, cx)
                                    })
                                    .ok();
                            })
                            .on_key_down(cx.listener(
                                move |this, event: &gpui::KeyDownEvent, window, cx| {
                                    if !is_keyboard_activation(event) {
                                        return;
                                    }
                                    this.activate_link(display_revision, &key_link, window, cx);
                                    window.prevent_default();
                                    cx.stop_propagation();
                                },
                            ))
                            .on_a11y_action(AccessibleAction::Click, move |_, window, cx| {
                                accessible_reader
                                    .update(cx, |this, cx| {
                                        this.activate_link(
                                            display_revision,
                                            &accessible_link,
                                            window,
                                            cx,
                                        )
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
        row: RichRow<'_>,
        window: &mut Window,
        cx: &mut Context<Self>,
        palette: DocumentPalette,
    ) -> AnyElement {
        let RichRow {
            row,
            id,
            rich,
            checked,
        } = row;
        self.render_rich_highlighted(
            row,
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
        row: usize,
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
            .map(|(index, link)| {
                let key = (id.to_owned(), index);
                self.visible_link_focus_keys.insert(key.clone());
                // Remember which painted flex segment owns each target on this
                // row so a focus request can be resolved after layout.
                self.link_focus_targets
                    .entry((row, link.target.clone()))
                    .or_default()
                    .push(key.clone());
                self.link_focus_handles
                    .entry(key)
                    .or_insert_with(|| cx.focus_handle().tab_stop(true))
                    .clone()
            })
            .collect::<Vec<_>>();
        let mut highlights = rich.highlights_for(palette, checked);
        if (!rich.highlights.is_empty() || search_range.is_some())
            && let Some((link, _)) = rich
                .links
                .iter()
                .zip(&link_focus_handles)
                .find(|(_, handle)| handle.is_focused(window))
        {
            let focus_style = HighlightStyle {
                color: Some(palette.accent),
                font_weight: Some(FontWeight::BOLD),
                underline: Some(UnderlineStyle {
                    thickness: px(1.),
                    color: Some(palette.accent),
                    wavy: false,
                }),
                ..Default::default()
            };
            highlights.push((link.range.clone(), focus_style));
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
            let child_spec = link_a11y_child_spec(rich, link);
            let reader = cx.entity().downgrade();
            let focus_handle = link_focus_handles[index].clone();
            wrapper = wrapper.child(
                div()
                    .id(SharedString::from(format!("{id}-a11y-link-{index}")))
                    .accessibility_id(SharedString::from(format!("reader-a11y-link-{id}-{index}")))
                    .role(child_spec.role)
                    .aria_label(child_spec.label)
                    .aria_description(child_spec.description.unwrap_or_default())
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
                        row_index,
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
                        row_index,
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
        let (table_row_index, table_row_count) = self.table_position(row_index);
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
                    .role(table_cell_accessibility_role(header))
                    .aria_label(normalize_accessibility_text(&cell.text))
                    .aria_column_index(column)
                    .aria_column_count(columns)
                    .aria_row_index(table_row_index)
                    .aria_row_count(table_row_count);
            }
            if header {
                cell_div = cell_div.font_weight(FontWeight::BOLD);
            }
            let cell_id = format!("{id}-{column}");
            let media = cell_media.get(column).map_or(&[][..], Vec::as_slice);
            if media.is_empty() {
                cell_div = cell_div.child(self.render_rich(
                    RichRow {
                        row: row_index,
                        id: &cell_id,
                        rich: cell,
                        checked: false,
                    },
                    window,
                    cx,
                    palette,
                ));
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
        let media_a11y = media_a11y_child_spec(media);
        let ids = MediaElementIds::new(row, media_index);
        let mut wrapper = if inline {
            div()
                .id(ids.wrapper.clone())
                .debug_selector({
                    let selector = format!("reader-media-slot-{row}-{media_index}");
                    move || selector
                })
                .flex_none()
                .min_w_0()
        } else {
            div().id(ids.wrapper.clone()).w_full().my_2()
        };
        if a11y_active {
            wrapper = wrapper
                .accessibility_id(ids.accessibility.clone())
                .role(media_a11y.role)
                .aria_label(media_a11y.label.clone());
        }
        let mut a11y_description = media_a11y.description.unwrap_or_default();
        match slot {
            MediaSlot::Ready(decoded) => {
                let (width, height) = media_display_size(
                    media.kind,
                    IntrinsicMediaSize {
                        width: decoded.width,
                        height: decoded.height,
                        pixel_scale: decoded.pixel_scale,
                    },
                    media_width,
                    self.font_size,
                    media.placement,
                    media.width,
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
                        IntrinsicMediaSize {
                            width: intrinsic.width,
                            height: intrinsic.height,
                            pixel_scale: intrinsic.pixel_scale,
                        },
                        media_width,
                        self.font_size,
                        media.placement,
                        media.width,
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
                        IntrinsicMediaSize {
                            width: intrinsic.width,
                            height: intrinsic.height,
                            pixel_scale: intrinsic.pixel_scale,
                        },
                        media_width,
                        self.font_size,
                        media.placement,
                        media.width,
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
                    .text_size(px(MEDIA_CAPTION_FONT_SIZE))
                    .line_height(px(MEDIA_CAPTION_LINE))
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
                    crate::editor::icon::paint_filled_disclosure(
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
        // A deferred estimate pass is applied here, before the list is built
        // for this frame. Resetting the list in `on_children_prepainted`
        // (after layout) would discard the rows just measured and leave the
        // next frame without bounds for hit-testing.
        if let Some(anchor) = self.apply_deferred_estimates.take() {
            self.invalidate_measurements(anchor);
        }
        // The list materializes rows after render builds its root element, so
        // keep one prior visible/overdraw window until this pass repopulates it.
        self.link_focus_targets.clear();
        let visible_link_focus_keys = &self.visible_link_focus_keys;
        self.link_focus_handles.retain(|key, handle| {
            visible_link_focus_keys.contains(key) || handle.is_focused(window)
        });
        self.visible_link_focus_keys.clear();
        let visible_footnote_back_rows = &self.visible_footnote_back_rows;
        self.footnote_back_focus_handles.retain(|row, handle| {
            visible_footnote_back_rows.contains(row) || handle.is_focused(window)
        });
        self.visible_footnote_back_rows.clear();
        let palette = DocumentPalette::for_window(window);
        let processor = cx.processor(|this, index, window, cx| this.render_row(index, window, cx));
        let reader = cx.entity().downgrade();
        let state = self.list.clone();
        let end_padding = READING_END_PADDING.min(self.viewport_height * 0.12);
        div()
            .on_children_prepainted(move |bounds, window, cx| {
                // A footnote reference jump must land keyboard focus on the ↩
                // backlink of the definition it reached. The virtualized row
                // only creates that handle while painting, so resolve it here
                // and consume the request once.
                let link_focus = reader
                    .update(cx, |reader, _| reader.take_painted_link_focus())
                    .ok()
                    .flatten();
                if let Some(handle) = link_focus {
                    window.focus(&handle, cx);
                }
                let row_focus = reader
                    .update(cx, |reader, _| reader.take_painted_row_focus())
                    .ok()
                    .flatten();
                if let Some(handle) = row_focus {
                    window.focus(&handle, cx);
                }
                let back_focus = reader
                    .update(cx, |reader, _| reader.take_painted_footnote_back_focus())
                    .ok()
                    .flatten();
                if let Some(handle) = back_focus {
                    window.focus(&handle, cx);
                }
                if let Some(bounds) = bounds.first() {
                    let width = f32::from(bounds.size.width);
                    let height = f32::from(bounds.size.height);
                    let _ = reader.update(cx, |reader, cx| {
                        let mut changed = false;
                        if (reader.viewport_width - width).abs() > 0.5 {
                            // Column width invalidates every lazy estimate and
                            // measured hint. The list has already reflowed at the
                            // new width by the time children are prepainted, so
                            // use the snapshot recorded on the previous frame
                            // rather than reading a drifted fraction now. The
                            // full-document estimate pass is deferred so a
                            // resize drag does not rescan every row per frame.
                            let anchor = reader.last_anchor.or_else(|| reader.anchor_snapshot());
                            reader.viewport_width = width;
                            reader.invalidate_measurements_deferred(anchor);
                            changed = true;
                        } else if reader.defer_estimate_frames > 0 {
                            reader.defer_estimate_frames -= 1;
                            // Keep painting until the countdown completes so an
                            // idle window still runs the deferred pass.
                            changed = true;
                            if reader.defer_estimate_frames == 0 {
                                // The width has been stable for several frames:
                                // the drag settled, so pay the O(document)
                                // estimate pass once. Any navigation or direct
                                // list scroll since the width change is already
                                // reflected in the current list anchor. Apply it
                                // at the start of the next render so the reset
                                // rows are measured in that same frame.
                                let anchor = reader.anchor_snapshot().or(reader.last_anchor);
                                reader.apply_deferred_estimates = Some(anchor);
                            }
                        }
                        if (height - reader.viewport_height).abs() > 0.5 {
                            reader.viewport_height = height;
                            changed = true;
                        }
                        // Layout has now replaced pending estimates with real
                        // measurements. Correct the anchor for a bounded number
                        // of frames so a lazily measured tall row lands at the
                        // requested intra-row fraction.
                        if reader.reconcile_pending_anchor() {
                            changed = true;
                        }
                        reader.last_anchor = reader.anchor_snapshot();
                        if changed {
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
                "阅读视图；任务复选框可编辑，仅包含当前可见的内容。",
                "Reading view; task checkboxes are editable; only currently visible content is included."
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
        crate::editor::prose::TABLE_CELL_Y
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
    options: FindOptions,
    hits: Vec<ReaderFindHit>,
    active: Option<usize>,
}

#[derive(Clone)]
struct ReaderFindHit {
    row: usize,
    column: Option<usize>,
    range: Range<usize>,
}

impl ReaderFind {
    fn new(query: &str, options: FindOptions, rows: &[Arc<Row>]) -> Self {
        let mut find = Self {
            query: query.to_owned(),
            options,
            ..Default::default()
        };
        if query.is_empty() {
            return find;
        }
        for (row, entry) in rows.iter().enumerate() {
            let mut search = |column, text: &str| {
                find.hits.extend(
                    find_ranges_with_options(text, query, options)
                        .into_iter()
                        .map(|range| ReaderFindHit { row, column, range }),
                );
            };
            match &entry.kind {
                RowKind::Heading { text, .. }
                | RowKind::Paragraph { text, .. }
                | RowKind::List { text, .. }
                | RowKind::Footnote { text, .. }
                | RowKind::DetailsSummary { text, .. } => search(None, &text.text),
                RowKind::Code { text, .. } => search(
                    None,
                    crate::rendering::text_metrics::code_display_text(text),
                ),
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

/// One interactive or media leaf rendered beneath a row or table cell. The
/// production `render_rich`/`render_media` paths and the offline harness both
/// build these from the same helpers, so the synthetic tree cannot drift from
/// the roles and labels real painting publishes.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RowA11yChildSpec {
    role: Role,
    label: String,
    description: Option<String>,
}

/// One cell of an AccessKit table row. Production rendering and the offline
/// accessibility harness both consume this record, so cell indexes cannot
/// drift from what `render_table_row` publishes.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RowA11yCellSpec {
    role: Role,
    label: String,
    column_index: usize,
    column_count: usize,
    row_index: usize,
    row_count: usize,
    /// Link/media leaves painted inside the cell body. Only the offline
    /// harness consumes this aggregation; production renders the leaves while
    /// painting the cell.
    #[cfg(test)]
    children: Vec<RowA11yChildSpec>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RowA11yCheckboxSpec {
    label: String,
    toggled: Toggled,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RowA11yToggleSpec {
    role: Role,
    label: String,
    description: Option<String>,
    expanded: Option<bool>,
}

/// Everything one painted row exposes to assistive technology. This is the
/// single source of truth shared by `render_row`/`render_table_row` and the
/// offscreen harness; the harness must not invent attributes production does
/// not set.
#[derive(Clone, Debug)]
struct RowA11ySpec {
    role: Role,
    label: String,
    level: Option<usize>,
    description: Option<String>,
    row_index: Option<usize>,
    row_count: Option<usize>,
    column_count: Option<usize>,
    cells: Vec<RowA11yCellSpec>,
    checkbox: Option<RowA11yCheckboxSpec>,
    /// Expanded state for a row that is itself an interactive toggle
    /// (`DetailsSummary`). Only the offline harness consumes this.
    #[cfg(test)]
    expanded: Option<bool>,
    /// A fold/disclosure button painted inside the row (heading fold). Both
    /// `render_row` and the offline harness derive its semantics from the same
    /// helper; only the harness attaches it as a child node.
    #[cfg(test)]
    toggle: Option<RowA11yToggleSpec>,
    /// Link/media leaves painted directly under a non-table row. Only the
    /// offline harness consumes this aggregation.
    #[cfg(test)]
    children: Vec<RowA11yChildSpec>,
}

fn task_checkbox_accessibility_label(text: &str) -> String {
    trf!("任务：{text}", "Task: {text}", text = text)
}

fn task_checkbox_toggled(checked: bool) -> Toggled {
    if checked {
        Toggled::True
    } else {
        Toggled::False
    }
}

/// AccessKit role for a rendered media leaf. `render_media` and the offline
/// harness both go through this function so diagram/image/math roles cannot
/// diverge.
fn media_accessibility_role(kind: MediaKind) -> Role {
    match kind {
        MediaKind::Image => Role::Image,
        MediaKind::Math => Role::Math,
        MediaKind::Mermaid | MediaKind::PlantUml | MediaKind::Markmap => Role::Figure,
    }
}

/// Leaf semantics for one link span. Both `render_rich` and the offline harness
/// call this helper, so labels, descriptions and roles stay identical.
fn link_a11y_child_spec(rich: &RichText, link: &LinkSpan) -> RowA11yChildSpec {
    RowA11yChildSpec {
        role: Role::Link,
        label: link_accessibility_name(rich, link),
        description: Some(link_description(link)),
    }
}

/// Leaf semantics for one rendered media element. The base description matches
/// the initial value in `render_media` before a particular slot refines it with
/// loading/failure detail.
fn media_a11y_child_spec(media: &MediaSpec) -> RowA11yChildSpec {
    RowA11yChildSpec {
        role: media_accessibility_role(media.kind),
        label: media_accessibility_name(media),
        description: Some(trf!(
            "来源：{source}",
            "Source: {source}",
            source = media.source
        )),
    }
}

/// Semantics of the heading fold button painted next to every foldable
/// heading. `render_row` sets the live element attributes from this helper and
/// the offline harness attaches the same node.
fn heading_fold_a11y_toggle(folded: bool, text: &str) -> RowA11yToggleSpec {
    RowA11yToggleSpec {
        role: Role::Button,
        label: text.to_owned(),
        description: Some(
            if folded {
                tr!("展开章节", "Expand section")
            } else {
                tr!("收起章节", "Collapse section")
            }
            .to_owned(),
        ),
        expanded: Some(!folded),
    }
}

/// Semantics of the `<details>` summary. Production paints the summary itself
/// as `Role::Button`; the offline harness publishes the same row node.
fn details_summary_a11y_toggle(open: bool, text: &str) -> RowA11yToggleSpec {
    let label = if text.trim().is_empty() {
        if open {
            tr!("收起详情", "Collapse details")
        } else {
            tr!("展开详情", "Expand details")
        }
    } else {
        text
    };
    RowA11yToggleSpec {
        role: Role::Button,
        label: label.to_owned(),
        description: Some(
            tr!(
                "点击展开或收起详情。",
                "Click to expand or collapse details."
            )
            .to_owned(),
        ),
        expanded: Some(open),
    }
}

/// Leaf semantics for the ↩ backlink painted at the end of a footnote
/// definition. Production `render_row` and the offline harness both build this
/// spec, so the Link role and localized name cannot drift.
fn footnote_backlink_a11y_spec() -> RowA11yChildSpec {
    RowA11yChildSpec {
        role: Role::Link,
        label: tr!("返回脚注引用", "Back to footnote reference").to_owned(),
        description: None,
    }
}

/// Every interactive/media leaf painted inside one rich body, in paint order:
/// link overlays first, then inline/block media.
#[cfg(test)]
fn rich_a11y_children(rich: &RichText, media: &[MediaSpec]) -> Vec<RowA11yChildSpec> {
    let mut children = rich
        .links
        .iter()
        .map(|link| link_a11y_child_spec(rich, link))
        .collect::<Vec<_>>();
    children.extend(media.iter().map(media_a11y_child_spec));
    children
}

/// Build the AccessKit semantics for one row from its content plus the live
/// folding/disclosure state, which does not live in `RowKind`.
fn row_accessibility_spec(row: &Row, _folded: bool, details_open: bool) -> Option<RowA11ySpec> {
    // The `<details>` summary is itself the interactive toggle; it has no
    // separate content row node. Production paints those attributes on the
    // summary header and the offline harness publishes the same node and its
    // nested link/media leaves.
    if let RowKind::DetailsSummary {
        text,
        media: _media,
        ..
    } = &row.kind
    {
        let toggle = details_summary_a11y_toggle(details_open, &text.text);
        return Some(RowA11ySpec {
            role: toggle.role,
            label: toggle.label,
            level: None,
            description: toggle.description,
            row_index: None,
            row_count: None,
            column_count: None,
            cells: Vec::new(),
            checkbox: None,
            #[cfg(test)]
            expanded: toggle.expanded,
            #[cfg(test)]
            toggle: None,
            #[cfg(test)]
            children: rich_a11y_children(text, _media),
        });
    }
    let base = row.accessibility()?;
    let mut spec = RowA11ySpec {
        role: base.role,
        label: base.label,
        level: base.level,
        description: None,
        row_index: None,
        row_count: None,
        column_count: None,
        cells: Vec::new(),
        checkbox: None,
        #[cfg(test)]
        expanded: None,
        #[cfg(test)]
        toggle: None,
        #[cfg(test)]
        children: Vec::new(),
    };
    #[cfg(test)]
    if row.foldable_heading
        && let RowKind::Heading { text, .. } = &row.kind
    {
        spec.toggle = Some(heading_fold_a11y_toggle(_folded, &text.text));
    }
    match &row.kind {
        RowKind::TableHeader {
            cells,
            cell_media: _cell_media,
            row_count,
            ..
        } => {
            let (row_index, row_count) = (0, *row_count);
            let column_count = row.table_column_count().unwrap_or(cells.len()).max(1);
            let cell_role = table_cell_accessibility_role(true);
            spec.row_index = Some(row_index);
            spec.row_count = Some(row_count);
            spec.column_count = Some(column_count);
            spec.description = Some(table_row_accessibility_description(row_index, row_count));
            spec.cells = cells
                .iter()
                .enumerate()
                .map(|(column, cell)| RowA11yCellSpec {
                    role: cell_role,
                    label: normalize_accessibility_text(&cell.text),
                    column_index: column,
                    column_count,
                    row_index,
                    row_count,
                    #[cfg(test)]
                    children: rich_a11y_children(
                        cell,
                        _cell_media.get(column).map(Vec::as_slice).unwrap_or(&[]),
                    ),
                })
                .collect();
        }
        RowKind::TableRow {
            cells,
            cell_media: _cell_media,
            row_index,
            row_count,
            ..
        } => {
            let column_count = row.table_column_count().unwrap_or(cells.len()).max(1);
            let cell_role = table_cell_accessibility_role(false);
            spec.row_index = Some(*row_index);
            spec.row_count = Some(*row_count);
            spec.column_count = Some(column_count);
            spec.description = Some(table_row_accessibility_description(*row_index, *row_count));
            spec.cells = cells
                .iter()
                .enumerate()
                .map(|(column, cell)| RowA11yCellSpec {
                    role: cell_role,
                    label: normalize_accessibility_text(&cell.text),
                    column_index: column,
                    column_count,
                    row_index: *row_index,
                    row_count: *row_count,
                    #[cfg(test)]
                    children: rich_a11y_children(
                        cell,
                        _cell_media.get(column).map(Vec::as_slice).unwrap_or(&[]),
                    ),
                })
                .collect();
        }
        RowKind::List {
            text,
            task: Some(task),
            ..
        } => {
            spec.checkbox = Some(RowA11yCheckboxSpec {
                label: task_checkbox_accessibility_label(&text.text),
                toggled: task_checkbox_toggled(task.checked),
            });
        }
        _ => {}
    }
    // Non-table rows paint their rich body (and any inline/block media)
    // directly under the row node; table rows expose leaves under each cell
    // instead. This aggregation is only consumed by the offline harness.
    #[cfg(test)]
    match &row.kind {
        RowKind::Heading { text, media, .. }
        | RowKind::Paragraph { text, media }
        | RowKind::DetailsSummary { text, media, .. }
        | RowKind::List { text, media, .. } => {
            spec.children = rich_a11y_children(text, media);
        }
        RowKind::Footnote {
            text,
            media,
            backlink,
            ..
        } => {
            spec.children = rich_a11y_children(text, media);
            // The ↩ backlink is painted after the body as its own focusable
            // link; the offline tree must expose that same leaf.
            if backlink.is_some() {
                spec.children.push(footnote_backlink_a11y_spec());
            }
        }
        _ => {}
    }
    Some(spec)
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

/// AccessKit table indexes are zero-based. The header is row 0 and the first
/// body row is row 1; `row_count` includes the header row.
fn table_cell_accessibility_role(header: bool) -> Role {
    if header {
        Role::ColumnHeader
    } else {
        Role::Cell
    }
}

/// Spoken table context for a row. Reading has no separate `Role::Table`
/// container (each row is a virtual list item), so the row description carries
/// the "row N of M" semantics that would otherwise come from the table node.
fn table_row_accessibility_description(row_index: usize, row_count: usize) -> String {
    if row_index == 0 {
        trf!(
            "表格表头，共 {rows} 行",
            "Table header, {rows} rows",
            rows = row_count
        )
    } else {
        trf!(
            "表格第 {row} 行，共 {rows} 行",
            "Table row {row} of {rows}",
            row = row_index + 1,
            rows = row_count
        )
    }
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
        /// Zero-based chunk index within the fenced block. Byte-split
        /// fragments of one overlong source line share `source_line`, so this
        /// index identifies the exact fragment a viewport was inside.
        chunk_index: usize,
        /// Total chunks produced for the fenced block.
        chunk_count: usize,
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
        /// Zero-based row index including the header row (header = 0, first
        /// body row = 1). Published directly as AccessKit's `row_index`.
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
                    ..
                },
                Code {
                    language: other_language,
                    text: other,
                    highlights: other_highlights,
                    first: other_first,
                    last: other_last,
                    ..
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

#[derive(Clone, Default)]
struct RichText {
    text: String,
    highlights: Vec<(Range<usize>, HighlightStyle)>,
    code_ranges: Vec<Range<usize>>,
    scripts: Vec<(Range<usize>, Script)>,
    links: Vec<LinkSpan>,
    anchors: Vec<String>,
    footnote_refs: Vec<String>,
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
    /// Bumped whenever an intrinsic footprint appears, changes, or is evicted.
    /// Row estimates depend on these sizes, so the estimate cache keys on it.
    footprint_revision: u64,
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
        self.footprint_revision = self.footprint_revision.wrapping_add(1);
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
        if spec.kind == MediaKind::Image && is_url_like(&spec.source) && !is_https_url(&spec.source)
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
        if self.footprints.get(&identity) != Some(&intrinsic) {
            self.footprint_revision = self.footprint_revision.wrapping_add(1);
        }
        self.footprint_order.retain(|known| known != &identity);
        self.footprint_order.push_back(identity.clone());
        self.footprints.insert(identity, intrinsic);
        while self.footprints.len() > MEDIA_CACHE_ITEMS {
            let Some(oldest) = self.footprint_order.pop_front() else {
                break;
            };
            if self.footprints.remove(&oldest).is_some() {
                self.footprint_revision = self.footprint_revision.wrapping_add(1);
            }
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
            let result = decode_media_guarded(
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
                    reader.sync_media_estimates(&rows);
                    // The resolved media changed the painted box of these rows
                    // regardless of whether the estimate cache was advanced.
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
    let asset = if kind == MediaKind::Image && is_https_url(source) {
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

/// Background decoding entry point. A decoder panic must become a visible
/// per-media error instead of killing the executor task, matching Rich's
/// `media::spawn_job` isolation. Cancellation still happens through the
/// generation check in `finish`, which this wrapper does not touch.
fn decode_media_guarded(
    source: &str,
    kind: MediaKind,
    base_dir: Option<&Path>,
    math_ink: Option<[u8; 3]>,
    diagram_theme: Option<AssetTheme>,
) -> Result<CachedMedia, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        #[cfg(test)]
        if PANIC_NEXT_MEDIA_DECODE.swap(false, Ordering::SeqCst) {
            panic!("injected media decode panic");
        }
        decode_media(source, kind, base_dir, math_ink, diagram_theme)
    }))
    .unwrap_or_else(|_| Err(tr!("媒体渲染器崩溃", "Media renderer crashed").to_owned()))
}

fn decode_asset(
    asset: RenderAsset,
    max_pixels: u64,
    math_ink: Option<[u8; 3]>,
) -> Result<CachedMedia, String> {
    let source_scale = asset.pixel_scale;
    let decoded =
        crate::rendering::image_decode::decode_render_asset(&asset, max_pixels, math_ink)?;
    let (width, height) = (decoded.rgba.width(), decoded.rgba.height());
    let mut rgba = decoded.rgba;
    for pixel in rgba.as_chunks_mut::<4>().0 {
        // GPUI RenderImage uses BGRA bytes.
        pixel.swap(0, 2);
    }
    let frame = image::Frame::new(rgba);
    let image = Arc::new(RenderImage::new(std::iter::once(frame).collect::<Vec<_>>()));
    Ok(CachedMedia {
        image,
        pixel_scale: source_scale * width as f32 / decoded.source_width as f32,
        width: width as f32,
        height: height as f32,
    })
}

fn cached_cost(media: &CachedMedia) -> (usize, u64) {
    let bytes = media.image.as_bytes(0).map(<[u8]>::len).unwrap_or(0);
    let pixels = u64::from(media.width.max(0.) as u32) * u64::from(media.height.max(0.) as u32);
    (bytes, pixels)
}

struct IntrinsicMediaSize {
    width: f32,
    height: f32,
    pixel_scale: f32,
}

fn media_display_size(
    kind: MediaKind,
    intrinsic: IntrinsicMediaSize,
    content_width: f32,
    font_size: f32,
    placement: MediaPlacement,
    width_attr: Option<f32>,
) -> (f32, f32) {
    let IntrinsicMediaSize {
        width,
        height,
        pixel_scale,
    } = intrinsic;
    if width <= 0. || height <= 0. {
        return (240., 80.);
    }
    let inline = placement == MediaPlacement::Inline;
    let base_width = width / pixel_scale.max(0.01);
    let base_height = height / pixel_scale.max(0.01);
    if kind == MediaKind::Image && !inline {
        return media_geometry::block_image_size(
            base_width,
            base_height,
            width_attr,
            content_width,
        );
    }
    let (natural_width, natural_height, max_height) = match kind {
        MediaKind::Math => {
            // RaTeX builds a 32 px formula and resvg normally rasterizes it at
            // 2x. Divide that raster back to CSS pixels, then scale the glyphs
            // to the Reader's body font. Short formulas therefore keep their
            // intrinsic size instead of growing to the paragraph width.
            let ratio = font_size.max(8.) / media_geometry::MATH_EM;
            (
                base_width * ratio,
                base_height * ratio,
                if inline {
                    font_size * media_geometry::INLINE_MATH_HEIGHT_EM
                } else {
                    media_geometry::MATH_MAX_HEIGHT
                },
            )
        }
        MediaKind::Mermaid => (base_width, base_height, media_geometry::MERMAID_MAX_HEIGHT),
        MediaKind::PlantUml | MediaKind::Markmap => {
            (base_width, base_height, media_geometry::DIAGRAM_MAX_HEIGHT)
        }
        MediaKind::Image => (base_width, base_height, prose::BLOCK_IMAGE_MAX_HEIGHT),
    };
    let width_limit = if inline {
        media_geometry::inline_media_width_limit(content_width)
    } else {
        media_geometry::block_media_width(content_width)
    };
    media_geometry::fit_media_box(natural_width, natural_height, width_limit, max_height)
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

#[cfg(test)]
std::thread_local! {
    /// Number of times the greedy flex packing model ran on this test thread.
    /// Rows without inline media must short-circuit before it.
    static FLEX_PACK_RUNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn reset_flex_pack_runs() {
    FLEX_PACK_RUNS.with(|runs| runs.set(0));
}

#[cfg(test)]
fn flex_pack_runs() -> usize {
    FLEX_PACK_RUNS.with(std::cell::Cell::get)
}

/// One open wrapper flex line. Text runs and media boxes accumulate until the
/// next item's max-content width no longer fits, then the line closes at its
/// tallest item.
#[derive(Default)]
struct FlexLine {
    used: f32,
    tallest: f32,
    has_items: bool,
}

impl FlexLine {
    fn place(&mut self, width: f32, base: f32, height: f32, total: &mut f32) {
        if self.has_items && self.used + base > width {
            *total += self.tallest;
            self.used = 0.;
            self.tallest = 0.;
            self.has_items = false;
        }
        // A run or box wider than the row owns the line, so anything after it
        // starts a fresh flex line.
        self.used = (self.used + base).min(width);
        self.tallest = self.tallest.max(height);
        self.has_items = true;
    }

    fn finish(&mut self, total: &mut f32) {
        if self.has_items {
            *total += self.tallest;
        }
    }
}

/// Conservative max-content advance of a text segment in pixels. Inline media
/// flex rows place text segments before wrapping them, so the estimated width
/// decides whether the next media box still fits on the same flex line. Uses
/// the same per-grapheme em model as [`estimated_wrapped_lines`] so the two
/// estimates stay consistent.
fn estimated_text_max_width(text: &str, font_size: f32) -> f32 {
    estimated_text_max_width_in(text, 0, &[], font_size)
}

fn estimated_text_max_width_in(
    text: &str,
    base: usize,
    code_ranges: &[Range<usize>],
    font_size: f32,
) -> f32 {
    crate::rendering::text_metrics::max_line_width(text, base, code_ranges, font_size)
}

/// Conservative visual-line count for proportional text in an unmeasured row.
///
/// `columns` is expressed in ems so a full-width CJK grapheme consumes one
/// column and a typical Latin advance consumes
/// [`BODY_GLYPH_EM`](crate::rendering::text_metrics::BODY_GLYPH_EM). Inline
/// code is charged at
/// [`CODE_GLYPH_EM`](crate::rendering::text_metrics::CODE_GLYPH_EM) per
/// monospace cell, which stays at or above the painted mono advance after
/// [`ESTIMATE_SAFETY`](crate::rendering::text_metrics::ESTIMATE_SAFETY). The
/// safety factor keeps the estimate at or above the shaped result for the
/// fonts Inkling ships with.
#[cfg(test)]
fn estimated_wrapped_lines(text: &str, font_size: f32, width: f32) -> f32 {
    estimated_wrapped_lines_in(text, 0, &[], font_size, width)
}

/// Rich-text variant that applies the monospace model to inline code ranges.
fn estimated_rich_wrapped_lines(text: &RichText, font_size: f32, width: f32) -> f32 {
    estimated_wrapped_lines_in(&text.text, 0, &text.code_ranges, font_size, width)
}

fn estimated_wrapped_lines_in(
    text: &str,
    base: usize,
    code_ranges: &[Range<usize>],
    font_size: f32,
    width: f32,
) -> f32 {
    crate::rendering::text_metrics::wrapped_lines_in(text, base, code_ranges, font_size, width)
}

/// Reading's real estimate, exposed for the cross-view consistency test in
/// `editor::tests`. Production callers use the wrappers above.
#[cfg(test)]
pub(crate) fn estimated_rows_for_test(text: &str, font_size: f32, width: f32) -> f32 {
    estimated_wrapped_lines(text, font_size, width)
}
/// Width reserved for a list marker cell.
///
/// Unordered markers and task boxes stay at the historical 1.15em. Ordered
/// markers grow with their digit count: a fixed 1.4em box overflows on
/// three-digit numbers such as `100.` and paints over the first body glyph.
fn list_marker_width(marker: &str, font_size: f32) -> f32 {
    if marker.ends_with('.') {
        estimated_text_max_width(marker, font_size).max(font_size * 1.4)
    } else {
        font_size * 1.15
    }
}

/// Visual text lines for a row that may paint only block media.
///
/// An empty text run with only block media (a standalone image or display
/// formula) paints no text, so it must not be charged the one-line minimum
/// that [`estimated_wrapped_lines`] applies. Rows with inline media keep the
/// text line because the media shares the flex line with the surrounding
/// prose.
fn estimated_text_lines_for_media(
    text: &RichText,
    media: &[MediaSpec],
    font_size: f32,
    width: f32,
) -> f32 {
    let block_media_only = text.text.is_empty()
        && !media.is_empty()
        && media
            .iter()
            .all(|media| media.placement == MediaPlacement::Block);
    if block_media_only {
        0.
    } else {
        estimated_rich_wrapped_lines(text, font_size, width)
    }
}

/// Height of a row whose marker or fold indicator is a `line_height` flex child.
///
/// List markers, footnote markers, disclosure toggles, and heading fold
/// indicators all occupy their own flex cell. When the body only carries block
/// media and the media box (including its margin) is shorter than that cell,
/// the painted row is still one line high. The generic block-media optimization
/// would otherwise charge the media span alone and let the virtual list end
/// short of the real bottom.
fn estimated_marker_row_height(lines: f32, line_height: f32, media_span: f32) -> f32 {
    if lines <= 0. {
        media_span.max(line_height)
    } else {
        lines * line_height + media_span
    }
}

/// Monospace soft wraps. Every source line is measured independently because
/// `whitespace_normal()` still wraps overlong lines instead of clipping them.
/// The shared metric model keeps Reading at or above the editor's provisional
/// estimate for the same line.
fn estimated_code_lines(text: &str, font_size: f32, width: f32) -> f32 {
    crate::rendering::text_metrics::code_lines(text, font_size, width)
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
    // Rows are sorted by source line and then by row order. An overlong code
    // line is split into several byte chunks that all share one source line,
    // so partition on `<` and prefer the first row that *contains* the line
    // instead of the last row that starts at or before it. Restoring an anchor
    // must land on the beginning of that line, not its final chunk.
    let next = index.partition_point(|(source, _)| *source < line);
    match index.get(next) {
        Some((source, row)) if *source == line => Some(*row),
        _ => Some(index[next.saturating_sub(1)].1),
    }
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
    // Byte chunks of one overlong source line share `source_line` and each
    // consumes exactly one line, so only the chunk index can distinguish them.
    let chunk_index = match &row.kind {
        RowKind::Code {
            chunk_index,
            chunk_count,
            ..
        } if *chunk_count > 1 && lines == 1 => Some(*chunk_index as u32),
        _ => None,
    };
    if lines <= 1 {
        return ReaderViewportAnchor::new(row.source_line, fraction).with_chunk(chunk_index);
    }
    let position = fraction * lines as f32;
    let offset = (position.floor() as usize).min(lines - 1);
    let within = if position >= lines as f32 {
        1.
    } else {
        position - position.floor()
    };
    ReaderViewportAnchor::new(row.source_line.saturating_add(offset), within)
        .with_chunk(chunk_index)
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
    let footnotes = footnotes::footnote_numbers(&document.blocks);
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

struct Flattener<'a> {
    revision: &'a SemanticDocument,
    source: &'a str,
    body_start: usize,
    cursor: usize,
    line_starts: Vec<usize>,
    /// Fenced code byte ranges in the exact source. The flattener never derives
    /// a row line from text inside one of these ranges.
    fenced_code: Vec<Range<usize>>,
    footnote_lines: HashMap<String, usize>,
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
        let fenced_code = fenced_code_ranges(source);
        let footnote_lines = footnote_definition_lines(source, body_start, &line_starts);
        Self {
            revision,
            source,
            body_start,
            cursor: body_start,
            line_starts,
            fenced_code,
            footnote_lines,
            footnotes,
            rows: Vec::new(),
            anchors: HashMap::new(),
            footnote: false,
            details_stack: Vec::new(),
            next_details_id: 0,
        }
    }

    fn line_at(&self, byte: usize) -> usize {
        self.line_starts
            .partition_point(|start| *start <= byte)
            .saturating_sub(1)
    }

    fn line_byte(&self, line: usize) -> usize {
        self.line_starts
            .get(line)
            .copied()
            .unwrap_or(self.source.len())
    }

    /// First line at or after the cursor. A cursor parked at the end of the
    /// previous block still points at that block's line, so move past it.
    fn next_line(&self) -> usize {
        let line = self.line_at(self.cursor);
        if self.line_starts.get(line).copied() == Some(self.cursor) {
            line
        } else {
            line.saturating_add(1)
        }
    }

    fn next_content_line(&self) -> usize {
        let last = self.line_starts.len().saturating_sub(1);
        let mut line = self.next_line().min(last);
        while line < self.line_starts.len()
            && (self.line_is_blank(line) || line_is_footnote_definition(self.stripped_line(line)))
        {
            line += 1;
        }
        line.min(last)
    }

    fn line_is_blank(&self, line: usize) -> bool {
        self.stripped_line(line).trim().is_empty()
    }

    /// Line text with blockquote markers removed, used only for structural
    /// classification.
    fn stripped_line(&self, line: usize) -> &'a str {
        let mut text = self.line_text(line);
        loop {
            text = text.trim_start_matches([' ', '\t']);
            let Some(after) = text.strip_prefix('>') else {
                return text;
            };
            text = after;
        }
    }

    /// End (exclusive) of the block that starts at `start_line`. Paragraphs end
    /// at a blank line or at a line that begins another block. This keeps every
    /// anchor search inside one block instead of scanning the rest of the file.
    fn block_end_line(&self, start_line: usize) -> usize {
        let mut line = start_line.saturating_add(1);
        while line < self.line_starts.len() {
            let raw = self.line_text(line).trim_start_matches([' ', '\t']);
            let text = self.stripped_line(line);
            if text.trim().is_empty()
                || raw.starts_with('>')
                || raw.starts_with('<')
                || line_starts_block(text)
            {
                break;
            }
            line += 1;
        }
        line
    }

    fn line_text(&self, line: usize) -> &'a str {
        let Some(&start) = self.line_starts.get(line) else {
            return "";
        };
        if start > self.source.len() {
            return "";
        }
        let end = match self.line_starts.get(line + 1) {
            Some(&next) => next.saturating_sub(1).max(start),
            None => self.source[start..]
                .find('\n')
                .map(|offset| start + offset)
                .unwrap_or(self.source.len()),
        };
        &self.source[start..end]
    }

    /// Locate `anchor` inside `[start_line, end_line)`, never inside fenced or
    /// inline code. The cursor moves to the match; a miss falls back to the
    /// start of the searched block rather than scanning later blocks.
    fn line_near_in(&mut self, anchor: &str, start_line: usize, end_line: usize) -> usize {
        let last = self.line_starts.len().saturating_sub(1);
        let start_line = start_line.min(last);
        let end_line = end_line
            .max(start_line.saturating_add(1))
            .min(self.line_starts.len());
        let start = self.line_byte(start_line);
        let limit = self.line_byte(end_line);
        let anchor = anchor.trim();
        if anchor.is_empty() || start >= limit {
            self.cursor = start;
            return start_line;
        }
        if let Some(absolute) = self.find_anchor(anchor, start, limit) {
            self.cursor = (absolute + anchor.len()).min(self.source.len());
            self.line_at(absolute)
        } else {
            self.cursor = start;
            start_line
        }
    }

    fn find_anchor(&self, anchor: &str, start: usize, limit: usize) -> Option<usize> {
        let mut at = start;
        for range in &self.fenced_code {
            if range.end <= at {
                continue;
            }
            if range.start >= limit {
                break;
            }
            let gap_end = range.start.min(limit);
            if at < gap_end
                && let Some(found) = self.find_anchor_in_gap(anchor, at, gap_end)
            {
                return Some(found);
            }
            at = at.max(range.end);
            if at >= limit {
                return None;
            }
        }
        self.find_anchor_in_gap(anchor, at, limit)
    }

    fn find_anchor_in_gap(&self, anchor: &str, mut at: usize, end: usize) -> Option<usize> {
        while at < end {
            let relative = self.source[at..end].find(anchor)?;
            let absolute = at + relative;
            if !self.in_inline_code(absolute) {
                return Some(absolute);
            }
            at = (absolute + anchor.len()).max(absolute + 1);
            while at < self.source.len() && !self.source.is_char_boundary(at) {
                at += 1;
            }
        }
        None
    }

    fn in_inline_code(&self, absolute: usize) -> bool {
        let line = self.line_at(absolute);
        let start = self.line_byte(line);
        let end = start + self.line_text(line).len();
        inline_code_ranges(&self.source[start..end])
            .iter()
            .any(|range| start + range.start <= absolute && absolute < start + range.end)
    }

    fn line_from(&mut self, line: usize, anchor: &str) -> usize {
        self.line_near_in(anchor, line, line.saturating_add(1))
    }

    fn line_global(&self, anchor: &str) -> usize {
        let start = self.body_start;
        self.source[start..]
            .find(anchor)
            .map(|relative| self.line_at(start + relative))
            .unwrap_or_else(|| self.line_at(self.cursor))
    }

    fn task_target(&self, line: usize, checked: bool) -> Option<TaskTarget> {
        // A checkbox may only rewrite the source line that is this list item's
        // own task marker. Reject anchor matches that landed on a fenced-code
        // line that happens to contain the same "- [ ]" text.
        let line_start = *self.line_starts.get(line)?;
        if self
            .fenced_code
            .iter()
            .any(|range| range.start <= line_start && line_start < range.end)
        {
            return None;
        }
        let text = self.line_text(line);
        let state = task_state_offset(text)?;
        let current = *text.as_bytes().get(state)?;
        let actual = matches!(current, b'x' | b'X');
        if actual != checked {
            return None;
        }
        Some(TaskTarget {
            offset: line_start.saturating_add(state),
            checked,
        })
    }

    /// Source location of a code block: the first non-empty code line and the
    /// exclusive line after the block (including a closing fence). Deriving the
    /// full extent here prevents later anchor searches from entering the code.
    fn code_block_location(&self, text: &str) -> (usize, usize) {
        let first = self.next_content_line();
        let line_count = code_line_count(text);
        let leading_blank = text
            .split_inclusive('\n')
            .take_while(|line| line.trim().is_empty())
            .count();
        let fenced = fence_opener(self.line_text(first)).is_some();
        if text.is_empty() {
            return (first, first.saturating_add(if fenced { 2 } else { 1 }));
        }
        if fenced {
            let start = first.saturating_add(1);
            let end = start.saturating_add(line_count).saturating_add(1);
            // `split_code` indexes source lines from the first byte of `text`,
            // which is the line immediately after the opening fence. Leading
            // blank lines inside the fence are already part of that text and
            // must not be added here or every Code row shifts down.
            (start, end)
        } else {
            let start = first.saturating_sub(leading_blank);
            (first, start.saturating_add(line_count))
        }
    }

    /// The `<details>` opening block usually keeps its `<summary>` on the next
    /// line. Bound the summary search there so the body blocks that follow keep
    /// their own source lines.
    fn details_summary_end(&self, start_line: usize) -> usize {
        let mut line = start_line;
        let limit = start_line.saturating_add(8);
        while line < self.line_starts.len() && line < limit {
            if self.line_text(line).contains("<summary") {
                return line.saturating_add(1);
            }
            if line > start_line && self.line_is_blank(line) {
                break;
            }
            line += 1;
        }
        start_line.saturating_add(2)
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
                    let start_line = self.next_content_line();
                    let line = self.line_near_in(
                        &plain_inlines(inlines),
                        start_line,
                        start_line.saturating_add(1),
                    );
                    self.cursor = self
                        .cursor
                        .max(self.line_byte(start_line.saturating_add(1)));
                    line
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
                let start_line = self.next_content_line();
                let end_line = self.block_end_line(start_line);
                let image_range = if let [Inline::Image { source_id, .. }] = inlines.as_slice() {
                    self.revision.image_range(*source_id)
                } else {
                    None
                };
                let line = if let Some(range) = image_range.clone() {
                    self.cursor = self.cursor.max(range.end);
                    self.line_at(range.start)
                } else {
                    self.line_near_in(&inline_anchor(inlines), start_line, end_line)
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
                // A standalone image's exact range already ends the block; a
                // textual paragraph may continue onto later source lines.
                if image_range.is_none() {
                    self.cursor = self.cursor.max(self.line_byte(end_line));
                }
            }
            Block::Code { language, text } => {
                let (line, end_line) = self.code_block_location(text);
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
                self.cursor = self.cursor.max(self.line_byte(end_line));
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
                            // AccessKit indexes are zero-based: the header is
                            // row 0, so the first body row is stored as 1.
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
                let line = self.next_content_line();
                self.cursor = self.cursor.max(self.line_byte(line.saturating_add(1)));
                self.push(RowKind::Rule, line, indent, quote_depth, quote_label);
            }
            Block::Footnote { label, blocks } => {
                let canonical = label.to_lowercase();
                let next_number = self.footnotes.len() + 1;
                let number = *self
                    .footnotes
                    .entry(canonical.clone())
                    .or_insert(next_number);
                let target = format!("footnote-ref-{canonical}");
                let backlink = self.anchors.contains_key(&target).then_some(target);
                let definition = format!("[^{label}]:");
                let definition_line = self
                    .footnote_lines
                    .get(&canonical)
                    .copied()
                    .unwrap_or_else(|| self.line_global(&definition));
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
                self.anchors.insert(format!("footnote-{canonical}"), row);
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
                let start_line = self.next_content_line();
                let end_line = self.details_summary_end(start_line);
                let line = self.line_near_in(&anchor, start_line, end_line);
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
        // Every list item starts at the next content line. For task items this
        // is the item's own marker line, so a checkbox can never resolve to a
        // different line that happens to contain the same visible text.
        let start_line = self.next_content_line();
        let end_line = self.block_end_line(start_line);
        if item.blocks.is_empty() {
            let task = item
                .checked
                .and_then(|checked| self.task_target(start_line, checked));
            self.push(
                RowKind::List {
                    marker,
                    text: RichText::default(),
                    media: Vec::new(),
                    checked: item.checked,
                    task,
                },
                start_line,
                indent,
                quote_depth,
                None,
            );
            self.cursor = self
                .cursor
                .max(self.line_byte(start_line.saturating_add(1)));
            return;
        }

        let mut first = true;
        for child in &item.blocks {
            if let Block::Paragraph(inlines) = child
                && first
            {
                let line = match item.checked {
                    Some(_) => start_line,
                    None => self.line_near_in(&inline_anchor(inlines), start_line, end_line),
                };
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
                self.cursor = self.cursor.max(self.line_byte(end_line));
                first = false;
            } else {
                if first {
                    let line = start_line;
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
                    self.cursor = self
                        .cursor
                        .max(self.line_byte(start_line.saturating_add(1)));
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
        let chunks_len = chunks.len();
        let spans = if text.len() <= CODE_HIGHLIGHT_MAX_BYTES {
            highlight_code(language.as_deref(), text)
        } else {
            Vec::new()
        };
        let last = chunks.len().saturating_sub(1);
        let mut offset = 0;
        let mut span_cursor = 0;
        for (chunk_index, chunk) in chunks.into_iter().enumerate() {
            let chunk_len = chunk.text.len();
            let highlights = chunk_highlights(&spans, offset, chunk_len, &mut span_cursor);
            let chunk_line = line.saturating_add(chunk.start_line);
            let chunk_lines = chunk.line_count.max(1);
            self.push_range(
                RowKind::Code {
                    language: language.clone(),
                    text: chunk.text,
                    highlights,
                    chunk_index,
                    chunk_count: chunks_len,
                    first: chunk_index == 0,
                    last: chunk_index == last,
                },
                chunk_line,
                chunk_line.saturating_add(chunk_lines),
                indent,
                quote_depth,
                if chunk_index == 0 { quote_label } else { None },
            );
            offset = offset.saturating_add(chunk_len);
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

struct CodeChunk {
    text: String,
    /// Source-line offset relative to the start of the code block.
    start_line: usize,
    /// Number of source lines consumed by this chunk. A byte-split fragment of
    /// one overlong line still consumes exactly one source line.
    line_count: usize,
}

fn split_code(text: &str) -> Vec<CodeChunk> {
    fn flush(
        chunks: &mut Vec<CodeChunk>,
        current: &mut String,
        start_line: usize,
        lines: &mut usize,
    ) {
        if !current.is_empty() {
            chunks.push(CodeChunk {
                text: std::mem::take(current),
                start_line,
                line_count: (*lines).max(1),
            });
            *lines = 0;
        }
    }

    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut current_start = 0usize;
    let mut lines = 0usize;
    let mut line_index = 0usize;
    for line in text.split_inclusive('\n') {
        if line.len() > CODE_CHUNK_BYTES {
            flush(&mut chunks, &mut current, current_start, &mut lines);
            let mut start = 0;
            for (index, _) in line.char_indices() {
                if index - start >= CODE_CHUNK_BYTES {
                    chunks.push(CodeChunk {
                        text: line[start..index].to_owned(),
                        start_line: line_index,
                        line_count: 1,
                    });
                    start = index;
                }
            }
            if start < line.len() {
                chunks.push(CodeChunk {
                    text: line[start..].to_owned(),
                    start_line: line_index,
                    line_count: 1,
                });
            }
            line_index += 1;
            current_start = line_index;
            continue;
        }
        if lines >= CODE_CHUNK_LINES
            || (!current.is_empty() && current.len() + line.len() > CODE_CHUNK_BYTES)
        {
            flush(&mut chunks, &mut current, current_start, &mut lines);
            current_start = line_index;
        }
        if current.is_empty() {
            current_start = line_index;
        }
        current.push_str(line);
        lines += 1;
        line_index += 1;
    }
    if !current.is_empty() || chunks.is_empty() {
        chunks.push(CodeChunk {
            text: current,
            start_line: current_start,
            line_count: lines.max(1),
        });
    }
    chunks
}

/// Strip the container prefixes that can precede a fence on a source line:
/// indentation, blockquote markers, and an inline list marker.
fn strip_container_prefix(mut rest: &str) -> &str {
    loop {
        rest = rest.trim_start_matches([' ', '\t']);
        if let Some(after) = rest.strip_prefix('>') {
            rest = after;
            continue;
        }
        if let Some(after) = strip_list_marker(rest) {
            rest = after;
            continue;
        }
        return rest;
    }
}

fn strip_list_marker(rest: &str) -> Option<&str> {
    let bytes = rest.as_bytes();
    let mut index = 0;
    match bytes.first()? {
        b'-' | b'*' | b'+' => index = 1,
        b'0'..=b'9' => {
            while matches!(bytes.get(index), Some(b'0'..=b'9')) {
                index += 1;
            }
            if !matches!(bytes.get(index), Some(b'.' | b')')) {
                return None;
            }
            index += 1;
        }
        _ => return None,
    }
    matches!(bytes.get(index), Some(b' ' | b'\t')).then(|| &rest[index..])
}

fn fence_opener(line: &str) -> Option<(u8, usize)> {
    let rest = strip_container_prefix(line);
    let bytes = rest.as_bytes();
    let marker = *bytes.first()?;
    if marker != b'`' && marker != b'~' {
        return None;
    }
    let mut length = 0;
    while bytes.get(length).copied() == Some(marker) {
        length += 1;
    }
    if length < 3 {
        return None;
    }
    // A backtick fence's info string may not contain another backtick.
    if marker == b'`' && rest[length..].contains('`') {
        return None;
    }
    Some((marker, length))
}

fn closing_fence(line: &str, marker: u8, opening_length: usize) -> bool {
    let rest = strip_container_prefix(line);
    let bytes = rest.as_bytes();
    let mut length = 0;
    while bytes.get(length).copied() == Some(marker) {
        length += 1;
    }
    length >= opening_length && rest[length..].trim_matches([' ', '\t']).is_empty()
}

/// Byte ranges of complete fenced code blocks, including both fence lines.
/// An unterminated opener is ignored so malformed input cannot hide the rest
/// of the document from row line mapping.
fn fenced_code_ranges(source: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut open: Option<(usize, u8, usize)> = None;
    let mut offset = 0usize;
    for line in source.split_inclusive('\n') {
        let content = line.trim_end_matches(['\r', '\n']);
        if let Some((start, marker, length)) = open {
            if closing_fence(content, marker, length) {
                ranges.push(start..offset + line.len());
                open = None;
            }
        } else if let Some((marker, length)) = fence_opener(content) {
            open = Some((offset, marker, length));
        }
        offset += line.len();
    }
    ranges
}

fn line_is_thematic_break(text: &str) -> bool {
    let mut marker = None;
    let mut count = 0;
    for character in text.trim_matches([' ', '\t']).chars() {
        match character {
            ' ' | '\t' => {}
            '-' | '*' | '_' => {
                if marker.is_some_and(|known| known != character) {
                    return false;
                }
                marker = Some(character);
                count += 1;
            }
            _ => return false,
        }
    }
    count >= 3
}

fn line_is_footnote_definition(text: &str) -> bool {
    text.trim_start_matches([' ', '\t'])
        .strip_prefix("[^")
        .is_some_and(|rest| rest.contains("]:"))
}

/// Whether a line begins a new block and therefore terminates a paragraph.
fn line_starts_block(text: &str) -> bool {
    let text = text.trim_start_matches([' ', '\t']);
    if text.is_empty() {
        return true;
    }
    if fence_opener(text).is_some() || text.starts_with('>') {
        return true;
    }
    if line_is_footnote_definition(text) {
        return true;
    }
    if let Some(rest) = text.strip_prefix('#')
        && (rest.is_empty() || rest.starts_with([' ', '\t']))
    {
        return true;
    }
    if strip_list_marker(text).is_some() {
        return true;
    }
    line_is_thematic_break(text)
}

fn code_line_count(text: &str) -> usize {
    if text.is_empty() {
        0
    } else {
        text.bytes().filter(|byte| *byte == b'\n').count() + usize::from(!text.ends_with('\n'))
    }
}

/// Backtick-delimited inline code ranges on a single line.
fn inline_code_ranges(line: &str) -> Vec<Range<usize>> {
    let bytes = line.as_bytes();
    let mut ranges = Vec::new();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] != b'`' {
            index += 1;
            continue;
        }
        let opening = index;
        let mut length = 0;
        while bytes.get(index + length).copied() == Some(b'`') {
            length += 1;
        }
        let mut scan = index + length;
        let mut closing = None;
        while scan < bytes.len() {
            if bytes[scan] != b'`' {
                scan += 1;
                continue;
            }
            let mut run = 0;
            while bytes.get(scan + run).copied() == Some(b'`') {
                run += 1;
            }
            if run == length {
                closing = Some(scan + run);
                break;
            }
            scan += run;
        }
        if let Some(close) = closing {
            ranges.push(opening..close);
            index = close;
        } else {
            index += length;
        }
    }
    ranges
}

fn footnote_definition_lines(
    source: &str,
    body_start: usize,
    line_starts: &[usize],
) -> HashMap<String, usize> {
    let mut definitions = HashMap::new();
    let first = line_starts.partition_point(|start| *start < body_start);
    for (line, &start) in line_starts.iter().enumerate().skip(first) {
        let end = source[start..]
            .find('\n')
            .map(|offset| start + offset)
            .unwrap_or(source.len());
        let text = source[start..end].trim_start();
        let Some(rest) = text.strip_prefix("[^") else {
            continue;
        };
        let Some(close) = rest.find("]:") else {
            continue;
        };
        let label = &rest[..close];
        if !label.is_empty() {
            definitions.entry(label.to_lowercase()).or_insert(line);
        }
    }
    definitions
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
                let canonical = label.to_lowercase();
                let number = *footnotes.get(&canonical).unwrap_or(&1);
                // GPUI's HighlightStyle has no baseline shift or per-run size.
                // Unicode superscript digits provide the visual superscript at
                // the normal reading size on every platform.
                let shown = footnotes::superscript_number(number);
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
                rich.footnote_refs.push(canonical.clone());
                rich.links.push(LinkSpan {
                    range: start..rich.text.len(),
                    target: format!("footnote-{canonical}"),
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
        assert!(paragraph.links[1].local);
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
        let (view, cx) = app.add_window_view(|window, cx| {
            Reader::new(source.clone(), None, Vec::new(), window, cx)
        });
        cx.simulate_resize(gpui::size(px(740.), px(360.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, app| {
                window.activate_window();
                window.draw(app).clear(app);
            });
        };
        draw(cx);

        for row in [30, 60, 90] {
            view.update(&mut cx.cx, |reader, cx| {
                reader.list.scroll_to(gpui::ListOffset {
                    item_ix: row,
                    offset_in_item: px(0.),
                });
                cx.notify();
            });
            draw(cx);
            draw(cx);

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
    fn fenced_code_rows_start_at_the_line_after_the_opening_fence() {
        // A blank line before the fence and another directly after it used to
        // make `leading_blank` shift every Code row one line down.
        let markdown = "Intro\n\n```rust\n\nfn one() {}\n\nfn two() {}\n```\n";
        let (rows, _, _) = rows(markdown);
        let code_index = rows
            .iter()
            .position(|row| matches!(row.kind, RowKind::Code { .. }))
            .expect("code row");
        let code = &rows[code_index];
        assert_eq!(
            code.source_line, 3,
            "the code row starts on the line immediately after the opening fence"
        );
        assert_eq!(
            code.source_line_count(),
            4,
            "the blank line inside the fence belongs to the code row"
        );
        assert_eq!(
            semantic_row_for_line(&rows, 3),
            Some(code_index),
            "line lookup must find the fence body, not a shifted row"
        );
    }

    #[test]
    fn repeated_source_line_rows_restore_the_first_chunk() {
        // A single overlong code line is split into several byte chunks that
        // all report the same source line. Anchoring by line must select the
        // beginning of that line, not the final byte chunk.
        let long = "x".repeat(CODE_CHUNK_BYTES * 3 + 17);
        let markdown = format!("Intro.\n\n```js\n{long}\nlet after = 1;\n```\n");
        let (rows, _, _) = rows(&markdown);
        let code_rows = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| matches!(row.kind, RowKind::Code { .. }))
            .collect::<Vec<_>>();
        assert!(
            code_rows.len() > 3,
            "the overlong line must be split into several chunks"
        );
        let line = code_rows[0].1.source_line;
        let sharing_line = code_rows
            .iter()
            .filter(|(_, row)| row.source_line == line)
            .count();
        assert!(
            sharing_line > 3,
            "all byte chunks share source_line {line}: {sharing_line}"
        );
        let first = code_rows
            .iter()
            .find(|(_, row)| row.source_line == line)
            .map(|(index, _)| *index)
            .unwrap();
        assert_eq!(
            semantic_row_for_line(&rows, line),
            Some(first),
            "line lookup must prefer the first chunk containing the source line"
        );

        let mut app = TestAppContext::single();
        let (reader, cx) =
            app.add_window_view(|window, cx| Reader::new(markdown, None, Vec::new(), window, cx));
        cx.simulate_resize(size(px(600.), px(500.)));
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let jumped = cx.update_window_entity(&reader, |reader, window, cx| {
            assert!(reader.jump_to_line(line, window, cx));
            reader.current_anchor_row()
        });
        assert_eq!(
            jumped,
            Some(first),
            "jump_to_line must land on the first chunk of the repeated source line"
        );

        // The passive restore path goes through the same line lookup. The
        // requested anchor is applied to the virtual list immediately; a
        // subsequent layout may reconcile and clear `pending_anchor` once the
        // target row is measured, so assert the resulting scroll position
        // rather than the transient bookkeeping.
        let restored_top = cx.update_window_entity(&reader, |reader, _, cx| {
            reader.anchor_row = None;
            assert!(reader.scroll_to_anchor(ReaderViewportAnchor::new(line, 0.25), cx));
            reader.list.logical_scroll_top()
        });
        let expected_row = semantic_row_for_line(&rows, line).unwrap();
        assert_eq!(
            restored_top.item_ix, expected_row,
            "the passive restore must land on the first chunk of the repeated source line"
        );
        assert!(
            restored_top.offset_in_item > px(0.),
            "the intra-row fraction must be preserved: {restored_top:?}"
        );
    }

    #[test]
    fn byte_chunk_anchor_restores_the_middle_of_an_overlong_line() {
        // 1 MiB on one source line becomes ~128 byte chunks. Without a chunk
        // index in the anchor, every restore snapped back to the first chunk.
        let long = "x".repeat(1024 * 1024);
        let markdown = format!("Intro.\n\n```js\n{long}\nlet after = 1;\n```\n");
        let (rows, _, _) = rows(&markdown);
        let chunks = rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| match &row.kind {
                RowKind::Code {
                    chunk_index,
                    chunk_count,
                    ..
                } if *chunk_count > 1 => Some((index, *chunk_index, row.source_line)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(chunks.len() > 60, "expected a deep byte-chunk split");
        let (target_row, target_chunk, line) = chunks
            .iter()
            .copied()
            .find(|(_, chunk, _)| *chunk == 60)
            .expect("the 60th chunk");

        let mut app = TestAppContext::single();
        let (reader, cx) =
            app.add_window_view(|window, cx| Reader::new(markdown, None, Vec::new(), window, cx));
        cx.simulate_resize(size(px(600.), px(500.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        draw(cx);
        draw(cx);

        cx.update_window_entity(&reader, |reader, _, cx| {
            reader.list.scroll_to(gpui::ListOffset {
                item_ix: target_row,
                offset_in_item: px(0.),
            });
            cx.notify();
        });
        draw(cx);
        let anchor = reader
            .read_with(&cx.cx, |reader, _| reader.anchor_snapshot())
            .expect("anchor at the 60th chunk");
        assert_eq!(anchor.source_line, line);
        assert_eq!(
            anchor.chunk_index,
            Some(target_chunk as u32),
            "leaving the viewport in a middle byte chunk must be encoded in the anchor"
        );

        // Tab switch / editor round-trip: restore the captured anchor after
        // moving somewhere else first.
        cx.update_window_entity(&reader, |reader, _, cx| {
            reader.list.scroll_to(gpui::ListOffset {
                item_ix: 0,
                offset_in_item: px(0.),
            });
            assert!(reader.scroll_to_anchor(anchor, cx));
        });
        draw(cx);
        draw(cx);
        let restored = reader
            .read_with(&cx.cx, |reader, _| reader.anchor_snapshot())
            .expect("anchor after chunk restore");
        assert_eq!(
            restored.chunk_index,
            Some(target_chunk as u32),
            "restoring a chunk anchor must not snap to the first chunk"
        );

        // Width settle runs the deferred list reset; the chunk must survive.
        cx.simulate_resize(size(px(520.), px(500.)));
        for _ in 0..8 {
            draw(cx);
        }
        let after_resize = reader
            .read_with(&cx.cx, |reader, _| reader.anchor_snapshot())
            .expect("anchor after resize");
        assert_eq!(after_resize.source_line, line);
        assert_eq!(
            after_resize.chunk_index,
            Some(target_chunk as u32),
            "a deferred width reset must keep the middle chunk: {after_resize:?}"
        );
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
    fn three_digit_ordered_markers_widen_their_box() {
        // A fixed 1.4em marker cell overflowed for three-digit numbers and
        // painted over the first body glyph. The cell must grow with the
        // digits while keeping single-digit markers at their old width.
        let size = 16.;
        assert_eq!(list_marker_width("1.", size), size * 1.4);
        assert!(list_marker_width("99.", size) > list_marker_width("1.", size));
        assert!(list_marker_width("100.", size) > list_marker_width("99.", size));
        assert!(
            list_marker_width("100.", size) >= estimated_text_max_width("100.", size),
            "the marker cell must cover the painted three-digit number"
        );

        let (rows, _, _) = rows("100. item\n");
        let RowKind::List { marker, .. } = &rows[0].kind else {
            panic!("expected a list row");
        };
        assert_eq!(marker, "100.");
        assert_eq!(
            list_marker_width(marker, size),
            list_marker_width("100.", size)
        );
    }

    #[test]
    fn list_rhythm_matches_the_miaoyan_retina_measurement() {
        // MiaoYan's 65 px Retina list-row delta is 32.5 logical px. Its CSS
        // uses 1.64 line-height plus a 0.4em collapsed item margin.
        let logical = 16. * (READING_LINE_RATIO + LIST_GAP_EM);
        assert!((32.0..=33.0).contains(&logical), "{logical}");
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
    fn task_checkbox_ignores_matching_text_inside_a_preceding_fence() {
        let markdown = "```text\nfirst\n- [ ] buy milk\n```\n\n- [ ] buy milk\n";
        let (rows, _, _) = rows(markdown);
        let tasks = rows
            .iter()
            .filter_map(|row| match &row.kind {
                RowKind::List {
                    task: Some(task), ..
                } => Some((row.source_line, *task)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(tasks.len(), 1, "only the real task is interactive");
        let (line, task) = tasks[0];
        assert_eq!(line, 5, "the task row points at the real task line");
        assert!(!task.checked);
        let real_start = markdown.rfind("- [ ] buy milk").expect("real task line");
        assert!(
            (real_start..real_start + "- [ ] buy milk".len()).contains(&task.offset),
            "offset {} must fall in the real task, not the fenced example",
            task.offset
        );
        assert_eq!(markdown.as_bytes()[task.offset], b' ');
        let code = rows
            .iter()
            .find_map(|row| match &row.kind {
                RowKind::Code { text, .. } => Some(text),
                _ => None,
            })
            .expect("code row");
        assert!(code.contains("- [ ] buy milk"), "{code:?}");
    }

    #[test]
    fn large_document_task_and_footnote_lines_use_the_line_index() {
        let tasks = 2000usize;
        let mut markdown = String::new();
        for index in 0..tasks {
            markdown.push_str(&format!("- [ ] task {index}\n"));
        }
        markdown.push_str("\nBody[^n].\n\n[^n]: footnote body\n");
        let (rows, _, _) = rows(&markdown);
        let task_rows = rows
            .iter()
            .filter_map(|row| match &row.kind {
                RowKind::List {
                    task: Some(task), ..
                } => Some((row, task)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(task_rows.len(), tasks);
        let (last_row, last_task) = task_rows[tasks - 1];
        assert_eq!(last_row.source_line, tasks - 1);
        assert_eq!(
            markdown.as_bytes()[last_task.offset],
            b' ',
            "the last task's offset still points at its own marker"
        );
        let footnote = rows
            .iter()
            .find(|row| matches!(row.kind, RowKind::Footnote { .. }))
            .expect("footnote row");
        assert_eq!(footnote.source_line, tasks + 3);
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
    fn mixed_case_footnote_labels_share_numbering_and_anchors() {
        let markdown = "A[^note] and B[^Other].\n\n[^Note]: Note body.\n\n[^other]: Other body.\n";
        let (rows, anchors, _) = rows(markdown);
        let body = rows
            .iter()
            .find_map(|row| match &row.kind {
                RowKind::Paragraph { text, .. } if text.text.contains('A') => Some(text),
                _ => None,
            })
            .expect("body paragraph");
        assert_eq!(body.text.matches('¹').count(), 1, "{}", body.text);
        assert_eq!(body.text.matches('²').count(), 1, "{}", body.text);
        assert!(
            body.text.find('¹') < body.text.find('²'),
            "references must keep document order: {}",
            body.text
        );

        assert!(anchors.contains_key("footnote-ref-note"));
        assert!(anchors.contains_key("footnote-ref-other"));
        assert!(!anchors.contains_key("footnote-ref-Other"));
        assert!(anchors.contains_key("footnote-note"));
        assert!(anchors.contains_key("footnote-other"));

        let footnotes: Vec<_> = rows
            .iter()
            .filter_map(|row| match &row.kind {
                RowKind::Footnote {
                    label,
                    number,
                    backlink,
                    text,
                    ..
                } => Some((label.clone(), *number, backlink.clone(), text.text.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(footnotes.len(), 2);
        assert_eq!(footnotes[0].0, "Note");
        assert_eq!(footnotes[0].1, 1);
        assert_eq!(footnotes[0].2.as_deref(), Some("footnote-ref-note"));
        assert_eq!(footnotes[0].3, "Note body.");
        assert_eq!(footnotes[1].0, "other");
        assert_eq!(footnotes[1].1, 2);
        assert_eq!(footnotes[1].2.as_deref(), Some("footnote-ref-other"));
        assert_eq!(footnotes[1].3, "Other body.");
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
            "each row carries O(1) zero-based table position metadata for accessibility"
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
                Block::Code { language, text } => {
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
    fn overlong_code_line_fragments_share_one_source_line() {
        let long = "x".repeat(1024 * 1024);
        let markdown = format!("```js\n{long}\nlet after = 1;\n```\n");
        let (rows, _, _) = rows(&markdown);
        let code = rows
            .iter()
            .filter_map(|row| match &row.kind {
                RowKind::Code { text, .. } => Some((row, text)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(code.len() > 2, "the long line must be byte-chunked");
        for (row, text) in &code {
            if text.contains("after") {
                assert_eq!(row.source_line, 2, "the following line keeps its own line");
            } else {
                assert_eq!(row.source_line, 1, "every long-line fragment maps to L");
            }
            assert_eq!(row.source_line_count(), 1);
        }
        let after = code
            .iter()
            .find(|(_, text)| text.contains("after"))
            .expect("following line chunk");
        assert_eq!(after.0.source_line, 2);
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
            assert_eq!(
                reader.update_find_query("世纪", FindOptions::default(), cx),
                3
            );
            assert_eq!(
                reader.rows[0].accessibility().unwrap().label.as_str(),
                "世纪 普通，16世纪末期，H世纪O。"
            );
        });

        let mut active_bounds = |expected| {
            cx.update_window_entity(&view, |reader, _, cx| {
                assert_eq!(
                    reader.find_in_direction(
                        "世纪",
                        FindOptions::default(),
                        FindDirection::Next,
                        cx
                    ),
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
    fn single_tilde_strike_matches_native_and_reader_line_style() {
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

        let task = rows
            .iter()
            .find_map(|row| match &row.kind {
                RowKind::List {
                    marker,
                    text,
                    task: Some(task),
                    ..
                } => Some((marker, text, *task)),
                _ => None,
            })
            .expect("task row");
        assert_eq!(
            task.0, "☐",
            "the task marker is rendered as a checkbox glyph, not source"
        );
        assert!(!task.1.text.contains("[ ]"));
        assert!(!task.2.checked);

        // Row labels are built from rendered text, not the Markdown source.
        for row in &rows {
            let Some(a11y) = row.accessibility() else {
                continue;
            };
            for source_marker in ["##", "**", "](", "- ["] {
                assert!(
                    !a11y.label.contains(source_marker),
                    "row label for {:?} leaked source marker {source_marker:?}: {:?}",
                    row.source_line,
                    a11y.label
                );
            }
        }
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
        crate::rendering::image_decode::recolor_math_ink(&mut image, ink);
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
        for (light, dark) in light
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dark.as_chunks::<4>().0.iter())
        {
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
    fn remote_image_scheme_check_is_case_insensitive() {
        assert!(is_https_url("https://example.com/a.png"));
        assert!(is_https_url("  HTTPS://example.com/a.png  "));
        assert!(!is_https_url("http://example.com/a.png"));
        assert!(!is_https_url("file:///etc/passwd"));
        assert!(!is_https_url("https:/example.com/a.png"));
    }

    #[test]
    fn media_decode_panics_become_displayable_errors() {
        PANIC_NEXT_MEDIA_DECODE.store(true, Ordering::SeqCst);
        let error = match decode_media_guarded("x^2", MediaKind::Math, None, None, None) {
            Ok(_) => panic!("an injected decoder panic must be caught"),
            Err(error) => error,
        };
        assert!(
            error.contains('崩') || error.to_ascii_lowercase().contains("crash"),
            "unexpected panic error: {error}"
        );
        assert!(
            !PANIC_NEXT_MEDIA_DECODE.load(Ordering::SeqCst),
            "the injected panic is one-shot"
        );
        // The guard does not swallow ordinary decode errors.
        let ordinary = decode_media_guarded("", MediaKind::Image, None, None, None);
        assert!(ordinary.is_err());
    }

    #[test]
    fn code_and_media_sources_have_hard_size_bounds() {
        let chunks = split_code(&"x".repeat((CODE_CHUNK_BYTES * 2) + 1));
        assert_eq!(chunks.len(), 3);
        let (width, height) = media_display_size(
            MediaKind::Mermaid,
            IntrinsicMediaSize {
                width: 4000.,
                height: 2000.,
                pixel_scale: 2.0,
            },
            820.,
            17.,
            MediaPlacement::Block,
            None,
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
    fn estimated_height_uses_effective_column_width_and_row_gaps() {
        let long = "words keep wrapping in a narrow reading column ".repeat(30);
        let source = format!("Intro paragraph.\n\n{long}\n\nTail paragraph.\n");
        let mut app = TestAppContext::single();
        let (reader, cx) =
            app.add_window_view(|window, cx| Reader::new(source, None, Vec::new(), window, cx));
        cx.update_window_entity(&reader, |reader, _, _| {
            reader.font_size = 16.;
            reader.content_width = 760.;
            reader.viewport_width = 460.;
            let tall = reader
                .rows
                .iter()
                .position(|row| {
                    matches!(&row.kind, RowKind::Paragraph { text, .. } if text.text.starts_with("words keep"))
                })
                .expect("long paragraph row");
            let narrow = reader.estimated_height(tall);
            let gap = reader.row_gap(tall);
            let line_height = 16. * READING_LINE_RATIO;
            let effective = prose::content_width(460., 760.);
            assert!((reader.row_content_width(&reader.rows[tall]) - effective).abs() < 0.01);

            // Independent lower bound: Latin glyphs are at least about half an
            // em wide, so this many visual rows must fit in the effective
            // column. The row must also pay its collapsed block gap.
            let independent_lines =
                (long.chars().count() as f32 * 0.5 / (effective / 16.)).ceil();
            assert!(
                narrow >= gap + independent_lines * line_height,
                "narrow estimate {narrow} must include effective width and gap {gap}"
            );

            // The old estimate divided by the preferred content width. If the
            // preferred width leaked in, wrapping at 760 px would report fewer
            // rows than the narrow viewport really paints.
            let preferred_lines =
                (long.chars().count() as f32
                    * crate::rendering::text_metrics::BODY_GLYPH_EM
                    / (760. / 16.))
                    .ceil();
            assert!(
                narrow > gap + preferred_lines * line_height,
                "preferred width must not dominate the estimate"
            );

            reader.viewport_width = 1_200.;
            let wide = reader.estimated_height(tall);
            assert!(
                wide < narrow,
                "a wider effective column must estimate fewer rows: {wide} vs {narrow}"
            );
        });
    }

    #[test]
    fn estimated_height_soft_wraps_code_and_tables_and_bounds_media() {
        let code_line = "let value = call_something_with_a_long_name(argument_one, argument_two, argument_three);";
        let cell =
            "a table cell with enough words to wrap over several painted lines in a narrow column";
        let source = format!(
            "# H\n\n```rust\n{code_line}\n```\n\n| Alpha | Beta |\n| --- | --- |\n| {cell} | short |\n\n![alt](missing-image-for-estimate.png)\n"
        );
        let mut app = TestAppContext::single();
        let (reader, cx) =
            app.add_window_view(|window, cx| Reader::new(source, None, Vec::new(), window, cx));
        cx.update_window_entity(&reader, |reader, _, _| {
            reader.font_size = 16.;
            reader.content_width = 760.;
            reader.viewport_width = 500.;
            let width = prose::content_width(500., 760.);

            let code = reader
                .rows
                .iter()
                .position(|row| matches!(row.kind, RowKind::Code { .. }))
                .expect("code row");
            let code_estimate = reader.estimated_height(code);
            let code_gap = reader.estimated_top_gap(code);
            let code_width = width - 2. * CODE_HORIZONTAL_PADDING;
            assert!(estimated_code_lines(code_line, 16., code_width) > 1.);
            assert!(
                code_estimate - code_gap > 2. * reader.code_line_height(),
                "a long code line wraps instead of counting as one source line"
            );

            let table = reader
                .rows
                .iter()
                .position(|row| matches!(row.kind, RowKind::TableRow { .. }))
                .expect("table body row");
            let table_estimate = reader.estimated_height(table);
            let table_gap = reader.estimated_top_gap(table);
            let single_line =
                16. * prose::TABLE_LINE_RATIO + 2. * prose::TABLE_CELL_Y + TABLE_BORDER;
            assert!(
                table_estimate - table_gap > single_line,
                "long cells add soft-wrapped lines: {table_estimate} vs {single_line}"
            );

            let media = reader
                .rows
                .iter()
                .position(|row| {
                    matches!(
                        &row.kind,
                        RowKind::Paragraph { text, media }
                            if text.text.is_empty()
                                && media.iter().any(|media| {
                                    media.kind == MediaKind::Image
                                        && media.placement == MediaPlacement::Block
                                })
                    )
                })
                .expect("standalone image row");
            let media_estimate = reader.estimated_height(media);
            let media_gap = reader.estimated_top_gap(media);
            assert!(
                media_estimate - media_gap >= prose::BLOCK_IMAGE_MAX_HEIGHT,
                "unknown media must reserve its conservative upper bound"
            );
        });
    }

    #[test]
    fn wide_inline_media_estimates_reserve_their_own_flex_line() {
        // Both formulas rasterize to ~0.78 of the content width. `flex_wrap`
        // cannot place them side by side, so each occupies its own flex line
        // and the row must budget their full heights, not one line less.
        let source = "A $alpha+beta$ B $gamma+delta$ C.\n";
        let mut app = TestAppContext::single();
        let (reader, cx) = app.add_window_view(|window, cx| {
            Reader::new(source.to_owned(), None, Vec::new(), window, cx)
        });
        cx.simulate_resize(size(px(760.), px(600.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        let row = cx.update_window_entity(&reader, |reader, _, _| {
            reader.font_size = 16.;
            reader.content_width = 760.;
            reader.viewport_width = 760.;
            let row = reader
                .rows
                .iter()
                .position(|row| {
                    matches!(&row.kind, RowKind::Paragraph { media, .. }
                        if media.len() == 2
                            && media
                                .iter()
                                .all(|media| media.placement == MediaPlacement::Inline))
                })
                .expect("inline math paragraph");
            let RowKind::Paragraph { media, .. } = &reader.rows[row].kind else {
                unreachable!();
            };
            for media in media {
                reader.media.remember_footprint(
                    MediaIdentity {
                        kind: media.kind,
                        source: media.source.clone(),
                        document_path: None,
                    },
                    // 20:1 aspect ratio so the width limit (not the inline
                    // height cap) decides the painted size.
                    MediaIntrinsic {
                        width: 1600.,
                        height: 80.,
                        pixel_scale: 1.,
                    },
                );
            }
            reader.reset_list();
            row
        });
        draw(cx);
        draw(cx);

        let (estimate, painted, expected, top_gap) = reader.read_with(&cx.cx, |reader, _| {
            let RowKind::Paragraph { text, media } = &reader.rows[row].kind else {
                panic!("inline math paragraph");
            };
            let width = reader.row_content_width(&reader.rows[row]);
            let line_height = 16. * READING_LINE_RATIO;
            let text_lines = estimated_wrapped_lines(&text.text, 16., width);
            let media_heights = media
                .iter()
                .map(|media| {
                    assert!(
                        reader.inline_media_occupies_own_line(media, width),
                        "a 0.78-width formula must be treated as its own flex line"
                    );
                    reader.estimated_media_height(media, width, line_height)
                })
                .collect::<Vec<_>>();
            // The short leading text shares the first text line with the first
            // wide box, so only its excess over the text line is extra. Every
            // further wide box occupies a full flex line.
            let expected = text_lines * line_height
                + (media_heights.first().copied().unwrap_or(0.) - line_height).max(0.)
                + media_heights.iter().skip(1).sum::<f32>();
            let bounds = reader
                .list
                .bounds_for_item(row)
                .expect("the paragraph row must be measured");
            (
                reader.estimated_height(row),
                f32::from(bounds.size.height),
                expected,
                reader.estimated_top_gap(row),
            )
        });
        assert!(
            estimate - top_gap + 0.5 >= expected,
            "estimate {estimate} must include the text line plus the additional wide media lines: \
             expected {expected}"
        );
        assert!(
            estimate + 0.5 >= painted,
            "estimate {estimate} must cover the painted row height {painted}"
        );
    }

    #[test]
    fn narrow_inline_media_pack_onto_shared_flex_lines() {
        // Four ~0.3-column formulas: each is below the 50% own-line limit, but
        // only two fit on a flex line, so the paragraph paints two extra media
        // rows. Treating each as sharing the body's text line once undercounts
        // by one row.
        let source = "A $a$ B $b$ C $c$ D $d$ E.\n";
        let mut app = TestAppContext::single();
        let (reader, cx) = app.add_window_view(|window, cx| {
            Reader::new(source.to_owned(), None, Vec::new(), window, cx)
        });
        cx.simulate_resize(size(px(760.), px(600.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        let row = cx.update_window_entity(&reader, |reader, _, _| {
            reader.font_size = 16.;
            reader.content_width = 760.;
            reader.viewport_width = 760.;
            let row = reader
                .rows
                .iter()
                .position(|row| {
                    matches!(&row.kind, RowKind::Paragraph { media, .. }
                        if media.len() == 4
                            && media
                                .iter()
                                .all(|media| media.placement == MediaPlacement::Inline))
                })
                .expect("four inline math paragraph");
            let RowKind::Paragraph { media, .. } = &reader.rows[row].kind else {
                unreachable!();
            };
            for media in media {
                reader.media.remember_footprint(
                    MediaIdentity {
                        kind: media.kind,
                        source: media.source.clone(),
                        document_path: None,
                    },
                    // Inline math halves the intrinsic size, so a 600x60 raster
                    // paints as ~300x30: about 0.39 of a 772px row. That is
                    // below the 50% own-line limit, but only two fit on a flex
                    // line.
                    MediaIntrinsic {
                        width: 600.,
                        height: 60.,
                        pixel_scale: 1.,
                    },
                );
            }
            reader.reset_list();
            row
        });
        draw(cx);
        draw(cx);

        let (estimate, painted, expected, top_gap) = reader.read_with(&cx.cx, |reader, _| {
            let RowKind::Paragraph { text, media } = &reader.rows[row].kind else {
                panic!("inline math paragraph");
            };
            let width = reader.row_content_width(&reader.rows[row]);
            let line_height = 16. * READING_LINE_RATIO;
            let text_lines = estimated_wrapped_lines(&text.text, 16., width);
            let widths = media
                .iter()
                .map(|media| {
                    let (display_width, _) =
                        reader.media_display_size_for_row(media, width).unwrap();
                    assert!(
                        !reader.inline_media_occupies_own_line(media, width),
                        "each formula must stay below the own-line limit"
                    );
                    display_width
                })
                .collect::<Vec<_>>();
            // Greedy packing as painted by the wrapping flex row.
            let mut lines: f32 = 1.;
            let mut used = 0.;
            for display_width in widths {
                if used > 0. && used + display_width > width {
                    lines += 1.;
                    used = display_width;
                } else {
                    used += display_width;
                }
            }
            let media_lines = lines - 1.;
            // Every media box on one flex line shares the tallest height.
            let media_height: f32 = media
                .iter()
                .map(|media| reader.estimated_media_height(media, width, line_height))
                .fold(0., f32::max);
            let bounds = reader
                .list
                .bounds_for_item(row)
                .expect("the paragraph row must be measured");
            (
                reader.estimated_height(row),
                f32::from(bounds.size.height),
                text_lines * line_height + media_lines * media_height,
                reader.estimated_top_gap(row),
            )
        });
        assert!(
            estimate - top_gap + 0.5 >= expected,
            "estimate {estimate} must budget every shared media flex line: expected {expected}"
        );
        let text_only = reader.read_with(&cx.cx, |reader, _| {
            let RowKind::Paragraph { text, .. } = &reader.rows[row].kind else {
                unreachable!();
            };
            let width = reader.row_content_width(&reader.rows[row]);
            estimated_wrapped_lines(&text.text, 16., width) * 16. * READING_LINE_RATIO
        });
        assert!(
            expected > text_only + 0.5,
            "the fixture must pack more media than the text line absorbs"
        );
        assert!(
            estimate + 0.5 >= painted,
            "estimate {estimate} must cover the painted row height {painted}"
        );
    }

    #[test]
    fn inline_media_estimate_counts_text_width_on_the_shared_flex_line() {
        // Four ~180px formulas fit on one flex line by width alone (4*180 <
        // row), but the CJK prose between them pushes one box onto a second
        // line. Ignoring the text segments undercounts that media row.
        let source = "其中 $a$ 表示 $b$，$c$ 表示 $d$。\n";
        let mut app = TestAppContext::single();
        let (reader, cx) = app.add_window_view(|window, cx| {
            Reader::new(source.to_owned(), None, Vec::new(), window, cx)
        });
        cx.simulate_resize(size(px(760.), px(600.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        let row = cx.update_window_entity(&reader, |reader, _, _| {
            reader.font_size = 16.;
            reader.content_width = 760.;
            reader.viewport_width = 760.;
            let row = reader
                .rows
                .iter()
                .position(|row| {
                    matches!(&row.kind, RowKind::Paragraph { media, .. }
                        if media.len() == 4
                            && media
                                .iter()
                                .all(|media| media.placement == MediaPlacement::Inline))
                })
                .expect("four inline math paragraph");
            let RowKind::Paragraph { media, .. } = &reader.rows[row].kind else {
                unreachable!();
            };
            for media in media {
                reader.media.remember_footprint(
                    MediaIdentity {
                        kind: media.kind,
                        source: media.source.clone(),
                        document_path: None,
                    },
                    // Inline math halves the intrinsic size, so this paints as
                    // ~150x30 and four boxes still fit on one 656px line.
                    MediaIntrinsic {
                        width: 300.,
                        height: 60.,
                        pixel_scale: 1.,
                    },
                );
            }
            reader.reset_list();
            row
        });
        draw(cx);
        draw(cx);

        let (estimate, painted, expected, top_gap) = reader.read_with(&cx.cx, |reader, _| {
            let RowKind::Paragraph { text, media } = &reader.rows[row].kind else {
                panic!("inline math paragraph");
            };
            let width = reader.row_content_width(&reader.rows[row]);
            let line_height = 16. * READING_LINE_RATIO;
            let text_lines = estimated_wrapped_lines(&text.text, 16., width);
            let widths = media
                .iter()
                .map(|media| {
                    let (display_width, _) =
                        reader.media_display_size_for_row(media, width).unwrap();
                    display_width
                })
                .collect::<Vec<_>>();
            assert!(
                widths.iter().sum::<f32>() <= width,
                "the fixture must fit all media on one line without prose"
            );
            assert!(
                widths.iter().sum::<f32>() + estimated_text_max_width(&text.text, 16.) > width,
                "the prose must be wide enough to spill one media box"
            );
            // The first media flex line overlaps the text line; the second
            // one is a full line.
            let media_height = media
                .iter()
                .map(|media| reader.estimated_media_height(media, width, line_height))
                .fold(0., f32::max);
            let bounds = reader
                .list
                .bounds_for_item(row)
                .expect("the paragraph row must be measured");
            (
                reader.estimated_height(row),
                f32::from(bounds.size.height),
                text_lines * line_height + media_height,
                reader.estimated_top_gap(row),
            )
        });
        assert!(
            estimate - top_gap + 0.5 >= expected,
            "estimate {estimate} must include the text-width-driven media line: expected {expected}"
        );
        assert!(
            estimate + 0.5 >= painted,
            "estimate {estimate} must cover the painted row height {painted}"
        );
    }

    #[test]
    fn footnote_estimate_reserves_the_backlink_cell_and_gap() {
        // Pick a single unbreakable token whose painted width fits in the
        // wider (backlink-free) body but needs a second row once the ↩ cell
        // and its flex gap narrow the body, so ignoring the backlink
        // undercounts by exactly one line.
        let size = (DEFAULT_FONT_SIZE - 2.).max(12.);
        let width = prose::content_width(
            DEFAULT_CONTENT_WIDTH + prose::CONTENT_INSET * 2.,
            DEFAULT_CONTENT_WIDTH,
        );
        let marker_width = size * 1.5;
        let gap = (size * 0.35).max(4.);
        let wide_width = (width - marker_width - gap).max(1.);
        let narrow_width = (width - marker_width - gap - gap - size).max(1.);
        let text = (1..2_000)
            .map(|len| "x".repeat(len))
            .find(|text| {
                estimated_wrapped_lines(text, size, narrow_width)
                    > estimated_wrapped_lines(text, size, wide_width)
            })
            .expect("a token that crosses the backlink width boundary");

        let source = format!("Body[^n].\n\n[^n]: {text}\n");
        let mut app = TestAppContext::single();
        let (reader, cx) =
            app.add_window_view(|window, cx| Reader::new(source, None, Vec::new(), window, cx));
        let (estimate, expected, wide_estimate, has_backlink) =
            reader.read_with(&cx.cx, |reader, _| {
                let row = reader
                    .rows
                    .iter()
                    .position(|row| matches!(row.kind, RowKind::Footnote { .. }))
                    .expect("footnote row");
                let RowKind::Footnote { text, backlink, .. } = &reader.rows[row].kind else {
                    unreachable!();
                };
                let size = reader.body_size(&reader.rows[row]);
                let line_height = size * READING_LINE_RATIO;
                let width = reader.row_content_width(&reader.rows[row]);
                let marker_width = size * 1.5;
                let gap = (size * 0.35).max(4.);
                let wide_width = (width - marker_width - gap).max(1.);
                let narrow_width = (width - marker_width - gap - gap - size).max(1.);
                let wide_lines = estimated_wrapped_lines(&text.text, size, wide_width);
                let narrow_lines = estimated_wrapped_lines(&text.text, size, narrow_width);
                assert!(
                    narrow_lines > wide_lines,
                    "the crafted footnote must need one more line without the backlink cell"
                );
                (
                    reader.estimated_height(row) - reader.estimated_top_gap(row),
                    narrow_lines * line_height,
                    wide_lines * line_height,
                    backlink.is_some(),
                )
            });
        assert!(has_backlink, "a reference footnote must paint a backlink");
        assert!(
            estimate + 0.01 >= expected,
            "the estimate must reserve the narrower backlink-free width: {estimate} vs {expected}"
        );
        assert!(
            estimate > wide_estimate + 0.01,
            "ignoring the ↩ cell would undercount a long footnote: {estimate} vs {wide_estimate}"
        );
    }

    #[test]
    fn leading_inline_media_with_wide_trailing_text_reserves_its_own_line() {
        // Media at the very start of the flex row followed by 48 CJK glyphs:
        // the trailing text is one max-content flex item, so it wraps to a
        // second flex line instead of overlapping the media line. Only
        // counting the media line against a text line undercounts by one row.
        let trailing = "文".repeat(48);
        let source = format!("$E=mc^2$ {trailing}\n");
        let mut app = TestAppContext::single();
        let (reader, cx) = app.add_window_view(|window, cx| {
            Reader::new(source.to_owned(), None, Vec::new(), window, cx)
        });
        cx.simulate_resize(size(px(760.), px(600.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        let row = cx.update_window_entity(&reader, |reader, _, _| {
            reader.font_size = 16.;
            reader.content_width = 760.;
            reader.viewport_width = 760.;
            let row = reader
                .rows
                .iter()
                .position(|row| {
                    matches!(&row.kind, RowKind::Paragraph { media, .. }
                        if media.len() == 1
                            && media[0].placement == MediaPlacement::Inline
                            && media[0].offset == 0)
                })
                .expect("a paragraph that starts with inline math");
            let RowKind::Paragraph { media, .. } = &reader.rows[row].kind else {
                unreachable!();
            };
            reader.media.remember_footprint(
                MediaIdentity {
                    kind: media[0].kind,
                    source: media[0].source.clone(),
                    document_path: None,
                },
                // Inline math halves the intrinsic size: ~150x30 painted.
                MediaIntrinsic {
                    width: 300.,
                    height: 60.,
                    pixel_scale: 1.,
                },
            );
            reader.reset_list();
            row
        });
        draw(cx);
        draw(cx);

        let (estimate, painted, expected, top_gap) = reader.read_with(&cx.cx, |reader, _| {
            let RowKind::Paragraph { text, media } = &reader.rows[row].kind else {
                panic!("inline media paragraph");
            };
            let width = reader.row_content_width(&reader.rows[row]);
            let line_height = 16. * READING_LINE_RATIO;
            let text_lines = estimated_wrapped_lines(&text.text, 16., width);
            let media_height = reader.estimated_media_height(&media[0], width, line_height);
            // The media line and the wrapped text line are disjoint, so the
            // row is the media plus every text line.
            let expected = text_lines * line_height + media_height;
            let bounds = reader
                .list
                .bounds_for_item(row)
                .expect("the paragraph row must be measured");
            (
                reader.estimated_height(row),
                f32::from(bounds.size.height),
                expected,
                reader.estimated_top_gap(row),
            )
        });
        assert!(
            estimate - top_gap + 0.5 >= expected,
            "estimate {estimate} must include the separate media line: expected {expected}"
        );
        assert!(
            estimate + 0.5 >= painted,
            "estimate {estimate} must cover the painted row height {painted}"
        );
    }

    #[test]
    fn inline_media_with_leading_text_and_wide_trailing_text_reserves_the_wrapped_line() {
        // A short lead shares the first flex line with the formula, but the
        // long trailing prose is its own max-content flex item and wraps to a
        // new text line. The media line overlaps the leading text line only;
        // the wrapped trailing line must still be paid in full, so the row is
        // every text line plus the media box.
        let trailing = "文".repeat(48);
        let source = format!("前文 $E=mc^2$ {trailing}\n");
        let mut app = TestAppContext::single();
        let (reader, cx) = app.add_window_view(|window, cx| {
            Reader::new(source.to_owned(), None, Vec::new(), window, cx)
        });
        cx.simulate_resize(size(px(760.), px(600.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        let row = cx.update_window_entity(&reader, |reader, _, _| {
            reader.font_size = 16.;
            reader.content_width = 760.;
            reader.viewport_width = 760.;
            let row = reader
                .rows
                .iter()
                .position(|row| {
                    matches!(&row.kind, RowKind::Paragraph { media, .. }
                        if media.len() == 1
                            && media[0].placement == MediaPlacement::Inline
                            && media[0].offset > 0)
                })
                .expect("a paragraph with inline math after leading text");
            let RowKind::Paragraph { media, .. } = &reader.rows[row].kind else {
                unreachable!();
            };
            reader.media.remember_footprint(
                MediaIdentity {
                    kind: media[0].kind,
                    source: media[0].source.clone(),
                    document_path: None,
                },
                // Inline math halves the intrinsic size: ~150x30 painted.
                MediaIntrinsic {
                    width: 300.,
                    height: 60.,
                    pixel_scale: 1.,
                },
            );
            reader.reset_list();
            row
        });
        draw(cx);
        draw(cx);

        let (estimate, painted, expected, top_gap) = reader.read_with(&cx.cx, |reader, _| {
            let RowKind::Paragraph { text, media } = &reader.rows[row].kind else {
                panic!("inline media paragraph");
            };
            let width = reader.row_content_width(&reader.rows[row]);
            let line_height = 16. * READING_LINE_RATIO;
            let text_lines = estimated_wrapped_lines(&text.text, 16., width);
            let media_height = reader.estimated_media_height(&media[0], width, line_height);
            // The trailing text wraps past the lead-plus-formula line. Without
            // the trailing-wrap correction the estimate would overlap the
            // media line with the already-counted lead text row and lose the
            // additional trailing row.
            let expected = text_lines * line_height + media_height;
            let bounds = reader
                .list
                .bounds_for_item(row)
                .expect("the paragraph row must be measured");
            (
                reader.estimated_height(row),
                f32::from(bounds.size.height),
                expected,
                reader.estimated_top_gap(row),
            )
        });
        assert!(
            estimate - top_gap + 0.5 >= expected,
            "estimate {estimate} must charge the media line plus every text line: expected {expected}"
        );
        assert!(
            estimate + 0.5 >= painted,
            "estimate {estimate} must cover the painted row height {painted}"
        );
    }

    #[test]
    fn wrapped_leading_text_pushes_media_and_trailing_text_onto_separate_lines() {
        // The leading run is wide enough that the 0.78-column formula cannot
        // share its line, so the formula owns the next flex line. The trailing
        // run then cannot fit beside the formula either and starts a third flex
        // line. Concatenating both runs still estimates one text row, but the
        // paint has two separate text rows around the media line; clearing
        // `first_line` when the media wrapped charged the media line without
        // the trailing row.
        let leading = "leading words here";
        let trailing = "trailing prose text";
        let source = format!("{leading} $E=mc^2$ {trailing}\n");
        let mut app = TestAppContext::single();
        let (reader, cx) =
            app.add_window_view(|window, cx| Reader::new(source, None, Vec::new(), window, cx));
        cx.simulate_resize(size(px(760.), px(600.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        let (row, width) = cx.update_window_entity(&reader, |reader, _, _| {
            reader.font_size = 16.;
            reader.content_width = 760.;
            reader.viewport_width = 760.;
            let row = reader
                .rows
                .iter()
                .position(|row| {
                    matches!(&row.kind, RowKind::Paragraph { media, .. }
                        if media.len() == 1
                            && media[0].placement == MediaPlacement::Inline
                            && media[0].offset > 0)
                })
                .expect("a paragraph with inline math after leading text");
            let RowKind::Paragraph { media, .. } = &reader.rows[row].kind else {
                unreachable!();
            };
            reader.media.remember_footprint(
                MediaIdentity {
                    kind: media[0].kind,
                    source: media[0].source.clone(),
                    document_path: None,
                },
                // 20:1 aspect ratio so the width limit (not the inline height
                // cap) decides the painted size, matching the 0.78-column
                // formula fixtures elsewhere.
                MediaIntrinsic {
                    width: 1600.,
                    height: 80.,
                    pixel_scale: 1.,
                },
            );
            reader.reset_list();
            let width = reader.row_content_width(&reader.rows[row]);
            (row, width)
        });
        draw(cx);
        draw(cx);

        let (estimate, painted, expected, top_gap, leading_lines, trailing_lines, media_height) =
            reader.read_with(&cx.cx, |reader, _| {
                let RowKind::Paragraph { text, media } = &reader.rows[row].kind else {
                    panic!("inline media paragraph");
                };
                let line_height = 16. * READING_LINE_RATIO;
                let leading_lines = estimated_wrapped_lines(leading, 16., width);
                let trailing_lines = estimated_wrapped_lines(trailing, 16., width);
                let concatenated = estimated_wrapped_lines(&text.text, 16., width);
                assert_eq!(leading_lines, 1., "the leading run must fit one line");
                assert_eq!(trailing_lines, 1., "the trailing run must fit one line");
                assert!(
                    concatenated < leading_lines + trailing_lines,
                    "the fixture must merge the runs only in the concatenated estimate"
                );
                let media_height = reader.estimated_media_height(&media[0], width, line_height);
                let media_width = reader
                    .media_display_size_for_row(&media[0], width)
                    .expect("recorded footprint")
                    .0;
                assert!(
                    width < estimated_text_max_width(leading, 16.) + media_width,
                    "the formula must wrap off the leading text line"
                );
                assert!(
                    width < estimated_text_max_width(trailing, 16.) + media_width,
                    "the trailing run must wrap off the media line"
                );
                let expected =
                    leading_lines * line_height + media_height + trailing_lines * line_height;
                let bounds = reader
                    .list
                    .bounds_for_item(row)
                    .expect("the paragraph row must be measured");
                (
                    reader.estimated_height(row),
                    f32::from(bounds.size.height),
                    expected,
                    reader.estimated_top_gap(row),
                    leading_lines,
                    trailing_lines,
                    media_height,
                )
            });
        assert!(
            estimate - top_gap + 0.5 >= expected,
            "estimate {estimate} must charge the wrapped leading run, the media line, and the \
             trailing run ({leading_lines} + media {media_height} + {trailing_lines}): \
             expected {expected}"
        );
        assert!(
            estimate + 0.5 >= painted,
            "estimate {estimate} must cover the painted row height {painted}"
        );
    }

    #[test]
    fn empty_paragraph_with_block_media_does_not_charge_a_text_line() {
        // Standalone images and display formulas parse as an empty RichText
        // plus a block media box. The wrapped-line helper clamps empty text to
        // one line, but the row paints no text there, so the estimate must be
        // the media span alone.
        let source = "![alt](missing-image-for-estimate.png)\n";
        let mut app = TestAppContext::single();
        let (reader, cx) = app.add_window_view(|window, cx| {
            Reader::new(source.to_owned(), None, Vec::new(), window, cx)
        });
        cx.update_window_entity(&reader, |reader, _, _| {
            reader.font_size = 16.;
            reader.content_width = 760.;
            reader.viewport_width = 760.;
            let row = reader
                .rows
                .iter()
                .position(|row| {
                    matches!(&row.kind, RowKind::Paragraph { text, media }
                        if text.text.is_empty()
                            && !media.is_empty()
                            && media
                                .iter()
                                .all(|media| media.placement == MediaPlacement::Block))
                })
                .expect("standalone block media paragraph");
            let RowKind::Paragraph { text, media } = &reader.rows[row].kind else {
                unreachable!();
            };
            let width = reader.row_content_width(&reader.rows[row]);
            let line_height = 16. * READING_LINE_RATIO;
            let media_span = reader.estimated_media_span(text, media, width, 16., line_height);
            let content = reader.estimated_height(row) - reader.estimated_top_gap(row);
            assert!(
                (content - media_span).abs() < 0.01,
                "a block-media-only paragraph must not charge an empty text line: \
                 content {content} vs media span {media_span}"
            );
        });
    }

    #[test]
    fn block_media_multiline_caption_uses_the_painted_caption_line_height() {
        let directory = tempfile::tempdir().unwrap();
        let document_path = directory.path().join("note.md");
        RgbaImage::from_pixel(10, 2, image::Rgba([20, 40, 60, 255]))
            .save(directory.path().join("tiny.png"))
            .unwrap();
        let caption = "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu \
                       nu xi omicron pi rho sigma tau upsilon phi chi psi omega";
        let source = format!("![{caption}](tiny.png)\n");
        let mut app = TestAppContext::single();
        let (reader, cx) = app.add_window_view(|window, cx| {
            Reader::new(source, Some(document_path.clone()), Vec::new(), window, cx)
        });
        cx.simulate_resize(size(px(760.), px(600.)));
        cx.update_window_entity(&reader, |reader, _, _| {
            reader.font_size = 16.;
            reader.content_width = 760.;
            reader.viewport_width = 760.;
            reader.media.remember_footprint(
                MediaIdentity {
                    kind: MediaKind::Image,
                    source: "tiny.png".into(),
                    document_path: Some(document_path.clone()),
                },
                MediaIntrinsic {
                    width: 10.,
                    height: 2.,
                    pixel_scale: 1.,
                },
            );
            reader.reset_list();
        });
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        for _ in 0..4 {
            draw(cx);
            cx.run_until_parked();
        }

        let (row, estimate, expected, painted) = reader.read_with(&cx.cx, |reader, _| {
            let row = reader
                .rows
                .iter()
                .position(|row| {
                    matches!(&row.kind, RowKind::Paragraph { text, media }
                        if text.text.is_empty()
                            && media.len() == 1
                            && media[0].placement == MediaPlacement::Block
                            && media[0].caption.is_some())
                })
                .expect("standalone image with a caption");
            let RowKind::Paragraph { media, .. } = &reader.rows[row].kind else {
                unreachable!();
            };
            let width = reader.row_content_width(&reader.rows[row]);
            let line = reader.body_size(&reader.rows[row]) * READING_LINE_RATIO;
            let display = reader
                .media_display_height(&media[0], width)
                .expect("recorded footprint");
            let caption_lines = estimated_wrapped_lines(caption, MEDIA_CAPTION_FONT_SIZE, width);
            assert!(
                caption_lines >= 2.,
                "the fixture caption must wrap: {caption_lines} lines"
            );
            let expected = display
                + MEDIA_BLOCK_MARGIN
                + media_geometry::MEDIA_CAPTION_GAP
                + caption_lines * MEDIA_CAPTION_LINE;
            let estimate = reader.estimated_height(row) - reader.estimated_top_gap(row);
            let painted = reader
                .list
                .bounds_for_item(row)
                .map(|bounds| f32::from(bounds.size.height))
                .unwrap_or(0.);
            let media_estimate = reader.estimated_media_height(&media[0], width, line);
            assert!(
                (media_estimate - expected).abs() < 0.01,
                "caption estimate {media_estimate} must use the painted {expected} line height"
            );
            (row, estimate, expected, painted)
        });
        assert!(
            estimate + 1.5 >= painted,
            "row {row}: estimate {estimate} must cover painted {painted} \
             (expected content {expected})"
        );
    }

    #[test]
    fn marker_rows_with_short_block_media_charge_their_marker_line() {
        // A 10x2 image plus its 16pt block margin is shorter than a 16px body
        // line. List/footnote markers, disclosure toggles, and heading fold
        // indicators still paint a full line, so the estimate must not fall
        // below it.
        let directory = tempfile::tempdir().unwrap();
        let document_path = directory.path().join("note.md");
        RgbaImage::from_pixel(10, 2, image::Rgba([20, 40, 60, 255]))
            .save(directory.path().join("tiny.png"))
            .unwrap();
        let source = concat!(
            "Intro paragraph.\n\n",
            "- ![](tiny.png)\n\n",
            "# ![](tiny.png)\n\nHeading body.\n\n",
            "<details open>\n<summary>![](tiny.png)</summary>\n\nDetails body.\n\n</details>\n\n",
            "[^1]: ![](tiny.png)\n\nReference[^1].\n",
        );
        let mut app = TestAppContext::single();
        let (reader, cx) = app.add_window_view(|window, cx| {
            Reader::new(
                source.to_owned(),
                Some(document_path.clone()),
                Vec::new(),
                window,
                cx,
            )
        });
        cx.simulate_resize(size(px(760.), px(1400.)));
        cx.update_window_entity(&reader, |reader, _, _| {
            reader.font_size = 16.;
            reader.content_width = 760.;
            reader.viewport_width = 760.;
            let identities = reader
                .rows
                .iter()
                .flat_map(|row| match &row.kind {
                    RowKind::Heading { media, .. }
                    | RowKind::List { media, .. }
                    | RowKind::Footnote { media, .. }
                    | RowKind::DetailsSummary { media, .. } => media.as_slice(),
                    _ => &[],
                })
                .filter(|media| media.kind == MediaKind::Image)
                .map(|media| MediaIdentity {
                    kind: media.kind,
                    source: media.source.clone(),
                    document_path: Some(document_path.clone()),
                })
                .collect::<Vec<_>>();
            for identity in identities {
                reader.media.remember_footprint(
                    identity,
                    MediaIntrinsic {
                        width: 10.,
                        height: 2.,
                        pixel_scale: 1.,
                    },
                );
            }
            reader.reset_list();
        });
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        for _ in 0..4 {
            draw(cx);
            cx.run_until_parked();
        }

        let checked = reader.read_with(&cx.cx, |reader, _| {
            let mut checked = 0;
            for (index, row) in reader.rows.iter().enumerate() {
                let (label, text, media) = match &row.kind {
                    RowKind::Heading { text, media, .. } => ("heading", text, media),
                    RowKind::List { text, media, .. } => ("list", text, media),
                    RowKind::Footnote { text, media, .. } => ("footnote", text, media),
                    RowKind::DetailsSummary { text, media, .. } => ("details", text, media),
                    _ => continue,
                };
                // Each marker/fold cell uses its row's own font size.
                let line_height = match &row.kind {
                    RowKind::Footnote { .. } => reader.footnote_size() * READING_LINE_RATIO,
                    RowKind::Heading { level, .. } => {
                        reader.heading_size(*level) * READING_HEADING_RATIO
                    }
                    _ => reader.body_size(row) * READING_LINE_RATIO,
                };
                if !text.text.is_empty()
                    || media.is_empty()
                    || !media
                        .iter()
                        .all(|media| media.placement == MediaPlacement::Block)
                {
                    continue;
                }
                let Some(bounds) = reader.list.bounds_for_item(index) else {
                    continue;
                };
                let estimate = reader.estimated_height(index);
                let content = estimate - reader.estimated_top_gap(index);
                assert!(
                    content + 0.5 >= line_height,
                    "{label}: short block media must still reserve the marker line: {content}"
                );
                assert!(
                    estimate + 0.5 >= f32::from(bounds.size.height),
                    "{label}: estimate {estimate} must cover painted {}",
                    f32::from(bounds.size.height)
                );
                checked += 1;
            }
            checked
        });
        assert_eq!(
            checked, 4,
            "one measured block-media row of each marker kind"
        );
    }

    #[test]
    fn foldable_heading_estimate_uses_the_full_row_width_for_block_media() {
        // The fold triangle hangs in the left gutter via a negative margin, so
        // the heading body still spans the whole row. A width-constrained block
        // image must therefore be estimated at `row_content_width`, not 16px
        // less; otherwise the virtual row is too short and the media clips.
        let directory = tempfile::tempdir().unwrap();
        let document_path = directory.path().join("note.md");
        RgbaImage::from_pixel(2000, 500, image::Rgba([20, 40, 60, 255]))
            .save(directory.path().join("wide.png"))
            .unwrap();
        let source = "# ![](wide.png)\n\nHeading body.\n";
        let mut app = TestAppContext::single();
        let (reader, cx) = app.add_window_view(|window, cx| {
            Reader::new(
                source.to_owned(),
                Some(document_path.clone()),
                Vec::new(),
                window,
                cx,
            )
        });
        cx.update_window_entity(&reader, |reader, _, _| {
            reader.font_size = 16.;
            reader.content_width = 760.;
            reader.viewport_width = 760.;
            let identities = reader
                .rows
                .iter()
                .flat_map(|row| match &row.kind {
                    RowKind::Heading { media, .. } => media.as_slice(),
                    _ => &[],
                })
                .filter(|media| media.kind == MediaKind::Image)
                .map(|media| MediaIdentity {
                    kind: media.kind,
                    source: media.source.clone(),
                    document_path: Some(document_path.clone()),
                })
                .collect::<Vec<_>>();
            for identity in identities {
                reader.media.remember_footprint(
                    identity,
                    MediaIntrinsic {
                        width: 2000.,
                        height: 500.,
                        pixel_scale: 1.,
                    },
                );
            }
            reader.reset_list();
        });

        reader.read_with(&cx.cx, |reader, _| {
            let index = reader
                .rows
                .iter()
                .position(|row| {
                    row.foldable_heading
                        && matches!(
                            &row.kind,
                            RowKind::Heading { media, .. } if !media.is_empty()
                        )
                })
                .expect("foldable heading with a block image");
            let RowKind::Heading { level, text, media } = &reader.rows[index].kind else {
                unreachable!();
            };
            let width = reader.row_content_width(&reader.rows[index]);
            let heading = reader.heading_size(*level);
            let heading_line = heading * READING_HEADING_RATIO;
            let lines = estimated_text_lines_for_media(text, media, heading, width);
            let full_span = reader.estimated_media_span(text, media, width, heading, heading_line);
            let narrow_span = reader.estimated_media_span(
                text,
                media,
                (width - FOLD_INDICATOR_SIZE).max(1.),
                heading,
                heading_line,
            );
            assert!(
                full_span - narrow_span > 1.,
                "fixture image must be width-constrained: full {full_span}, narrow {narrow_span}"
            );
            let expected = reader.estimated_top_gap(index)
                + estimated_marker_row_height(lines, heading_line, full_span);
            let estimate = reader.estimated_height(index);
            assert!(
                (estimate - expected).abs() < 0.01,
                "foldable heading estimate {estimate} must use the full {width}px row: \
                 expected {expected}"
            );
        });
    }

    #[test]
    fn empty_table_cell_with_inline_media_does_not_charge_a_text_line() {
        let directory = tempfile::tempdir().unwrap();
        let document_path = directory.path().join("note.md");
        RgbaImage::from_pixel(10, 2, image::Rgba([20, 40, 60, 255]))
            .save(directory.path().join("tiny.png"))
            .unwrap();
        // The first header cell has no prose in either table. Only the second
        // one carries an inline image, and its 2px height fits inside the text
        // line, so both rows must reserve the same single line.
        let source = concat!(
            "|  | B |\n| --- | --- |\n| one | two |\n\n",
            "| ![](tiny.png) | B |\n| --- | --- |\n| one | two |\n",
        );
        let mut app = TestAppContext::single();
        let (reader, cx) = app.add_window_view(|window, cx| {
            Reader::new(
                source.to_owned(),
                Some(document_path.clone()),
                Vec::new(),
                window,
                cx,
            )
        });
        cx.simulate_resize(size(px(760.), px(600.)));
        cx.update_window_entity(&reader, |reader, _, _| {
            reader.font_size = 16.;
            reader.content_width = 760.;
            reader.viewport_width = 760.;
            reader.media.remember_footprint(
                MediaIdentity {
                    kind: MediaKind::Image,
                    source: "tiny.png".into(),
                    document_path: Some(document_path.clone()),
                },
                MediaIntrinsic {
                    width: 10.,
                    height: 2.,
                    pixel_scale: 1.,
                },
            );
            reader.reset_list();
        });
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        for _ in 0..4 {
            draw(cx);
            cx.run_until_parked();
        }

        let (empty_row, media_row, empty_content, media_content) =
            reader.read_with(&cx.cx, |reader, _| {
                let mut headers = Vec::new();
                for (index, row) in reader.rows.iter().enumerate() {
                    let RowKind::TableHeader {
                        cells, cell_media, ..
                    } = &row.kind
                    else {
                        continue;
                    };
                    let has_media = cell_media.first().is_some_and(|media| !media.is_empty());
                    if has_media {
                        assert!(
                            cells[0].text.is_empty(),
                            "the fixture cell must not carry text"
                        );
                        assert_eq!(cell_media[0][0].placement, MediaPlacement::Inline);
                    } else {
                        assert!(cells[0].text.is_empty());
                    }
                    headers.push((index, has_media));
                }
                assert_eq!(headers.len(), 2, "two table headers");
                let (empty, media) = if headers[0].1 {
                    (headers[1].0, headers[0].0)
                } else {
                    (headers[0].0, headers[1].0)
                };
                (
                    empty,
                    media,
                    reader.estimated_height(empty) - reader.estimated_top_gap(empty),
                    reader.estimated_height(media) - reader.estimated_top_gap(media),
                )
            });
        assert!(
            media_content <= empty_content + 0.01,
            "an inline image in an empty cell must not add a line: \
             empty {empty_content} vs media {media_content}"
        );
        for row in [empty_row, media_row] {
            let bounds = reader.read_with(&cx.cx, |reader, _| reader.list.bounds_for_item(row));
            if let Some(bounds) = bounds {
                let estimate = reader.read_with(&cx.cx, |reader, _| reader.estimated_height(row));
                assert!(
                    estimate + 1.5 >= f32::from(bounds.size.height),
                    "row {row}: estimate {estimate} must cover painted {}",
                    f32::from(bounds.size.height)
                );
            }
        }
    }

    #[test]
    fn empty_table_cell_packs_multiple_inline_media_on_one_flex_line() {
        let directory = tempfile::tempdir().unwrap();
        let document_path = directory.path().join("note.md");
        RgbaImage::from_pixel(10, 2, image::Rgba([20, 40, 60, 255]))
            .save(directory.path().join("tiny.png"))
            .unwrap();
        // The media header cell has no prose, so its flex row contains only
        // the two images. Both are much narrower than the cell, so they share
        // one line and the row must be as tall as a single image, not the sum
        // of both image heights.
        let source = concat!(
            "|  | B |\n| --- | --- |\n| one | two |\n\n",
            "| ![](tiny.png)![](tiny.png) | B |\n| --- | --- |\n| one | two |\n",
        );
        let mut app = TestAppContext::single();
        let (reader, cx) = app.add_window_view(|window, cx| {
            Reader::new(
                source.to_owned(),
                Some(document_path.clone()),
                Vec::new(),
                window,
                cx,
            )
        });
        cx.simulate_resize(size(px(760.), px(600.)));
        cx.update_window_entity(&reader, |reader, _, _| {
            reader.font_size = 16.;
            reader.content_width = 760.;
            reader.viewport_width = 760.;
            reader.media.remember_footprint(
                MediaIdentity {
                    kind: MediaKind::Image,
                    source: "tiny.png".into(),
                    document_path: Some(document_path.clone()),
                },
                MediaIntrinsic {
                    width: 10.,
                    height: 2.,
                    pixel_scale: 1.,
                },
            );
            reader.reset_list();
        });
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        for _ in 0..4 {
            draw(cx);
            cx.run_until_parked();
        }

        let (empty_row, media_row, empty_content, media_content) =
            reader.read_with(&cx.cx, |reader, _| {
                let mut rows = Vec::new();
                for (index, row) in reader.rows.iter().enumerate() {
                    let RowKind::TableHeader {
                        cells, cell_media, ..
                    } = &row.kind
                    else {
                        continue;
                    };
                    let has_media = cell_media.first().is_some_and(|media| !media.is_empty());
                    if has_media {
                        assert!(
                            cells[0].text.is_empty(),
                            "the fixture cell must not carry text"
                        );
                        assert_eq!(cell_media[0].len(), 2, "both images stay in the cell");
                        assert!(
                            cell_media[0]
                                .iter()
                                .all(|media| media.placement == MediaPlacement::Inline)
                        );
                    } else {
                        assert!(cells[0].text.is_empty());
                    }
                    rows.push((index, has_media));
                }
                assert_eq!(rows.len(), 2, "two table headers");
                let (empty, media) = if rows[0].1 {
                    (rows[1].0, rows[0].0)
                } else {
                    (rows[0].0, rows[1].0)
                };
                (
                    empty,
                    media,
                    reader.estimated_height(empty) - reader.estimated_top_gap(empty),
                    reader.estimated_height(media) - reader.estimated_top_gap(media),
                )
            });
        assert!(
            media_content <= empty_content + 0.01,
            "two narrow inline images in an empty cell must share one flex line: \
             empty {empty_content} vs media {media_content}"
        );
        for row in [empty_row, media_row] {
            let bounds = reader.read_with(&cx.cx, |reader, _| reader.list.bounds_for_item(row));
            if let Some(bounds) = bounds {
                let estimate = reader.read_with(&cx.cx, |reader, _| reader.estimated_height(row));
                assert!(
                    estimate + 1.5 >= f32::from(bounds.size.height),
                    "row {row}: estimate {estimate} must cover painted {}",
                    f32::from(bounds.size.height)
                );
            }
        }
    }

    #[test]
    fn table_estimate_does_not_sum_text_and_inline_media_lines() {
        let directory = tempfile::tempdir().unwrap();
        let document_path = directory.path().join("note.md");
        RgbaImage::from_pixel(10, 2, image::Rgba([20, 40, 60, 255]))
            .save(directory.path().join("tiny.png"))
            .unwrap();
        // The first table has no text or media at all, so its rows paint only
        // padding and borders. The second header pairs one short text line with
        // an image shorter than that line: both share one flex line.
        let source = concat!(
            "|  |  |\n| --- | --- |\n|  |  |\n\n",
            "| hi ![](tiny.png) | B |\n| --- | --- |\n| one | two |\n",
        );
        let mut app = TestAppContext::single();
        let (reader, cx) = app.add_window_view(|window, cx| {
            Reader::new(
                source.to_owned(),
                Some(document_path.clone()),
                Vec::new(),
                window,
                cx,
            )
        });
        cx.simulate_resize(size(px(760.), px(600.)));
        cx.update_window_entity(&reader, |reader, _, _| {
            reader.font_size = 16.;
            reader.content_width = 760.;
            reader.viewport_width = 760.;
            reader.media.remember_footprint(
                MediaIdentity {
                    kind: MediaKind::Image,
                    source: "tiny.png".into(),
                    document_path: Some(document_path.clone()),
                },
                MediaIntrinsic {
                    width: 10.,
                    height: 2.,
                    pixel_scale: 1.,
                },
            );
            reader.reset_list();
        });
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        for _ in 0..4 {
            draw(cx);
            cx.run_until_parked();
        }
        let line = 16. * prose::TABLE_LINE_RATIO;
        let chrome = 2. * prose::TABLE_CELL_Y + TABLE_BORDER;
        let mut rows = Vec::new();
        let mut saw_empty = false;
        let mut saw_short_text_media = false;
        reader.read_with(&cx.cx, |reader, _| {
            for (index, row) in reader.rows.iter().enumerate() {
                match &row.kind {
                    RowKind::TableHeader {
                        cells, cell_media, ..
                    } => {
                        let content =
                            reader.estimated_height(index) - reader.estimated_top_gap(index);
                        if cells.iter().all(|cell| cell.text.is_empty())
                            && cell_media.iter().all(Vec::is_empty)
                        {
                            saw_empty = true;
                            assert!(
                                content + 0.01 < chrome + line,
                                "an all-empty header must not charge a text line: {content}"
                            );
                        } else if cell_media.iter().any(|media| !media.is_empty()) {
                            saw_short_text_media = true;
                            assert!(
                                content < chrome + TABLE_HEADER_MARGIN + 1.5 * line,
                                "text and inline media must share the flex line: {content}"
                            );
                            assert!(
                                content + 0.5 >= chrome + TABLE_HEADER_MARGIN + line,
                                "the shared line must still be charged: {content}"
                            );
                        }
                    }
                    RowKind::TableRow {
                        cells, cell_media, ..
                    } if cells.iter().all(|cell| cell.text.is_empty())
                        && cell_media.iter().all(Vec::is_empty) =>
                    {
                        let content =
                            reader.estimated_height(index) - reader.estimated_top_gap(index);
                        saw_empty = true;
                        assert!(
                            content + 0.01 < chrome + line,
                            "an all-empty body row must not charge a text line: {content}"
                        );
                    }
                    _ => {}
                }
                rows.push(index);
            }
        });
        assert!(saw_empty, "fixture must include an all-empty table row");
        assert!(
            saw_short_text_media,
            "fixture must include short text beside inline media"
        );
        for row in rows {
            let Some(bounds) =
                reader.read_with(&cx.cx, |reader, _| reader.list.bounds_for_item(row))
            else {
                continue;
            };
            let estimate = reader.read_with(&cx.cx, |reader, _| reader.estimated_height(row));
            assert!(
                estimate + 1.5 >= f32::from(bounds.size.height),
                "row {row}: estimate {estimate} must cover painted {}",
                f32::from(bounds.size.height)
            );
        }
    }

    #[test]
    fn wrapping_table_cell_text_and_inline_media_stack_in_the_estimate() {
        let directory = tempfile::tempdir().unwrap();
        let document_path = directory.path().join("note.md");
        RgbaImage::from_pixel(300, 200, image::Rgba([20, 40, 60, 255]))
            .save(directory.path().join("wide.png"))
            .unwrap();
        // Every body cell carries long prose plus a wide inline image. The
        // prose max-content exceeds the cell width, so text and image cannot
        // share one flex line: the painted cell stacks the wrapped text block
        // above the image. `max(text_lines, media_lines)` charged only the
        // taller side, so a long table under-reserved its total height.
        let cell = "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi rho sigma tau";
        let mut source = String::from("| Alpha | Beta |\n| --- | --- |\n");
        for _ in 0..8 {
            source.push_str(&format!("| {cell} ![](wide.png) | short |\n"));
        }
        let mut app = TestAppContext::single();
        let (reader, cx) = app.add_window_view(|window, cx| {
            Reader::new(source, Some(document_path.clone()), Vec::new(), window, cx)
        });
        cx.simulate_resize(size(px(760.), px(600.)));
        cx.update_window_entity(&reader, |reader, _, _| {
            reader.font_size = 16.;
            reader.content_width = 760.;
            reader.viewport_width = 760.;
            reader.media.remember_footprint(
                MediaIdentity {
                    kind: MediaKind::Image,
                    source: "wide.png".into(),
                    document_path: Some(document_path.clone()),
                },
                MediaIntrinsic {
                    width: 300.,
                    height: 200.,
                    pixel_scale: 1.,
                },
            );
            reader.reset_list();
        });
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        for _ in 0..4 {
            draw(cx);
            cx.run_until_parked();
        }

        let line = 16. * prose::TABLE_LINE_RATIO;
        let chrome = 2. * prose::TABLE_CELL_Y + TABLE_BORDER;
        let mut painted = 0;
        reader.read_with(&cx.cx, |reader, _| {
            for (index, row) in reader.rows.iter().enumerate() {
                let RowKind::TableRow {
                    cells,
                    cell_media,
                    metrics,
                    ..
                } = &row.kind
                else {
                    continue;
                };
                let Some(media) = cell_media.first().and_then(|media| media.first()) else {
                    continue;
                };
                let width = reader.row_content_width(&reader.rows[index]);
                let layout = metrics.resolve(reader.font_size, width);
                let cell_width = (layout.widths[0] - 2. * prose::TABLE_CELL_X).max(1.);
                let table_size = prose::table_font_size(reader.font_size);
                let text_lines = estimated_wrapped_lines(&cells[0].text, table_size, cell_width);
                let (display_width, display_height) = reader
                    .media_display_size_for_row(media, cell_width)
                    .expect("the wide image must have a decoded footprint");
                assert!(
                    estimated_text_max_width(&cells[0].text, table_size) + display_width
                        > cell_width,
                    "the fixture text and image must not share one flex line"
                );
                let content = reader.estimated_height(index) - reader.estimated_top_gap(index);
                assert!(
                    content + 0.5 >= chrome + text_lines * line + display_height,
                    "row {index}: the stacked text block ({text_lines} lines) and image \
                     ({display_height}px) must both be charged, got {content}"
                );
                if let Some(bounds) = reader.list.bounds_for_item(index) {
                    painted += 1;
                    let estimate = reader.estimated_height(index);
                    assert!(
                        estimate + 0.5 >= f32::from(bounds.size.height),
                        "row {index}: estimate {estimate} must cover painted {}",
                        f32::from(bounds.size.height)
                    );
                }
            }
        });
        assert!(
            painted > 0,
            "the table must paint at least one long body row"
        );
    }

    #[test]
    fn table_cell_text_around_a_wide_media_charges_both_text_runs() {
        let directory = tempfile::tempdir().unwrap();
        let document_path = directory.path().join("note.md");
        RgbaImage::from_pixel(900, 200, image::Rgba([20, 40, 60, 255]))
            .save(directory.path().join("wide.png"))
            .unwrap();
        // The image is wider than its cell, so it cannot share the first flex
        // line with the leading text. The trailing text is a separate
        // max-content flex item and must wrap onto a third line. The old
        // estimate charged the concatenated text line plus the media box and
        // missed that trailing line.
        let cell = "before ![](wide.png) after";
        let mut source = String::from("| Alpha | Beta |\n| --- | --- |\n");
        for _ in 0..4 {
            source.push_str(&format!("| {cell} | short |\n"));
        }
        let mut app = TestAppContext::single();
        let (reader, cx) = app.add_window_view(|window, cx| {
            Reader::new(source, Some(document_path.clone()), Vec::new(), window, cx)
        });
        cx.simulate_resize(size(px(620.), px(600.)));
        cx.update_window_entity(&reader, |reader, _, _| {
            reader.font_size = 16.;
            reader.content_width = 620.;
            reader.viewport_width = 620.;
            reader.media.remember_footprint(
                MediaIdentity {
                    kind: MediaKind::Image,
                    source: "wide.png".into(),
                    document_path: Some(document_path.clone()),
                },
                MediaIntrinsic {
                    width: 900.,
                    height: 200.,
                    pixel_scale: 1.,
                },
            );
            reader.reset_list();
        });
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        for _ in 0..4 {
            draw(cx);
            cx.run_until_parked();
        }

        let line = 16. * prose::TABLE_LINE_RATIO;
        let chrome = 2. * prose::TABLE_CELL_Y + TABLE_BORDER;
        let mut painted = 0;
        reader.read_with(&cx.cx, |reader, _| {
            for (index, row) in reader.rows.iter().enumerate() {
                let RowKind::TableRow {
                    cells,
                    cell_media,
                    metrics,
                    ..
                } = &row.kind
                else {
                    continue;
                };
                let Some(media) = cell_media.first().and_then(|media| media.first()) else {
                    continue;
                };
                let width = reader.row_content_width(&reader.rows[index]);
                let layout = metrics.resolve(reader.font_size, width);
                let cell_width = (layout.widths[0] - 2. * prose::TABLE_CELL_X).max(1.);
                let table_size = prose::table_font_size(reader.font_size);
                let (display_width, display_height) = reader
                    .media_display_size_for_row(media, cell_width)
                    .expect("the wide image must have a decoded footprint");
                assert!(
                    display_width > cell_width,
                    "row {index}: the fixture media must own a whole flex line, \
                     media {display_width} vs cell {cell_width}"
                );
                assert!(
                    estimated_text_max_width("before ", table_size) + display_width > cell_width,
                    "row {index}: leading text must be pushed off the media line"
                );
                assert!(cells[0].text.ends_with("after"));
                let content = reader.estimated_height(index) - reader.estimated_top_gap(index);
                let expected = chrome + 2. * line + display_height.max(line);
                assert!(
                    content + 0.5 >= expected,
                    "row {index}: leading text, media, and trailing text must each be \
                     charged ({expected}px expected), got {content}"
                );
                if let Some(bounds) = reader.list.bounds_for_item(index) {
                    painted += 1;
                    let estimate = reader.estimated_height(index);
                    assert!(
                        estimate + 0.5 >= f32::from(bounds.size.height),
                        "row {index}: estimate {estimate} must cover painted {}",
                        f32::from(bounds.size.height)
                    );
                }
            }
        });
        assert!(painted > 0, "the table must paint at least one body row");
    }

    #[test]
    fn block_media_only_text_rows_do_not_charge_a_text_line() {
        let empty = RichText::default();
        let mut block_media = MediaSpec {
            kind: MediaKind::Image,
            source: "missing-image-for-estimate.png".into(),
            caption: None,
            line: 1,
            placement: MediaPlacement::Block,
            offset: 0,
            width: None,
            source_id: None,
        };
        assert_eq!(
            estimated_text_lines_for_media(&empty, &[block_media.clone()], 16., 760.),
            0.
        );

        // Inline media shares the painted flex line with text, so an empty
        // text run still pays its one-line minimum.
        block_media.placement = MediaPlacement::Inline;
        assert_eq!(
            estimated_text_lines_for_media(&empty, &[block_media.clone()], 16., 760.),
            estimated_wrapped_lines("", 16., 760.)
        );

        // Prose plus block media charges the prose lines; no media also keeps
        // the empty text line.
        let prose = RichText {
            text: "caption".into(),
            ..RichText::default()
        };
        assert_eq!(
            estimated_text_lines_for_media(&prose, &[block_media.clone()], 16., 760.),
            estimated_wrapped_lines("caption", 16., 760.)
        );
        assert_eq!(
            estimated_text_lines_for_media(&empty, &[], 16., 760.),
            estimated_wrapped_lines("", 16., 760.)
        );
    }

    #[test]
    fn plain_text_paragraph_estimate_skips_flex_packing() {
        // Rows without inline media cannot gain anything from the greedy flex
        // model: the only flex item is the prose run itself. The estimate must
        // short-circuit to `estimated_wrapped_lines` instead of rescanning the
        // text through `FlexLine::place`.
        let source = "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu \
                      nu xi omicron pi rho sigma tau upsilon phi chi psi omega\n";
        let mut app = TestAppContext::single();
        let (reader, cx) = app.add_window_view(|window, cx| {
            Reader::new(source.to_owned(), None, Vec::new(), window, cx)
        });
        cx.update_window_entity(&reader, |reader, _, _| {
            reader.font_size = 16.;
            reader.content_width = 760.;
            reader.viewport_width = 760.;
            let row = reader
                .rows
                .iter()
                .position(
                    |row| matches!(&row.kind, RowKind::Paragraph { media, .. } if media.is_empty()),
                )
                .expect("plain text paragraph");
            let RowKind::Paragraph { text, media } = &reader.rows[row].kind else {
                unreachable!();
            };
            let width = reader.row_content_width(&reader.rows[row]);
            let line_height = 16. * READING_LINE_RATIO;
            let expected = estimated_wrapped_lines(&text.text, 16., width) * line_height;

            reset_flex_pack_runs();
            let flex_height =
                reader.estimated_rich_flex_height(text, media, 16., width, line_height);
            let span = reader.estimated_media_span(text, media, width, 16., line_height);

            assert_eq!(
                flex_pack_runs(),
                0,
                "plain text rows must not enter the flex packing model"
            );
            assert!(
                (flex_height - expected).abs() < 0.01,
                "short-circuit {flex_height} must match the wrapped-line model {expected}"
            );
            assert_eq!(span, 0., "plain text rows have no media span");
        });
    }

    #[test]
    fn footnote_inline_media_paints_inside_the_definition_line() {
        // A definition with three inline formulas in the middle of its prose.
        // The estimate packs them onto the flex line; painting each one as a
        // separate block after the sentence both undercounts height and moves
        // the formulas below the prose.
        let source = "Body[^n].\n\n[^n]: 见 $a$、$b$、$c$。\n";
        let mut app = TestAppContext::single();
        let (reader, cx) = app.add_window_view(|window, cx| {
            Reader::new(source.to_owned(), None, Vec::new(), window, cx)
        });
        cx.simulate_resize(size(px(760.), px(600.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        let footnote_row = cx.update_window_entity(&reader, |reader, _, _| {
            reader.font_size = 16.;
            reader.content_width = 760.;
            reader.viewport_width = 760.;
            let row = reader
                .rows
                .iter()
                .position(|row| matches!(row.kind, RowKind::Footnote { .. }))
                .expect("footnote row");
            let RowKind::Footnote { media, .. } = &reader.rows[row].kind else {
                unreachable!();
            };
            assert_eq!(
                media.len(),
                3,
                "the fixture must hold three inline formulas"
            );
            for media in media {
                assert_eq!(media.placement, MediaPlacement::Inline);
                reader.media.remember_footprint(
                    MediaIdentity {
                        kind: media.kind,
                        source: media.source.clone(),
                        document_path: None,
                    },
                    // ~150x30 painted each; all three fit on one flex line.
                    MediaIntrinsic {
                        width: 300.,
                        height: 60.,
                        pixel_scale: 1.,
                    },
                );
            }
            reader.reset_list();
            row
        });
        draw(cx);
        draw(cx);

        let (estimate, painted, expected, top_gap) = reader.read_with(&cx.cx, |reader, _| {
            let RowKind::Footnote {
                text,
                media,
                backlink,
                ..
            } = &reader.rows[footnote_row].kind
            else {
                panic!("footnote row");
            };
            let size = reader.footnote_size();
            let line_height = size * READING_LINE_RATIO;
            let width = reader.row_content_width(&reader.rows[footnote_row]);
            let marker_width = size * 1.5;
            let gap = (size * 0.35).max(4.);
            let backlink_width = if backlink.is_some() { gap + size } else { 0. };
            let text_width = (width - marker_width - gap - backlink_width).max(1.);
            let text_lines = estimated_wrapped_lines(&text.text, size, text_width);
            let media_height = media
                .iter()
                .map(|media| reader.estimated_media_height(media, text_width, line_height))
                .fold(0., f32::max);
            // All three boxes share the first flex line with the prose, so the
            // row is the text lines plus the tallest box's excess.
            let expected = text_lines * line_height + (media_height - line_height).max(0.);
            let bounds = reader
                .list
                .bounds_for_item(footnote_row)
                .expect("the footnote row must be measured");
            (
                reader.estimated_height(footnote_row),
                f32::from(bounds.size.height),
                expected,
                reader.estimated_top_gap(footnote_row),
            )
        });
        assert!(
            estimate - top_gap + 0.5 >= expected,
            "footnote estimate {estimate} must include the inline flex line: expected {expected}"
        );
        assert!(
            estimate + 0.5 >= painted,
            "footnote estimate {estimate} must cover the painted row height {painted}"
        );
        // Stacking the three blocks after the prose would add three media
        // boxes (~90pt) instead of sharing one flex line.
        assert!(
            painted - top_gap <= expected + 2.,
            "the painted footnote must keep media on the prose line: painted {} vs expected {expected}",
            painted - top_gap
        );

        // Paint order: all three inline media sit on the same flex line.
        // Debug selectors are only recorded with `debug_assertions`, so the
        // release-profile suite skips this positional probe.
        if cfg!(debug_assertions) {
            let bounds = |index: usize| -> &'static str {
                Box::leak(format!("reader-media-slot-{footnote_row}-{index}").into_boxed_str())
            };
            let first = cx
                .debug_bounds(bounds(0))
                .expect("first inline media must be painted");
            let second = cx
                .debug_bounds(bounds(1))
                .expect("second inline media must be painted");
            let third = cx
                .debug_bounds(bounds(2))
                .expect("third inline media must be painted");
            assert!(
                (first.center().y - second.center().y).abs() < px(1.5),
                "inline formulas must share the first flex line: {first:?} vs {second:?}"
            );
            assert!(
                (first.center().y - third.center().y).abs() < px(1.5),
                "inline formulas must share the first flex line: {first:?} vs {third:?}"
            );
        }
    }

    #[test]
    fn code_line_estimate_is_an_upper_bound_for_word_wrapping() {
        // 20 long URL tokens separated by spaces. `ceil(chars / columns)`
        // reported ~15 rows because it ignored the unused tail of each row;
        // the painted result is one URL per row.
        let url = format!("https://example.com/{}", "a".repeat(16));
        let line = std::iter::repeat_n(url.as_str(), 20)
            .collect::<Vec<_>>()
            .join(" ");
        let source = format!("```\n{line}\n```\n");
        let mut app = TestAppContext::single();
        let (reader, cx) =
            app.add_window_view(|window, cx| Reader::new(source, None, Vec::new(), window, cx));
        cx.simulate_resize(size(px(600.), px(500.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        draw(cx);
        draw(cx);

        let (estimate, painted) = reader.read_with(&cx.cx, |reader, _| {
            let row = reader
                .rows
                .iter()
                .position(|row| matches!(row.kind, RowKind::Code { .. }))
                .expect("code row");
            let bounds = reader
                .list
                .bounds_for_item(row)
                .expect("the visible code row must be measured");
            let line_height = reader.code_line_height();
            let content = f32::from(bounds.size.height)
                - reader.estimated_top_gap(row)
                - 2. * CODE_VERTICAL_PADDING;
            let painted = (content / line_height).round().max(1.);
            let RowKind::Code { text, .. } = &reader.rows[row].kind else {
                unreachable!()
            };
            let code_width =
                reader.row_content_width(&reader.rows[row]) - 2. * CODE_HORIZONTAL_PADDING;
            (
                estimated_code_lines(text, reader.font_size, code_width),
                painted,
            )
        });
        assert!(
            estimate >= painted,
            "code estimation must be an upper bound: estimate={estimate}, painted={painted}"
        );
    }

    #[test]
    fn paragraph_estimate_is_an_upper_bound_for_wide_glyphs() {
        // Every paragraph is 200 `W`s with no spaces. The old 0.56em model
        // estimated fewer rows than the shaped font paints, which shrank the
        // virtual list and made the real bottom unreachable.
        let paragraph = "W".repeat(200);
        let source = std::iter::repeat_n(paragraph.as_str(), 4)
            .collect::<Vec<_>>()
            .join("\n\n");
        let mut app = TestAppContext::single();
        let (reader, cx) =
            app.add_window_view(|window, cx| Reader::new(source, None, Vec::new(), window, cx));
        cx.simulate_resize(size(px(640.), px(800.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        draw(cx);
        draw(cx);

        let checked = reader.read_with(&cx.cx, |reader, _| {
            let mut checked = 0;
            for (index, row) in reader.rows.iter().enumerate() {
                let RowKind::Paragraph { text, .. } = &row.kind else {
                    continue;
                };
                let Some(bounds) = reader.list.bounds_for_item(index) else {
                    continue;
                };
                let size = reader.body_size(row);
                let line_height = size * READING_LINE_RATIO;
                let estimate =
                    estimated_wrapped_lines(&text.text, size, reader.row_content_width(row));
                let painted = ((f32::from(bounds.size.height) - reader.estimated_top_gap(index))
                    / line_height)
                    .round()
                    .max(1.);
                assert!(
                    painted > 1.,
                    "fixture must wrap the wide glyph run: {painted} painted rows"
                );
                assert!(
                    estimate >= painted,
                    "Reader estimate {estimate} must not undershoot {painted} painted rows of {}",
                    text.text.chars().count()
                );
                checked += 1;
            }
            checked
        });
        assert!(
            checked > 0,
            "at least one wide-glyph paragraph must be measured"
        );
    }

    #[test]
    fn inline_code_estimate_uses_the_monospace_advance() {
        // Eight-character code words made of narrow `i` glyphs. The prose model
        // charges each `i` 0.5em and a space 0.56em, while the mono font paints
        // 0.6em per cell, so a long inline-code span wraps to more rows than
        // the proportional estimate predicted.
        let code = std::iter::repeat_n("iiiiiiii", 20)
            .collect::<Vec<_>>()
            .join(" ");
        let source = format!("`{code}`\n");
        let mut app = TestAppContext::single();
        let (reader, cx) =
            app.add_window_view(|window, cx| Reader::new(source, None, Vec::new(), window, cx));
        cx.simulate_resize(size(px(420.), px(600.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        draw(cx);
        draw(cx);

        let (prose_estimate, estimate, painted) = reader.read_with(&cx.cx, |reader, _| {
            let row = reader
                .rows
                .iter()
                .position(|row| {
                    matches!(
                        &row.kind,
                        RowKind::Paragraph { text, .. } if !text.code_ranges.is_empty()
                    )
                })
                .expect("inline-code paragraph");
            let RowKind::Paragraph { text, .. } = &reader.rows[row].kind else {
                unreachable!();
            };
            let size = reader.body_size(&reader.rows[row]);
            let width = reader.row_content_width(&reader.rows[row]);
            let line_height = size * READING_LINE_RATIO;
            let bounds = reader
                .list
                .bounds_for_item(row)
                .expect("the inline-code row must be measured");
            let painted = ((f32::from(bounds.size.height) - reader.estimated_top_gap(row))
                / line_height)
                .round()
                .max(1.);
            (
                estimated_wrapped_lines(&text.text, size, width),
                estimated_rich_wrapped_lines(text, size, width),
                painted,
            )
        });
        assert!(
            painted > prose_estimate,
            "fixture must expose the proportional undercount: \
             prose={prose_estimate}, painted={painted}"
        );
        assert!(
            estimate >= painted,
            "inline code estimate {estimate} must cover {painted} painted rows"
        );
    }

    #[test]
    fn unmeasured_tall_row_anchor_is_reprojected_after_measurement() {
        let tall = "The quick brown fox jumps over the lazy dog. ".repeat(120);
        let mut source = String::new();
        for index in 0..60 {
            source.push_str(&format!("Filler paragraph {index}.\n\n"));
        }
        source.push_str(&tall);
        source.push_str("\n\n");
        for index in 0..40 {
            source.push_str(&format!("Trailing paragraph {index}.\n\n"));
        }
        let mut app = TestAppContext::single();
        let (reader, cx) =
            app.add_window_view(|window, cx| Reader::new(source, None, Vec::new(), window, cx));
        cx.simulate_resize(size(px(520.), px(360.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        draw(cx);
        draw(cx);

        let (tall_row, anchor) = reader.read_with(&cx.cx, |reader, _| {
            let row = reader
                .rows
                .iter()
                .position(|row| {
                    matches!(&row.kind, RowKind::Paragraph { text, .. } if text.text.starts_with("The quick"))
                })
                .expect("tall paragraph row");
            assert!(
                reader.list.bounds_for_item(row).is_none(),
                "the tall row must start unmeasured"
            );
            (row, row_anchor(&reader.rows[row], 0.5))
        });
        assert_eq!(anchor.intra_row, 0.5);
        assert!(reader.read_with(&cx.cx, |reader, _| {
            reader.list.bounds_for_item(tall_row).is_none()
        }));

        cx.update_window_entity(&reader, |reader, _, cx| {
            assert!(reader.scroll_to_anchor(anchor, cx));
        });
        let mut settled = None;
        for _ in 0..6 {
            draw(cx);
            let current = cx.update_window_entity(&reader, |reader, _, _| reader.viewport_anchor());
            if let Some(current) = current {
                settled = Some(current);
                if current.source_line == anchor.source_line
                    && (current.intra_row - anchor.intra_row).abs() <= 0.05
                {
                    break;
                }
            }
        }
        let settled = settled.expect("viewport anchor after measurement");
        assert_eq!(settled.source_line, anchor.source_line);
        assert!(
            (settled.intra_row - anchor.intra_row).abs() <= 0.05,
            "lazy measurement must re-project the intra-row anchor: {anchor:?} -> {settled:?}"
        );
    }

    #[test]
    fn resize_and_typography_changes_preserve_the_reading_anchor() {
        let source = (0..120)
            .map(|index| format!("Paragraph {index} with a stable reading position."))
            .collect::<Vec<_>>()
            .join("\n\n");
        let mut app = TestAppContext::single();
        let (reader, cx) =
            app.add_window_view(|window, cx| Reader::new(source, None, Vec::new(), window, cx));
        cx.simulate_resize(size(px(720.), px(500.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        draw(cx);
        draw(cx);

        let (target_row, anchor) = reader.read_with(&cx.cx, |reader, _| {
            let row = 40.min(reader.rows.len() - 1);
            (row, row_anchor(&reader.rows[row], 0.4))
        });
        cx.update_window_entity(&reader, |reader, _, cx| {
            assert!(reader.scroll_to_anchor(anchor, cx));
        });
        for _ in 0..4 {
            draw(cx);
        }
        let before = cx
            .update_window_entity(&reader, |reader, _, _| reader.viewport_anchor())
            .expect("anchor before width change");
        assert_eq!(before.source_line, anchor.source_line);

        // Width changes invalidate every lazy estimate. The semantic anchor
        // must survive even though the row heights change.
        cx.simulate_resize(size(px(430.), px(500.)));
        for _ in 0..6 {
            draw(cx);
        }
        let after_resize = cx
            .update_window_entity(&reader, |reader, _, _| reader.viewport_anchor())
            .expect("anchor after resize");
        assert_eq!(after_resize.source_line, before.source_line);
        assert!(
            (after_resize.intra_row - before.intra_row).abs() <= 0.05,
            "resize lost the intra-row anchor: {before:?} -> {after_resize:?}"
        );

        cx.update_window_entity(&reader, |reader, _, cx| {
            reader.set_typography(20., 760., cx);
        });
        for _ in 0..6 {
            draw(cx);
        }
        let after_size = cx
            .update_window_entity(&reader, |reader, _, _| reader.viewport_anchor())
            .expect("anchor after font size change");
        assert_eq!(after_size.source_line, after_resize.source_line);
        assert!(
            (after_size.intra_row - after_resize.intra_row).abs() <= 0.05,
            "font size change lost the intra-row anchor: {after_resize:?} -> {after_size:?}"
        );

        // The Reader inherits the writing font family, so a family-only change
        // reaches it as another set_typography call with identical size/width.
        // It must invalidate measured heights instead of returning early.
        let far_row = (target_row + 20)
            .min(reader.read_with(&cx.cx, |reader, _| reader.rows.len().saturating_sub(1)));
        cx.update_window_entity(&reader, |reader, _, cx| {
            reader.known_heights.insert(far_row, 9_999.);
            reader.set_typography(20., 760., cx);
            assert!(
                !reader.known_heights.contains_key(&far_row),
                "an unchanged size/width call still represents a possible font-family change"
            );
        });
        for _ in 0..6 {
            draw(cx);
        }
        let after_family = cx
            .update_window_entity(&reader, |reader, _, _| reader.viewport_anchor())
            .expect("anchor after font-family invalidation");
        assert_eq!(after_family.source_line, after_size.source_line);
        assert!(
            (after_family.intra_row - after_size.intra_row).abs() <= 0.05,
            "font family invalidation lost the intra-row anchor: {after_size:?} -> {after_family:?}"
        );
    }

    #[test]
    fn resize_drag_defers_document_wide_estimate_passes_and_keeps_anchor() {
        // Hundreds of rows make a per-frame full-document estimate pass
        // observable through the pass counter.
        let source = (0..400)
            .map(|index| {
                format!(
                    "Paragraph {index} with enough words to wrap in a narrow column and make the \
                     estimate pass non-trivial."
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        let mut app = TestAppContext::single();
        let (reader, cx) =
            app.add_window_view(|window, cx| Reader::new(source, None, Vec::new(), window, cx));
        cx.simulate_resize(size(px(720.), px(520.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        draw(cx);
        draw(cx);

        let anchor = reader.read_with(&cx.cx, |reader, _| {
            let row = 180.min(reader.rows.len() - 1);
            row_anchor(&reader.rows[row], 0.45)
        });
        cx.update_window_entity(&reader, |reader, _, cx| {
            assert!(reader.scroll_to_anchor(anchor, cx));
        });
        for _ in 0..4 {
            draw(cx);
        }
        let before = cx
            .update_window_entity(&reader, |reader, _, _| reader.viewport_anchor())
            .expect("anchor before resize drag");
        assert_eq!(before.source_line, anchor.source_line);
        let passes_before = reader.read_with(&cx.cx, |reader, _| reader.estimate_passes);
        let resets_before = reader.read_with(&cx.cx, |reader, _| reader.reset_list_calls);

        // Each width change is one frame of a resize drag. None of these
        // frames may run the O(document) estimate pass or rebuild the whole
        // virtual list; GPUI already invalidates cached heights on a width
        // change, so the Reader-side reset is deferred until the drag settles.
        for width in [640., 580., 520., 470.] {
            cx.simulate_resize(size(px(width), px(520.)));
            draw(cx);
            let passes = reader.read_with(&cx.cx, |reader, _| reader.estimate_passes);
            assert_eq!(
                passes, passes_before,
                "width change to {width}px must not rescan every row"
            );
            let resets = reader.read_with(&cx.cx, |reader, _| reader.reset_list_calls);
            assert_eq!(
                resets, resets_before,
                "width change to {width}px must not reset the whole list"
            );
        }

        // The width is applied on a later frame; once it stays stable exactly
        // one deferred pass runs and the semantic anchor survives.
        let mut passes_after = passes_before;
        for _ in 0..6 {
            draw(cx);
            let passes = reader.read_with(&cx.cx, |reader, _| reader.estimate_passes);
            if passes != passes_before {
                passes_after = passes;
                break;
            }
        }
        assert_eq!(
            passes_after,
            passes_before + 1,
            "the settled width must trigger exactly one full estimate pass"
        );
        assert_eq!(
            reader.read_with(&cx.cx, |reader, _| reader.reset_list_calls),
            resets_before + 1,
            "the drag must rebuild the list once, when the width settles"
        );
        // Further frames must reuse the cached estimates.
        for _ in 0..3 {
            draw(cx);
        }
        assert_eq!(
            reader.read_with(&cx.cx, |reader, _| reader.estimate_passes),
            passes_after,
            "stable-width frames must not repeat the estimate pass"
        );
        let after = cx
            .update_window_entity(&reader, |reader, _, _| reader.viewport_anchor())
            .expect("anchor after resize drag");
        assert_eq!(after.source_line, before.source_line);
        assert!(
            (after.intra_row - before.intra_row).abs() <= 0.05,
            "resize drag lost the intra-row anchor: {before:?} -> {after:?}"
        );
    }

    #[test]
    fn first_reading_layout_deduplicates_equivalent_typography_estimates() {
        let source = (0..120)
            .map(|index| format!("Paragraph {index} with enough words to wrap in a narrow column."))
            .collect::<Vec<_>>()
            .join("\n\n");
        let mut app = TestAppContext::single();
        let (reader, cx) =
            app.add_window_view(|window, cx| Reader::new(source, None, Vec::new(), window, cx));
        // Construction seeds viewport 864 / preferred 760. The first real frame
        // may widen the viewport before typography is applied, so 780 can be a
        // genuine content-width change; either way the whole first-open
        // sequence must stay within the construction pass plus one real pass.
        cx.update_window_entity(&reader, |reader, _, cx| {
            reader.set_typography(15., 780., cx);
        });
        let after_typography = reader.read_with(&cx.cx, |reader, _| reader.estimate_passes);
        assert!(
            after_typography <= 2,
            "first typography application must not add a third document scan: {after_typography}"
        );
        // Re-applying the same effective typography is a cache hit.
        cx.update_window_entity(&reader, |reader, _, cx| {
            reader.set_typography(15., 780., cx);
        });
        assert_eq!(
            reader.read_with(&cx.cx, |reader, _| reader.estimate_passes),
            after_typography,
            "repeated typography with the same estimate key must reuse the cache"
        );

        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        for _ in 0..10 {
            draw(cx);
        }
        let passes = reader.read_with(&cx.cx, |reader, _| reader.estimate_passes);
        assert!(
            passes <= 2,
            "first Reading layout must pay at most two estimate passes: {passes}"
        );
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
            IntrinsicMediaSize {
                width: 100.,
                height: 50.,
                pixel_scale: 1.0,
            },
            820.,
            17.,
            MediaPlacement::Block,
            Some(500.),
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
            IntrinsicMediaSize {
                width: 120.,
                height: 48.,
                pixel_scale: 2.0,
            },
            820.,
            17.,
            MediaPlacement::Block,
            None,
        );
        assert!(small_width < 40., "short math must keep its intrinsic font");
        assert!(small_height < 30.);
        let (wide_width, _) = media_display_size(
            MediaKind::Math,
            IntrinsicMediaSize {
                width: 6_000.,
                height: 480.,
                pixel_scale: 2.0,
            },
            820.,
            17.,
            MediaPlacement::Block,
            None,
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
        let (view, cx) = app.add_window_view(|window, cx| {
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
        draw(cx);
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
        draw(cx);
        cx.run_until_parked();
        draw(cx);
        cx.run_until_parked();
        draw(cx);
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
            draw(cx);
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
        draw(cx);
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
        let (view, cx) = app.add_window_view(|window, cx| {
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
        settle(cx);
        let before = bitmap(cx).expect("initial Reading image");
        assert_eq!(&before.image.as_bytes(0).unwrap()[..4], &[20, 35, 50, 255]);
        poll(cx);
        assert!(Arc::ptr_eq(&before.image, &bitmap(cx).unwrap().image));

        write_image(9, [8, 19, 110, 255]);
        poll(cx);
        assert!(bitmap(cx).is_none(), "changed bitmap was evicted");
        settle(cx);
        let after = bitmap(cx).expect("replacement Reading image");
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
    fn disclosure_toggle_updates_only_the_body_estimate_range() {
        let body = (0..40)
            .map(|index| format!("Hidden paragraph {index} with enough words to wrap."))
            .collect::<Vec<_>>()
            .join("\n\n");
        let source = format!(
            "<details>\n<summary>More</summary>\n\n{body}\n\n</details>\n\nTail paragraph.\n"
        );
        let mut app = TestAppContext::single();
        let (reader, cx) =
            app.add_window_view(|window, cx| Reader::new(source, None, Vec::new(), window, cx));
        let (summary_row, id, before, passes_before, scanned_before, resets_before) = reader
            .read_with(&cx.cx, |reader, _| {
                let (summary_row, id) = reader
                    .rows
                    .iter()
                    .enumerate()
                    .find_map(|(index, row)| match &row.kind {
                        RowKind::DetailsSummary { id, .. } => Some((index, *id)),
                        _ => None,
                    })
                    .expect("details summary");
                (
                    summary_row,
                    id,
                    reader.estimate_total,
                    reader.estimate_passes,
                    reader.estimate_rows_scanned,
                    reader.reset_list_calls,
                )
            });

        cx.update_window_entity(&reader, |reader, window, cx| {
            reader.toggle_details(id, summary_row, window, cx);
        });
        let (after, passes_after, scanned_after, resets_after, any_hidden) =
            reader.read_with(&cx.cx, |reader, _| {
                (
                    reader.estimate_total,
                    reader.estimate_passes,
                    reader.estimate_rows_scanned,
                    reader.reset_list_calls,
                    reader.rows.iter().any(|row| reader.row_is_hidden(row)),
                )
            });
        assert!(!any_hidden, "the body must be visible after expanding");
        assert!(
            after > before,
            "expanding a disclosure must raise the estimate total: {before} -> {after}"
        );
        assert_eq!(
            passes_after, passes_before,
            "a disclosure toggle must not rescan the whole document"
        );
        let scanned = scanned_after - scanned_before;
        assert!(
            scanned <= 42,
            "only the body rows and their successor may be re-estimated, scanned {scanned}"
        );
        assert_eq!(
            resets_after, resets_before,
            "a disclosure toggle must preserve every measured row height"
        );
    }

    #[test]
    fn disclosure_toggle_cost_does_not_grow_with_document_length() {
        // The disclosure body is fixed at 20 rows while another 800 paragraphs
        // follow it. Toggling must re-estimate the body only, never fall back to
        // an O(document) scan.
        let body = (0..20)
            .map(|index| format!("Body paragraph {index} wraps in the reading column."))
            .collect::<Vec<_>>()
            .join("\n\n");
        let tail = (0..800)
            .map(|index| format!("Tail paragraph {index} also wraps in the reading column."))
            .collect::<Vec<_>>()
            .join("\n\n");
        let source =
            format!("<details>\n<summary>More</summary>\n\n{body}\n\n</details>\n\n{tail}\n");
        let mut app = TestAppContext::single();
        let (reader, cx) =
            app.add_window_view(|window, cx| Reader::new(source, None, Vec::new(), window, cx));
        let (summary_row, id, rows, scanned_before, resets_before) =
            reader.read_with(&cx.cx, |reader, _| {
                let (summary_row, id) = reader
                    .rows
                    .iter()
                    .enumerate()
                    .find_map(|(index, row)| match &row.kind {
                        RowKind::DetailsSummary { id, .. } => Some((index, *id)),
                        _ => None,
                    })
                    .expect("details summary");
                (
                    summary_row,
                    id,
                    reader.rows.len(),
                    reader.estimate_rows_scanned,
                    reader.reset_list_calls,
                )
            });
        assert!(rows > 800, "the document must be large: {rows} rows");

        cx.update_window_entity(&reader, |reader, window, cx| {
            reader.toggle_details(id, summary_row, window, cx);
        });
        let (scanned_after, resets_after) = reader.read_with(&cx.cx, |reader, _| {
            (reader.estimate_rows_scanned, reader.reset_list_calls)
        });
        let scanned = scanned_after - scanned_before;
        assert!(
            scanned <= 21,
            "only the 20-row body may be re-estimated, scanned {scanned} of {rows}"
        );
        assert!(
            scanned * 10 < rows,
            "toggle cost must not scale with the document length: {scanned} of {rows}"
        );
        assert_eq!(
            resets_after, resets_before,
            "the measured rows of the large document must survive the toggle"
        );
    }

    #[test]
    fn reveal_row_opens_collapsed_details_without_a_document_wide_pass() {
        let body = (0..40)
            .map(|index| format!("Hidden paragraph {index} with enough words to wrap."))
            .collect::<Vec<_>>()
            .join("\n\n");
        let source = format!(
            "<details>\n<summary>More</summary>\n\n{body}\n\n</details>\n\nTail paragraph.\n"
        );
        let mut app = TestAppContext::single();
        let (reader, cx) =
            app.add_window_view(|window, cx| Reader::new(source, None, Vec::new(), window, cx));
        let (target_row, before, passes_before, scanned_before, resets_before) =
            reader.read_with(&cx.cx, |reader, _| {
                let target = reader
                    .rows
                    .iter()
                    .position(|row| {
                        matches!(&row.kind, RowKind::Paragraph { text, .. }
                            if text.text.starts_with("Hidden paragraph 0 "))
                            && reader.row_is_hidden(row)
                    })
                    .expect("hidden disclosure body row");
                (
                    target,
                    reader.estimate_total,
                    reader.estimate_passes,
                    reader.estimate_rows_scanned,
                    reader.reset_list_calls,
                )
            });

        // The outline/find navigation path opens collapsed ancestors through
        // `reveal_row` (not `toggle_details`). It must update the collapsed
        // body estimates in place, clear any older pending anchor, and keep the
        // measured rows.
        cx.update_window_entity(&reader, |reader, _, _| {
            let stale = ReaderViewportAnchor::new(reader.rows[0].source_line, 0.5);
            reader.pending_anchor = Some(PendingAnchor {
                target: stale,
                frames_left: PENDING_ANCHOR_FRAMES,
            });
            reader.reveal_row(target_row);
            assert!(
                reader.pending_anchor.is_none(),
                "reveal_row must supersede an older programmatic anchor"
            );
        });
        let (after, passes_after, scanned_after, resets_after, visible, top) =
            reader.read_with(&cx.cx, |reader, _| {
                (
                    reader.estimate_total,
                    reader.estimate_passes,
                    reader.estimate_rows_scanned,
                    reader.reset_list_calls,
                    !reader.row_is_hidden(&reader.rows[target_row]),
                    reader.list.logical_scroll_top().item_ix,
                )
            });
        assert!(visible, "reveal_row must open the target's ancestors");
        assert!(
            after > before,
            "revealing a disclosure must raise the estimate total: {before} -> {after}"
        );
        assert_eq!(
            passes_after, passes_before,
            "reveal_row must not rescan the whole document"
        );
        assert!(
            scanned_after - scanned_before <= 42,
            "reveal_row must only re-estimate the opened body"
        );
        assert_eq!(
            resets_after, resets_before,
            "reveal_row must preserve every measured row height"
        );
        assert_eq!(top, target_row, "the revealed row is the new scroll target");
    }

    #[test]
    fn find_clears_a_stale_pending_anchor_even_at_the_visible_top() {
        // A hit whose row already sits at the visible top skips `reveal_row`,
        // so the explicit clear in `find_in_direction` is what stops an older
        // programmatic anchor from pulling the viewport back after the find
        // highlight moved.
        let source = "First match alpha.\n\nSecond paragraph beta.\n\nThird paragraph gamma.\n";
        let mut app = TestAppContext::single();
        let (reader, cx) = app.add_window_view(|window, cx| {
            Reader::new(source.to_owned(), None, Vec::new(), window, cx)
        });
        cx.simulate_resize(size(px(600.), px(500.)));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let top = cx.update_window_entity(&reader, |reader, _, _| {
            reader.list.logical_scroll_top().item_ix
        });
        let (hit_row, source_line) = cx.update_window_entity(&reader, |reader, _, cx| {
            reader.find_in_direction("alpha", FindOptions::default(), FindDirection::Next, cx);
            let active = reader.find.active.expect("a find hit");
            let hit = reader.find.hits[active].row;
            // The stale anchor targets the top row at a half-row fraction, so
            // reconciling it would scroll the freshly highlighted hit away.
            let stale = ReaderViewportAnchor::new(reader.rows[top].source_line, 0.5);
            reader.pending_anchor = Some(PendingAnchor {
                target: stale,
                frames_left: PENDING_ANCHOR_FRAMES,
            });
            (hit, reader.rows[hit].source_line)
        });
        assert_eq!(hit_row, top, "the fixture hit must already be the top row");
        cx.update_window_entity(&reader, |reader, _, cx| {
            let line =
                reader.find_in_direction("alpha", FindOptions::default(), FindDirection::Next, cx);
            assert_eq!(line, Some(source_line + 1));
            assert!(
                reader.pending_anchor.is_none(),
                "an active find hit must discard any older programmatic anchor"
            );
            assert!(
                !reader.reconcile_pending_anchor(),
                "no pending anchor may reposition the viewport after find"
            );
        });
    }

    #[test]
    fn media_footprint_updates_only_the_owning_row_estimate() {
        let source = "Intro.\n\n![alt](https://example.com/image.png)\n";
        let mut app = TestAppContext::single();
        let (reader, cx) = app.add_window_view(|window, cx| {
            Reader::new(source.to_owned(), None, Vec::new(), window, cx)
        });
        let (media_row, before, passes_before, scanned_before, resets_before) =
            reader.read_with(&cx.cx, |reader, _| {
                let media_row = reader
                    .rows
                    .iter()
                    .position(|row| {
                        matches!(&row.kind, RowKind::Paragraph { media, .. } if !media.is_empty())
                    })
                    .expect("media row");
                (
                    media_row,
                    reader.estimate_total,
                    reader.estimate_passes,
                    reader.estimate_rows_scanned,
                    reader.reset_list_calls,
                )
            });
        let image = MediaIdentity {
            kind: MediaKind::Image,
            source: "https://example.com/image.png".into(),
            document_path: None,
        };
        cx.update_window_entity(&reader, |reader, _, _| {
            reader.media.remember_footprint(
                image,
                MediaIntrinsic {
                    width: 100.,
                    height: 50.,
                    pixel_scale: 1.,
                },
            );
            assert!(
                reader.sync_media_estimates(&[media_row]),
                "a new footprint must advance the estimate key"
            );
        });
        let (after, passes_after, scanned_after, resets_after) =
            reader.read_with(&cx.cx, |reader, _| {
                (
                    reader.estimate_total,
                    reader.estimate_passes,
                    reader.estimate_rows_scanned,
                    reader.reset_list_calls,
                )
            });
        assert!(
            after < before,
            "the real 100x50 footprint replaces the generic image bound: {before} -> {after}"
        );
        assert_eq!(
            passes_after, passes_before,
            "a media resolve must not rescan the whole document"
        );
        assert_eq!(
            scanned_after - scanned_before,
            1,
            "only the row that owns the media may be re-estimated"
        );
        assert_eq!(
            resets_after, resets_before,
            "a media resolve must not reset the list and discard measured heights"
        );
    }

    #[test]
    fn caret_bottom_scroll_reader_has_small_tail_after_its_last_row() {
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(|window, cx| {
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
        draw(cx);
        draw(cx);
        cx.update_window_entity(&view, |reader, _, _| reader.list.scroll_to_end());
        draw(cx);
        cx.simulate_event(gpui::ScrollEvent {
            position: point(px(250.), px(280.)),
            delta: gpui::ScrollDelta::Pixels(point(px(0.), -px(10000.))),
            modifiers: gpui::Modifiers::default(),
            touch_phase: gpui::TouchPhase::Moved,
            source: gpui::ScrollSource::Pointer,
        });
        draw(cx);
        let height = cx.update(|window, _| window.viewport_size().height);
        let last_row = view.read_with(&cx.cx, |reader, _| {
            reader.list.bounds_for_item(reader.rows.len() - 1).unwrap()
        });
        let gap = f32::from(height - last_row.bottom());
        assert!((35. ..60.).contains(&gap), "reader tail: {gap}px");
        cx.simulate_click(last_row.center(), gpui::Modifiers::default());
        draw(cx);
        let current = view.read_with(&cx.cx, |reader, _| {
            reader.list.bounds_for_item(reader.rows.len() - 1).unwrap()
        });
        assert_eq!(current, last_row, "reading clicks must not move the pane");
    }

    #[test]
    fn clicking_details_summary_toggles_the_painted_body() {
        let source = "Before\n\n<details>\n<summary>More</summary>\n\nHidden paragraph\n\n</details>\n\nAfter";
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(|window, cx| {
            Reader::new(source.to_owned(), None, Vec::new(), window, cx)
        });
        cx.simulate_resize(gpui::size(px(650.), px(460.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, app| {
                window.activate_window();
                window.draw(app).clear(app);
            });
        };
        draw(cx);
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
        assert_eq!(height(cx), px(0.));
        let bounds = header_bounds(cx);
        let click = point(bounds.center().x, bounds.bottom() - px(10.));
        cx.simulate_mouse_move(click, None, Default::default());
        cx.simulate_click(click, Default::default());
        draw(cx);
        assert!(height(cx) > px(10.));
        assert_eq!(header_bounds(cx), bounds);
        cx.simulate_click(click, Default::default());
        draw(cx);
        assert_eq!(height(cx), px(0.));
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
        row_index: Option<usize>,
        row_count: Option<usize>,
    }

    #[derive(Debug)]
    struct ReaderAxRow {
        role: Role,
        label: String,
        level: Option<usize>,
        description: Option<String>,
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

    /// Build the bounded AccessKit record from the same `RowA11ySpec` that
    /// `render_row`/`render_table_row` publish. The harness must mirror the
    /// production node shape instead of adding attributes production never
    /// sets: one Document containing only painted rows that intersect the
    /// viewport, task rows with a CheckBox child, table rows as peer
    /// `Role::Row` nodes with `Cell`/`ColumnHeader` children (no synthetic
    /// `Role::Table` wrapper), and the Link/Image/Math/Figure leaves that
    /// `render_rich`/`render_media` paint. Offscreen rows are represented by
    /// the virtual list and document outline, never by synthetic copies in
    /// this record.
    fn reader_ax_update(
        reader: &Reader,
        scale_factor: f32,
    ) -> (gpui::accesskit::TreeUpdate, Vec<ReaderAxRow>) {
        use gpui::accesskit::{Node as AxNode, NodeId, Tree, TreeId, TreeUpdate};

        const ROOT_ID: NodeId = NodeId(1);
        let viewport = reader.list.viewport_bounds();
        // Root semantics are copied from `Render for Reader`; in particular
        // production does not set a read-only flag, so neither does this tree.
        let mut root = AxNode::new(Role::Document);
        root.set_label(tr!("Markdown 阅读视图", "Markdown reading view").to_owned());
        root.set_description(
            tr!(
                "阅读视图；任务复选框可编辑，仅包含当前可见的内容。",
                "Reading view; task checkboxes are editable; only currently visible content is included."
            )
            .to_owned(),
        );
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
                let spec = reader.row_a11y_spec(row)?;
                Some((index, bounds, spec))
            })
            .collect::<Vec<_>>();
        // Standalone `RowKind::Media` rows (for example display math) carry no
        // row node in production; `render_media` publishes an Image/Math/
        // Figure leaf directly. Surface that same leaf as a Document child so
        // the offline tree does not silently drop it.
        let standalone_media = reader
            .rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| {
                if reader.row_is_hidden(row) {
                    return None;
                }
                let RowKind::Media(media) = &row.kind else {
                    return None;
                };
                let bounds = reader.list.bounds_for_item(index)?;
                if !bounds.intersects(&viewport) {
                    return None;
                }
                Some((index, bounds, media_a11y_child_spec(media)))
            })
            .collect::<Vec<_>>();

        let mut child_ids = Vec::new();
        let mut nodes = Vec::new();
        let mut rows = Vec::new();
        for (row_index_source, bounds, spec) in &visible {
            let id = NodeId(*row_index_source as u64 + 2);
            let mut node = AxNode::new(spec.role);
            node.set_label(spec.label.clone());
            if let Some(level) = spec.level {
                node.set_level(level);
            }
            if let Some(row_index) = spec.row_index {
                node.set_row_index(row_index);
            }
            if let Some(row_count) = spec.row_count {
                node.set_row_count(row_count);
            }
            if let Some(column_count) = spec.column_count {
                node.set_column_count(column_count);
            }
            if let Some(description) = spec.description.as_ref() {
                node.set_description(description.clone());
            }
            if let Some(expanded) = spec.expanded {
                node.set_expanded(expanded);
            }
            node.set_bounds(reader_ax_rect(*bounds, scale_factor));

            let mut cell_records = Vec::with_capacity(spec.cells.len());
            let mut cell_ids = Vec::with_capacity(spec.cells.len());
            for (column, cell) in spec.cells.iter().enumerate() {
                let cell_id = NodeId(2_000_000 + *row_index_source as u64 * 1_000 + column as u64);
                let mut cell_node = AxNode::new(cell.role);
                cell_node.set_label(cell.label.clone());
                cell_node.set_column_index(cell.column_index);
                cell_node.set_column_count(cell.column_count);
                cell_node.set_row_index(cell.row_index);
                cell_node.set_row_count(cell.row_count);
                let mut cell_child_ids = Vec::with_capacity(cell.children.len());
                for (child_index, child) in cell.children.iter().enumerate() {
                    let child_id = NodeId(
                        5_000_000
                            + *row_index_source as u64 * 1_000_000
                            + column as u64 * 1_000
                            + child_index as u64,
                    );
                    let mut child_node = AxNode::new(child.role);
                    child_node.set_label(child.label.clone());
                    if let Some(description) = child.description.as_ref() {
                        child_node.set_description(description.clone());
                    }
                    cell_child_ids.push(child_id);
                    nodes.push((child_id, child_node));
                }
                if !cell_child_ids.is_empty() {
                    cell_node.set_children(cell_child_ids);
                }
                cell_ids.push(cell_id);
                nodes.push((cell_id, cell_node));
                cell_records.push(ReaderAxCell {
                    role: cell.role,
                    label: cell.label.clone(),
                    column_index: Some(cell.column_index),
                    column_count: Some(cell.column_count),
                    row_index: Some(cell.row_index),
                    row_count: Some(cell.row_count),
                });
            }
            if let Some(checkbox_spec) = spec.checkbox.as_ref() {
                let checkbox_id = NodeId(3_000_000 + *row_index_source as u64);
                let mut checkbox = AxNode::new(Role::CheckBox);
                checkbox.set_label(checkbox_spec.label.clone());
                checkbox.set_toggled(checkbox_spec.toggled);
                cell_ids.push(checkbox_id);
                nodes.push((checkbox_id, checkbox));
            }
            // Heading fold buttons are painted inside the heading row by
            // `render_row`; the shared toggle helper keeps role/label/state in
            // sync with the live element.
            if let Some(toggle) = spec.toggle.as_ref() {
                let toggle_id = NodeId(7_000_000 + *row_index_source as u64);
                let mut toggle_node = AxNode::new(toggle.role);
                toggle_node.set_label(toggle.label.clone());
                if let Some(description) = toggle.description.as_ref() {
                    toggle_node.set_description(description.clone());
                }
                if let Some(expanded) = toggle.expanded {
                    toggle_node.set_expanded(expanded);
                }
                cell_ids.push(toggle_id);
                nodes.push((toggle_id, toggle_node));
            }
            // Link overlays and media leaves are the same nodes `render_rich`/
            // `render_media` publish; the spec derives them from the row data
            // through those production helpers.
            for (child_index, child) in spec.children.iter().enumerate() {
                let child_id =
                    NodeId(4_000_000 + *row_index_source as u64 * 1_000 + child_index as u64);
                let mut child_node = AxNode::new(child.role);
                child_node.set_label(child.label.clone());
                if let Some(description) = child.description.as_ref() {
                    child_node.set_description(description.clone());
                }
                cell_ids.push(child_id);
                nodes.push((child_id, child_node));
            }
            if !cell_ids.is_empty() {
                node.set_children(cell_ids);
            }
            child_ids.push(id);
            nodes.push((id, node));
            rows.push(ReaderAxRow {
                role: spec.role,
                label: spec.label.clone(),
                level: spec.level,
                description: spec.description.clone(),
                row_index: spec.row_index,
                row_count: spec.row_count,
                column_count: spec.column_count,
                cells: cell_records,
            });
        }
        for (row_index_source, bounds, media) in &standalone_media {
            let id = NodeId(6_000_000 + *row_index_source as u64);
            let mut node = AxNode::new(media.role);
            node.set_label(media.label.clone());
            if let Some(description) = media.description.as_ref() {
                node.set_description(description.clone());
            }
            node.set_bounds(reader_ax_rect(*bounds, scale_factor));
            child_ids.push(id);
            nodes.push((id, node));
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
        let (reader, cx) = app.add_window_view(|window, cx| {
            Reader::new(source.to_owned(), None, Vec::new(), window, cx)
        });
        cx.simulate_resize(size(px(600.), px(500.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        draw(cx);
        draw(cx);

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

        assert!(
            update
                .nodes
                .iter()
                .all(|(_, node)| node.role() != Role::Table),
            "Reading has no Role::Table container; table rows are peer Row nodes"
        );

        let read_only_nodes: HashMap<_, _> =
            update.nodes.iter().map(|(id, node)| (*id, node)).collect();
        let header_row_id = update.nodes[0]
            .1
            .children()
            .iter()
            .copied()
            .find(|id| {
                read_only_nodes
                    .get(id)
                    .is_some_and(|node| node.role() == Role::Row && node.row_index() == Some(0))
            })
            .expect("header row is a direct Document child");
        let header_row = read_only_nodes
            .get(&header_row_id)
            .expect("header row node");
        assert!(
            header_row
                .label()
                .is_some_and(|label| label.ends_with("Alpha | Beta")),
            "header row keeps its cell text: {:?}",
            header_row.label()
        );
        assert_eq!(header_row.column_count(), Some(2));
        assert_eq!(header_row.row_count(), Some(3));
        assert_eq!(
            header_row.description(),
            Some("表格表头，共 3 行"),
            "the row description carries table context without a Table node"
        );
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
        assert_eq!(header_cells[0].column_index(), Some(0));
        assert_eq!(header_cells[0].column_count(), Some(2));
        assert_eq!(header_cells[0].row_index(), Some(0));
        assert_eq!(header_cells[0].row_count(), Some(3));
        assert_eq!(header_cells[1].label(), Some("Beta"));
        assert_eq!(header_cells[1].column_index(), Some(1));

        let body_rows: Vec<_> = rows.iter().filter(|row| row.role == Role::Row).collect();
        assert_eq!(body_rows.len(), 3);
        assert_eq!(
            body_rows
                .iter()
                .map(|row| row.row_index)
                .collect::<Vec<_>>(),
            vec![Some(0), Some(1), Some(2)],
            "AccessKit row indexes are zero-based"
        );
        assert_eq!(
            body_rows[1].description.as_deref(),
            Some("表格第 2 行，共 3 行")
        );
        assert_eq!(
            body_rows[1].cells,
            vec![
                ReaderAxCell {
                    role: Role::Cell,
                    label: "One".into(),
                    column_index: Some(0),
                    column_count: Some(2),
                    row_index: Some(1),
                    row_count: Some(3),
                },
                ReaderAxCell {
                    role: Role::Cell,
                    label: "Two".into(),
                    column_index: Some(1),
                    column_count: Some(2),
                    row_index: Some(1),
                    row_count: Some(3),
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
    fn reading_accesskit_semantics_use_rendered_text_and_checkbox_tasks() {
        let source = "# Title\n\nA [visible link](https://example.com) and **bold** text.\n\nInline math $x^2$ and ![chart](chart.png) media.\n\n- [ ] task\n\n> quote\n";
        let mut app = TestAppContext::single();
        let (reader, cx) = app.add_window_view(|window, cx| {
            Reader::new(source.to_owned(), None, Vec::new(), window, cx)
        });
        cx.simulate_resize(size(px(600.), px(500.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        draw(cx);
        draw(cx);

        let scale_factor = cx.update(|window, _| window.scale_factor());
        let (update, _) =
            reader.read_with(&cx.cx, |reader, _| reader_ax_update(reader, scale_factor));

        assert_eq!(update.nodes[0].1.role(), Role::Document);
        assert_eq!(
            update.nodes[0].1.label(),
            Some(tr!("Markdown 阅读视图", "Markdown reading view")),
            "the harness root must carry the production Reader label"
        );
        assert_eq!(
            update.nodes[0].1.description(),
            Some(tr!(
                "阅读视图；任务复选框可编辑，仅包含当前可见的内容。",
                "Reading view; task checkboxes are editable; only currently visible content is included."
            )),
            "the root description must not claim the task checkboxes are read-only"
        );

        let labels = update
            .nodes
            .iter()
            .filter_map(|(_, node)| node.label())
            .collect::<Vec<_>>();
        assert!(
            labels.contains(&"Title"),
            "rendered heading missing: {labels:?}"
        );
        assert!(
            labels.contains(&"A visible link and bold text."),
            "rendered paragraph missing: {labels:?}"
        );
        for label in &labels {
            for source_marker in ["##", "**", "](", "- ["] {
                assert!(
                    !label.contains(source_marker),
                    "Reading label leaked source marker {source_marker:?}: {label:?}"
                );
            }
        }

        let checkbox = update
            .nodes
            .iter()
            .find(|(_, node)| node.role() == Role::CheckBox)
            .expect("task rendered as a CheckBox node");
        assert_eq!(checkbox.1.label(), Some("任务：task"));
        assert_eq!(checkbox.1.toggled(), Some(Toggled::False));

        // The offline harness must include the same link/media leaves that
        // `render_rich`/`render_media` publish while a11y is active.
        let link = update
            .nodes
            .iter()
            .find(|(_, node)| node.role() == Role::Link)
            .expect("link rendered as a Link node");
        assert_eq!(link.1.label(), Some("visible link"));
        let link_description = format!(
            "{}: {}",
            tr!("外部链接", "External link"),
            "https://example.com"
        );
        assert_eq!(link.1.description(), Some(link_description.as_str()));

        let math = update
            .nodes
            .iter()
            .find(|(_, node)| node.role() == Role::Math)
            .expect("inline math rendered as a Math node");
        let math_label = trf!("公式：{label}", "Formula: {label}", label = "x^2");
        assert_eq!(math.1.label(), Some(math_label.as_str()));

        let image = update
            .nodes
            .iter()
            .find(|(_, node)| node.role() == Role::Image)
            .expect("image rendered as an Image node");
        assert_eq!(
            image.1.label(),
            Some("chart"),
            "image alt text becomes the accessible name"
        );
        let image_description = trf!("来源：{source}", "Source: {source}", source = "chart.png");
        assert_eq!(image.1.description(), Some(image_description.as_str()));

        // Leaves must hang off a painted row (or cell), not sit loose in the
        // tree: every synthetic leaf has exactly one parent in this bounded
        // update.
        for leaf_id in [link.0, math.0, image.0] {
            let parents = update
                .nodes
                .iter()
                .filter(|(_, node)| node.children().contains(&leaf_id))
                .count();
            assert_eq!(
                parents, 1,
                "accessibility leaf {leaf_id:?} must have exactly one painted parent"
            );
        }

        for (_, node) in &update.nodes {
            assert!(
                !node.supports_action(gpui::accesskit::Action::SetTextSelection),
                "Reading must not expose SetTextSelection"
            );
            assert!(
                !node.supports_action(gpui::accesskit::Action::ReplaceSelectedText),
                "Reading must not expose ReplaceSelectedText"
            );
            assert!(
                !node.supports_action(gpui::accesskit::Action::SetValue),
                "Reading must not expose SetValue"
            );
        }
    }

    #[test]
    fn footnote_backlink_is_focusable_and_activation_targets_the_reference() {
        // Production paints the ↩ backlink with a tracked tab stop. Focusing it
        // and activating it (the keyboard/screen-reader path) must return to
        // the reference row and schedule focus on the definition's backlink.
        let source = "Body[^n].\n\n[^n]: Footnote body.\n";
        let mut app = TestAppContext::single();
        let (reader, cx) = app.add_window_view(|window, cx| {
            Reader::new(source.to_owned(), None, Vec::new(), window, cx)
        });
        cx.simulate_resize(size(px(600.), px(500.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        draw(cx);
        draw(cx);
        let (footnote_row, reference_row) = reader.read_with(&cx.cx, |reader, _| {
            let footnote = reader
                .rows
                .iter()
                .position(|row| matches!(row.kind, RowKind::Footnote { .. }))
                .expect("footnote row");
            let reference = reader
                .rows
                .iter()
                .position(|row| {
                    matches!(&row.kind, RowKind::Paragraph { text, .. }
                        if text.links.iter().any(|link| link.kind == ReaderTargetKind::Footnote))
                })
                .expect("reference row");
            (footnote, reference)
        });
        let handle = reader.read_with(&cx.cx, |reader, _| {
            reader
                .footnote_back_focus_handles
                .get(&footnote_row)
                .cloned()
                .expect("painted backlink must register a focus handle")
        });
        assert!(handle.tab_stop, "the backlink must be a tab stop");
        cx.update(|window, cx| window.focus(&handle, cx));
        assert!(
            cx.update(|window, _| handle.is_focused(window)),
            "the backlink must accept keyboard focus"
        );

        // Activating the reference jumps into the definition and schedules
        // focus on the painted ↩; activating the ↩ returns to the reference and
        // clears that request.
        cx.update_window_entity(&reader, |reader, window, cx| {
            let reference = LinkSpan {
                range: 0..0,
                target: "footnote-n".to_owned(),
                kind: ReaderTargetKind::Footnote,
                local: true,
                line: reader.rows[reference_row].source_line,
            };
            reader.activate_link(reader.display_revision, &reference, window, cx);
        });
        assert_eq!(
            reader.read_with(&cx.cx, |reader, _| reader.anchor_row),
            Some(footnote_row),
            "a footnote reference must jump into the definition"
        );
        // `activate_link` refreshes the window, and the next prepaint consumes
        // the request by moving keyboard focus onto the painted ↩.
        draw(cx);
        assert!(
            cx.update(|window, _| handle.is_focused(window)),
            "reaching the definition must move keyboard focus onto its ↩ backlink"
        );
        assert_eq!(
            reader.read_with(&cx.cx, |reader, _| reader.pending_footnote_back_focus),
            None,
            "the pending ↩ focus request must be consumed once it is painted"
        );
        cx.update_window_entity(&reader, |reader, window, cx| {
            let back = LinkSpan {
                range: 0..0,
                target: "footnote-ref-n".to_owned(),
                kind: ReaderTargetKind::Anchor,
                local: true,
                line: reader.rows[footnote_row].source_line,
            };
            reader.activate_link(reader.display_revision, &back, window, cx);
        });
        assert_eq!(
            reader.read_with(&cx.cx, |reader, _| reader.anchor_row),
            Some(reference_row),
            "the ↩ backlink must return to the reference row"
        );
        assert_eq!(
            reader.read_with(&cx.cx, |reader, _| reader.pending_footnote_back_focus),
            None,
            "returning to a non-footnote row must clear the ↩ focus request"
        );
        // The next prepaint must move focus onto the `[^n]` reference link in
        // the body instead of leaving it on the now off-screen ↩.
        draw(cx);
        let reference_handle = reader.read_with(&cx.cx, |reader, _| {
            let RowKind::Paragraph { text, .. } = &reader.rows[reference_row].kind else {
                panic!("the reference row must stay a paragraph");
            };
            let link_index = text
                .links
                .iter()
                .position(|link| link.kind == ReaderTargetKind::Footnote)
                .expect("the reference row must keep its footnote link");
            reader
                .link_focus_handles
                .get(&(format!("reader-{reference_row}"), link_index))
                .cloned()
                .expect("the painted reference link must register a focus handle")
        });
        assert!(
            cx.update(|window, _| reference_handle.is_focused(window)),
            "activating the ↩ must move keyboard focus back onto the reference link"
        );
        assert_eq!(
            reader.read_with(&cx.cx, |reader, _| reader.pending_link_focus.clone()),
            None,
            "the pending reference-link focus request must be consumed once painted"
        );
    }

    #[test]
    fn table_cell_footnote_reference_receives_reverse_backlink_focus() {
        // A reference inside a table cell lives in a TableRow, not a
        // Paragraph. Activating the definition's ↩ must still move focus back
        // onto the painted `[^n]` link in that cell.
        let source = "| Header |\n| --- |\n| Cell[^n] |\n\n[^n]: Footnote body.\n";
        let mut app = TestAppContext::single();
        let (reader, cx) = app.add_window_view(|window, cx| {
            Reader::new(source.to_owned(), None, Vec::new(), window, cx)
        });
        cx.simulate_resize(size(px(760.), px(600.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        draw(cx);
        draw(cx);
        let (table_row, footnote_row, column, link_index) =
            reader.read_with(&cx.cx, |reader, _| {
                let table_row = reader
                    .rows
                    .iter()
                    .position(|row| matches!(row.kind, RowKind::TableRow { .. }))
                    .expect("table row");
                let footnote_row = reader
                    .rows
                    .iter()
                    .position(|row| matches!(row.kind, RowKind::Footnote { .. }))
                    .expect("footnote row");
                let RowKind::TableRow { cells, .. } = &reader.rows[table_row].kind else {
                    unreachable!();
                };
                let (column, link_index) = cells
                    .iter()
                    .enumerate()
                    .find_map(|(column, cell)| {
                        cell.links
                            .iter()
                            .position(|link| link.kind == ReaderTargetKind::Footnote)
                            .map(|index| (column, index))
                    })
                    .expect("the table cell must keep its footnote reference link");
                (table_row, footnote_row, column, link_index)
            });
        assert_eq!(
            reader.read_with(&cx.cx, |reader, _| {
                reader
                    .anchors
                    .get("footnote-ref-n")
                    .and_then(|target| target.row)
            }),
            Some(table_row),
            "the footnote reference anchor must point at the table row"
        );

        // Follow the reference into the definition, then activate its ↩.
        cx.update_window_entity(&reader, |reader, window, cx| {
            let reference = LinkSpan {
                range: 0..0,
                target: "footnote-n".to_owned(),
                kind: ReaderTargetKind::Footnote,
                local: true,
                line: reader.rows[table_row].source_line,
            };
            reader.activate_link(reader.display_revision, &reference, window, cx);
        });
        draw(cx);
        assert_eq!(
            reader.read_with(&cx.cx, |reader, _| reader.anchor_row),
            Some(footnote_row),
            "the cell reference must jump into the definition"
        );
        cx.update_window_entity(&reader, |reader, window, cx| {
            let back = LinkSpan {
                range: 0..0,
                target: "footnote-ref-n".to_owned(),
                kind: ReaderTargetKind::Anchor,
                local: true,
                line: reader.rows[footnote_row].source_line,
            };
            reader.activate_link(reader.display_revision, &back, window, cx);
        });
        assert_eq!(
            reader.read_with(&cx.cx, |reader, _| reader.anchor_row),
            Some(table_row),
            "the ↩ backlink must return to the table row"
        );
        draw(cx);
        let reference_handle = reader.read_with(&cx.cx, |reader, _| {
            reader
                .link_focus_handles
                .get(&(format!("reader-{table_row}-{column}"), link_index))
                .cloned()
                .expect("the painted table-cell reference link must register a handle")
        });
        assert!(
            cx.update(|window, _| reference_handle.is_focused(window)),
            "activating the ↩ must focus the reference link inside the table cell"
        );
    }

    #[test]
    fn duplicate_footnote_references_focus_the_anchored_row() {
        // The anchor map stores the first `[^n]` reference. The painted-link
        // map must be keyed by row so the ↩ cannot resolve to the last painted
        // duplicate instead.
        let source = "First[^n] reference.\n\nLater[^n] reference.\n\n[^n]: Body.\n";
        let mut app = TestAppContext::single();
        let (reader, cx) = app.add_window_view(|window, cx| {
            Reader::new(source.to_owned(), None, Vec::new(), window, cx)
        });
        cx.simulate_resize(size(px(760.), px(600.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        draw(cx);
        draw(cx);
        let (reference_rows, footnote_row, first_link_index) =
            reader.read_with(&cx.cx, |reader, _| {
                let reference_rows = reader
                    .rows
                    .iter()
                    .enumerate()
                    .filter_map(|(row, entry)| match &entry.kind {
                        RowKind::Paragraph { text, .. } => text
                            .links
                            .iter()
                            .any(|link| link.kind == ReaderTargetKind::Footnote)
                            .then_some(row),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                let footnote_row = reader
                    .rows
                    .iter()
                    .position(|row| matches!(row.kind, RowKind::Footnote { .. }))
                    .expect("footnote row");
                let RowKind::Paragraph { text, .. } = &reader.rows[reference_rows[0]].kind else {
                    unreachable!();
                };
                let link_index = text
                    .links
                    .iter()
                    .position(|link| link.kind == ReaderTargetKind::Footnote)
                    .expect("footnote link");
                (reference_rows, footnote_row, link_index)
            });
        assert!(
            reference_rows.len() >= 2,
            "the fixture must reference the footnote twice"
        );

        cx.update_window_entity(&reader, |reader, window, cx| {
            let back = LinkSpan {
                range: 0..0,
                target: "footnote-ref-n".to_owned(),
                kind: ReaderTargetKind::Anchor,
                local: true,
                line: reader.rows[footnote_row].source_line,
            };
            reader.activate_link(reader.display_revision, &back, window, cx);
        });
        assert_eq!(
            reader.read_with(&cx.cx, |reader, _| reader.anchor_row),
            Some(reference_rows[0]),
            "the backlink must return to the first reference"
        );
        draw(cx);
        let first_handle = reader.read_with(&cx.cx, |reader, _| {
            reader
                .link_focus_handles
                .get(&(format!("reader-{}", reference_rows[0]), first_link_index))
                .cloned()
                .expect("the first reference link must register a focus handle")
        });
        let later_handle = reader.read_with(&cx.cx, |reader, _| {
            let link_index = match &reader.rows[reference_rows[1]].kind {
                RowKind::Paragraph { text, .. } => text
                    .links
                    .iter()
                    .position(|link| link.kind == ReaderTargetKind::Footnote)
                    .expect("second footnote link"),
                _ => unreachable!(),
            };
            reader
                .link_focus_handles
                .get(&(format!("reader-{}", reference_rows[1]), link_index))
                .cloned()
                .expect("the second reference link must register a focus handle")
        });
        assert!(
            cx.update(|window, _| first_handle.is_focused(window)),
            "the ↩ must focus the anchored (first) reference, not the last painted duplicate"
        );
        assert!(
            !cx.update(|window, _| later_handle.is_focused(window)),
            "the later duplicate reference must not steal focus"
        );
    }

    #[test]
    fn accesskit_harness_exposes_the_footnote_backlink_as_a_link() {
        // The ↩ backlink painted at the end of a definition is a focusable
        // link in production; the offline tree must publish the same leaf so a
        // keyboard/screen-reader user can discover how to return.
        let source = "Body[^n].\n\n[^n]: Footnote body.\n";
        let mut app = TestAppContext::single();
        let (reader, cx) = app.add_window_view(|window, cx| {
            Reader::new(source.to_owned(), None, Vec::new(), window, cx)
        });
        cx.simulate_resize(size(px(600.), px(500.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        draw(cx);
        draw(cx);

        let scale_factor = cx.update(|window, _| window.scale_factor());
        let (update, _) =
            reader.read_with(&cx.cx, |reader, _| reader_ax_update(reader, scale_factor));
        let label = tr!("返回脚注引用", "Back to footnote reference");
        let backlink = update
            .nodes
            .iter()
            .find(|(_, node)| node.role() == Role::Link && node.label() == Some(label))
            .expect("footnote backlink must be a Link leaf");
        let parents = update
            .nodes
            .iter()
            .filter(|(_, node)| node.children().contains(&backlink.0))
            .count();
        assert_eq!(
            parents, 1,
            "the backlink leaf must hang off its footnote row node"
        );
        assert_eq!(
            reader.read_with(&cx.cx, |reader, _| {
                reader
                    .rows
                    .iter()
                    .filter(|row| {
                        matches!(
                            row.kind,
                            RowKind::Footnote {
                                backlink: Some(_),
                                ..
                            }
                        )
                    })
                    .count()
            }),
            1,
            "the fixture must paint exactly one backlink"
        );
    }

    #[test]
    fn accesskit_harness_includes_standalone_media_leaves() {
        // A fenced `math` block is a `RowKind::Media` row with no row node in
        // production; `render_media` still publishes a Math leaf.
        let source = "```math\nE = mc^2\n```\n";
        let mut app = TestAppContext::single();
        let (reader, cx) = app.add_window_view(|window, cx| {
            Reader::new(source.to_owned(), None, Vec::new(), window, cx)
        });
        cx.simulate_resize(size(px(600.), px(400.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        draw(cx);
        draw(cx);

        let scale_factor = cx.update(|window, _| window.scale_factor());
        let (update, _) =
            reader.read_with(&cx.cx, |reader, _| reader_ax_update(reader, scale_factor));
        let expected_label = reader.read_with(&cx.cx, |reader, _| {
            reader
                .rows
                .iter()
                .find_map(|row| match &row.kind {
                    RowKind::Media(media) => Some(media_accessibility_name(media)),
                    _ => None,
                })
                .expect("display math row")
        });
        let math = update
            .nodes
            .iter()
            .find(|(_, node)| node.role() == Role::Math)
            .expect("standalone display math must expose a Math leaf");
        assert_eq!(math.1.label(), Some(expected_label.as_str()));
        assert!(
            update.nodes[0].1.children().contains(&math.0),
            "the standalone media leaf must hang off the Document"
        );
    }

    #[test]
    fn accesskit_harness_exposes_heading_and_details_toggle_buttons() {
        let source = "# Section\n\nIntro.\n\n<details>\n<summary>More [link](https://example.com) $x$ ![pic](pic.png)</summary>\n\nInside paragraph.\n\n</details>\n";
        let mut app = TestAppContext::single();
        let (reader, cx) = app.add_window_view(|window, cx| {
            Reader::new(source.to_owned(), None, Vec::new(), window, cx)
        });
        cx.simulate_resize(size(px(640.), px(600.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        draw(cx);
        draw(cx);

        let scale_factor = cx.update(|window, _| window.scale_factor());
        let (update, details_label) = reader.read_with(&cx.cx, |reader, _| {
            let label = reader
                .rows
                .iter()
                .find_map(|row| match &row.kind {
                    RowKind::DetailsSummary { text, .. } => {
                        Some(details_summary_a11y_toggle(false, &text.text).label)
                    }
                    _ => None,
                })
                .expect("details summary row");
            (reader_ax_update(reader, scale_factor).0, label)
        });
        let nodes: HashMap<_, _> = update.nodes.iter().map(|(id, node)| (*id, node)).collect();

        // The foldable heading paints a fold Button inside the Heading node.
        let heading_id = update
            .nodes
            .iter()
            .find(|(_, node)| node.role() == Role::Heading && node.label() == Some("Section"))
            .map(|(id, _)| *id)
            .expect("heading node");
        let heading_children = nodes[&heading_id].children();
        let fold = heading_children
            .iter()
            .filter_map(|id| nodes.get(id))
            .find(|node| node.role() == Role::Button)
            .expect("heading fold button must be a Heading child");
        assert_eq!(fold.label(), Some("Section"));
        assert_eq!(
            fold.description(),
            Some(tr!("收起章节", "Collapse section")),
            "an expanded heading offers to collapse"
        );
        assert_eq!(fold.is_expanded(), Some(true));

        // The `<details>` summary is itself the toggle button.
        let summary = update
            .nodes
            .iter()
            .find(|(_, node)| node.role() == Role::Button && node.label() == Some(&details_label))
            .map(|(id, node)| (*id, node))
            .expect("details summary button");
        assert_eq!(
            summary.1.description(),
            Some(tr!(
                "点击展开或收起详情。",
                "Click to expand or collapse details."
            ))
        );
        assert_eq!(
            summary.1.is_expanded(),
            Some(false),
            "a default <details> reports its collapsed state"
        );

        // Summary content is painted under that button; the offline harness
        // must keep the Link/Image/Math leaves production renders there.
        let leaf_roles = nodes[&summary.0]
            .children()
            .iter()
            .filter_map(|id| nodes.get(id))
            .map(|node| node.role())
            .collect::<Vec<_>>();
        for expected in [Role::Link, Role::Math, Role::Image] {
            assert!(
                leaf_roles.contains(&expected),
                "details summary missing a {expected:?} leaf: {leaf_roles:?}"
            );
        }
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
        let (reader, cx) = app.add_window_view(|window, cx| {
            Reader::new(source.clone(), None, Vec::new(), window, cx)
        });
        cx.simulate_resize(size(px(600.), px(320.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        draw(cx);
        draw(cx);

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
        assert_eq!(
            before_update.nodes[0].1.label(),
            Some(tr!("Markdown 阅读视图", "Markdown reading view"))
        );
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
        draw(cx);
        draw(cx);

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
        draw(cx);
        draw(cx);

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
        draw(cx);
        draw(cx);
        let (_, top_rows) =
            reader.read_with(&cx.cx, |reader, _| reader_ax_update(reader, scale_factor));
        assert!(
            top_rows.iter().all(|row| row.label != "One | Two"),
            "the table starts offscreen again"
        );

        cx.update_window_entity(&reader, |reader, window, cx| {
            assert!(reader.jump_to_line(table_body_line, window, cx));
        });
        draw(cx);
        draw(cx);
        let (table_update, table_rows) =
            reader.read_with(&cx.cx, |reader, _| reader_ax_update(reader, scale_factor));
        assert!(table_update.nodes.len() < 64);
        let body = table_rows
            .iter()
            .find(|row| row.label == "One | Two")
            .expect("table body row is announced");
        assert_eq!(body.role, Role::Row);
        assert_eq!(body.row_index, Some(1));
        assert_eq!(body.row_count, Some(2));
        println!(
            "AccessKit after table jump:\n{}",
            reader_ax_record(&table_update).join("\n")
        );
    }
}
