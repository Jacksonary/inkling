use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io::{self, Cursor, Write},
    path::Path,
};

use flate2::{Compression, write::ZlibEncoder};
use image::{
    DynamicImage, GenericImageView, ImageDecoder as _, ImageFormat, ImageReader, Limits,
    imageops::FilterType,
};
use pdf_writer::{
    Content, Finish, Name, Pdf, Rect, Ref, Str, TextStr,
    types::{
        ActionType, AnnotationType, CidFontType, FontFlags, SystemInfo, TextRenderingMode,
        UnicodeCmap,
    },
};
use unicode_segmentation::UnicodeSegmentation;

use super::{
    AssetFormat, AssetKind, Block, Document, FrontMatter, Inline, REMOTE_IMAGE_OMITTED_EN,
    TokenKind,
    font::{FontFace, PreparedFont, bitmap_font, is_cjk_required},
    graphics, html, remote_image_description, remote_image_omitted_label, syntax,
};

const PAGE_W: f32 = 595.28;
const PAGE_H: f32 = 841.89;
const MARGIN_X: f32 = 54.0;
const MARGIN_TOP: f32 = 64.0;
const MARGIN_BOTTOM: f32 = 58.0;
const CONTENT_W: f32 = PAGE_W - MARGIN_X * 2.0;
const CONTENT_H: f32 = PAGE_H - MARGIN_TOP - MARGIN_BOTTOM;
// Preserve room for text even when several kinds of container are nested.
const MAX_BLOCK_INDENT: f32 = MARGIN_X + CONTENT_W / 2.0;
const BODY_SIZE: f32 = 10.5;
/// Table cells use the smallest normal text size, so they bound inline math.
const TABLE_TEXT_SIZE: f32 = 8.8;
const PARAGRAPH_GAP: f32 = 3.0;
const DISPLAY_MATH_PADDING_EM: f32 = 0.35;
const MAX_DISPLAY_MATH_HEIGHT: f32 = 270.0;
const FIGURE_AFTER: f32 = 10.0;
const MIN_FIGURE_SCALE: f32 = 0.88;
const COLOR_TEXT: (f32, f32, f32) = (0.16, 0.15, 0.14);
const COLOR_LINK: (f32, f32, f32) = (0.56, 0.20, 0.12);
const COLOR_STRIKE: (f32, f32, f32) = (0.42, 0.416, 0.392);
const COLOR_CODE: (f32, f32, f32) = (0.22, 0.21, 0.19);
const COLOR_CODE_BG: (f32, f32, f32) = (0.95, 0.94, 0.92);
/// The export strike rule is one CSS pixel, or 0.75 PostScript points.
const STRIKE_LINE_WIDTH: f32 = 0.75;
const MAX_MEDIA_ASSETS: usize = 256;
const MAX_TOTAL_MEDIA_PIXELS: u64 = 64 * 1024 * 1024;
const MAX_PDF_IMAGE_PIXELS: u64 = 12_000_000;
const MAX_PDF_IMAGE_SIDE: u32 = 8192;
const MAX_RENDER_IMAGE_SIDE: u32 = 16_384;
const MAX_RENDER_IMAGE_PIXELS: u64 = 40_000_000;

pub(super) fn render(
    document: &Document,
    metadata: &FrontMatter,
    base: Option<&Path>,
) -> io::Result<Vec<u8>> {
    let mut used = BTreeSet::new();
    collect_document_chars(document, &mut used);
    // Preload first: a locally rendered image or diagram replaces its alt text
    // or source, so those characters are drawable fallback material but are not
    // mandatory. `used` keeps them for font preparation and fallback.
    let mut images = preload_images(document, base);
    // Font metrics must be ready before the required-character pass: the
    // collector measures table columns through the same `sample` rule the
    // layout uses, so both sides always agree on a cell's real content width.
    // `used` already lists every document character, so preparation does not
    // depend on the narrowed set.
    let face = FontFace::discover_for(&used)?;
    // Callout labels are generated copy too. Add their glyphs to `used` so font
    // preparation and fallback patches can draw them, but keep them out of the
    // required set so a missing label degrades instead of failing the export.
    // They also stay out of primary discovery, which follows document text.
    collect_optional_label_chars(&document.blocks, &mut used);
    used.extend(" •—·☑☐0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz?[]".chars());
    if images.omits_remote_images {
        // Add the translated export copy so it renders when a CJK face is
        // available; a missing glyph degrades like any other optional label.
        used.extend(remote_image_omitted_label().chars());
        used.insert(':');
    }
    let prepared = face.prepare(&used)?;
    let missing = used
        .iter()
        .copied()
        .filter(|&c| !invisible_format(c) && !prepared.char_to_gid.contains_key(&c))
        .collect::<BTreeSet<_>>();
    let mut fonts = vec![(face, prepared)];
    let mono = FontFace::monospaced().and_then(|face| {
        let prepared = face.prepare(&used).ok()?;
        let index = fonts.len();
        fonts.push((face, prepared));
        Some(index)
    });
    fonts.extend(FontFace::fallback_faces(&missing));
    let fonts = FontSet { faces: fonts, mono };
    let missing = missing
        .into_iter()
        .filter(|&c| fonts.find(c, false).is_none())
        .collect::<BTreeSet<_>>();
    // Emoji advances take part in table measurement, so prepare them before
    // collecting required glyphs; the collector then sees the same widths the
    // layout will use.
    images.prepare_emoji(&missing);
    let mut required = BTreeSet::new();
    collect_required_chars(document, &images, Some(&fonts), &mut required);
    // Only the document's own CJK characters are mandatory. Optional generated
    // labels stay out of `required`, so on a machine without a CJK font they
    // must not turn an otherwise-English export into an error.
    let document_cjk: BTreeSet<char> = required
        .iter()
        .copied()
        .filter(|&c| is_cjk_required(c))
        .collect();
    if let Some(character) = unsupported_cjk(&missing, &document_cjk) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            trf!(
                "本机 PDF 字体无法显示「{character}」。请安装 Noto Sans CJK，或用 INKLING_PDF_FONT 指定含该字符的字体",
                "The local PDF fonts cannot display “{character}”. Install Noto Sans CJK, or point INKLING_PDF_FONT at a font that contains it",
                character = character
            ),
        ));
    }
    let mut layout = PdfLayout::new(&fonts, &images);
    layout.footnotes = super::footnotes::footnote_numbers(&document.blocks);
    layout.blocks(&document.blocks, MARGIN_X);
    let (pages, anchors) = layout.finish();
    let title = metadata
        .title()
        .or(document.title.as_deref())
        .unwrap_or(tr!("轻墨文档", "Inkling document"));
    write_pdf(&fonts, images, pages, &anchors, title, metadata)
}

struct FontSet {
    faces: Vec<(FontFace, PreparedFont)>,
    mono: Option<usize>,
}

impl FontSet {
    fn find(&self, character: char, code: bool) -> Option<usize> {
        if code
            && let Some(index) = self.mono
            && self.faces[index].1.char_to_gid.contains_key(&character)
        {
            return Some(index);
        }
        self.faces
            .iter()
            .position(|(_, font)| font.char_to_gid.contains_key(&character))
    }

    fn width(&self, index: usize, c: char) -> f32 {
        let font = &self.faces[index].1;
        font.char_to_gid
            .get(&c)
            .map_or(0.0, |gid| font.widths[*gid as usize] / 1000.0)
    }
}

fn invisible_format(c: char) -> bool {
    matches!(c, '\u{200b}'..='\u{200d}' | '\u{fe0e}'..='\u{fe0f}' | '\u{e0100}'..='\u{e01ef}')
}

/// A document CJK character (letter or punctuation) with no font after
/// fallback would otherwise be painted as `?`; return it so the caller can
/// report an actionable font error instead. Optional generated labels are
/// deliberately excluded.
fn unsupported_cjk(missing: &BTreeSet<char>, document_cjk: &BTreeSet<char>) -> Option<char> {
    document_cjk
        .iter()
        .copied()
        .filter(|&character| is_cjk_required(character) && !character.is_whitespace())
        .find(|character| missing.contains(character))
}

struct ImageInfo {
    width: u32,
    height: u32,
    logical_size: Option<(f32, f32)>,
    compressed_rgb: Vec<u8>,
    compressed_alpha: Option<Vec<u8>>,
}

struct Images {
    by_source: BTreeMap<(AssetKind, String), usize>,
    data: Vec<ImageInfo>,
    total_pixels: u64,
    omits_remote_images: bool,
    emoji: BTreeMap<char, Emoji>,
}

struct Emoji {
    index: usize,
    advance: f32,
    width: f32,
    height: f32,
}

impl Images {
    fn key(&self, kind: AssetKind, source: &str) -> Option<usize> {
        self.by_source
            .get(&(kind, source.trim().to_string()))
            .copied()
    }

    fn prepare_emoji(&mut self, missing: &BTreeSet<char>) {
        if missing.is_empty() {
            return;
        }
        let Some((bytes, index)) = bitmap_font() else {
            return;
        };
        let Ok(face) = ttf_parser::Face::parse(&bytes, index) else {
            return;
        };
        for &c in missing {
            if self.data.len() >= MAX_MEDIA_ASSETS {
                break;
            }
            let Some(gid) = face.glyph_index(c) else {
                continue;
            };
            let Some(raster) = face.glyph_raster_image(gid, 96) else {
                continue;
            };
            let pixels = u64::from(raster.width) * u64::from(raster.height);
            if raster.format != ttf_parser::RasterImageFormat::PNG
                || raster.width > 256
                || raster.height > 256
                || pixels == 0
                || pixels + self.total_pixels > MAX_TOTAL_MEDIA_PIXELS
            {
                continue;
            }
            let Ok(info) = decode_pdf_image(raster.data).ok_or(()) else {
                continue;
            };
            let aspect = info.width as f32 / info.height as f32;
            let (width, height) = if aspect >= 1.0 {
                (1.0, 1.0 / aspect)
            } else {
                (aspect, 1.0)
            };
            let advance = face
                .glyph_hor_advance(gid)
                .map_or(1.0, |advance| advance as f32 / face.units_per_em() as f32)
                .clamp(0.8, 1.3);
            self.emoji.insert(
                c,
                Emoji {
                    index: self.data.len(),
                    advance,
                    width,
                    height,
                },
            );
            self.data.push(info);
            self.total_pixels += pixels;
        }
    }
}

fn preload_images(document: &Document, base: Option<&Path>) -> Images {
    let mut images = Images {
        by_source: BTreeMap::new(),
        data: Vec::new(),
        total_pixels: 0,
        omits_remote_images: false,
        emoji: BTreeMap::new(),
    };
    collect_images(&document.blocks, base, &mut images);
    images
}

fn collect_images(blocks: &[Block], base: Option<&Path>, images: &mut Images) {
    for block in blocks {
        match block {
            Block::Heading { inlines, .. } | Block::Paragraph(inlines) => {
                collect_inline_images(inlines, base, images);
            }
            Block::Code { language, text } => {
                if let Some(kind) = AssetKind::from_fence(language.as_deref()) {
                    add_image(images, kind, text, base);
                }
            }
            Block::Quote { blocks, .. } | Block::Footnote { blocks, .. } => {
                collect_images(blocks, base, images);
            }
            Block::List { items, .. } => {
                for item in items {
                    collect_images(&item.blocks, base, images);
                }
            }
            Block::Table { headers, rows, .. } => {
                for cell in headers.iter().chain(rows.iter().flatten()) {
                    collect_inline_images(cell, base, images);
                }
            }
            Block::Details {
                summary, blocks, ..
            } => {
                collect_inline_images(summary, base, images);
                collect_images(blocks, base, images);
            }
            Block::Rule => {}
        }
    }
}

fn collect_inline_images(inlines: &[Inline], base: Option<&Path>, images: &mut Images) {
    for inline in inlines {
        match inline {
            Inline::Image { url, alt, .. } => {
                if remote_image_description(url, alt).is_some() {
                    images.omits_remote_images = true;
                } else {
                    add_image(images, AssetKind::Image, url, base);
                }
            }
            Inline::Math { source, .. } => add_image(images, AssetKind::Math, source, base),
            Inline::Emphasis(children)
            | Inline::Strong(children)
            | Inline::Strikethrough(children)
            | Inline::Subscript(children)
            | Inline::Superscript(children) => collect_inline_images(children, base, images),
            Inline::Link { children, .. } => collect_inline_images(children, base, images),
            Inline::Text(_)
            | Inline::Code(_)
            | Inline::Footnote(_)
            | Inline::Anchor(_)
            | Inline::SoftBreak
            | Inline::HardBreak => {}
        }
    }
}

fn add_image(images: &mut Images, kind: AssetKind, source: &str, base: Option<&Path>) {
    let key = (kind, source.trim().to_string());
    if images.by_source.contains_key(&key)
        || images.data.len() >= MAX_MEDIA_ASSETS
        || images.total_pixels >= MAX_TOTAL_MEDIA_PIXELS
    {
        return;
    }
    let Ok(asset) = super::render_asset(source, kind, base, AssetFormat::Png) else {
        return;
    };
    let (width, height) = bounded_image_dimensions(asset.width, asset.height);
    let pixels = u64::from(width) * u64::from(height);
    if images.total_pixels.saturating_add(pixels) > MAX_TOTAL_MEDIA_PIXELS {
        return;
    }
    let Some(mut image) = decode_pdf_image(&asset.bytes) else {
        return;
    };
    // Keep the logical dimensions even if the raster was supersampled for
    // sharpness or reduced again to fit the PDF image budget. Diagrams rasterize
    // at 2x by default, so their raster pixels must not be treated as points;
    // formula layout also scales from this same logical size.
    let pixels_per_unit = asset.pixel_scale.max(0.01);
    image.logical_size = Some((
        asset.width as f32 / pixels_per_unit,
        asset.height as f32 / pixels_per_unit,
    ));
    let index = images.data.len();
    images.total_pixels = images.total_pixels.saturating_add(pixels);
    images.by_source.insert(key, index);
    images.data.push(image);
}

fn decode_pdf_image(bytes: &[u8]) -> Option<ImageInfo> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_RENDER_IMAGE_SIDE);
    limits.max_image_height = Some(MAX_RENDER_IMAGE_SIDE);
    limits.max_alloc = Some(256 * 1024 * 1024);
    reader.limits(limits);
    let format = reader.format()?;
    if !matches!(
        format,
        ImageFormat::Png
            | ImageFormat::Jpeg
            | ImageFormat::Gif
            | ImageFormat::WebP
            | ImageFormat::Bmp
            | ImageFormat::Tiff
            | ImageFormat::Ico
    ) {
        return None;
    }
    let mut decoder = reader.into_decoder().ok()?;
    let (width, height) = decoder.dimensions();
    if width == 0
        || height == 0
        || width > MAX_RENDER_IMAGE_SIDE
        || height > MAX_RENDER_IMAGE_SIDE
        || u64::from(width) * u64::from(height) > MAX_RENDER_IMAGE_PIXELS
    {
        return None;
    }
    let orientation = decoder.orientation().ok()?;
    let mut dynamic = DynamicImage::from_decoder(decoder).ok()?;
    dynamic.apply_orientation(orientation);
    let dynamic = bound_pdf_image(dynamic);
    let (width, height) = dynamic.dimensions();
    if width == 0 || height == 0 {
        return None;
    }
    compress_pdf_pixels(dynamic).ok()
}

fn compress_pdf_pixels(dynamic: DynamicImage) -> io::Result<ImageInfo> {
    let (width, height) = dynamic.dimensions();
    let mut rgb = ZlibEncoder::new(Vec::new(), Compression::default());
    if let Some(rgb8) = dynamic.as_rgb8() {
        rgb.write_all(rgb8.as_raw())?;
        return Ok(ImageInfo {
            width,
            height,
            logical_size: None,
            compressed_rgb: rgb.finish()?,
            compressed_alpha: None,
        });
    }
    let mut alpha = dynamic
        .color()
        .has_alpha()
        .then(|| ZlibEncoder::new(Vec::new(), Compression::default()));
    let mut rgb_row = Vec::with_capacity(width as usize * 3);
    let mut alpha_row = Vec::with_capacity(if alpha.is_some() { width as usize } else { 0 });
    let mut has_transparency = false;
    for y in 0..height {
        rgb_row.clear();
        alpha_row.clear();
        for x in 0..width {
            let [r, g, b, a] = dynamic.get_pixel(x, y).0;
            if alpha.is_some() {
                has_transparency |= a != 255;
                alpha_row.push(a);
            }
            // The alpha channel is written as a separate SMask, so the color
            // samples stay unpremultiplied: viewers composite the mask against
            // the page background themselves. Blending to white here as well
            // would lighten every translucent pixel twice.
            rgb_row.extend_from_slice(&[r, g, b]);
        }
        rgb.write_all(&rgb_row)?;
        if let Some(alpha) = &mut alpha {
            alpha.write_all(&alpha_row)?;
        }
    }
    Ok(ImageInfo {
        width,
        height,
        logical_size: None,
        compressed_rgb: rgb.finish()?,
        compressed_alpha: alpha
            .filter(|_| has_transparency)
            .map(ZlibEncoder::finish)
            .transpose()?,
    })
}

fn bound_pdf_image(image: DynamicImage) -> DynamicImage {
    let (width, height) = (image.width(), image.height());
    let (target_width, target_height) = bounded_image_dimensions(width, height);
    if (width, height) == (target_width, target_height) {
        image
    } else {
        image.resize_exact(target_width, target_height, FilterType::Triangle)
    }
}

fn bounded_image_dimensions(width: u32, height: u32) -> (u32, u32) {
    let pixels = u64::from(width) * u64::from(height);
    if pixels <= MAX_PDF_IMAGE_PIXELS && width <= MAX_PDF_IMAGE_SIDE && height <= MAX_PDF_IMAGE_SIDE
    {
        return (width, height);
    }
    let scale = (MAX_PDF_IMAGE_PIXELS as f64 / pixels.max(1) as f64)
        .sqrt()
        .min(f64::from(MAX_PDF_IMAGE_SIDE) / f64::from(width.max(1)))
        .min(f64::from(MAX_PDF_IMAGE_SIDE) / f64::from(height.max(1)));
    let target_width = ((f64::from(width) * scale).floor() as u32).max(1);
    let target_height = ((f64::from(height) * scale).floor() as u32).max(1);
    (target_width, target_height)
}

/// Collect every character the document mentions, whether or not an asset
/// replaces it at paint time. These glyphs are kept for font preparation and
/// fallback; [`collect_required_chars`] narrows them to what is actually drawn.
fn collect_document_chars(document: &Document, used: &mut BTreeSet<char>) {
    collect_block_chars(&document.blocks, used, None, None, MARGIN_X);
}

/// Collect the characters paint will actually need, using preloaded images to
/// tell an alt text or diagram source from the image that replaces it. Must run
/// after [`preload_images`] so successful assets are known.
///
/// `fonts` supplies the same metrics [`PdfLayout::table_widths`] samples, so a
/// formula next to measured columns is classified exactly as layout will paint
/// it. Callers without prepared metrics pass `None` and fall back to the shared
/// baseline preference.
fn collect_required_chars(
    document: &Document,
    images: &Images,
    fonts: Option<&FontSet>,
    required: &mut BTreeSet<char>,
) {
    collect_block_chars(&document.blocks, required, Some(images), fonts, MARGIN_X);
}

/// Whether a preloaded formula can be painted as `latex_plain` source text
/// instead of its raster image in the context it occupies.
///
/// [`PdfLayout::append_math_tokens`] paints the image only when both scaled
/// axes exceed [`MIN_INLINE_MEDIA_PT`]; otherwise it falls back to the source
/// text. The collector runs before layout, but the container geometry comes
/// from the same block tree layout walks, so each context passes the
/// width/height budget its `append_inline_tokens` call actually receives.
fn math_falls_back_to_text(images: &Images, source: &str, context: MathContext) -> bool {
    let Some(index) = images.key(AssetKind::Math, source) else {
        return false;
    };
    let Some((width, height)) = images.data.get(index).and_then(|image| image.logical_size) else {
        return false;
    };
    let (size, max_width, max_height) = match context {
        // Fenced math is laid out at body size with at least half the content
        // width (`MAX_BLOCK_INDENT`) and at most `MAX_DISPLAY_MATH_HEIGHT`.
        MathContext::Fenced => (BODY_SIZE, CONTENT_W / 2.0, MAX_DISPLAY_MATH_HEIGHT),
        // Inline math is measured against its real container (paragraph,
        // heading, summary, or table cell), mirroring the style size and height
        // ceiling `append_math_tokens` applies.
        MathContext::Inline { display, budget } => {
            let max_height = budget.image_max_height.min(if display {
                MAX_DISPLAY_MATH_HEIGHT
            } else {
                budget.size * 3.2
            });
            (budget.size, budget.max_width, max_height)
        }
    };
    let scale = (size / graphics::MATH_BASE_FONT_SIZE as f32)
        .min(max_width / width)
        .min(max_height / height);
    below_inline_media_minimum(width * scale, height * scale)
}

/// Smallest extent an inline image or formula may paint at. Layout emits the
/// alt/source fallback whenever either axis lands at or below this value, so
/// the collector must make the same call.
const MIN_INLINE_MEDIA_PT: f32 = 0.1;

/// Shared fallback test for a rasterized inline asset after clamping.
fn below_inline_media_minimum(width: f32, height: f32) -> bool {
    width <= MIN_INLINE_MEDIA_PT || height <= MIN_INLINE_MEDIA_PT
}

/// Painted size of one inline image in the flow, or `None` when the clamped
/// size falls below [`MIN_INLINE_MEDIA_PT`] and layout paints the alt text
/// instead.
///
/// [`PdfLayout::append_inline_tokens`] and the required-character collector
/// both call this, so a silently un-painted image can never keep its alt text
/// out of the required glyph set.
fn inline_image_paint_size(
    image: &ImageInfo,
    size: f32,
    max_width: f32,
    image_max_height: f32,
) -> Option<(f32, f32)> {
    let (natural_width, natural_height) = image_natural_points(image);
    if natural_width <= 0.0 || natural_height <= 0.0 {
        return None;
    }
    let mut height = (size * 2.2).min(natural_height).min(image_max_height);
    let mut width = natural_width * height / natural_height;
    if width > max_width {
        width = max_width;
        height = natural_height * width / natural_width;
    }
    (!below_inline_media_minimum(width, height)).then_some((width, height))
}

/// Intrinsic image box in PDF points.
///
/// `logical_size` is the CSS-pixel box recorded by [`add_image`], which already
/// divided raster pixels by `pixel_scale`. Markdown/HTML sizes are CSS pixels
/// while PDF draws in points, so convert at 96 DPI. A raw raster without a
/// recorded scale is likewise assumed to be 96 DPI.
fn image_natural_points(image: &ImageInfo) -> (f32, f32) {
    let (natural_width, natural_height) = image
        .logical_size
        .unwrap_or((image.width as f32, image.height as f32));
    (natural_width * 72.0 / 96.0, natural_height * 72.0 / 96.0)
}

/// Layout budget for inline content in one container, mirroring the arguments
/// `append_inline_tokens` receives.
#[derive(Clone, Copy)]
struct InlineBudget {
    /// Style size before emphasis or sub/superscript scaling; math scales from
    /// this value.
    size: f32,
    /// Available line width in points.
    max_width: f32,
    /// Height ceiling passed as `image_max_height`.
    image_max_height: f32,
}

/// Where a formula is laid out, used by [`math_falls_back_to_text`] to mirror
/// the clamping done by `append_math_tokens`.
#[derive(Clone, Copy)]
enum MathContext {
    /// A fenced (```` ```math ````) block, painted through `fenced_math_lines`.
    Fenced,
    /// Inline or `$$` math, painted through `append_inline_tokens` in the given
    /// container budget.
    Inline { display: bool, budget: InlineBudget },
}

/// Padding `PdfLayout::table` reserves around every table cell.
fn table_padding(width: f32, columns: usize) -> f32 {
    (width / columns.max(1) as f32 * 0.15).clamp(1.5, 5.0)
}

/// Split a table's total width across `columns`, where `preferred` holds each
/// column's preferred width including padding.
///
/// This is the single allocation rule shared by `PdfLayout::table_widths` and
/// the required-character collector: every column first receives `floor`, then
/// the remaining width is shared in proportion to `preferred`.
fn distribute_table_widths(width: f32, columns: usize, preferred: &[f32]) -> Vec<f32> {
    let columns = columns.max(1);
    let floor = (width / columns as f32 * 0.42).min(33.0);
    let available = (width - floor * columns as f32).max(0.0);
    let total = preferred.iter().sum::<f32>();
    debug_assert!(
        total > 0.0,
        "table columns always have a positive preference"
    );
    preferred
        .iter()
        .map(|value| floor + available * value / total)
        .collect()
}

/// Per-column preferred widths used by both [`PdfLayout::table_widths`] and
/// [`table_cell_content_widths`].
///
/// `size` is the table text size, so both callers start from the same
/// `size * 3` baseline. `measured` carries widths derived from font metrics
/// when they are available; it can only raise a column above the baseline.
/// The required-character collector passes the metrics sample produced by the
/// exact same helper the layout uses; when metrics are not prepared yet it
/// passes `None` and the shared baseline applies to both sides. A committed
/// author width (from the editor) overrides either choice and makes the
/// allocation exact.
fn table_preferred_widths(
    columns: usize,
    size: f32,
    measured: Option<&[f32]>,
    committed: Option<&[f32]>,
) -> Vec<f32> {
    let mut preferred = vec![size * 3.0; columns];
    if let Some(measured) = measured {
        for (preferred, measured) in preferred.iter_mut().zip(measured) {
            if measured.is_finite() {
                *preferred = preferred.max(*measured);
            }
        }
    }
    if let Some(committed) = committed {
        for (preferred, requested) in preferred.iter_mut().zip(committed) {
            if requested.is_finite() && *requested > 0.0 {
                *preferred = *requested * 72.0 / 96.0;
            }
        }
    }
    preferred
}

/// Narrowest width `layout_cell` gives each table column as content, in
/// points.
///
/// The collector shares [`table_preferred_widths`] and
/// [`distribute_table_widths`] with `PdfLayout::table_widths`, so both agree on
/// the allocation. When font metrics are prepared the collector calls
/// `PdfLayout::table_widths` directly (same measurement and row sampling).
/// This baseline helper covers the metric-less pass, where the layout would
/// start from the same baseline preference. A committed width (from the
/// editor) overrides it and makes the allocation exact. Either way a normally
/// drawn formula is no longer mistaken for a fallback the way the old
/// floor-only budget did.
fn table_cell_content_widths(width: f32, columns: usize, committed: Option<&[f32]>) -> Vec<f32> {
    let columns = columns.max(1);
    let padding = table_padding(width, columns);
    let preferred = table_preferred_widths(columns, TABLE_TEXT_SIZE, None, committed);
    distribute_table_widths(width, columns, &preferred)
        .into_iter()
        .map(|value| (value - padding * 2.0).max(1.0))
        .collect()
}

/// Metric-aware counterpart of [`table_cell_content_widths`], used when the
/// required-character collector already has prepared fonts.
///
/// This calls [`PdfLayout::table_widths`] itself, so the collection pass sees
/// exactly the measurement inputs, row sampling and allocation the layout will
/// apply. There is no separate sampling rule left to drift.
fn table_cell_content_widths_with_metrics(
    layout: &PdfLayout<'_>,
    headers: &[Vec<Inline>],
    rows: &[Vec<Vec<Inline>>],
    committed: Option<&[f32]>,
    columns: usize,
    width: f32,
) -> Vec<f32> {
    let columns = columns.max(1);
    let padding = table_padding(width, columns);
    layout
        .table_widths(
            headers,
            rows,
            committed,
            columns,
            width,
            TABLE_TEXT_SIZE,
            padding,
        )
        .into_iter()
        .map(|value| (value - padding * 2.0).max(1.0))
        .collect()
}

fn collect_block_chars(
    blocks: &[Block],
    used: &mut BTreeSet<char>,
    images: Option<&Images>,
    fonts: Option<&FontSet>,
    indent: f32,
) {
    // Mirror `PdfLayout::block`: every container clamps indentation to
    // `MAX_BLOCK_INDENT` and hands inline content the resulting column width.
    let indent = indent.min(MAX_BLOCK_INDENT);
    let width = CONTENT_W - (indent - MARGIN_X);
    for block in blocks {
        match block {
            Block::Heading { level, inlines, .. } => collect_inline_chars(
                inlines,
                used,
                images,
                InlineBudget {
                    size: heading_size(*level),
                    max_width: width,
                    image_max_height: 160.0,
                },
            ),
            Block::Paragraph(inlines) => {
                // `PdfLayout::block` paints a paragraph that is just one local
                // image as a block figure, not through the inline token flow.
                // A preloaded block figure ignores the inline 0.1pt minimum and
                // replaces the alt text; only a missing asset falls back to the
                // alt text (painted as a code-style block).
                if let Some(images) = images
                    && let Some((kind, source, fallback, _)) = block_media(inlines)
                {
                    if images.key(kind, source).is_none() {
                        used.extend(clean_text(fallback).chars());
                    }
                } else {
                    collect_inline_chars(
                        inlines,
                        used,
                        images,
                        InlineBudget {
                            size: BODY_SIZE,
                            max_width: width,
                            image_max_height: 220.0,
                        },
                    );
                }
            }
            Block::Code { language, text } => {
                // Mermaid/PlantUML/markmap/math fences paint the rendered image
                // when preload succeeded; only the source fallback is text.
                let kind = AssetKind::from_fence(language.as_deref());
                let drawn_as_image = images
                    .is_some_and(|images| kind.and_then(|kind| images.key(kind, text)).is_some());
                // A rendered formula too small to paint falls back to
                // `latex_plain(text)` in `append_math_tokens`, so its source is
                // text after all.
                let painted_as_text = !drawn_as_image
                    || (kind == Some(AssetKind::Math)
                        && images.is_some_and(|images| {
                            math_falls_back_to_text(images, text, MathContext::Fenced)
                        }));
                if painted_as_text {
                    used.extend(clean_text(text).chars());
                }
                // The fence language is metadata rather than painted text:
                // `PdfLayout::code` uses it only to pick highlight colors and
                // never draws it. Keep it in `used` (the `images.is_none()`
                // pass) for font preparation/fallback, but never make it
                // mandatory.
                if let Some(language) = language
                    && images.is_none()
                {
                    used.extend(language.chars());
                }
            }
            Block::Quote { blocks, .. } => collect_block_chars(
                blocks,
                used,
                images,
                fonts,
                (indent + 16.0).min(MAX_BLOCK_INDENT),
            ),
            Block::Footnote { blocks, .. } => collect_block_chars(
                blocks,
                used,
                images,
                fonts,
                (indent + 20.0).min(MAX_BLOCK_INDENT),
            ),
            Block::List {
                ordered,
                start,
                items,
            } => {
                // `block` sizes list bodies from the measured marker width. Fonts
                // are unavailable here, so bound each marker character at one em:
                // that can only narrow the budget, which keeps a formula the
                // layout must clamp mandatory.
                let marker_width = if *ordered {
                    let last = start.saturating_add(items.len().saturating_sub(1) as u64);
                    format!("{last}.").chars().count() as f32 * BODY_SIZE
                } else {
                    0.0
                };
                let body_indent = (indent + (marker_width + 7.0).max(20.0)).min(MAX_BLOCK_INDENT);
                for item in items {
                    used.extend(
                        if item.checked == Some(true) {
                            "☑ "
                        } else {
                            "☐ "
                        }
                        .chars(),
                    );
                    collect_block_chars(&item.blocks, used, images, fonts, body_indent);
                }
            }
            Block::Table {
                headers,
                rows,
                column_widths,
                ..
            } => {
                let columns = headers
                    .len()
                    .max(rows.iter().map(Vec::len).max().unwrap_or(0))
                    .max(1);
                let cell_widths = match (fonts, images) {
                    // With prepared metrics the collector runs the exact same
                    // measurement and row sampling as `PdfLayout::table`, so
                    // the fallback decision cannot diverge.
                    (Some(fonts), Some(images)) => table_cell_content_widths_with_metrics(
                        &PdfLayout::new(fonts, images),
                        headers,
                        rows,
                        column_widths.as_deref(),
                        columns,
                        width,
                    ),
                    // No metrics yet (`collect_document_chars`): both sides
                    // start from the shared baseline preference.
                    _ => table_cell_content_widths(width, columns, column_widths.as_deref()),
                };
                let budget = |column: usize| InlineBudget {
                    size: TABLE_TEXT_SIZE,
                    max_width: cell_widths.get(column).copied().unwrap_or(1.0),
                    image_max_height: 72.0,
                };
                for (column, cell) in headers.iter().enumerate() {
                    collect_inline_chars(cell, used, images, budget(column));
                }
                for row in rows {
                    for (column, cell) in row.iter().enumerate() {
                        collect_inline_chars(cell, used, images, budget(column));
                    }
                }
            }
            Block::Details {
                summary, blocks, ..
            } => {
                collect_inline_chars(
                    summary,
                    used,
                    images,
                    InlineBudget {
                        size: BODY_SIZE,
                        max_width: width,
                        image_max_height: 160.0,
                    },
                );
                collect_block_chars(blocks, used, images, fonts, indent + 12.0);
            }
            Block::Rule => {}
        }
    }
}

/// Collect characters from optional generated copy: callout labels and footnote
/// markers.
///
/// These glyphs join `used` for font preparation and fallback, but callers must
/// compute `document_cjk` before this pass: a label that no installed face can
/// draw degrades to the usual missing-glyph path instead of failing the export.
/// Traversal mirrors `collect_block_chars` so nested quotes in lists,
/// footnotes, and disclosures are found too.
fn collect_optional_label_chars(blocks: &[Block], used: &mut BTreeSet<char>) {
    for block in blocks {
        match block {
            Block::Quote { kind, blocks } => {
                if let Some(kind) = kind {
                    used.extend(kind.chars());
                }
                collect_optional_label_chars(blocks, used);
            }
            Block::Footnote { label, blocks } => {
                // The painted marker is the document-order number, but the
                // label remains part of the anchor id and optional metadata.
                used.extend(label.chars());
                collect_optional_label_chars(blocks, used);
            }
            Block::Details { blocks, .. } => {
                collect_optional_label_chars(blocks, used);
            }
            Block::List { items, .. } => {
                for item in items {
                    collect_optional_label_chars(&item.blocks, used);
                }
            }
            Block::Heading { .. }
            | Block::Paragraph(_)
            | Block::Code { .. }
            | Block::Table { .. }
            | Block::Rule => {}
        }
    }
}

fn collect_inline_chars(
    inlines: &[Inline],
    used: &mut BTreeSet<char>,
    images: Option<&Images>,
    budget: InlineBudget,
) {
    for inline in inlines {
        match inline {
            Inline::Text(text) | Inline::Code(text) | Inline::Footnote(text) => {
                used.extend(clean_text(text).chars())
            }
            Inline::Emphasis(children)
            | Inline::Strong(children)
            | Inline::Strikethrough(children)
            | Inline::Link { children, .. } => collect_inline_chars(children, used, images, budget),
            // `append_inline_tokens` shrinks sub/superscript style size, which
            // scales nested math too.
            Inline::Subscript(children) | Inline::Superscript(children) => {
                let next = InlineBudget {
                    size: budget.size * 0.72,
                    ..budget
                };
                collect_inline_chars(children, used, images, next)
            }
            Inline::Image { url, alt, .. } => {
                // A remote image is replaced by its description label, so the
                // description is painted. A local image that preloaded replaces
                // its alt text entirely — unless layout finds its clamped size
                // too small and paints the alt text instead. That decision comes
                // from the same `inline_image_paint_size` helper layout uses.
                let description = remote_image_description(url, alt);
                let drawn_as_image = description.is_none()
                    && images.is_some_and(|images| {
                        images
                            .key(AssetKind::Image, url)
                            .and_then(|index| images.data.get(index))
                            .is_some_and(|image| {
                                inline_image_paint_size(
                                    image,
                                    budget.size,
                                    budget.max_width,
                                    budget.image_max_height,
                                )
                                .is_some()
                            })
                    });
                if !drawn_as_image {
                    used.extend(description.unwrap_or(alt).chars());
                }
            }
            Inline::Math { source, display } => {
                let context = MathContext::Inline {
                    display: *display,
                    budget,
                };
                let painted_as_text = images.is_none_or(|images| {
                    images.key(AssetKind::Math, source).is_none()
                        || math_falls_back_to_text(images, source, context)
                });
                if painted_as_text {
                    used.extend(latex_plain(source).chars());
                }
            }
            Inline::Anchor(_) => {}
            Inline::SoftBreak | Inline::HardBreak => {
                used.insert(' ');
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum LinkTarget {
    Uri(String),
    Anchor(String),
}

#[derive(Clone, Debug, PartialEq)]
struct TextStyle {
    size: f32,
    bold: bool,
    italic: bool,
    code: bool,
    highlight: Option<TokenKind>,
    strike: bool,
    underline: bool,
    rise: f32,
    link: Option<LinkTarget>,
}

impl TextStyle {
    fn new(size: f32) -> Self {
        Self {
            size,
            bold: false,
            italic: false,
            code: false,
            highlight: None,
            strike: false,
            underline: false,
            rise: 0.0,
            link: None,
        }
    }

    fn bold(mut self) -> Self {
        self.bold = true;
        self
    }

    fn with_link(mut self, link: Option<LinkTarget>) -> Self {
        if link.is_some() {
            self.link = link;
            self.underline = true;
        }
        self
    }
}

#[derive(Clone, Debug)]
enum FlowKind {
    Text(String),
    Image {
        index: usize,
        width: f32,
        height: f32,
        bottom_offset: f32,
        link: Option<LinkTarget>,
        display_padding: Option<f32>,
    },
    Anchor(String),
    Break,
}

#[derive(Clone, Debug)]
struct FlowToken {
    kind: FlowKind,
    style: TextStyle,
    width: f32,
}

#[derive(Clone, Debug)]
enum PlacedItem {
    Text {
        text: String,
        style: TextStyle,
        x: f32,
        width: f32,
    },
    Image {
        index: usize,
        x: f32,
        width: f32,
        height: f32,
        bottom_offset: f32,
        link: Option<LinkTarget>,
    },
    Anchor {
        id: String,
        x: f32,
    },
}

impl PlacedItem {
    fn width(&self) -> f32 {
        match self {
            Self::Text { width, .. } | Self::Image { width, .. } => *width,
            Self::Anchor { .. } => 0.0,
        }
    }

    fn set_x(&mut self, x: f32) {
        match self {
            Self::Text { x: item_x, .. }
            | Self::Image { x: item_x, .. }
            | Self::Anchor { x: item_x, .. } => *item_x = x,
        }
    }
}

#[derive(Clone, Debug)]
struct RichLine {
    items: Vec<PlacedItem>,
    width: f32,
    ascent: f32,
    height: f32,
    centered: bool,
}

#[derive(Clone, Debug)]
struct LinkAnnot {
    rect: Rect,
    target: LinkTarget,
}

struct Page {
    content: Content,
    links: Vec<LinkAnnot>,
}

impl Default for Page {
    fn default() -> Self {
        Self {
            content: Content::new(),
            links: Vec::new(),
        }
    }
}

struct PdfLayout<'a> {
    fonts: &'a FontSet,
    images: &'a Images,
    pages: Vec<Page>,
    page: Page,
    y: f32,
    has_page_content: bool,
    anchors: BTreeMap<String, (usize, f32)>,
    list_markers: Vec<(f32, String)>,
    figure_height_limit: Option<f32>,
    /// Document-order footnote numbers shared with Reading and HTML export.
    footnotes: HashMap<String, usize>,
}

impl<'a> PdfLayout<'a> {
    fn new(fonts: &'a FontSet, images: &'a Images) -> Self {
        Self {
            fonts,
            images,
            pages: Vec::new(),
            page: Page::default(),
            y: PAGE_H - MARGIN_TOP,
            has_page_content: false,
            anchors: BTreeMap::new(),
            list_markers: Vec::new(),
            figure_height_limit: None,
            footnotes: HashMap::new(),
        }
    }

    fn finish(mut self) -> (Vec<Page>, BTreeMap<String, (usize, f32)>) {
        let current = self.page_index();
        let has_anchor_on_current = self
            .anchors
            .values()
            .any(|(anchor_page, _)| *anchor_page == current);
        if self.has_page_content || has_anchor_on_current || self.pages.is_empty() {
            self.pages.push(self.page);
        }
        (self.pages, self.anchors)
    }

    fn page_index(&self) -> usize {
        self.pages.len()
    }

    fn ensure(&mut self, height: f32) {
        if self.y - height < MARGIN_BOTTOM && self.has_page_content {
            self.flush_page();
        }
    }

    fn flush_page(&mut self) {
        let page = std::mem::take(&mut self.page);
        self.pages.push(page);
        self.y = PAGE_H - MARGIN_TOP;
        self.has_page_content = false;
    }

    fn text_width(&self, text: &str, size: f32) -> f32 {
        self.styled_width(text, size, false)
    }

    fn styled_width(&self, text: &str, size: f32, code: bool) -> f32 {
        text.chars()
            .map(|c| {
                if invisible_format(c) {
                    return 0.0;
                }
                let advance = if let Some(index) = self.fonts.find(c, code) {
                    self.fonts.width(index, c)
                } else if let Some(emoji) = self.images.emoji.get(&c) {
                    emoji.advance
                } else {
                    let replacement = if c.is_whitespace() { ' ' } else { '?' };
                    self.fonts
                        .find(replacement, code)
                        .map_or(0.5, |index| self.fonts.width(index, replacement))
                };
                advance * size
            })
            .sum()
    }

    fn record_anchor(&mut self, id: &str, y: f32) {
        if valid_anchor_id(id) {
            let page = self.page_index();
            self.anchors.entry(id.to_string()).or_insert((page, y));
        }
    }

    fn gap(&mut self, amount: f32) {
        self.y = (self.y - amount).max(MARGIN_BOTTOM);
    }

    fn blocks(&mut self, blocks: &[Block], indent: f32) {
        for (index, block) in blocks.iter().enumerate() {
            if matches!(block, Block::Heading { .. })
                && index
                    .checked_sub(1)
                    .is_none_or(|previous| !matches!(blocks[previous], Block::Heading { .. }))
            {
                self.keep_heading_with_content(&blocks[index..], indent);
            }
            if let Some(following) = blocks.get(index + 1) {
                let width = CONTENT_W - (indent.min(MAX_BLOCK_INDENT) - MARGIN_X);
                let group_height = self.formula_intro_height(block, following, width);
                if group_height > 0.0 {
                    self.ensure(group_height + 1.0);
                }
            }
            self.block(block, indent);
            if index + 1 < blocks.len() && matches!(block, Block::List { .. }) {
                self.gap(2.0);
            }
        }
        self.gap(5.0);
    }

    fn heading_lines(&self, level: u8, inlines: &[Inline], width: f32) -> Vec<RichLine> {
        let tokens = self.inline_tokens(
            inlines,
            TextStyle::new(heading_size(level)).bold(),
            width,
            160.0,
        );
        self.flow(tokens, width)
    }

    fn keep_heading_with_content(&mut self, blocks: &[Block], indent: f32) {
        let width = CONTENT_W - (indent.min(MAX_BLOCK_INDENT) - MARGIN_X);
        let mut height = 0.0;
        let mut count = 0;
        while let Some(Block::Heading { level, inlines, .. }) = blocks.get(count) {
            let lines = self.heading_lines(*level, inlines, width);
            height += heading_gap(*level) + first_lines_height(&lines, lines.len());
            height += heading_rule_gap(*level);
            count += 1;
            if height >= CONTENT_H * 0.5 {
                // Pathological heading runs must still split normally.
                return;
            }
        }
        let Some(next) = blocks.get(count) else {
            return;
        };
        let mut figure = self.block_figure(next, width);
        let mut figure_intro = 0.0;
        if figure.is_none()
            && let Block::Paragraph(inlines) = next
            && let Some(following) = blocks.get(count + 1)
            && let Some(media) = self.block_figure(following, width)
        {
            let lines = self.paragraph_lines(inlines, width);
            if lines.len() <= 3 {
                figure_intro = first_lines_height(&lines, lines.len()) + PARAGRAPH_GAP;
                figure = Some(media);
            }
        }
        if let Some(figure_height) = figure {
            let fixed = height + figure_intro + FIGURE_AFTER + 1.0;
            if fixed + figure_height * MIN_FIGURE_SCALE <= CONTENT_H {
                self.ensure(fixed + figure_height * MIN_FIGURE_SCALE);
                self.figure_height_limit =
                    Some((self.y - MARGIN_BOTTOM - fixed).min(figure_height));
                return;
            }
        }
        let next_height = self.leading_height(next, width, 0);
        let following_formula = blocks.get(count + 1).map_or(0.0, |following| {
            self.formula_intro_height(next, following, width)
        });
        self.ensure(height + next_height.max(following_formula) + 1.0);
    }

    fn formula_intro_height(&self, block: &Block, following: &Block, width: f32) -> f32 {
        if let Block::Paragraph(inlines) = block
            && !block_is_display_math(block)
            && block_is_display_math(following)
            && block_media(inlines).is_none()
        {
            let lines = self.paragraph_lines(inlines, width);
            if lines.len() <= 3 {
                return first_lines_height(&lines, lines.len())
                    + PARAGRAPH_GAP
                    + self.leading_height(following, width, 0);
            }
        }
        0.0
    }

    fn paragraph_lines(&self, inlines: &[Inline], width: f32) -> Vec<RichLine> {
        self.flow(
            self.inline_tokens(inlines, TextStyle::new(BODY_SIZE), width, 220.0),
            width,
        )
    }

    fn block_figure(&self, block: &Block, width: f32) -> Option<f32> {
        let (kind, source, requested) = match block {
            Block::Paragraph(inlines) => {
                let (kind, source, _, requested) = block_media(inlines)?;
                (kind, source, requested.map(|width| width * 72.0 / 96.0))
            }
            Block::Code { language, text } => (
                AssetKind::from_fence(language.as_deref())?,
                text.as_str(),
                None,
            ),
            _ => return None,
        };
        if kind == AssetKind::Math {
            return None;
        }
        let index = self.images.key(kind, source)?;
        Some(image_size(&self.images.data[index], width, requested, CONTENT_H - 18.0).1)
    }

    fn leading_height(&self, block: &Block, width: f32, depth: usize) -> f32 {
        if depth >= 8 {
            return BODY_SIZE * 1.6;
        }
        match block {
            Block::Paragraph(inlines) => {
                first_lines_height(&self.paragraph_lines(inlines, width), 2)
            }
            Block::Heading { level, inlines, .. } => {
                heading_gap(*level)
                    + first_lines_height(&self.heading_lines(*level, inlines, width), 1)
            }
            Block::List { items, .. } => items
                .first()
                .and_then(|item| item.blocks.first())
                .map_or(BODY_SIZE * 1.6, |block| {
                    self.leading_height(block, (width - 20.0).max(CONTENT_W * 0.5), depth + 1)
                }),
            Block::Quote { kind, blocks } => {
                4.0 + kind.map_or(0.0, |_| 15.0)
                    + blocks.first().map_or(0.0, |block| {
                        self.leading_height(block, (width - 16.0).max(CONTENT_W * 0.5), depth + 1)
                    })
            }
            Block::Table { .. } => 48.0,
            Block::Code { language, text }
                if AssetKind::from_fence(language.as_deref()) == Some(AssetKind::Math) =>
            {
                let lines = self.fenced_math_lines(text, width);
                first_lines_height(&lines, 1)
            }
            Block::Code { .. } => 32.0,
            _ => BODY_SIZE * 1.6,
        }
    }

    fn paint_list_markers(&mut self, baseline: f32) {
        for (indent, marker) in std::mem::take(&mut self.list_markers) {
            self.paint_text(&marker, &TextStyle::new(BODY_SIZE), indent, baseline);
        }
    }

    fn block(&mut self, block: &Block, indent: f32) {
        let indent = indent.min(MAX_BLOCK_INDENT);
        let width = CONTENT_W - (indent - MARGIN_X);
        match block {
            Block::Heading {
                level, inlines, id, ..
            } => {
                let size = heading_size(*level);
                let lines = self.heading_lines(*level, inlines, width);
                // `draw_lines` performs its own per-line `ensure` with a 0.5pt
                // pad. Reserve that same pad here so a heading in that narrow
                // window is not flushed after the anchor was recorded on the
                // previous page.
                self.ensure(heading_gap(*level) + first_lines_height(&lines, 1) + 0.5);
                self.gap(heading_gap(*level));
                self.record_anchor(id, self.y + size * 0.8);
                self.draw_lines(&lines, indent, width, None, 0.0);
                let rule_gap = heading_rule_gap(*level);
                if rule_gap > 0.0 && self.y - MARGIN_BOTTOM >= rule_gap {
                    self.page.content.set_stroke_rgb(0.73, 0.70, 0.65);
                    self.page.content.set_line_width(0.7);
                    self.page.content.move_to(indent, self.y);
                    self.page.content.line_to(indent + width, self.y);
                    self.page.content.stroke();
                    self.y -= rule_gap;
                }
            }
            Block::Paragraph(inlines) => {
                if let Some((kind, source, fallback, image_width)) = block_media(inlines) {
                    // A block figure bypasses the inline token flow, so any
                    // anchor that shares the paragraph (for example
                    // `<a id="figure"></a>![diagram](...)`) must be recorded
                    // here or internal links to it lose their destination.
                    // The anchor belongs at the figure's top, not at `self.y`
                    // after painting (which is a full figure + gap lower), or
                    // `[back](#fig)` scrolls past the image.
                    let anchors = inlines.iter().filter_map(|inline| match inline {
                        Inline::Anchor(id) => Some(id.as_str()),
                        _ => None,
                    });
                    if let Some(index) = self.images.key(kind, source) {
                        // Markdown and HTML specify logical pixels, while PDF
                        // dimensions are points.
                        let width_in_points = image_width.map(|width| width * 72. / 96.);
                        let top = self.draw_indexed_image(index, indent, width, width_in_points);
                        for id in anchors {
                            self.record_anchor(id, top);
                        }
                    } else {
                        // `code_anchored` ensures the first code page and only
                        // then records the anchor, before any line is painted.
                        let anchors = inlines
                            .iter()
                            .filter_map(|inline| match inline {
                                Inline::Anchor(id) => Some(id.as_str()),
                                _ => None,
                            })
                            .collect::<Vec<_>>();
                        self.code_anchored(None, fallback, indent, width, &anchors);
                    }
                } else {
                    let lines = self.paragraph_lines(inlines, width);
                    self.draw_lines(&lines, indent, width, None, 0.0);
                    self.gap(PARAGRAPH_GAP);
                }
            }
            Block::Code { language, text } => match AssetKind::from_fence(language.as_deref()) {
                Some(AssetKind::Math) if self.images.key(AssetKind::Math, text).is_some() => {
                    let lines = self.fenced_math_lines(text, width);
                    self.draw_lines(&lines, indent, width, None, 0.0);
                    self.gap(PARAGRAPH_GAP);
                }
                Some(kind) => self.preloaded(kind, text, text, indent, width),
                None => self.code(language.as_deref(), text, indent, width),
            },
            Block::Quote { kind, blocks } => {
                self.gap(4.0);
                let quote_indent = (indent + 16.0).min(MAX_BLOCK_INDENT);
                let width = CONTENT_W - (quote_indent - MARGIN_X);
                self.ensure(22.0);
                let start_page = self.page_index();
                let start_y = self.y;
                if let Some(kind) = kind {
                    // The label is generated copy. If its localized glyphs are
                    // unavailable, prefer the English copy over `?` boxes.
                    let label = if kind.chars().all(|c| self.fonts.find(c, false).is_some()) {
                        (*kind).to_string()
                    } else {
                        callout_label_fallback(kind).unwrap_or(*kind).to_string()
                    };
                    let tokens = self.inline_tokens(
                        &[Inline::Text(label)],
                        TextStyle::new(9.5).bold(),
                        width,
                        80.0,
                    );
                    let lines = self.flow(tokens, width);
                    self.draw_lines(&lines, quote_indent, width, None, 0.0);
                }
                self.blocks(blocks, quote_indent);
                self.paint_quote_bar(start_page, start_y, indent);
            }
            Block::List {
                ordered,
                start,
                items,
            } => {
                let number_width = if *ordered {
                    self.text_width(
                        &format!(
                            "{}.",
                            start.saturating_add(items.len().saturating_sub(1) as u64)
                        ),
                        BODY_SIZE,
                    )
                } else {
                    0.0
                };
                let body_indent = (indent + (number_width + 7.0).max(20.0)).min(MAX_BLOCK_INDENT);
                for (index, item) in items.iter().enumerate() {
                    let marker = if let Some(checked) = item.checked {
                        if checked { "☑" } else { "☐" }.to_string()
                    } else if *ordered {
                        format!("{}.", start.saturating_add(index as u64))
                    } else {
                        "•".to_string()
                    };
                    self.list_markers.push((indent, marker));
                    self.blocks(&item.blocks, body_indent);
                    if !self.list_markers.is_empty() {
                        self.ensure(BODY_SIZE * 1.6);
                        self.paint_list_markers(self.y - BODY_SIZE * 1.15);
                        self.gap(BODY_SIZE * 1.53);
                    }
                }
            }
            Block::Table {
                alignments,
                headers,
                rows,
                column_widths,
                ..
            } => self.table(
                alignments,
                headers,
                rows,
                column_widths.as_deref(),
                indent,
                width,
            ),
            Block::Rule => {
                self.ensure(12.0);
                self.paint_list_markers(self.y - BODY_SIZE * 1.15);
                self.y -= 7.0;
                self.page.content.set_stroke_rgb(0.78, 0.75, 0.70);
                self.page.content.set_line_width(0.65);
                self.page.content.move_to(indent, self.y);
                self.page.content.line_to(indent + width, self.y);
                self.page.content.stroke();
                self.has_page_content = true;
                self.y -= 8.0;
            }
            Block::Details {
                summary, blocks, ..
            } => {
                // PDFs are static: always paint the full disclosure body while
                // keeping the summary as a visually distinct heading.
                self.gap(5.0);
                if !summary.is_empty() {
                    let tokens =
                        self.inline_tokens(summary, TextStyle::new(BODY_SIZE).bold(), width, 160.0);
                    let lines = self.flow(tokens, width);
                    self.draw_lines(&lines, indent, width, None, 0.0);
                    self.gap(2.0);
                }
                self.blocks(blocks, indent + 12.0);
            }
            Block::Footnote { label, blocks } => {
                let body_indent = (indent + 20.0).min(MAX_BLOCK_INDENT);
                let body_width = CONTENT_W - (body_indent - MARGIN_X);
                let keep = blocks.first().map_or(BODY_SIZE * 1.6, |block| {
                    self.leading_height(block, body_width, 0)
                });
                self.ensure(keep + 1.0);
                let id = html::footnote_id(label);
                self.record_anchor(&id, self.y);
                let number = self
                    .footnotes
                    .get(&label.to_lowercase())
                    .copied()
                    .unwrap_or(1);
                let mark = format!("{number}.");
                let marker_width = self.text_width(&mark, BODY_SIZE);
                let marker_x = indent.min(body_indent - marker_width - 4.0).max(MARGIN_X);
                self.list_markers.push((marker_x, mark));
                self.blocks(blocks, body_indent);
                if !self.list_markers.is_empty() {
                    self.ensure(BODY_SIZE * 1.6);
                    self.paint_list_markers(self.y - BODY_SIZE * 1.15);
                    self.gap(BODY_SIZE * 1.53);
                }
            }
        }
    }

    fn paint_quote_bar(&mut self, start_page: usize, start_y: f32, indent: f32) {
        let current_page = self.pages.len();
        let end_page = if self.has_page_content {
            current_page
        } else {
            current_page.saturating_sub(1)
        };
        if start_page > end_page {
            return;
        }
        let end_y = self.y.max(MARGIN_BOTTOM);
        for page_index in start_page..=end_page {
            let (top, bottom) = if page_index == start_page && page_index == end_page {
                (start_y, end_y)
            } else if page_index == start_page {
                (start_y, MARGIN_BOTTOM)
            } else if page_index == end_page {
                (PAGE_H - MARGIN_TOP, end_y)
            } else {
                (PAGE_H - MARGIN_TOP, MARGIN_BOTTOM)
            };
            if top <= bottom {
                continue;
            }
            let content = if page_index == current_page {
                &mut self.page.content
            } else {
                &mut self.pages[page_index].content
            };
            content.set_fill_rgb(0.70, 0.29, 0.20);
            content.rect(indent + 3.0, bottom, 2.2, top - bottom);
            content.fill_nonzero();
        }
    }

    fn inline_tokens(
        &self,
        inlines: &[Inline],
        style: TextStyle,
        max_width: f32,
        image_max_height: f32,
    ) -> Vec<FlowToken> {
        let mut tokens = Vec::new();
        self.append_inline_tokens(inlines, &style, max_width, image_max_height, &mut tokens);
        tokens
    }

    fn append_inline_tokens(
        &self,
        inlines: &[Inline],
        style: &TextStyle,
        max_width: f32,
        image_max_height: f32,
        tokens: &mut Vec<FlowToken>,
    ) {
        for (position, inline) in inlines.iter().enumerate() {
            match inline {
                Inline::Text(text) => text_tokens(text, style, self, tokens),
                Inline::Code(text) => {
                    let mut code_style = style.clone();
                    code_style.size *= 0.92;
                    code_style.code = true;
                    code_style.italic = false;
                    text_tokens(text, &code_style, self, tokens);
                }
                Inline::Emphasis(children) => {
                    let mut next = style.clone();
                    next.italic = true;
                    self.append_inline_tokens(children, &next, max_width, image_max_height, tokens);
                }
                Inline::Strong(children) => {
                    let mut next = style.clone();
                    next.bold = true;
                    self.append_inline_tokens(children, &next, max_width, image_max_height, tokens);
                }
                Inline::Strikethrough(children) => {
                    let mut next = style.clone();
                    next.strike = true;
                    self.append_inline_tokens(children, &next, max_width, image_max_height, tokens);
                }
                Inline::Subscript(children) => {
                    let mut next = style.clone();
                    next.size *= 0.72;
                    next.rise = style.rise - style.size * 0.20;
                    self.append_inline_tokens(children, &next, max_width, image_max_height, tokens);
                }
                Inline::Superscript(children) => {
                    let mut next = style.clone();
                    next.size *= 0.72;
                    next.rise = style.rise + style.size * 0.38;
                    self.append_inline_tokens(children, &next, max_width, image_max_height, tokens);
                }
                Inline::Link {
                    url,
                    title: _,
                    children,
                } => {
                    let next = style.clone().with_link(pdf_link_target(url));
                    self.append_inline_tokens(children, &next, max_width, image_max_height, tokens);
                }
                Inline::Image { url, alt, .. } => {
                    if let Some(description) = remote_image_description(url, alt) {
                        let label = remote_image_omitted_label();
                        let label = if label.chars().all(|c| self.fonts.find(c, false).is_some()) {
                            label
                        } else {
                            REMOTE_IMAGE_OMITTED_EN
                        };
                        text_tokens(&format!("[{label}: {description}]"), style, self, tokens);
                    } else if let Some(index) = self.images.key(AssetKind::Image, url) {
                        let image = &self.images.data[index];
                        if let Some((width, height)) =
                            inline_image_paint_size(image, style.size, max_width, image_max_height)
                        {
                            tokens.push(FlowToken {
                                kind: FlowKind::Image {
                                    index,
                                    width,
                                    height,
                                    bottom_offset: -style.size * 0.18,
                                    link: style.link.clone(),
                                    display_padding: None,
                                },
                                style: style.clone(),
                                width,
                            });
                        } else {
                            text_tokens(alt, style, self, tokens);
                        }
                    } else {
                        text_tokens(alt, style, self, tokens);
                    }
                }
                Inline::Math { source, display } => {
                    self.append_math_tokens(
                        source,
                        *display,
                        style,
                        max_width,
                        image_max_height,
                        tokens,
                    );
                }
                Inline::Footnote(label) => {
                    let mut next = style.clone();
                    next.size *= 0.80;
                    next.rise = style.rise + style.size * 0.34;
                    next.link = Some(LinkTarget::Anchor(html::footnote_id(label)));
                    next.underline = true;
                    let number = self
                        .footnotes
                        .get(&label.to_lowercase())
                        .copied()
                        .unwrap_or(1);
                    text_tokens(&format!("[{number}]"), &next, self, tokens);
                }
                Inline::Anchor(id) => tokens.push(FlowToken {
                    kind: FlowKind::Anchor(id.clone()),
                    style: style.clone(),
                    width: 0.0,
                }),
                Inline::SoftBreak | Inline::HardBreak => tokens.push(FlowToken {
                    kind: if matches!(inline, Inline::HardBreak)
                        || adjacent_inline_formula(inlines, position)
                    {
                        FlowKind::Break
                    } else {
                        FlowKind::Text(" ".to_string())
                    },
                    style: style.clone(),
                    width: self.styled_width(" ", style.size, style.code),
                }),
            }
        }
    }

    fn fenced_math_lines(&self, source: &str, width: f32) -> Vec<RichLine> {
        let mut tokens = Vec::new();
        self.append_math_tokens(
            source,
            true,
            &TextStyle::new(BODY_SIZE),
            width,
            MAX_DISPLAY_MATH_HEIGHT,
            &mut tokens,
        );
        self.flow(tokens, width)
    }

    fn append_math_tokens(
        &self,
        source: &str,
        display: bool,
        style: &TextStyle,
        max_width: f32,
        image_max_height: f32,
        tokens: &mut Vec<FlowToken>,
    ) {
        let Some(index) = self.images.key(AssetKind::Math, source) else {
            text_tokens(&latex_plain(source), style, self, tokens);
            return;
        };
        let image = &self.images.data[index];
        // Invariant: `Images::by_source` is populated only by `add_image`,
        // which records `logical_size` from the rendered asset's pixel scale.
        // Emoji rasters are stored in `Images::emoji` and are never reachable
        // through `Images::key(AssetKind::Math, _)`, so a math image always
        // carries a logical box here. Keep the assertion rather than silently
        // dropping a formula if a future asset source breaks that contract.
        let (logical_width, logical_height) = image.logical_size.expect("math has a logical size");
        let scale = style.size / graphics::MATH_BASE_FONT_SIZE as f32;
        let max_height = if display {
            image_max_height.min(MAX_DISPLAY_MATH_HEIGHT)
        } else {
            image_max_height.min(style.size * 3.2)
        };
        let scale = scale
            .min(max_width / logical_width)
            .min(max_height / logical_height);
        let width = logical_width * scale;
        let height = logical_height * scale;
        if below_inline_media_minimum(width, height) {
            text_tokens(&latex_plain(source), style, self, tokens);
            return;
        }
        tokens.push(FlowToken {
            kind: FlowKind::Image {
                index,
                width,
                height,
                bottom_offset: if display {
                    0.0
                } else {
                    -height * 0.5 + style.size * 0.25
                },
                link: style.link.clone(),
                display_padding: display.then_some(style.size * DISPLAY_MATH_PADDING_EM),
            },
            style: style.clone(),
            width,
        });
    }

    fn flow(&self, tokens: Vec<FlowToken>, max_width: f32) -> Vec<RichLine> {
        let mut lines = Vec::new();
        let mut items = Vec::new();
        let mut cursor = 0.0f32;
        for token in tokens {
            match token.kind {
                FlowKind::Break => {
                    finish_line(&mut items, &mut cursor, &mut lines);
                }
                FlowKind::Anchor(id) => items.push(PlacedItem::Anchor { id, x: cursor }),
                FlowKind::Text(text) => {
                    let whitespace = text.chars().all(char::is_whitespace);
                    if whitespace && items.is_empty() {
                        continue;
                    }
                    if cursor > 0.1 && cursor + token.width > max_width + 0.1 {
                        finish_line(&mut items, &mut cursor, &mut lines);
                    }
                    if whitespace && cursor < 0.1 {
                        continue;
                    }
                    if token.width <= max_width - cursor + 0.1 {
                        push_text(&mut items, text, token.style, cursor, token.width);
                        cursor += token.width;
                    } else {
                        for grapheme in text.graphemes(true) {
                            let width =
                                self.styled_width(grapheme, token.style.size, token.style.code);
                            if cursor > 0.1 && cursor + width > max_width + 0.1 {
                                finish_line(&mut items, &mut cursor, &mut lines);
                            }
                            push_text(
                                &mut items,
                                grapheme.to_owned(),
                                token.style.clone(),
                                cursor,
                                width,
                            );
                            cursor += width;
                        }
                    }
                }
                FlowKind::Image {
                    index,
                    width,
                    height,
                    bottom_offset,
                    link,
                    display_padding,
                } => {
                    if let Some(padding) = display_padding {
                        // An anchor immediately before display math still belongs to its line.
                        if cursor > 0.0 {
                            finish_line(&mut items, &mut cursor, &mut lines);
                        }
                        items.push(PlacedItem::Image {
                            index,
                            x: 0.0,
                            width,
                            height,
                            bottom_offset,
                            link,
                        });
                        let mut line = build_line(std::mem::take(&mut items));
                        line.centered = true;
                        line.ascent += padding;
                        line.height += padding * 2.0;
                        lines.push(line);
                        continue;
                    }
                    if cursor > 0.1 && cursor + width > max_width + 0.1 {
                        finish_line(&mut items, &mut cursor, &mut lines);
                    }
                    items.push(PlacedItem::Image {
                        index,
                        x: cursor,
                        width,
                        height,
                        bottom_offset,
                        link,
                    });
                    cursor += width;
                }
            }
        }
        finish_line(&mut items, &mut cursor, &mut lines);
        if lines.is_empty() {
            lines.push(empty_line());
        }
        lines
    }

    fn draw_lines(
        &mut self,
        lines: &[RichLine],
        indent: f32,
        width: f32,
        alignment: Option<pulldown_cmark::Alignment>,
        after: f32,
    ) {
        for line in lines {
            self.ensure(line.height + 0.5);
            let top = self.y;
            self.paint_line(line, indent, width, alignment, top);
            self.y -= line.height;
        }
        self.y -= after;
    }

    fn paint_line(
        &mut self,
        line: &RichLine,
        indent: f32,
        width: f32,
        alignment: Option<pulldown_cmark::Alignment>,
        top: f32,
    ) {
        let offset = match if line.centered {
            Some(pulldown_cmark::Alignment::Center)
        } else {
            alignment
        } {
            Some(pulldown_cmark::Alignment::Center) => (width - line.width).max(0.0) / 2.0,
            Some(pulldown_cmark::Alignment::Right) => (width - line.width).max(0.0),
            _ => 0.0,
        };
        let baseline = top - line.ascent;
        if line.height > 0.0 {
            self.paint_list_markers(baseline);
        }
        for item in &line.items {
            match item {
                PlacedItem::Anchor { id, x } => {
                    self.record_anchor(id, top + 1.0);
                    let _ = x;
                }
                PlacedItem::Text {
                    text,
                    style,
                    x,
                    width,
                } => {
                    let x = indent + offset + *x;
                    let baseline = baseline + style.rise;
                    if style.code {
                        self.page.content.set_fill_rgb(
                            COLOR_CODE_BG.0,
                            COLOR_CODE_BG.1,
                            COLOR_CODE_BG.2,
                        );
                        self.page.content.rect(
                            x - 0.8,
                            baseline - style.size * 0.24,
                            width + 1.6,
                            style.size * 1.18,
                        );
                        self.page.content.fill_nonzero();
                    }
                    self.paint_text(text, style, x, baseline);
                    if let Some(link) = &style.link {
                        self.page.links.push(LinkAnnot {
                            rect: Rect::new(
                                x,
                                baseline - style.size * 0.32,
                                x + width,
                                baseline + style.size * 1.08,
                            ),
                            target: link.clone(),
                        });
                    }
                    if style.underline {
                        self.page
                            .content
                            .set_stroke_rgb(COLOR_LINK.0, COLOR_LINK.1, COLOR_LINK.2);
                        self.page.content.set_line_width(0.5);
                        self.page.content.move_to(x, baseline - style.size * 0.12);
                        self.page
                            .content
                            .line_to(x + width, baseline - style.size * 0.12);
                        self.page.content.stroke();
                    }
                    if style.strike {
                        self.page.content.set_stroke_rgb(
                            COLOR_STRIKE.0,
                            COLOR_STRIKE.1,
                            COLOR_STRIKE.2,
                        );
                        self.page.content.set_line_width(STRIKE_LINE_WIDTH);
                        self.page.content.move_to(x, baseline + style.size * 0.26);
                        self.page
                            .content
                            .line_to(x + width, baseline + style.size * 0.26);
                        self.page.content.stroke();
                    }
                }
                PlacedItem::Image {
                    index,
                    x,
                    width,
                    height,
                    bottom_offset,
                    link,
                } => {
                    let x = indent + offset + *x;
                    let y = baseline + bottom_offset;
                    let name = format!("Im{index}").into_bytes();
                    self.page.content.save_state();
                    self.page
                        .content
                        .transform([*width, 0.0, 0.0, *height, x, y]);
                    self.page.content.x_object(Name(&name));
                    self.page.content.restore_state();
                    self.has_page_content = true;
                    if let Some(link) = link {
                        self.page.links.push(LinkAnnot {
                            rect: Rect::new(x, y, x + width, y + height),
                            target: link.clone(),
                        });
                    }
                }
            }
        }
    }

    fn paint_text(&mut self, text: &str, style: &TextStyle, x: f32, baseline: f32) {
        let mut x = x;
        let mut run_start = x;
        let mut font = None;
        let mut run = String::new();
        for grapheme in text.graphemes(true) {
            let mut chars = grapheme.chars();
            let c = chars.next().unwrap();
            if chars.next().is_none()
                && let Some(index) = self.fonts.find(c, style.code)
            {
                if font != Some(index) {
                    if let Some(previous) = font {
                        self.paint_font_run(&run, previous, style, run_start, baseline, false);
                        run.clear();
                    }
                    font = Some(index);
                    run_start = x;
                }
                run.push(c);
                x += self.fonts.width(index, c) * style.size;
            } else {
                if let Some(previous) = font.take() {
                    self.paint_font_run(&run, previous, style, run_start, baseline, false);
                    run.clear();
                }
                let needs_actual_text = grapheme
                    .chars()
                    .any(|c| invisible_format(c) || self.fonts.find(c, style.code).is_none());
                if needs_actual_text {
                    self.page
                        .content
                        .begin_marked_content_with_properties(Name(b"Span"))
                        .properties()
                        .actual_text(TextStr(grapheme));
                }
                for c in grapheme.chars().filter(|&c| !invisible_format(c)) {
                    let mut buf = [0; 4];
                    let text = c.encode_utf8(&mut buf);
                    if let Some(index) = self.fonts.find(c, style.code) {
                        self.paint_font_run(text, index, style, x, baseline, false);
                    } else if let Some(emoji) = self.images.emoji.get(&c) {
                        let name = format!("Im{}", emoji.index);
                        let width = emoji.width * style.size;
                        let height = emoji.height * style.size;
                        self.page.content.save_state();
                        self.page.content.transform([
                            width,
                            0.0,
                            0.0,
                            height,
                            x,
                            baseline - style.size * 0.14,
                        ]);
                        self.page.content.x_object(Name(name.as_bytes()));
                        self.page.content.restore_state();
                        if let Some(index) = self.fonts.find('?', style.code) {
                            self.paint_font_run("?", index, style, x, baseline, true);
                        }
                    } else {
                        let replacement = if c.is_whitespace() { " " } else { "?" };
                        if let Some(index) = self
                            .fonts
                            .find(replacement.chars().next().unwrap(), style.code)
                        {
                            self.paint_font_run(replacement, index, style, x, baseline, false);
                        }
                    }
                    x += self.styled_width(text, style.size, style.code);
                }
                if needs_actual_text {
                    self.page.content.end_marked_content();
                }
            }
        }
        if let Some(index) = font {
            self.paint_font_run(&run, index, style, run_start, baseline, false);
        }
    }

    fn paint_font_run(
        &mut self,
        text: &str,
        font: usize,
        style: &TextStyle,
        x: f32,
        baseline: f32,
        invisible: bool,
    ) {
        let bytes = self.fonts.faces[font].1.encode(text);
        let name = format!("F{}", font + 1);
        self.page.content.begin_text();
        self.page
            .content
            .set_font(Name(name.as_bytes()), style.size);
        let matrix = if style.italic {
            [1.0, 0.0, 0.18, 1.0, x, baseline]
        } else {
            [1.0, 0.0, 0.0, 1.0, x, baseline]
        };
        self.page.content.set_text_matrix(matrix);
        let color = if let Some(kind) = style.highlight {
            token_color(kind)
        } else if style.code {
            COLOR_CODE
        } else if style.link.is_some() {
            COLOR_LINK
        } else {
            COLOR_TEXT
        };
        self.page.content.set_fill_rgb(color.0, color.1, color.2);
        if invisible {
            self.page
                .content
                .set_text_rendering_mode(TextRenderingMode::Invisible);
        } else if style.bold {
            self.page.content.set_stroke_rgb(color.0, color.1, color.2);
            self.page.content.set_line_width(style.size * 0.027);
            self.page
                .content
                .set_text_rendering_mode(TextRenderingMode::FillStroke);
        } else {
            self.page
                .content
                .set_text_rendering_mode(TextRenderingMode::Fill);
        }
        self.page.content.show(Str(&bytes));
        self.page.content.end_text();
        self.has_page_content = true;
    }

    fn code(&mut self, language: Option<&str>, text: &str, indent: f32, width: f32) {
        self.code_anchored(language, text, indent, width, &[]);
    }

    /// Paints a code block and returns the top of its first page.
    ///
    /// `anchors` are recorded after the initial page fit but before the first
    /// line is painted, so an anchor that shares a block-media paragraph keeps
    /// the first code page.
    fn code_anchored(
        &mut self,
        language: Option<&str>,
        text: &str,
        indent: f32,
        width: f32,
        anchors: &[&str],
    ) -> f32 {
        let size = 9.2;
        let leading = size * 1.45;
        let inner_width = (width - 16.0).max(1.0);
        let mut lines = Vec::new();
        for source_line in styled_code_lines(language, text) {
            lines.extend(self.wrap_code_line(&source_line, inner_width, size));
        }
        if lines.is_empty() {
            lines.push(Vec::new());
        }
        self.ensure(leading + 3.0);
        let top = self.y;
        for id in anchors {
            self.record_anchor(id, top);
        }
        for line in lines {
            self.ensure(leading + 3.0);
            self.page
                .content
                .set_fill_rgb(COLOR_CODE_BG.0, COLOR_CODE_BG.1, COLOR_CODE_BG.2);
            self.page
                .content
                .rect(indent, self.y - leading, width, leading);
            self.page.content.fill_nonzero();
            self.has_page_content = true;
            let baseline = self.y - leading * 0.78;
            self.paint_list_markers(baseline);
            let mut x = indent + 8.0;
            for (kind, run) in code_runs(&line) {
                let mut style = TextStyle::new(size);
                style.code = true;
                style.highlight = kind;
                self.paint_text(&run, &style, x, baseline);
                x += self.styled_width(&run, size, true);
            }
            self.y -= leading;
        }
        self.gap(5.0);
        top
    }

    fn wrap_code_line(
        &self,
        line: &[(char, TokenKind)],
        width: f32,
        size: f32,
    ) -> Vec<Vec<(char, TokenKind)>> {
        if line.is_empty() {
            return vec![Vec::new()];
        }
        let mut lines = Vec::new();
        let mut current = Vec::new();
        let mut current_width = 0.0f32;
        let mut last_space = None;
        for &(c, kind) in line {
            let glyph_width = self.styled_width(&c.to_string(), size, true);
            current.push((c, kind));
            current_width += glyph_width;
            if c.is_whitespace() {
                last_space = Some(current.len() - 1);
            }
            if current_width <= width + 0.01 {
                continue;
            }
            if c.is_whitespace() {
                current.pop();
                lines.push(trim_code_line(std::mem::take(&mut current)));
                current_width = 0.0;
                last_space = None;
                continue;
            }
            if let Some(split) = last_space {
                let mut rest: Vec<_> = current.split_off(split + 1);
                lines.push(trim_code_line(current));
                while rest.first().is_some_and(|(c, _)| c.is_whitespace()) {
                    rest.remove(0);
                }
                current_width = rest
                    .iter()
                    .map(|(c, _)| self.styled_width(&c.to_string(), size, true))
                    .sum();
                current = rest;
                last_space = current.iter().rposition(|(c, _)| c.is_whitespace());
            } else if current.len() > 1 {
                let overflow = current.pop().expect("non-empty line");
                lines.push(trim_code_line(std::mem::take(&mut current)));
                current.push(overflow);
                current_width = glyph_width;
                last_space = None;
            }
        }
        if !current.is_empty() || lines.is_empty() {
            lines.push(trim_code_line(current));
        }
        lines
    }

    fn preloaded(
        &mut self,
        kind: AssetKind,
        source: &str,
        fallback: &str,
        indent: f32,
        width: f32,
    ) {
        if let Some(index) = self.images.key(kind, source) {
            self.draw_indexed_image(index, indent, width, None);
        } else {
            self.code(None, fallback, indent, width);
        }
    }

    fn draw_indexed_image(
        &mut self,
        index: usize,
        indent: f32,
        max_width: f32,
        width_in_points: Option<f32>,
    ) -> f32 {
        let image = &self.images.data[index];
        let max_height = self.figure_height_limit.take().unwrap_or(CONTENT_H - 18.0);
        let (width, height) = image_size(image, max_width, width_in_points, max_height);
        self.ensure(height + FIGURE_AFTER);
        // The ensured top of the figure. Callers that share a paragraph with an
        // anchor must record it here, not at the post-paint `self.y`.
        let top = self.y;
        self.paint_list_markers(self.y - BODY_SIZE * 1.15);
        let x = indent + (max_width - width) / 2.0;
        let y = self.y - height;
        let name = format!("Im{index}").into_bytes();
        self.page.content.save_state();
        self.page.content.transform([width, 0.0, 0.0, height, x, y]);
        self.page.content.x_object(Name(&name));
        self.page.content.restore_state();
        self.y = y - FIGURE_AFTER;
        self.has_page_content = true;
        top
    }

    #[allow(clippy::too_many_arguments)]
    fn table(
        &mut self,
        alignments: &[pulldown_cmark::Alignment],
        headers: &[Vec<Inline>],
        rows: &[Vec<Vec<Inline>>],
        committed: Option<&[f32]>,
        indent: f32,
        width: f32,
    ) {
        let columns = headers
            .len()
            .max(rows.iter().map(Vec::len).max().unwrap_or(0))
            .max(1);
        let size = TABLE_TEXT_SIZE;
        let padding = table_padding(width, columns);
        let widths = self.table_widths(headers, rows, committed, columns, width, size, padding);
        let layout_row = |this: &Self, cells: &[Vec<Inline>], header| {
            widths
                .iter()
                .enumerate()
                .map(|(column, width)| {
                    this.layout_cell(
                        cells.get(column).map(Vec::as_slice).unwrap_or(&[]),
                        width - padding * 2.0,
                        size,
                        header,
                    )
                })
                .collect::<Vec<_>>()
        };

        let header = (!headers.is_empty()).then(|| layout_row(self, headers, true));
        let header_height = header
            .as_ref()
            .map_or(0.0, |header| table_row_height(header, padding));
        // A gigantic header still prints in full. Repeating it would leave
        // too little room for useful data on every continuation page.
        let repeat_header = header
            .as_ref()
            .filter(|_| header_height <= CONTENT_H * 0.45);
        let repeated_height = repeat_header.map_or(0.0, |_| header_height);
        let table = TableLayout {
            alignments,
            widths: &widths,
            indent,
            padding,
        };
        if let Some(header) = &header {
            let first_height = rows.first().map_or(0.0, |row| {
                table_row_height(&layout_row(self, row, false), padding)
            });
            let reserved = header_height + first_height.min(CONTENT_H - repeated_height);
            if reserved <= CONTENT_H {
                self.ensure(reserved);
            }
            self.table_row(header, &table, true, None, 0.0);
        }
        for row in rows {
            let cells = layout_row(self, row, false);
            self.table_row(&cells, &table, false, repeat_header, repeated_height);
        }
        self.gap(6.0);
    }

    #[allow(clippy::too_many_arguments)]
    fn table_widths(
        &self,
        headers: &[Vec<Inline>],
        rows: &[Vec<Vec<Inline>>],
        committed: Option<&[f32]>,
        columns: usize,
        width: f32,
        size: f32,
        padding: f32,
    ) -> Vec<f32> {
        let mut measured_columns: Vec<f32> = vec![0.0; columns];
        let mut sample = |cells: &[Vec<Inline>], header| {
            let mut style = TextStyle::new(size);
            style.bold = header;
            for (column, cell) in cells.iter().enumerate() {
                let tokens = self.inline_tokens(cell, style.clone(), width, 72.0);
                let measured = tokens
                    .iter()
                    .map(|token| token.width)
                    .sum::<f32>()
                    .min(170.0);
                measured_columns[column] = measured_columns[column].max(measured + padding * 2.0);
            }
        };
        sample(headers, true);
        for row in rows.iter().step_by(rows.len().div_ceil(128).max(1)) {
            sample(row, false);
        }
        if let Some(last) = rows.last() {
            sample(last, false);
        }
        let preferred = table_preferred_widths(columns, size, Some(&measured_columns), committed);
        distribute_table_widths(width, columns, &preferred)
    }

    fn layout_cell(
        &self,
        inlines: &[Inline],
        width: f32,
        size: f32,
        header: bool,
    ) -> Vec<RichLine> {
        let style = if header {
            TextStyle::new(size).bold()
        } else {
            TextStyle::new(size)
        };
        let tokens = self.inline_tokens(inlines, style, width.max(1.0), 72.0);
        self.flow(tokens, width.max(1.0))
    }

    fn table_row(
        &mut self,
        cells: &[Vec<RichLine>],
        table: &TableLayout<'_>,
        header: bool,
        repeat_header: Option<&Vec<Vec<RichLine>>>,
        repeated_height: f32,
    ) {
        let row_height = table_row_height(cells, table.padding);
        let full_page = CONTENT_H - repeated_height;
        if row_height <= full_page {
            if self.y - row_height < MARGIN_BOTTOM && self.has_page_content {
                self.flush_page();
                if let Some(header) = repeat_header {
                    self.paint_table_header(header, table, repeated_height);
                }
            }
            let offsets = vec![0; cells.len()];
            let take = cells.iter().map(Vec::len).collect::<Vec<_>>();
            self.paint_table_chunk(cells, table, header, &offsets, &take, row_height);
            return;
        }

        let mut offsets = vec![0; cells.len()];
        loop {
            let first_line = cells
                .iter()
                .zip(&offsets)
                .filter_map(|(lines, &offset)| lines.get(offset))
                .map(|line| line.height)
                .fold(0.0, f32::max);
            if self.y - first_line - table.padding * 2.0 < MARGIN_BOTTOM && self.has_page_content {
                self.flush_page();
                if let Some(header) = repeat_header {
                    self.paint_table_header(header, table, repeated_height);
                }
            }
            let room = (self.y - MARGIN_BOTTOM - table.padding * 2.0).max(0.0);
            let mut take = vec![0; cells.len()];
            let mut chunk_height = 0.0f32;
            for (column, lines) in cells.iter().enumerate() {
                let mut used = 0.0;
                for line in &lines[offsets[column]..] {
                    if take[column] > 0 && used + line.height > room {
                        break;
                    }
                    used += line.height;
                    take[column] += 1;
                }
                chunk_height = chunk_height.max(used);
            }
            self.paint_table_chunk(
                cells,
                table,
                header,
                &offsets,
                &take,
                chunk_height + table.padding * 2.0,
            );
            for (offset, count) in offsets.iter_mut().zip(take) {
                *offset += count;
            }
            if offsets
                .iter()
                .zip(cells)
                .all(|(&offset, lines)| offset == lines.len())
            {
                break;
            }
            self.flush_page();
            if let Some(header) = repeat_header {
                self.paint_table_header(header, table, repeated_height);
            }
        }
    }

    fn paint_table_header(
        &mut self,
        cells: &[Vec<RichLine>],
        table: &TableLayout<'_>,
        height: f32,
    ) {
        let offsets = vec![0; cells.len()];
        let take = cells.iter().map(Vec::len).collect::<Vec<_>>();
        self.paint_table_chunk(cells, table, true, &offsets, &take, height);
    }

    fn paint_table_chunk(
        &mut self,
        cells: &[Vec<RichLine>],
        table: &TableLayout<'_>,
        header: bool,
        offsets: &[usize],
        take: &[usize],
        chunk_height: f32,
    ) {
        let top = self.y;
        let width = table.widths.iter().sum::<f32>();
        if header {
            self.page.content.set_fill_rgb(0.93, 0.91, 0.88);
            self.page
                .content
                .rect(table.indent, top - chunk_height, width, chunk_height);
            self.page.content.fill_nonzero();
        }
        let mut x = table.indent;
        self.page.content.set_stroke_rgb(0.72, 0.69, 0.64);
        self.page.content.set_line_width(0.5);
        self.page
            .content
            .rect(table.indent, top - chunk_height, width, chunk_height);
        for &column_width in table
            .widths
            .iter()
            .take(table.widths.len().saturating_sub(1))
        {
            x += column_width;
            self.page.content.move_to(x, top);
            self.page.content.line_to(x, top - chunk_height);
        }
        self.page.content.stroke();
        self.has_page_content = true;

        x = table.indent;
        for (column, (lines, &column_width)) in cells.iter().zip(table.widths).enumerate() {
            let mut cell_y = top - table.padding;
            for line in lines.iter().skip(offsets[column]).take(take[column]) {
                let alignment = table.alignments.get(column).copied();
                self.paint_line(
                    line,
                    x + table.padding,
                    (column_width - table.padding * 2.0).max(1.0),
                    alignment,
                    cell_y,
                );
                cell_y -= line.height;
            }
            x += column_width;
        }
        if !self.list_markers.is_empty() {
            self.paint_list_markers(top - table.padding - BODY_SIZE * 1.15);
        }
        self.y -= chunk_height;
    }
}

struct TableLayout<'a> {
    alignments: &'a [pulldown_cmark::Alignment],
    widths: &'a [f32],
    indent: f32,
    padding: f32,
}

fn table_row_height(cells: &[Vec<RichLine>], padding: f32) -> f32 {
    cells
        .iter()
        .map(|lines| first_lines_height(lines, lines.len()))
        .fold(0.0, f32::max)
        + padding * 2.0
}

fn first_lines_height(lines: &[RichLine], count: usize) -> f32 {
    lines.iter().take(count).map(|line| line.height).sum()
}

fn heading_size(level: u8) -> f32 {
    match level {
        1 => 25.0,
        2 => 19.0,
        3 => 15.5,
        4 => 13.0,
        _ => 11.5,
    }
}

fn heading_gap(level: u8) -> f32 {
    if level <= 2 { 11.0 } else { 7.0 }
}

fn heading_rule_gap(level: u8) -> f32 {
    if level == 1 { 6.0 } else { 0.0 }
}

fn block_is_display_math(block: &Block) -> bool {
    match block {
        Block::Paragraph(inlines) => {
            let mut inlines = inlines.iter().filter(|inline| {
                !matches!(
                    inline,
                    Inline::Anchor(_) | Inline::SoftBreak | Inline::HardBreak
                ) && !matches!(inline, Inline::Text(text) if text.trim().is_empty())
            });
            matches!(inlines.next(), Some(Inline::Math { display: true, .. }))
                && inlines.next().is_none()
        }
        Block::Code { language, .. } => {
            AssetKind::from_fence(language.as_deref()) == Some(AssetKind::Math)
        }
        _ => false,
    }
}

fn image_size(
    image: &ImageInfo,
    max_width: f32,
    width_in_points: Option<f32>,
    max_height: f32,
) -> (f32, f32) {
    // Markdown/HTML sizes are CSS pixels while PDF draws in points. The logical
    // size (derived from `pixel_scale`) is the intrinsic CSS box; a raw raster
    // without a recorded scale is assumed to be 96 DPI. The old code treated
    // the 2x diagram raster as points, painting diagrams ~2x too large.
    let (natural_width, natural_height) = image_natural_points(image);
    let requested = width_in_points.unwrap_or(natural_width);
    let scale = (requested.min(max_width) / natural_width).min(max_height / natural_height);
    (natural_width * scale, natural_height * scale)
}

/// Retain a source line containing only an inline formula without forcing
/// ordinary wrapped Markdown prose onto separate PDF lines.
fn adjacent_inline_formula(inlines: &[Inline], position: usize) -> bool {
    fn formula_only<'a>(mut line: impl Iterator<Item = &'a Inline>) -> bool {
        let mut formula = false;
        for inline in line.by_ref() {
            match inline {
                Inline::SoftBreak | Inline::HardBreak => break,
                Inline::Anchor(_) => {}
                Inline::Text(text) if text.trim().is_empty() => {}
                Inline::Math { display: false, .. } if !formula => formula = true,
                _ => return false,
            }
        }
        formula
    }
    formula_only(inlines[..position].iter().rev()) || formula_only(inlines[position + 1..].iter())
}

/// English copy for a localized callout label whose glyphs are missing.
///
/// The AST stores the localized string rather than the original
/// `BlockQuoteKind`, so this reverse table is the narrowest way to recover an
/// ASCII fallback without changing the parser-facing block type.
fn callout_label_fallback(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "备注" | "Note" => "Note",
        "提示" | "Tip" => "Tip",
        "重要" | "Important" => "Important",
        "警告" | "Warning" => "Warning",
        "谨慎" | "Caution" => "Caution",
        _ => return None,
    })
}

fn block_media(inlines: &[Inline]) -> Option<(AssetKind, &str, &str, Option<f32>)> {
    let mut media = None;
    for inline in inlines {
        match inline {
            Inline::Anchor(_) | Inline::SoftBreak | Inline::HardBreak => {}
            Inline::Image {
                url, alt, width, ..
            } => {
                if media.is_some() || remote_image_description(url, alt).is_some() {
                    return None;
                }
                media = Some((AssetKind::Image, url.as_str(), alt.as_str(), *width));
            }
            _ => return None,
        }
    }
    media
}

fn pdf_link_target(url: &str) -> Option<LinkTarget> {
    let url = url.trim();
    if let Some(id) = url.strip_prefix('#') {
        let id = super::link_target::percent_decode(id);
        return valid_anchor_id(&id).then_some(LinkTarget::Anchor(id));
    }
    if url.is_empty() || url.chars().any(char::is_control) || url.starts_with("//") {
        return None;
    }
    if let Some(colon) = url.find(':') {
        let scheme = &url[..colon];
        if !scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        {
            return None;
        }
        if matches!(
            scheme.to_ascii_lowercase().as_str(),
            "http" | "https" | "mailto"
        ) {
            return Some(LinkTarget::Uri(url.to_string()));
        }
    }
    None
}

// IDs are only keys for numeric page destinations; they never become raw PDF
// syntax. This accepts Markdown IDs that the raw HTML sanitizer would reject.
fn valid_anchor_id(id: &str) -> bool {
    !id.is_empty() && !id.chars().any(char::is_control)
}

fn styled_code_lines(language: Option<&str>, text: &str) -> Vec<Vec<(char, TokenKind)>> {
    let spans = syntax::highlight(language, text);
    let mut lines = Vec::new();
    let mut span_index = 0;
    let mut at = 0;
    for raw in text.split_inclusive('\n') {
        let without_newline = raw.strip_suffix('\n').unwrap_or(raw);
        let content = without_newline
            .strip_suffix('\r')
            .unwrap_or(without_newline);
        let mut line = Vec::with_capacity(content.len());
        for (relative, c) in content.char_indices() {
            let absolute = at + relative;
            while spans
                .get(span_index)
                .is_some_and(|span| span.range.end <= absolute)
            {
                span_index += 1;
            }
            let kind = spans
                .get(span_index)
                .filter(|span| span.range.start <= absolute && absolute < span.range.end)
                .map(|span| span.kind)
                .unwrap_or(TokenKind::Punctuation);
            match c {
                '\t' => line.extend(std::iter::repeat_n((' ', kind), 4)),
                '\r' => {}
                c if c.is_control() => line.push((' ', kind)),
                c => line.push((c, kind)),
            }
        }
        lines.push(line);
        at += raw.len();
    }
    lines
}

fn trim_code_line(mut line: Vec<(char, TokenKind)>) -> Vec<(char, TokenKind)> {
    while line.last().is_some_and(|(c, _)| c.is_whitespace()) {
        line.pop();
    }
    line
}

fn code_runs(line: &[(char, TokenKind)]) -> Vec<(Option<TokenKind>, String)> {
    let mut runs: Vec<(Option<TokenKind>, String)> = Vec::new();
    for &(c, kind) in line {
        let kind = (kind != TokenKind::Punctuation).then_some(kind);
        if let Some((last_kind, text)) = runs.last_mut()
            && *last_kind == kind
        {
            text.push(c);
            continue;
        }
        runs.push((kind, c.to_string()));
    }
    runs
}

fn token_color(kind: TokenKind) -> (f32, f32, f32) {
    let value = kind.color();
    (
        ((value >> 16) & 0xff) as f32 / 255.0,
        ((value >> 8) & 0xff) as f32 / 255.0,
        (value & 0xff) as f32 / 255.0,
    )
}

fn text_tokens(text: &str, style: &TextStyle, layout: &PdfLayout<'_>, tokens: &mut Vec<FlowToken>) {
    let text = clean_text(text);
    let mut current = String::new();
    enum Class {
        Space,
        Wide,
        Word,
    }
    let mut current_class: Option<Class> = None;
    let flush = |current: &mut String, class: &mut Option<Class>, tokens: &mut Vec<FlowToken>| {
        if current.is_empty() {
            return;
        }
        let width = layout.styled_width(current, style.size, style.code);
        tokens.push(FlowToken {
            kind: FlowKind::Text(std::mem::take(current)),
            style: style.clone(),
            width,
        });
        *class = None;
    };
    for c in text.chars() {
        let class = if c.is_whitespace() {
            Class::Space
        } else if is_cjk(c) {
            Class::Wide
        } else {
            Class::Word
        };
        let same = match (&current_class, &class) {
            (Some(Class::Space), Class::Space) => true,
            (Some(Class::Wide), Class::Wide) => false,
            (Some(Class::Word), Class::Word) => true,
            _ => false,
        };
        if !same {
            flush(&mut current, &mut current_class, tokens);
            current_class = Some(class);
        } else if current_class.is_none() {
            current_class = Some(class);
        }
        current.push(c);
        if matches!(current_class, Some(Class::Wide)) {
            flush(&mut current, &mut current_class, tokens);
        }
    }
    flush(&mut current, &mut current_class, tokens);
}

fn is_cjk(c: char) -> bool {
    matches!(
        c as u32,
        0x2E80..=0x9FFF | 0xF900..=0xFAFF | 0xFE30..=0xFE4F | 0xFF00..=0xFFEF
            | 0x20000..=0x2FA1F
    )
}

fn clean_text(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\t' => output.push_str("    "),
            '\r' | '\n' => output.push(' '),
            c if c.is_control() => output.push(' '),
            _ => output.push(c),
        }
    }
    output
}

fn latex_plain(source: &str) -> String {
    let mut result = String::new();
    let mut chars = source.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            if !matches!(c, '{' | '}') {
                result.push(c);
            }
            continue;
        }
        let mut command = String::new();
        while let Some(&next) = chars.peek() {
            if next.is_ascii_alphabetic() {
                command.push(next);
                chars.next();
            } else {
                break;
            }
        }
        if command.is_empty() {
            if let Some(next) = chars.next() {
                result.push(next);
            }
            continue;
        }
        let replacement = match command.as_str() {
            "alpha" => "α",
            "beta" => "β",
            "gamma" => "γ",
            "delta" => "δ",
            "epsilon" => "ε",
            "theta" => "θ",
            "lambda" => "λ",
            "mu" => "μ",
            "pi" => "π",
            "sigma" => "σ",
            "phi" => "φ",
            "omega" => "ω",
            "times" => "×",
            "cdot" => "·",
            "pm" => "±",
            "le" | "leq" => "≤",
            "ge" | "geq" => "≥",
            "ne" | "neq" => "≠",
            "to" | "rightarrow" => "→",
            "infty" => "∞",
            "sum" => "∑",
            "prod" => "∏",
            "int" => "∫",
            "sqrt" => "√",
            "frac" => "",
            "text" | "mathrm" | "mathbf" | "mathit" => "",
            _ => "",
        };
        result.push_str(replacement);
    }
    result
}

fn push_text(items: &mut Vec<PlacedItem>, text: String, style: TextStyle, x: f32, width: f32) {
    if let Some(PlacedItem::Text {
        text: previous,
        style: previous_style,
        width: previous_width,
        ..
    }) = items.last_mut()
        && *previous_style == style
    {
        previous.push_str(&text);
        *previous_width += width;
        return;
    }
    items.push(PlacedItem::Text {
        text,
        style,
        x,
        width,
    });
}

fn finish_line(items: &mut Vec<PlacedItem>, cursor: &mut f32, lines: &mut Vec<RichLine>) {
    while let Some(PlacedItem::Text { text, width, .. }) = items.last_mut() {
        let trimmed = text.trim_end();
        if trimmed.len() == text.len() {
            break;
        }
        *width *= trimmed.len() as f32 / text.len().max(1) as f32;
        text.truncate(trimmed.len());
        if text.is_empty() {
            items.pop();
        } else {
            break;
        }
    }
    let mut x = 0.0;
    for item in items.iter_mut() {
        item.set_x(x);
        x += item.width();
    }
    let line = build_line(std::mem::take(items));
    *cursor = 0.0;
    if line.width > 0.0 || !line.items.is_empty() {
        lines.push(line);
    }
}

fn empty_line() -> RichLine {
    RichLine {
        items: Vec::new(),
        width: 0.0,
        ascent: 0.0,
        height: 0.0,
        centered: false,
    }
}

fn build_line(items: Vec<PlacedItem>) -> RichLine {
    let mut width = 0.0f32;
    let mut ascent = 0.0f32;
    let mut descent = 0.0f32;
    for item in &items {
        width += item.width();
        match item {
            PlacedItem::Text { style, .. } => {
                ascent = ascent.max(style.size * 1.15 + style.rise.max(0.0));
                descent = descent.max(style.size * 0.38 + (-style.rise).max(0.0));
            }
            PlacedItem::Image {
                height,
                bottom_offset,
                ..
            } => {
                ascent = ascent.max(height + bottom_offset);
                descent = descent.max(-bottom_offset);
            }
            PlacedItem::Anchor { .. } => {}
        }
    }
    RichLine {
        items,
        width,
        ascent,
        height: ascent + descent,
        centered: false,
    }
}

/// Allocates indirect object ids for one PDF. Every object in the file must
/// come from this allocator so `Pdf::finish` never sees a duplicate id.
struct RefAllocator(Ref);

impl RefAllocator {
    fn new() -> Self {
        // `Ref::new` rejects zero, and zero is reserved for the free entry.
        Self(Ref::new(1))
    }

    fn alloc(&mut self) -> Ref {
        self.0.bump()
    }
}

fn write_font(
    pdf: &mut Pdf,
    refs: &mut RefAllocator,
    index: usize,
    face: &FontFace,
    font: &PreparedFont,
    mono: bool,
) -> Ref {
    let font_id = refs.alloc();
    let cid_font_id = refs.alloc();
    let descriptor_id = refs.alloc();
    let font_file_id = refs.alloc();
    let to_unicode_id = refs.alloc();
    let base_name = format!("INKL{}A+{}", (b'A' + index as u8) as char, face.base_name);
    let base_bytes = base_name.as_bytes();
    let cid_subtype = if font.is_cff {
        CidFontType::Type0
    } else {
        CidFontType::Type2
    };
    pdf.type0_font(font_id)
        .base_font(Name(base_bytes))
        .encoding_predefined(Name(b"Identity-H"))
        .descendant_font(cid_font_id)
        .to_unicode(to_unicode_id);

    let mut cid = pdf.cid_font(cid_font_id);
    cid.subtype(cid_subtype)
        .base_font(Name(base_bytes))
        .system_info(SystemInfo {
            registry: Str(b"Adobe"),
            ordering: Str(b"Identity"),
            supplement: 0,
        })
        .font_descriptor(descriptor_id)
        .cid_to_gid_map_predefined(Name(b"Identity"))
        .default_width(1000.0);
    cid.widths().consecutive(0, font.widths.iter().copied());
    cid.finish();

    let scale = 1000.0 / face.units_per_em as f32;
    let mut descriptor = pdf.font_descriptor(descriptor_id);
    descriptor
        .name(Name(base_bytes))
        .flags(if mono {
            FontFlags::NON_SYMBOLIC | FontFlags::FIXED_PITCH
        } else {
            FontFlags::NON_SYMBOLIC
        })
        .bbox(Rect::new(
            face.bbox[0] as f32 * scale,
            face.bbox[1] as f32 * scale,
            face.bbox[2] as f32 * scale,
            face.bbox[3] as f32 * scale,
        ))
        .italic_angle(0.0)
        .ascent(face.ascent as f32 * scale)
        .descent(face.descent as f32 * scale)
        .cap_height(face.cap_height as f32 * scale)
        .stem_v(80.0);
    if font.is_cff {
        descriptor.font_file3(font_file_id);
    } else {
        descriptor.font_file2(font_file_id);
    }
    descriptor.finish();

    let mut font_stream = pdf.stream(font_file_id, &font.bytes);
    font_stream.pair(Name(b"Length1"), font.bytes.len() as i32);
    if font.is_cff {
        font_stream.pair(Name(b"Subtype"), Name(b"OpenType"));
    }
    font_stream.finish();

    let mut cmap = UnicodeCmap::<u16>::new(
        Name(b"Inkling-Unicode"),
        SystemInfo {
            registry: Str(b"Adobe"),
            ordering: Str(b"Identity"),
            supplement: 0,
        },
    );
    for (&c, &gid) in &font.char_to_gid {
        if c <= char::MAX {
            cmap.pair(gid, c);
        }
    }
    pdf.stream(to_unicode_id, cmap.finish().as_slice());
    font_id
}

/// Resolved destination for a link annotation. Unresolved internal anchors
/// (missing IDs, or an anchor whose page was never laid out) are rejected
/// before the annotation object is allocated, so no `/Annots` entry can point
/// at an object that is never written.
enum ResolvedLink<'a> {
    Uri(&'a [u8]),
    Anchor(Ref, f32),
}

fn resolve_link<'a>(
    link: &'a LinkAnnot,
    anchors: &BTreeMap<String, (usize, f32)>,
    page_ids: &[Ref],
) -> Option<ResolvedLink<'a>> {
    match &link.target {
        LinkTarget::Uri(url) => Some(ResolvedLink::Uri(url.as_bytes())),
        LinkTarget::Anchor(anchor) => {
            let (page_index, y) = anchors.get(anchor)?;
            let page = page_ids.get(*page_index).copied()?;
            Some(ResolvedLink::Anchor(page, *y))
        }
    }
}

fn write_pdf(
    fonts: &FontSet,
    images: Images,
    pages: Vec<Page>,
    anchors: &BTreeMap<String, (usize, f32)>,
    title: &str,
    metadata: &FrontMatter,
) -> io::Result<Vec<u8>> {
    let mut pdf = Pdf::new();
    let mut refs = RefAllocator::new();
    let catalog_id = refs.alloc();
    let pages_id = refs.alloc();
    let info_id = refs.alloc();

    pdf.catalog(catalog_id).pages(pages_id);
    let page_ids: Vec<Ref> = pages.iter().map(|_| refs.alloc()).collect();
    pdf.pages(pages_id)
        .kids(page_ids.iter().copied())
        .count(page_ids.len() as i32);

    let font_ids: Vec<Ref> = fonts
        .faces
        .iter()
        .enumerate()
        .map(|(index, (face, prepared))| {
            write_font(
                &mut pdf,
                &mut refs,
                index,
                face,
                prepared,
                fonts.mono == Some(index),
            )
        })
        .collect();

    let mut image_ids = Vec::with_capacity(images.data.len());
    for image in images.data {
        let image_id = refs.alloc();
        let mut image_object = pdf.image_xobject(image_id, &image.compressed_rgb);
        image_object.filter(pdf_writer::Filter::FlateDecode);
        image_object.width(image.width as i32);
        image_object.height(image.height as i32);
        image_object.color_space().device_rgb();
        image_object.bits_per_component(8);
        let mask_id = image.compressed_alpha.as_ref().map(|_| refs.alloc());
        if let Some(mask_id) = mask_id {
            image_object.s_mask(mask_id);
        }
        image_object.finish();
        if let Some(alpha) = image.compressed_alpha {
            let mask_id = mask_id.expect("alpha stream has a mask id");
            let mut mask = pdf.image_xobject(mask_id, &alpha);
            mask.filter(pdf_writer::Filter::FlateDecode);
            mask.width(image.width as i32);
            mask.height(image.height as i32);
            mask.color_space().device_gray();
            mask.bits_per_component(8);
            mask.finish();
        }
        image_ids.push(image_id);
    }

    let mut annotations = Vec::new();
    for (page_id, page_data) in page_ids.iter().zip(pages) {
        let content_id = refs.alloc();
        let mut page = pdf.page(*page_id);
        page.media_box(Rect::new(0.0, 0.0, PAGE_W, PAGE_H));
        page.parent(pages_id);
        page.contents(content_id);
        if !page_data.links.is_empty() {
            let mut ids = Vec::with_capacity(page_data.links.len());
            for link in &page_data.links {
                // Resolve before allocating: a link whose anchor is missing
                // must contribute neither an object nor an `/Annots` entry.
                if resolve_link(link, anchors, &page_ids).is_none() {
                    continue;
                }
                let id = refs.alloc();
                ids.push(id);
                annotations.push((id, *page_id, link.clone()));
            }
            if !ids.is_empty() {
                page.annotations(ids);
            }
        }
        let mut resources = page.resources();
        let mut font_resources = resources.fonts();
        for (index, font_id) in font_ids.iter().enumerate() {
            let name = format!("F{}", index + 1);
            font_resources.pair(Name(name.as_bytes()), *font_id);
        }
        font_resources.finish();
        let mut objects = resources.x_objects();
        for (image_index, image_id) in image_ids.iter().enumerate() {
            let name = format!("Im{image_index}").into_bytes();
            objects.pair(Name(&name), *image_id);
        }
        objects.finish();
        resources.finish();
        page.finish();
        pdf.stream(content_id, &page_data.content.finish());
    }

    for (id, page_id, link) in annotations {
        let target =
            resolve_link(&link, anchors, &page_ids).expect("unresolvable links are not queued");
        let mut annotation = pdf.annotation(id);
        annotation
            .subtype(AnnotationType::Link)
            .rect(link.rect)
            .border(0.0, 0.0, 0.0, None)
            .page(page_id);
        match target {
            ResolvedLink::Anchor(dest_page, y) => {
                let mut action = annotation.action();
                action.action_type(ActionType::GoTo);
                action.destination().page(dest_page).xyz(0.0, y, None);
                action.finish();
            }
            ResolvedLink::Uri(url) => {
                let mut action = annotation.action();
                action.action_type(ActionType::Uri);
                action.uri(Str(url));
                action.finish();
            }
        }
        annotation.finish();
    }

    let mut info = pdf.document_info(info_id);
    info.title(TextStr(title));
    if let Some(author) = metadata.author() {
        info.author(TextStr(author));
    }
    if let Some(summary) = metadata.summary() {
        info.subject(TextStr(summary));
    }
    if !metadata.tags().is_empty() {
        info.keywords(TextStr(&metadata.tags().join(", ")));
    }
    info.creator(TextStr("Inkling native renderer"));
    info.producer(TextStr("Inkling / pdf-writer"));
    info.finish();
    Ok(pdf.finish())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::super::parse_document_with_metadata;
    use super::*;

    #[test]
    fn remaining_missing_cjk_character_is_reported() {
        let document_cjk = BTreeSet::from(['界']);
        assert_eq!(
            unsupported_cjk(&BTreeSet::from(['😀', '界', '?']), &document_cjk),
            Some('界')
        );
        // Non-CJK leftovers keep the emoji/`?` degradation path.
        assert_eq!(
            unsupported_cjk(&BTreeSet::from(['😀', '?']), &document_cjk),
            None
        );
        // A CJK glyph used only by an optional generated label is not fatal.
        assert_eq!(
            unsupported_cjk(&BTreeSet::from(['界']), &BTreeSet::new()),
            None
        );
        assert_eq!(unsupported_cjk(&BTreeSet::new(), &document_cjk), None);
    }

    /// Mirrors `render`'s mandatory-CJK pass so the collector tests do not need
    /// a renderable document or an installed font.
    fn required_cjk(used: &BTreeSet<char>) -> BTreeSet<char> {
        used.iter()
            .copied()
            .filter(|&c| is_cjk_required(c))
            .collect()
    }

    #[test]
    fn optional_callout_labels_are_collected_for_fonts_but_not_required() {
        let document = Document {
            title: None,
            blocks: vec![Block::Quote {
                kind: Some("备注"),
                blocks: vec![Block::Paragraph(vec![Inline::Text("正文".into())])],
            }],
        };
        let mut used = BTreeSet::new();
        collect_document_chars(&document, &mut used);
        // `render` computes `document_cjk` at this point, before the optional
        // label pass.
        let document_cjk = required_cjk(&used);
        assert!(!document_cjk.contains(&'备'));
        assert!(!document_cjk.contains(&'注'));
        assert!(document_cjk.contains(&'正'));

        collect_optional_label_chars(&document.blocks, &mut used);
        assert!(used.contains(&'备'));
        assert!(used.contains(&'注'));
        // The label is available to prepare/fallback but still not mandatory.
        assert!(!document_cjk.contains(&'备'));
        assert!(!document_cjk.contains(&'注'));
    }

    #[test]
    fn optional_footnote_labels_are_collected_but_not_required() {
        let document = Document {
            title: None,
            blocks: vec![Block::Footnote {
                label: "註".into(),
                blocks: vec![Block::Paragraph(vec![Inline::Text("正文".into())])],
            }],
        };
        let mut used = BTreeSet::new();
        collect_document_chars(&document, &mut used);
        let document_cjk = required_cjk(&used);
        assert!(!document_cjk.contains(&'註'));
        collect_optional_label_chars(&document.blocks, &mut used);
        assert!(
            used.contains(&'註'),
            "a non-ASCII footnote label is drawable after the optional pass"
        );
        assert!(!document_cjk.contains(&'註'));
    }

    #[test]
    fn optional_callout_labels_are_found_in_nested_containers() {
        fn label(kind: &'static str) -> Block {
            Block::Quote {
                kind: Some(kind),
                blocks: vec![Block::Paragraph(vec![Inline::Text("body".into())])],
            }
        }
        let document = Document {
            title: None,
            blocks: vec![
                label("备注"),
                Block::List {
                    ordered: false,
                    start: 1,
                    items: vec![crate::rendering::ListItem {
                        checked: None,
                        blocks: vec![label("提示")],
                    }],
                },
                Block::Footnote {
                    label: "壹".into(),
                    blocks: vec![label("警告")],
                },
                Block::Details {
                    open: false,
                    summary: vec![Inline::Text("summary".into())],
                    blocks: vec![label("谨慎")],
                },
                Block::Table {
                    alignments: Vec::new(),
                    headers: vec![vec![Inline::Text("header".into())]],
                    rows: Vec::new(),
                    source_range: None,
                    column_widths: None,
                },
            ],
        };
        let mut used = BTreeSet::new();
        collect_optional_label_chars(&document.blocks, &mut used);
        for character in ['备', '注', '提', '示', '警', '告', '谨', '慎', '壹'] {
            assert!(
                used.contains(&character),
                "missing nested label char {character}"
            );
        }
    }

    fn indexed_images(keys: &[(AssetKind, &str)]) -> Images {
        Images {
            by_source: keys
                .iter()
                .enumerate()
                .map(|(index, (kind, source))| ((*kind, source.trim().to_string()), index))
                .collect(),
            // Real preloads always pair every `by_source` entry with decoded
            // data. Use a comfortably large raster so an indexed image paints
            // rather than falling back to its alt text.
            data: keys
                .iter()
                .map(|_| ImageInfo {
                    width: 400,
                    height: 400,
                    logical_size: Some((200.0, 50.0)),
                    compressed_rgb: Vec::new(),
                    compressed_alpha: None,
                })
                .collect(),
            total_pixels: 0,
            omits_remote_images: false,
            emoji: BTreeMap::new(),
        }
    }

    #[test]
    fn document_cjk_collector_requires_only_text_that_is_painted() {
        let mermaid = "graph TD\nA[节点]-->B";
        let math = "根号";
        let document = Document {
            title: None,
            blocks: vec![
                Block::Paragraph(vec![Inline::Text("正文，结束。".into())]),
                Block::Code {
                    language: Some("mermaid".into()),
                    text: mermaid.into(),
                },
                Block::Code {
                    language: Some("math".into()),
                    text: math.into(),
                },
                // This local image preloaded, so its alt text is never painted.
                Block::Paragraph(vec![Inline::Image {
                    url: "asset.png".into(),
                    title: String::new(),
                    alt: "本地资源".into(),
                    width: None,
                    source_id: None,
                }]),
                // This local image failed to preload, so the alt text is the
                // code-style fallback and must remain drawable.
                Block::Paragraph(vec![Inline::Image {
                    url: "missing.png".into(),
                    title: String::new(),
                    alt: "缺漏档案".into(),
                    width: None,
                    source_id: None,
                }]),
                // Remote images are replaced by their description label.
                Block::Paragraph(vec![Inline::Image {
                    url: "https://example.com/diagram.png".into(),
                    title: String::new(),
                    alt: "远程图片".into(),
                    width: None,
                    source_id: None,
                }]),
                Block::Table {
                    alignments: Vec::new(),
                    headers: vec![vec![Inline::Text("表头".into())]],
                    rows: vec![vec![vec![Inline::Text("单元格".into())]]],
                    source_range: None,
                    column_widths: None,
                },
            ],
        };
        let images = indexed_images(&[
            (AssetKind::Mermaid, mermaid),
            (AssetKind::Math, math),
            (AssetKind::Image, "asset.png"),
        ]);
        let mut used = BTreeSet::new();
        collect_document_chars(&document, &mut used);
        let mut required = BTreeSet::new();
        collect_required_chars(&document, &images, None, &mut required);
        let document_cjk = required_cjk(&required);
        for character in [
            '正', '文', '，', '。', // paragraph text and CJK punctuation
            '缺', '漏', '档', '案', // alt text of an image that did not preload
            '远', '程', '图', '片', // remote-image description label
            '表', '头', '单', '元', '格', // table cells
        ] {
            assert!(
                document_cjk.contains(&character),
                "{character} should be required CJK"
            );
        }
        // Rendered diagrams/math and a preloaded image replace their source or
        // alt text, so those characters must not force a CJK font.
        for character in ['节', '点', '根', '号', '本', '地', '资', '源'] {
            assert!(
                !document_cjk.contains(&character),
                "{character} is not painted and must not be required"
            );
        }
        // They still stay in `used` for font preparation and fallback.
        for character in ['节', '点', '根', '号', '本', '地', '资', '源'] {
            assert!(
                used.contains(&character),
                "{character} should remain available to font preparation"
            );
        }
        // ASCII punctuation is never promoted to the CJK requirement.
        assert!(!document_cjk.contains(&','));
        assert!(!document_cjk.contains(&'.'));
    }

    #[test]
    fn code_fence_language_is_never_required() {
        let drawn = "graph TD\nA-->B";
        let missing = "graph TD\nC-->D";
        let document = Document {
            title: None,
            blocks: vec![
                Block::Code {
                    language: Some("mermaid".into()),
                    text: drawn.into(),
                },
                Block::Code {
                    language: Some("乙".into()),
                    text: missing.into(),
                },
            ],
        };
        let images = indexed_images(&[(AssetKind::Mermaid, drawn)]);
        let mut used = BTreeSet::new();
        collect_document_chars(&document, &mut used);
        let mut required = BTreeSet::new();
        collect_required_chars(&document, &images, None, &mut required);
        // `used` keeps every fence language for font preparation/fallback.
        assert!(used.contains(&'m') && used.contains(&'乙'));
        // The language only selects highlight colors and is never painted, so
        // it must not become mandatory for either fence.
        assert!(
            !required.contains(&'m'),
            "a drawn fence's language is metadata, not painted text"
        );
        assert!(
            !required.contains(&'乙'),
            "a source fence's language is metadata, not painted text"
        );
    }

    #[test]
    fn cjk_code_fence_language_survives_without_a_cjk_font() {
        // The info string is not drawn; only the ASCII body is painted.
        let document = Document {
            title: None,
            blocks: vec![Block::Code {
                language: Some("中文".into()),
                text: "plain ascii\n".into(),
            }],
        };
        let images = indexed_images(&[]);
        let mut required = BTreeSet::new();
        collect_required_chars(&document, &images, None, &mut required);
        let mut used = BTreeSet::new();
        collect_document_chars(&document, &mut used);
        assert!(
            required_cjk(&required).is_empty(),
            "an undrawn fence language must not require a CJK font"
        );
        // It still stays available to font preparation and fallback.
        assert!(used.contains(&'中') && used.contains(&'文'));
    }

    fn images_with_math(entries: &[(&str, (f32, f32))]) -> Images {
        let mut by_source = BTreeMap::new();
        let mut data = Vec::new();
        for (index, (source, logical)) in entries.iter().enumerate() {
            by_source.insert((AssetKind::Math, source.trim().to_string()), index);
            data.push(ImageInfo {
                width: 1,
                height: 1,
                logical_size: Some(*logical),
                compressed_rgb: Vec::new(),
                compressed_alpha: None,
            });
        }
        Images {
            by_source,
            data,
            total_pixels: 0,
            omits_remote_images: false,
            emoji: BTreeMap::new(),
        }
    }

    /// Local raster images with the given pixel dimensions. The collector only
    /// needs `width`/`height` to reproduce layout's clamped paint size.
    fn images_with_raster(entries: &[(&str, u32, u32)]) -> Images {
        let mut by_source = BTreeMap::new();
        let mut data = Vec::new();
        for (index, (source, width, height)) in entries.iter().enumerate() {
            by_source.insert((AssetKind::Image, source.trim().to_string()), index);
            data.push(ImageInfo {
                width: *width,
                height: *height,
                logical_size: None,
                compressed_rgb: Vec::new(),
                compressed_alpha: None,
            });
        }
        Images {
            by_source,
            data,
            total_pixels: 0,
            omits_remote_images: false,
            emoji: BTreeMap::new(),
        }
    }

    #[test]
    fn tiny_inline_images_keep_alt_cjk_required_only_beside_text() {
        let alt = "示意图";
        let url = "tiny.png";
        let image = || Inline::Image {
            url: url.into(),
            title: String::new(),
            alt: alt.into(),
            width: None,
            source_id: None,
        };
        // Layout paints an inline image at `min(size * 2.2, ...)`, so a square
        // source would still exceed the minimum. A 1x1000000 source clamps to a
        // height of at least 1pt but a derived width far below it, forcing the
        // alt fallback while it flows beside text.
        let tiny = images_with_raster(&[(url, 1, 1_000_000)]);
        let budget = InlineBudget {
            size: BODY_SIZE,
            max_width: CONTENT_W,
            image_max_height: 220.0,
        };
        assert!(
            inline_image_paint_size(
                &tiny.data[0],
                budget.size,
                budget.max_width,
                budget.image_max_height
            )
            .is_none(),
            "the fixture must fall below the painted inline minimum"
        );
        let inline = Document {
            title: None,
            blocks: vec![Block::Paragraph(vec![
                Inline::Text("前".into()),
                image(),
                Inline::Text("后".into()),
            ])],
        };
        let mut required = BTreeSet::new();
        collect_required_chars(&inline, &tiny, None, &mut required);
        for character in alt.chars() {
            assert!(
                required.contains(&character),
                "{character} is painted as the inline image's alt fallback and must be required"
            );
        }

        // A standalone local image paragraph is painted through `block_media`
        // as a block figure, which has no inline 0.1pt minimum: the image is
        // drawn and its alt text stays optional (R9-RD-5).
        let standalone = Document {
            title: None,
            blocks: vec![Block::Paragraph(vec![image()])],
        };
        let mut not_required = BTreeSet::new();
        collect_required_chars(&standalone, &tiny, None, &mut not_required);
        for character in alt.chars() {
            assert!(
                !not_required.contains(&character),
                "{character} is drawn as a block figure and must not be required"
            );
        }

        // A normally sized image is drawn in either context, so its alt text
        // is never painted.
        let large = images_with_raster(&[(url, 400, 400)]);
        let mut not_required = BTreeSet::new();
        collect_required_chars(&inline, &large, None, &mut not_required);
        for character in alt.chars() {
            assert!(
                !not_required.contains(&character),
                "{character} is drawn as an image and must not be required"
            );
        }
    }

    #[test]
    fn tiny_math_images_keep_source_cjk_required() {
        let inline = "根号";
        let fenced = "公式";
        let document = Document {
            title: None,
            blocks: vec![
                Block::Paragraph(vec![Inline::Math {
                    source: inline.into(),
                    display: false,
                }]),
                Block::Code {
                    language: Some("math".into()),
                    text: fenced.into(),
                },
            ],
        };
        // `append_math_tokens` falls back to `latex_plain` whenever an axis,
        // even at the largest heading scale, cannot exceed 0.1pt.
        let tiny = images_with_math(&[(inline, (0.02, 0.02)), (fenced, (0.02, 0.02))]);
        let mut required = BTreeSet::new();
        collect_required_chars(&document, &tiny, None, &mut required);
        for character in ['根', '号', '公', '式'] {
            assert!(
                required.contains(&character),
                "{character} is painted as fallback math text and must be required"
            );
        }
        // A normally sized formula is painted as an image, so its source is
        // not mandatory.
        let large = images_with_math(&[(inline, (200.0, 50.0)), (fenced, (200.0, 50.0))]);
        let mut not_required = BTreeSet::new();
        collect_required_chars(&document, &large, None, &mut not_required);
        for character in ['根', '号', '公', '式'] {
            assert!(
                !not_required.contains(&character),
                "{character} is drawn as an image and must not be required"
            );
        }
    }

    /// A table whose first column is committed to one logical pixel, so the
    /// layout itself makes that cell narrow instead of relying on the old 1pt
    /// document-wide worst case.
    fn table_with_narrow_first_column(math: Inline) -> Block {
        let mut row = vec![Vec::new(); 12];
        row[0] = vec![math];
        let mut committed = vec![400.0; 12];
        committed[0] = 1.0;
        Block::Table {
            alignments: Vec::new(),
            headers: vec![Vec::new(); 12],
            rows: vec![row],
            source_range: None,
            column_widths: Some(committed),
        }
    }

    #[test]
    fn wide_paragraph_math_does_not_require_its_source_cjk() {
        let source = r"\text{中文} + a_1 + \cdots + a_{60}";
        let document = Document {
            title: None,
            blocks: vec![Block::Paragraph(vec![Inline::Math {
                source: source.into(),
                display: false,
            }])],
        };
        // A ~25:1 formula preloaded at its logical size fits the paragraph
        // column, so layout paints the image and never draws the source text.
        let images = images_with_math(&[(source, (500.0, 20.0))]);
        let mut required = BTreeSet::new();
        collect_required_chars(&document, &images, None, &mut required);
        let document_cjk = required_cjk(&required);
        assert!(
            !document_cjk.contains(&'中') && !document_cjk.contains(&'文'),
            "a paragraph formula drawn as an image must not require its source CJK"
        );
        // Simulate fonts that cannot draw the source CJK: no painted glyph uses
        // them, so the export must not fail.
        assert_eq!(
            unsupported_cjk(&BTreeSet::from(['中', '文']), &document_cjk),
            None
        );
    }

    /// A 30-column table without committed widths. Layout gives each column
    /// `TABLE_TEXT_SIZE * 3` plus a proportional share, not just the old floor,
    /// so a 25:1 formula is painted as an image. The collector must use the
    /// same baseline or it would demand CJK source glyphs that are never drawn.
    #[test]
    fn wide_uncommitted_table_math_does_not_require_its_source_cjk() {
        let source = r"\text{中文} + a_1 + \cdots + a_{60}";
        let columns = 30;
        let table = |column_widths: Option<Vec<f32>>| -> Block {
            let mut row = vec![Vec::new(); columns];
            row[0] = vec![Inline::Math {
                source: source.into(),
                display: false,
            }];
            Block::Table {
                alignments: Vec::new(),
                headers: vec![Vec::new(); columns],
                rows: vec![row],
                source_range: None,
                column_widths,
            }
        };
        let document = Document {
            title: None,
            blocks: vec![table(None)],
        };
        let images = images_with_math(&[(source, (500.0, 20.0))]);
        let context = |max_width| MathContext::Inline {
            display: false,
            budget: InlineBudget {
                size: TABLE_TEXT_SIZE,
                max_width,
                image_max_height: 72.0,
            },
        };
        let budgets = table_cell_content_widths(CONTENT_W, columns, None);
        assert!(
            !math_falls_back_to_text(&images, source, context(budgets[0])),
            "the collector's shared allocation clears the fallback threshold"
        );
        // Layout adds the formula's own measured width and other columns may
        // shrink because they measured wide. Even cap-sized neighbors leave
        // enough room to paint the image.
        let padding = table_padding(CONTENT_W, columns);
        let mut widest_neighbors = vec![170.0 + padding * 2.0; columns];
        widest_neighbors[0] = TABLE_TEXT_SIZE * 3.0;
        let width =
            distribute_table_widths(CONTENT_W, columns, &widest_neighbors)[0] - padding * 2.0;
        assert!(
            !math_falls_back_to_text(&images, source, context(width)),
            "even with maximum measured neighbors the layout paints this formula"
        );
        let mut required = BTreeSet::new();
        collect_required_chars(&document, &images, None, &mut required);
        let document_cjk = required_cjk(&required);
        assert!(
            !document_cjk.contains(&'中') && !document_cjk.contains(&'文'),
            "an image-painted formula must not require its source CJK"
        );
        // Simulate fonts that cannot draw the source CJK: no painted glyph
        // needs them, so the export must not fail.
        assert_eq!(
            unsupported_cjk(&BTreeSet::from(['中', '文']), &document_cjk),
            None
        );

        // The same table with a genuinely narrow committed first column:
        // layout clamps the formula and paints its source, so the collector
        // must keep those glyphs mandatory.
        let mut committed = vec![400.0; columns];
        committed[0] = 1.0;
        let budgets = table_cell_content_widths(CONTENT_W, columns, Some(&committed));
        assert!(
            math_falls_back_to_text(&images, source, context(budgets[0])),
            "a one-pixel committed column really falls back to source text"
        );
        let narrow = Document {
            title: None,
            blocks: vec![table(Some(committed))],
        };
        let mut required = BTreeSet::new();
        collect_required_chars(&narrow, &images, None, &mut required);
        assert!(
            required.contains(&'中') && required.contains(&'文'),
            "narrow cells that paint latex_plain must require the source CJK"
        );
    }

    /// The collector and the real layout must reach the same image/text
    /// decision for an uncommitted multi-column table with a wide formula.
    /// With prepared metrics both sides call the same `table_widths`
    /// measurement and row-sampling path, so even a table whose sampled
    /// neighbors consume most of a narrow budget cannot drift.
    #[test]
    fn table_collector_and_layout_agree_on_uncommitted_wide_math() {
        let source = r"\text{中文} + a_1 + \cdots + a_{60}";
        let columns = 30;
        let headers = vec![Vec::new(); columns];
        let mut row = vec![Vec::new(); columns];
        row[0] = vec![Inline::Math {
            source: source.into(),
            display: false,
        }];
        let rows = vec![row];
        let document = Document {
            title: None,
            blocks: vec![Block::Table {
                alignments: Vec::new(),
                headers: headers.clone(),
                rows: rows.clone(),
                source_range: None,
                column_widths: None,
            }],
        };
        let images = images_with_math(&[(source, (500.0, 20.0))]);

        // `table_widths` only measures the formula's image token here, so no
        // real font faces are needed; an empty set keeps the test hermetic.
        let fonts = FontSet {
            faces: Vec::new(),
            mono: None,
        };
        let layout = PdfLayout::new(&fonts, &images);
        let padding = table_padding(CONTENT_W, columns);
        let layout_widths = layout.table_widths(
            &headers,
            &rows,
            None,
            columns,
            CONTENT_W,
            TABLE_TEXT_SIZE,
            padding,
        );
        let layout_budgets: Vec<f32> = layout_widths
            .iter()
            .map(|width| (width - padding * 2.0).max(1.0))
            .collect();
        let collector_budgets = table_cell_content_widths_with_metrics(
            &layout, &headers, &rows, None, columns, CONTENT_W,
        );
        let context = |max_width| MathContext::Inline {
            display: false,
            budget: InlineBudget {
                size: TABLE_TEXT_SIZE,
                max_width,
                image_max_height: 72.0,
            },
        };
        let collector_fallback =
            math_falls_back_to_text(&images, source, context(collector_budgets[0]));
        let layout_fallback = math_falls_back_to_text(&images, source, context(layout_budgets[0]));
        assert_eq!(
            collector_budgets, layout_budgets,
            "the collector must sample the same preferences the layout does"
        );
        assert_eq!(
            collector_fallback, layout_fallback,
            "collector and layout disagree: collector {collector_budgets:?}, layout {layout_budgets:?}"
        );
        assert!(
            !collector_fallback,
            "a wide formula in a multi-column table is painted as an image"
        );

        // The production collector path (with metrics) mirrors that decision.
        let mut required = BTreeSet::new();
        collect_required_chars(&document, &images, Some(&fonts), &mut required);
        let document_cjk = required_cjk(&required);
        assert!(
            !document_cjk.contains(&'中') && !document_cjk.contains(&'文'),
            "the metric-aware collector must not require source CJK for an image-painted formula"
        );
    }

    /// A sampled wide neighbor can shrink the formula column below the point
    /// where its image is paintable. The metric-aware collector must follow
    /// the layout into the text fallback and keep the source CJK mandatory,
    /// even though the metric-less baseline would still paint an image.
    #[test]
    fn table_collector_follows_sampled_neighbors_into_the_math_fallback() {
        let source = r"\text{中文}";
        let columns = 80;
        let mut headers = vec![Vec::new(); columns];
        headers[0] = vec![Inline::Math {
            source: source.into(),
            display: false,
        }];
        for header in &mut headers[1..] {
            *header = vec![Inline::Text(
                "wwwwwwwwwwwwwwwwwwwwwwwwwwwwwwwwwwwwwwww".into(),
            )];
        }
        let rows = vec![vec![Vec::new(); columns]];
        let document = Document {
            title: None,
            blocks: vec![Block::Table {
                alignments: Vec::new(),
                headers: headers.clone(),
                rows: rows.clone(),
                source_range: None,
                column_widths: None,
            }],
        };
        let images = images_with_math(&[(source, (500.0, 20.0))]);
        let fonts = FontSet {
            faces: Vec::new(),
            mono: None,
        };
        let layout = PdfLayout::new(&fonts, &images);
        let context = |max_width| MathContext::Inline {
            display: false,
            budget: InlineBudget {
                size: TABLE_TEXT_SIZE,
                max_width,
                image_max_height: 72.0,
            },
        };
        // Without metrics the formula column keeps the equal baseline share and
        // looks paintable; the measured preference pushes it into fallback.
        let baseline_budgets = table_cell_content_widths(CONTENT_W, columns, None);
        assert!(
            !math_falls_back_to_text(&images, source, context(baseline_budgets[0])),
            "the metric-less baseline is the old, diverging prediction"
        );
        let collector_budgets = table_cell_content_widths_with_metrics(
            &layout, &headers, &rows, None, columns, CONTENT_W,
        );
        let padding = table_padding(CONTENT_W, columns);
        let layout_widths = layout.table_widths(
            &headers,
            &rows,
            None,
            columns,
            CONTENT_W,
            TABLE_TEXT_SIZE,
            padding,
        );
        let layout_budget = (layout_widths[0] - padding * 2.0).max(1.0);
        assert_eq!(collector_budgets[0], layout_budget);
        assert!(
            math_falls_back_to_text(&images, source, context(collector_budgets[0])),
            "the measured neighbors must push the formula into latex_plain"
        );
        let mut required = BTreeSet::new();
        collect_required_chars(&document, &images, Some(&fonts), &mut required);
        assert!(
            required.contains(&'中') && required.contains(&'文'),
            "the collector must require the CJK source it will paint as fallback"
        );
    }

    #[test]
    fn narrow_cell_math_fallbacks_keep_source_cjk_required() {
        let inline = "宽窄";
        let fenced = "长高";
        let document = Document {
            title: None,
            blocks: vec![
                table_with_narrow_first_column(Inline::Math {
                    source: inline.into(),
                    display: false,
                }),
                Block::Code {
                    language: Some("math".into()),
                    text: fenced.into(),
                },
            ],
        };
        // The narrow committed cell clamps the formula, which falls back to
        // source text even though it fits a fenced block.
        let wide = images_with_math(&[(inline, (500.0, 5.0)), (fenced, (500.0, 5.0))]);
        let mut required = BTreeSet::new();
        collect_required_chars(&document, &wide, None, &mut required);
        assert!(
            required.contains(&'宽') && required.contains(&'窄'),
            "inline math clamped by a narrow cell must require its source"
        );
        assert!(
            !required.contains(&'长') && !required.contains(&'高'),
            "the same wide formula still paints inside a fenced block"
        );
        // A formula with almost no width is clamped until its height collapses.
        let tall = images_with_math(&[(inline, (1.0, 300.0)), (fenced, (1.0, 300.0))]);
        let mut required = BTreeSet::new();
        collect_required_chars(&document, &tall, None, &mut required);
        assert!(
            required.contains(&'宽') && required.contains(&'窄'),
            "inline math clamped by a narrow cell must require its source"
        );
    }

    #[test]
    fn unsupported_cjk_reports_missing_cjk_punctuation() {
        let document_cjk = BTreeSet::from(['。', '，', '！', '（', '：']);
        for character in ['。', '，', '！', '（', '：'] {
            assert_eq!(
                unsupported_cjk(&BTreeSet::from([character]), &document_cjk),
                Some(character),
                "{character} should be reported when no font covers it"
            );
        }
        // Non-CJK sets passed in defensively are ignored.
        assert_eq!(
            unsupported_cjk(&BTreeSet::from([',', '.']), &BTreeSet::from([',', '.']),),
            None
        );
        // U+3000 is whitespace, not mandatory CJK content.
        assert_eq!(
            unsupported_cjk(&BTreeSet::from(['\u{3000}']), &BTreeSet::from(['\u{3000}'])),
            None
        );
    }

    #[test]
    fn callout_labels_fall_back_to_english_copy() {
        for (label, english) in [
            ("备注", "Note"),
            ("提示", "Tip"),
            ("重要", "Important"),
            ("警告", "Warning"),
            ("谨慎", "Caution"),
            ("Note", "Note"),
            ("Custom", ""),
        ] {
            assert_eq!(
                callout_label_fallback(label).unwrap_or(""),
                english,
                "unexpected fallback for {label}"
            );
        }
    }

    fn acceptance_fixture() -> String {
        format!(
            "---\ntitle: Inkling PDF Acceptance\nauthor: Native Renderer\ntags:\n  - pdf\n  - offline\n---\n\n# Inkling 中文 Rendering\n\nA **bold** and *italic* paragraph with selectable text, an [external link](https://example.com/x), an [internal link](#table-check), and real inline math $x^2 + \\frac{{a}}{{b}}$.\n\n$$\n\\frac{{a}}{{b}} = \\sqrt{{c}}\n$$\n\n![table SVG]({})\n\n## Table check\n\n| kind | value | image |\n| :-- | --: | :--: |\n| image | 42 | ![]({}) |\n| math | inline | $E = mc^2$ |\n| svg | local | ![]({}) |\n\n```mermaid\nclassDiagram\nclass Note {{\n +String title\n +save()\n}}\nNote <|-- Draft\n```\n\n```mermaid\nstateDiagram-v2\n[*] --> Draft\nDraft --> Saved\n```\n\n```mermaid\nerDiagram\nNOTE ||--o{{ TAG : has\nNOTE {{ string title }}\n```\n\n```mermaid\ngantt\n  title Offline schedule\n  dateFormat YYYY-MM-DD\n  section Render\n  Native :active, a1, 2026-01-01, 2d\n  PDF :a2, after a1, 3d\n```\n\n{}",
            "table-mark.svg",
            "table-mark.png",
            "table-mark.svg",
            (0..70)
                .map(|i| format!("Line {i}: wrapping text keeps a useful document.\n\n"))
                .collect::<String>()
        )
    }

    fn pdftotext(path: &Path, args: &[&str]) -> Option<std::process::Output> {
        // pdftotext is an optional independent extractor. Only a missing
        // executable skips the cross-check; a nonzero conversion is a failure
        // of either the generated PDF or the installed extractor.
        let output = match std::process::Command::new("pdftotext")
            .args(["-enc", "UTF-8"])
            .args(args)
            .arg(path)
            .arg("-")
            .output()
        {
            Ok(output) => output,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
            Err(error) => panic!("failed to launch pdftotext for {}: {error}", path.display()),
        };
        assert!(
            output.status.success(),
            "pdftotext failed for {}\nargs: {:?}\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
            path.display(),
            args,
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        Some(output)
    }

    #[test]
    fn pdf_code_lines_keep_source_and_token_kinds() {
        let source = "// note\nfn main() {\n    let value = \"ok\";\n    println!(\"{}\", 42);\n}";
        let lines = styled_code_lines(Some("rust"), source);
        let reconstructed = lines
            .iter()
            .flat_map(|line| line.iter().map(|(c, _)| *c))
            .collect::<String>();
        assert_eq!(reconstructed, source.replace('\n', ""));
        let kinds = lines
            .iter()
            .flatten()
            .map(|(_, kind)| *kind)
            .collect::<Vec<_>>();
        assert!(kinds.contains(&TokenKind::Comment));
        assert!(kinds.contains(&TokenKind::Keyword));
        assert!(kinds.contains(&TokenKind::Function));
        assert!(kinds.contains(&TokenKind::String));
        assert!(kinds.contains(&TokenKind::Number));

        let parsed = parse_document_with_metadata("```rust\nfn main() {}\n```");
        let bytes = render(&parsed.document, &parsed.front_matter, None).expect("PDF render");
        assert!(bytes.starts_with(b"%PDF-"));
    }

    #[test]
    fn pdf_preloads_compressed_color_and_alpha_streams() {
        use std::io::Read;

        let mut bitmap = image::RgbaImage::from_pixel(512, 512, image::Rgba([180, 74, 52, 255]));
        bitmap.put_pixel(1, 0, image::Rgba([0, 0, 0, 128]));
        let prepared = compress_pdf_pixels(DynamicImage::ImageRgba8(bitmap)).unwrap();
        let compressed_alpha = prepared.compressed_alpha.unwrap();
        assert!(prepared.compressed_rgb.len() + compressed_alpha.len() < 10 * 1024);
        let mut pixels = Vec::new();
        flate2::read::ZlibDecoder::new(prepared.compressed_rgb.as_slice())
            .read_to_end(&mut pixels)
            .unwrap();
        assert_eq!(pixels.len(), 512 * 512 * 3);
        // The alpha channel travels in the SMask, so RGB stays unpremultiplied:
        // a translucent black pixel is stored as black, not blended to white.
        assert_eq!(&pixels[..6], &[180, 74, 52, 0, 0, 0]);
        let mut alpha = Vec::new();
        flate2::read::ZlibDecoder::new(compressed_alpha.as_slice())
            .read_to_end(&mut alpha)
            .unwrap();
        assert_eq!(alpha.len(), 512 * 512);
        assert_eq!(&alpha[..3], &[255, 128, 255]);
    }

    #[test]
    fn pdf_preloads_every_supported_image_format() {
        let directory = tempfile::tempdir().unwrap();
        let source = image::RgbaImage::from_pixel(3, 2, image::Rgba([180, 74, 52, 255]));
        let formats = [
            ("png", Some(ImageFormat::Png)),
            ("jpg", Some(ImageFormat::Jpeg)),
            ("gif", Some(ImageFormat::Gif)),
            ("webp", Some(ImageFormat::WebP)),
            ("bmp", Some(ImageFormat::Bmp)),
            ("tiff", Some(ImageFormat::Tiff)),
            ("ico", Some(ImageFormat::Ico)),
            ("svg", None),
        ];
        let mut markdown = String::new();
        for (extension, format) in formats {
            assert!(
                crate::assets::supported_image_extension(extension),
                "PDF fixture must use an image extension accepted by the importer: {extension}"
            );
            let path = directory.path().join(format!("fixture.{extension}"));
            if let Some(format) = format {
                let mut encoded = Cursor::new(Vec::new());
                DynamicImage::ImageRgba8(source.clone())
                    .write_to(&mut encoded, format)
                    .unwrap();
                fs::write(path, encoded.into_inner()).unwrap();
            } else {
                fs::write(
                    path,
                    br##"<svg xmlns="http://www.w3.org/2000/svg" width="3" height="2"><rect width="3" height="2" fill="#b44b35"/></svg>"##,
                )
                .unwrap();
            }
            markdown.push_str(&format!("![{extension}](fixture.{extension})\n\n"));
        }

        let parsed = parse_document_with_metadata(&markdown);
        let images = preload_images(&parsed.document, Some(directory.path()));
        assert_eq!(
            images.data.len(),
            formats.len(),
            "PDF silently dropped an image format accepted by the import UI"
        );
    }

    #[test]
    fn plantuml_and_markmap_are_placed_as_pdf_images() {
        let markdown = concat!(
            "```PUML\n@startuml\nclass Note\nclass Draft\nNote <|-- Draft\n@enduml\n```\n\n",
            "```markmap\n# Topic\n## Branch\n- Item\n```\n",
        );
        let parsed = parse_document_with_metadata(markdown);
        let bytes = render(&parsed.document, &parsed.front_matter, None).unwrap();
        for command in [b"/Im0 Do", b"/Im1 Do"] {
            assert!(
                bytes.windows(command.len()).any(|window| window == command),
                "expected both diagrams to be drawn from image objects"
            );
        }
    }

    #[test]
    fn render_reports_missing_document_cjk_with_a_controlled_font_fixture() {
        if std::env::var_os("INKLING_PDF_FONT").is_some() {
            eprintln!(
                "skipping render_reports_missing_document_cjk_with_a_controlled_font_fixture: INKLING_PDF_FONT overrides discovery"
            );
            return;
        }
        // A controlled candidate list keeps fontconfig and system fallback out
        // of the test; a thread-local override avoids process-wide env vars.
        #[cfg(target_os = "macos")]
        let fixture = "/System/Library/Fonts/Supplemental/Verdana.ttf";
        #[cfg(target_os = "windows")]
        let fixture = r"C:\Windows\Fonts\arial.ttf";
        #[cfg(all(unix, not(target_os = "macos")))]
        let fixture = "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf";
        let fixture = std::path::PathBuf::from(fixture);
        if !fixture.is_file() {
            eprintln!(
                "skipping render_reports_missing_document_cjk_with_a_controlled_font_fixture: {} is not installed",
                fixture.display()
            );
            return;
        }
        // Confirm the fixture is a usable Latin-only face before asserting on
        // render's failure path; otherwise a subsetting failure would look like
        // the missing-CJK error this test targets.
        let usable = super::super::font::with_font_candidates(vec![(fixture.clone(), 0)], || {
            FontFace::discover()
                .ok()
                .filter(|face| face.gid('界').is_none())
                .is_some_and(|face| face.prepare(&"Hello 界".chars().collect()).is_ok())
        });
        if !usable {
            eprintln!(
                "skipping render_reports_missing_document_cjk_with_a_controlled_font_fixture: {} is not a usable Latin-only face",
                fixture.display()
            );
            return;
        }
        let parsed = parse_document_with_metadata("Hello 界");
        let result = super::super::font::with_font_candidates(vec![(fixture, 0)], || {
            render(&parsed.document, &parsed.front_matter, None)
        });
        let error = result.expect_err("a Latin-only fixture must not cover 界");
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert!(
            error.to_string().contains('界'),
            "the error should name the unsupported character: {error}"
        );
    }

    #[test]
    fn deeply_nested_content_links_stay_inside_the_pdf_page() {
        let nested_list = "- ".repeat(30);
        let markdown = format!("{nested_list}[Deep content](https://example.com)\n\nFollowing");
        let parsed = parse_document_with_metadata(&markdown);
        let face = FontFace::discover().unwrap();
        let mut used = BTreeSet::new();
        collect_document_chars(&parsed.document, &mut used);
        used.extend(" •?".chars());
        let font = face.prepare(&used).unwrap();
        let images = preload_images(&parsed.document, None);
        let fonts = FontSet {
            faces: vec![(face, font)],
            mono: None,
        };
        let mut layout = PdfLayout::new(&fonts, &images);
        layout.blocks(&parsed.document.blocks, MARGIN_X);
        let (pages, _) = layout.finish();
        let links = pages
            .iter()
            .flat_map(|page| &page.links)
            .collect::<Vec<_>>();
        assert_eq!(links.len(), 1);
        let rect = links[0].rect;
        assert!(
            rect.x1 >= MARGIN_X && rect.x2 <= PAGE_W - MARGIN_X,
            "{rect:?}"
        );
    }

    #[test]
    fn remote_images_become_text_in_pdf_even_with_no_alt_text() {
        let url = "https://example.com/no-alt.png";
        let parsed = parse_document_with_metadata(&format!("![]({url})"));
        let images = preload_images(&parsed.document, None);
        assert!(images.data.is_empty());

        crate::i18n::with_lang(crate::i18n::Lang::ZhHans, || {
            let face = FontFace::discover().unwrap();
            let expected = format!("[Remote image omitted: {url}]");
            // Simulates a font without a Chinese label in the prepared subset.
            let font = face.prepare(&expected.chars().collect()).unwrap();
            let fonts = FontSet {
                faces: vec![(face, font)],
                mono: None,
            };
            let mut layout = PdfLayout::new(&fonts, &images);
            let [Block::Paragraph(inlines)] = &parsed.document.blocks[..] else {
                panic!("expected one image paragraph");
            };
            let text: String = layout
                .inline_tokens(inlines, TextStyle::new(BODY_SIZE), CONTENT_W, CONTENT_H)
                .iter()
                .map(|token| match &token.kind {
                    FlowKind::Text(text) => text.as_str(),
                    _ => panic!("expected only text tokens for an offline image"),
                })
                .collect();
            assert_eq!(text, expected);
            layout.blocks(&parsed.document.blocks, MARGIN_X);
            let (mut pages, _) = layout.finish();
            let painted = pages.remove(0).content.finish();
            assert!(painted.windows(3).any(|op| op == b" Tj"));
        });
    }

    #[test]
    fn standalone_image_width_reaches_pdf_paint_in_points() {
        let base = tempfile::tempdir().unwrap();
        image::RgbaImage::from_pixel(40, 20, image::Rgba([100, 129, 38, 255]))
            .save(base.path().join("asset.png"))
            .unwrap();
        let parsed = parse_document_with_metadata("![sample](asset.png){width=160}\nAfter");
        let images = preload_images(&parsed.document, Some(base.path()));
        let face = FontFace::discover().unwrap();
        let font = face.prepare(&"After".chars().collect()).unwrap();
        let fonts = FontSet {
            faces: vec![(face, font)],
            mono: None,
        };
        let mut layout = PdfLayout::new(&fonts, &images);
        layout.blocks(&parsed.document.blocks, MARGIN_X);
        let (mut pages, _) = layout.finish();
        let painted = pages.remove(0).content.finish();
        // 160 CSS pixels are 120 pt. A 2:1 image retains that aspect ratio.
        assert!(painted.starts_with(b"q\n120 0 0 60 "));
    }

    #[test]
    fn svg_natural_size_paints_at_logical_points_not_raster_pixels() {
        let base = tempfile::tempdir().unwrap();
        fs::write(
            base.path().join("diagram.svg"),
            br##"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="5"><rect width="10" height="5" fill="#b44b35"/></svg>"##,
        )
        .unwrap();
        let parsed = parse_document_with_metadata("![diagram](diagram.svg)\nAfter");
        let images = preload_images(&parsed.document, Some(base.path()));
        let image = &images.data[0];
        // The SVG rasterizes at 2x for sharpness; its logical box stays 10x5.
        assert_eq!((image.width, image.height), (20, 10));
        assert_eq!(image.logical_size, Some((10.0, 5.0)));
        let face = FontFace::discover().unwrap();
        let font = face.prepare(&"After".chars().collect()).unwrap();
        let fonts = FontSet {
            faces: vec![(face, font)],
            mono: None,
        };
        let mut layout = PdfLayout::new(&fonts, &images);
        layout.blocks(&parsed.document.blocks, MARGIN_X);
        let (mut pages, _) = layout.finish();
        let painted = pages.remove(0).content.finish();
        // 10x5 CSS pixels are 7.5x3.75 pt, not the 20x10 raster pixels.
        assert!(
            painted.starts_with(b"q\n7.5 0 0 3.75 "),
            "{:?}",
            &painted[..80.min(painted.len())]
        );
    }

    #[test]
    fn diagram_asset_scale_maps_raster_pixels_to_logical_points() {
        // Mermaid/PlantUML/Markmap and local SVGs rasterize at pixel_scale 2.
        let diagram = ImageInfo {
            width: 20,
            height: 10,
            logical_size: Some((10.0, 5.0)),
            compressed_rgb: Vec::new(),
            compressed_alpha: None,
        };
        assert_eq!(
            image_size(&diagram, CONTENT_W, None, CONTENT_H),
            (7.5, 3.75)
        );
        // An explicit `{width=200}` is already converted to 150 pt by the
        // caller, so the logical aspect ratio must drive the height.
        assert_eq!(
            image_size(&diagram, CONTENT_W, Some(150.0), CONTENT_H),
            (150.0, 75.0)
        );
        // A raw raster without a recorded scale keeps the same 96 DPI rule.
        let raster = ImageInfo {
            width: 20,
            height: 10,
            logical_size: None,
            compressed_rgb: Vec::new(),
            compressed_alpha: None,
        };
        assert_eq!(image_size(&raster, CONTENT_W, None, CONTENT_H), (15.0, 7.5));
    }

    #[test]
    fn exif_rotated_jpeg_uses_oriented_pdf_dimensions() {
        let base = tempfile::tempdir().unwrap();
        fs::write(
            base.path().join("rotated.jpg"),
            jpeg_with_orientation(40, 20, 6),
        )
        .unwrap();
        let parsed = parse_document_with_metadata("![](rotated.jpg)");
        let images = preload_images(&parsed.document, Some(base.path()));
        let image = &images.data[0];
        // decode_pdf_image applies the EXIF rotation before compression; the
        // recorded logical box must match that oriented raster, not the 40x20
        // JPEG header, or the painted image stretches.
        assert_eq!((image.width, image.height), (20, 40));
        assert_eq!(image.logical_size, Some((20.0, 40.0)));
        // 20x40 CSS pixels are 15x30 pt and keep the 1:2 ratio.
        assert_eq!(image_size(image, CONTENT_W, None, CONTENT_H), (15.0, 30.0));
    }

    /// Builds a JPEG whose first metadata segment is an Exif APP1 block with
    /// the given orientation tag (a minimal little-endian TIFF IFD).
    fn jpeg_with_orientation(width: u32, height: u32, orientation: u8) -> Vec<u8> {
        let image = DynamicImage::new_rgb8(width, height);
        let mut encoded = Cursor::new(Vec::new());
        image.write_to(&mut encoded, ImageFormat::Jpeg).unwrap();
        let jpeg = encoded.into_inner();
        assert_eq!(&jpeg[..2], [0xFF, 0xD8]);
        let mut exif = Vec::new();
        exif.extend_from_slice(b"Exif\0\0");
        exif.extend_from_slice(b"II");
        exif.extend_from_slice(&42u16.to_le_bytes());
        exif.extend_from_slice(&8u32.to_le_bytes());
        exif.extend_from_slice(&1u16.to_le_bytes());
        exif.extend_from_slice(&0x0112u16.to_le_bytes());
        exif.extend_from_slice(&3u16.to_le_bytes());
        exif.extend_from_slice(&1u32.to_le_bytes());
        exif.extend_from_slice(&u32::from(orientation).to_le_bytes());
        exif.extend_from_slice(&0u32.to_le_bytes());
        let mut app1 = Vec::with_capacity(exif.len() + 2);
        app1.extend_from_slice(&((exif.len() + 2) as u16).to_be_bytes());
        app1.extend_from_slice(&exif);
        let mut rotated = Vec::with_capacity(jpeg.len() + app1.len() + 2);
        rotated.extend_from_slice(&jpeg[..2]);
        rotated.extend_from_slice(&[0xFF, 0xE1]);
        rotated.extend_from_slice(&app1);
        rotated.extend_from_slice(&jpeg[2..]);
        rotated
    }

    #[test]
    fn inline_image_height_uses_logical_points_not_raster_pixels() {
        // A 2x SVG raster is 40x20 pixels for a 20x10 CSS-pixel box. Inline
        // layout must cap at 15x7.5 pt, not the raw raster's 40x20.
        let diagram = ImageInfo {
            width: 40,
            height: 20,
            logical_size: Some((20.0, 10.0)),
            compressed_rgb: Vec::new(),
            compressed_alpha: None,
        };
        assert_eq!(
            inline_image_paint_size(&diagram, 10.0, CONTENT_W, CONTENT_H),
            Some((15.0, 7.5))
        );
        // A raw raster without a recorded scale is still 96 DPI.
        let raster = ImageInfo {
            width: 40,
            height: 20,
            logical_size: None,
            compressed_rgb: Vec::new(),
            compressed_alpha: None,
        };
        assert_eq!(
            inline_image_paint_size(&raster, 10.0, CONTENT_W, CONTENT_H),
            Some((30.0, 15.0))
        );
    }

    #[test]
    fn heading_anchor_stays_on_the_page_that_paints_the_heading() {
        let parsed = parse_document_with_metadata("# Anchor window\n\nBody text");
        let face = FontFace::discover().unwrap();
        let mut used = BTreeSet::new();
        collect_document_chars(&parsed.document, &mut used);
        let prepared = face.prepare(&used).unwrap();
        let fonts = FontSet {
            faces: vec![(face, prepared)],
            mono: None,
        };
        let images = preload_images(&parsed.document, None);
        let mut layout = PdfLayout::new(&fonts, &images);
        let Block::Heading { level, inlines, .. } = &parsed.document.blocks[0] else {
            panic!("expected a heading");
        };
        let lines = layout.heading_lines(*level, inlines, CONTENT_W);
        let first = first_lines_height(&lines, 1);
        // Enough room for `ensure(gap + line)` but not for `draw_lines`'s
        // `line + 0.5` pad: the heading is flushed to the next page.
        layout.has_page_content = true;
        layout.y = MARGIN_BOTTOM + heading_gap(*level) + first + 0.25;
        layout.blocks(&parsed.document.blocks, MARGIN_X);
        let (pages, anchors) = layout.finish();
        assert!(pages.len() >= 2);
        assert_eq!(
            anchors["anchor-window"].0, 1,
            "the heading anchor must follow the flushed heading"
        );
    }

    #[test]
    fn obsidian_embed_width_and_internal_wiki_link_reach_pdf() {
        let base = tempfile::tempdir().unwrap();
        image::RgbaImage::from_pixel(40, 20, image::Rgba([100, 129, 38, 255]))
            .save(base.path().join("asset.png"))
            .unwrap();
        let markdown = "![[asset.png|240px]]\n\n## Section\n\n[[#section]]\n";
        let parsed = parse_document_with_metadata(markdown);
        assert!(matches!(
            &parsed.document.blocks[0],
            Block::Paragraph(inlines)
                if matches!(inlines.as_slice(), [Inline::Image { url, width: Some(240.), .. }] if url == "asset.png")
        ));
        let images = preload_images(&parsed.document, Some(base.path()));
        let face = FontFace::discover().unwrap();
        let font = face.prepare(&"Section".chars().collect()).unwrap();
        let fonts = FontSet {
            faces: vec![(face, font)],
            mono: None,
        };
        let mut layout = PdfLayout::new(&fonts, &images);
        layout.blocks(&parsed.document.blocks, MARGIN_X);
        let (mut pages, _) = layout.finish();
        let painted = pages.remove(0).content.finish();
        // 240 CSS pixels are 180 pt; the 2:1 asset is 90 pt high.
        assert!(
            painted.starts_with(b"q\n180 0 0 90 "),
            "{:?}",
            &painted[..80.min(painted.len())]
        );
        let bytes = render(&parsed.document, &parsed.front_matter, Some(base.path())).unwrap();
        assert!(bytes.windows(5).any(|window| window == b"/GoTo"));
    }

    #[test]
    fn pdf_has_pages_unicode_text_media_links_and_tables() {
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/rendering/fixtures");
        let markdown = acceptance_fixture();
        let parsed = parse_document_with_metadata(&markdown);
        let bytes =
            render(&parsed.document, &parsed.front_matter, Some(&base)).expect("PDF render");
        let path =
            std::env::temp_dir().join(format!("inkling-render-test-{}.pdf", std::process::id()));
        fs::write(&path, &bytes).unwrap();
        assert!(bytes.starts_with(b"%PDF-"));
        assert!(bytes.windows(10).any(|w| w == b"/ToUnicode"));
        assert!(
            bytes.windows(10).any(|w| w == b"/FontFile2")
                || bytes.windows(10).any(|w| w == b"/FontFile3")
        );
        assert!(bytes.windows(8).any(|w| w == b"/XObject"));
        assert!(bytes.windows(4).any(|w| w == b"/URI"));
        assert!(bytes.windows(5).any(|w| w == b"/Link"));
        assert!(
            bytes.windows(5).any(|w| w == b"/GoTo"),
            "missing internal link action"
        );
        let page_count = bytes.windows(9).filter(|w| *w == b"/MediaBox").count();
        assert!(
            page_count >= 2,
            "expected pagination, got {page_count} pages"
        );

        if let Some(output) = pdftotext(&path, &[]) {
            let text = String::from_utf8_lossy(&output.stdout);
            assert!(text.contains("Inkling"));
            assert!(text.contains("selectable"));
            assert!(text.contains('中'));
            assert!(text.contains("Table check"));
            assert!(text.contains("image"));
        }
        if let Ok(output) = std::process::Command::new("pdfimages")
            .arg("-list")
            .arg(&path)
            .output()
            && output.status.success()
        {
            let list = String::from_utf8_lossy(&output.stdout);
            assert!(
                list.contains("image"),
                "pdfimages did not list images:\n{list}"
            );
        }
        let _ = fs::remove_file(path);
    }
    #[test]
    fn pdf_keeps_bold_italic_and_inline_math_as_native_content() {
        let parsed =
            parse_document_with_metadata("# Style\n\n**bold** and *italic* plus $x^2$ end.");
        let bytes = render(&parsed.document, &parsed.front_matter, None).unwrap();
        assert!(
            bytes.windows(4).any(|w| w == b"2 Tr"),
            "missing synthetic bold"
        );
        assert!(
            bytes.windows(4).any(|w| w == b"0.18"),
            "missing synthetic italic shear"
        );
        // Inline math is rendered through RaTeX and embedded as an image.
        let path = std::env::temp_dir().join(format!(
            "inkling-inline-math-test-{}.pdf",
            std::process::id()
        ));
        fs::write(&path, &bytes).unwrap();
        if let Ok(output) = std::process::Command::new("pdfimages")
            .arg("-list")
            .arg(&path)
            .output()
            && output.status.success()
        {
            let list = String::from_utf8_lossy(&output.stdout);
            assert!(
                list.lines()
                    .filter(|line| line.split_whitespace().nth(2) == Some("image"))
                    .count()
                    >= 1,
                "inline math image missing:\n{list}"
            );
        }
        let _ = fs::remove_file(path);
    }

    #[test]
    fn pdf_strike_uses_one_muted_rule_and_inherits_text_style() {
        let parsed = parse_document_with_metadata("~~plain~~ and ~~**bold**~~");
        let bytes = render(&parsed.document, &parsed.front_matter, None).unwrap();
        assert!(
            bytes.windows(6).any(|window| window == b"0.75 w"),
            "exported strike rule should be one CSS pixel thick"
        );
        assert!(
            bytes
                .windows(19)
                .any(|window| window == b"0.42 0.416 0.392 RG"),
            "strike rule should use the muted marker color"
        );
        // The strike line is separate from text: normal strike text inherits
        // the document fill, and the nested bold run keeps synthetic bold.
        assert!(
            bytes
                .windows(17)
                .any(|window| window == b"0.16 0.15 0.14 rg")
        );
        assert!(bytes.windows(4).any(|window| window == b"2 Tr"));
    }

    #[test]
    fn unicode_heading_anchor_gets_a_goto_annotation() {
        let parsed = parse_document_with_metadata("# 概览\n\n[回到概览](#%E6%A6%82%E8%A7%88)");
        let bytes = render(&parsed.document, &parsed.front_matter, None).unwrap();
        assert!(bytes.windows(5).any(|w| w == b"/GoTo"));
    }

    #[test]
    fn anchor_in_a_block_figure_paragraph_keeps_its_link_target() {
        // The paragraph is painted as a block figure, not through the inline
        // token flow, so the anchor must still be recorded for `[back](#fig)`.
        let parsed = parse_document_with_metadata(
            "<a id=\"fig\"></a>![diagram](missing-diagram.png)\n\n[back](#fig)\n",
        );
        let bytes = render(&parsed.document, &parsed.front_matter, None).unwrap();
        assert!(
            bytes.windows(5).any(|window| window == b"/GoTo"),
            "an anchor in a block-media paragraph must resolve internal links"
        );
    }

    #[test]
    fn block_figure_anchor_records_the_top_not_the_painted_bottom() {
        // Both the drawn-image path and the code fallback paint a block figure
        // below `self.y`. Recording the post-paint `y` would place the GoTo
        // destination under the image, so `[back](#fig)` would show the gap
        // instead of the figure. The anchor must stay at the figure's top.
        let image = Inline::Image {
            url: "diagram.png".into(),
            title: String::new(),
            alt: "diagram".into(),
            width: None,
            source_id: None,
        };
        let document = |image: Inline| Document {
            title: None,
            blocks: vec![Block::Paragraph(vec![Inline::Anchor("fig".into()), image])],
        };
        let face = FontFace::discover().unwrap();
        let font = face.prepare(&"diagram".chars().collect()).unwrap();
        let fonts = FontSet {
            faces: vec![(face, font)],
            mono: None,
        };

        for (label, images, document) in [
            (
                "drawn image",
                images_with_raster(&[("diagram.png", 400, 200)]),
                document(image.clone()),
            ),
            ("code fallback", images_with_raster(&[]), document(image)),
        ] {
            let mut layout = PdfLayout::new(&fonts, &images);
            layout.blocks(&document.blocks, MARGIN_X);
            let (_pages, anchors) = layout.finish();
            let (page, y) = anchors["fig"];
            assert_eq!(page, 0, "{label}: figure starts on the first page");
            assert!(
                (y - (PAGE_H - MARGIN_TOP)).abs() < 0.5,
                "{label}: anchor y {y} must sit at the figure top {}",
                PAGE_H - MARGIN_TOP
            );
        }
    }

    #[test]
    fn unresolved_internal_anchor_leaves_no_dangling_annotation() {
        let parsed = parse_document_with_metadata("[missing](#no-such-anchor)");
        let bytes = render(&parsed.document, &parsed.front_matter, None).unwrap();
        assert!(
            !bytes.windows(7).any(|window| window == b"/Annots"),
            "an unresolved internal anchor must not produce an /Annots entry"
        );
        assert!(
            !bytes.windows(6).any(|window| window == b"/GoTo"),
            "an unresolved internal anchor must not produce a GoTo action"
        );
    }

    #[test]
    fn pdf_list_and_footnote_markers_share_the_body_baseline() {
        let markdown = "- Parent item\n  - Nested item\n- [x] Checked item\n\nReference[^1].\n\n[^1]: Note body.\n";
        let parsed = parse_document_with_metadata(markdown);
        let bytes = render(&parsed.document, &parsed.front_matter, None).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("markers.pdf");
        fs::write(&path, bytes).unwrap();
        let Some(output) = pdftotext(&path, &["-layout"]) else {
            return;
        };
        let text = String::from_utf8(output.stdout).unwrap();
        for (marker, body) in [
            ('•', "Parent item"),
            ('•', "Nested item"),
            ('☑', "Checked item"),
            ('1', "Note body."),
        ] {
            if marker == '☑' && !text.contains(marker) {
                // Some local base fonts do not have the checkbox. The marker's
                // text is restored by ActualText when the viewer supports it.
                continue;
            }
            assert!(
                text.lines()
                    .any(|line| line.contains(marker) && line.contains(body)),
                "{text}"
            );
        }
    }

    #[test]
    fn pdf_numbers_named_footnotes_in_document_order() {
        let markdown = "Reference[^note].\n\n[^other]: Other body.\n\n[^note]: Note body.\n";
        let parsed = parse_document_with_metadata(markdown);
        let bytes = render(&parsed.document, &parsed.front_matter, None).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("named-footnotes.pdf");
        fs::write(&path, bytes).unwrap();
        let Some(output) = pdftotext(&path, &["-layout"]) else {
            return;
        };
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains("[1]"), "{text}");
        assert!(text.contains("1.") && text.contains("Note body."), "{text}");
        assert!(
            text.contains("2.") && text.contains("Other body."),
            "{text}"
        );
        assert!(
            !text.contains("[note]") && !text.contains("[other]"),
            "{text}"
        );
    }

    #[test]
    fn pdf_mixed_case_footnote_labels_share_numbering_and_anchors() {
        let markdown = "A[^note] and B[^Other].\n\n[^Note]: Note body.\n\n[^other]: Other body.\n";
        let parsed = parse_document_with_metadata(markdown);
        let bytes = render(&parsed.document, &parsed.front_matter, None).unwrap();
        assert!(
            bytes.windows(5).any(|window| window == b"/GoTo"),
            "mixed-case footnote anchors must resolve to an internal destination"
        );
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("mixed-case-footnotes.pdf");
        fs::write(&path, bytes).unwrap();
        let Some(output) = pdftotext(&path, &["-layout"]) else {
            return;
        };
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains("[1]") && text.contains("[2]"), "{text}");
        assert!(text.contains("1.") && text.contains("Note body."), "{text}");
        assert!(
            text.contains("2.") && text.contains("Other body."),
            "{text}"
        );
    }

    #[test]
    fn pdf_keeps_headings_and_repeats_table_headers_on_continuation_pages() {
        let mut markdown =
            "# Results\n\n| Sample identifier | Status |\n| --- | --- |\n".to_owned();
        for row in 0..100 {
            markdown.push_str(&format!("| Sample {row:03} | Complete |\n"));
        }
        let parsed = parse_document_with_metadata(&markdown);
        let face = FontFace::discover().unwrap();
        let mut used = BTreeSet::new();
        collect_document_chars(&parsed.document, &mut used);
        let prepared = face.prepare(&used).unwrap();
        let fonts = FontSet {
            faces: vec![(face, prepared)],
            mono: None,
        };
        let images = preload_images(&parsed.document, None);
        let mut layout = PdfLayout::new(&fonts, &images);
        // Leave enough room for the heading by itself but not the header and
        // first table row. The heading anchor must follow the group.
        layout.has_page_content = true;
        layout.y = MARGIN_BOTTOM + 70.0;
        layout.blocks(&parsed.document.blocks, MARGIN_X);
        let (pages, anchors) = layout.finish();
        assert_eq!(anchors["results"].0, 1);
        assert!(pages.len() > 2);
        for page in pages.into_iter().skip(1) {
            let contents = page.content.finish();
            let contents = std::str::from_utf8(&contents).unwrap();
            assert!(
                contents.contains("0.93 0.91 0.88 rg"),
                "missing header on table continuation"
            );
        }
    }

    #[test]
    fn pdf_preserves_the_unicode_of_a_rasterized_emoji() {
        let face = FontFace::discover().unwrap();
        let font = face.prepare(&BTreeSet::from(['?'])).unwrap();
        let fonts = FontSet {
            faces: vec![(face, font)],
            mono: None,
        };
        let parsed = parse_document_with_metadata("🙂️");
        let mut images = preload_images(&parsed.document, None);
        let pixels = image::RgbaImage::from_pixel(12, 12, image::Rgba([210, 170, 30, 255]));
        images
            .data
            .push(compress_pdf_pixels(DynamicImage::ImageRgba8(pixels)).unwrap());
        images.emoji.insert(
            '🙂',
            Emoji {
                index: 0,
                advance: 1.0,
                width: 1.0,
                height: 1.0,
            },
        );
        let mut layout = PdfLayout::new(&fonts, &images);
        layout.blocks(&parsed.document.blocks, MARGIN_X);
        let (pages, _) = layout.finish();
        let contents = pages.into_iter().next().unwrap().content.finish();
        let contents = std::str::from_utf8(&contents).unwrap();
        assert!(contents.contains("/Im0 Do"));
        assert!(
            contents
                .to_ascii_uppercase()
                .contains("/ACTUALTEXT <FEFFD83DDE42FE0F>"),
            "{contents}"
        );
        assert!(
            contents.contains("3 Tr"),
            "selectable text should be invisible over the glyph"
        );
    }

    #[test]
    fn pdf_formulas_use_body_em_and_keep_their_source_placement() {
        let markdown = concat!(
            "Introductory prose.\n$y^2$\nFollowing prose.\n\n",
            "An inline $x^2$ stays in its sentence.\n\n",
            "$$\\frac{1+\\sqrt{5}}{2}$$\n\n",
            "```math\n\\sum_{n=1}^{\\infty} n^{-2}\n```\n"
        );
        let parsed = parse_document_with_metadata(markdown);
        let face = FontFace::discover().unwrap();
        let mut used = BTreeSet::new();
        collect_document_chars(&parsed.document, &mut used);
        let prepared = face.prepare(&used).unwrap();
        let fonts = FontSet {
            faces: vec![(face, prepared)],
            mono: None,
        };
        let images = preload_images(&parsed.document, None);
        let mut layout = PdfLayout::new(&fonts, &images);
        let Block::Paragraph(inlines) = &parsed.document.blocks[0] else {
            panic!("prose")
        };
        let source_lines = layout.paragraph_lines(inlines, CONTENT_W);
        assert_eq!(source_lines.len(), 3);
        assert!(matches!(
            source_lines[1].items.as_slice(),
            [PlacedItem::Image { .. }]
        ));
        assert!(!source_lines[1].centered);

        let Block::Paragraph(inlines) = &parsed.document.blocks[1] else {
            panic!("inline prose")
        };
        let inline_lines = layout.paragraph_lines(inlines, CONTENT_W);
        assert_eq!(inline_lines.len(), 1);
        assert!(matches!(
            inline_lines[0].items.as_slice(),
            [
                PlacedItem::Text { .. },
                PlacedItem::Image { .. },
                PlacedItem::Text { .. }
            ]
        ));

        let Block::Paragraph(inlines) = &parsed.document.blocks[2] else {
            panic!("display math")
        };
        let display_lines = layout.paragraph_lines(inlines, CONTENT_W);
        let [
            PlacedItem::Image {
                width,
                height,
                index,
                ..
            },
        ] = display_lines[0].items.as_slice()
        else {
            panic!("display image")
        };
        let logical = images.data[*index].logical_size.unwrap();
        assert!(
            (*width - logical.0 * BODY_SIZE / graphics::MATH_BASE_FONT_SIZE as f32).abs() < 0.01
        );
        assert!(
            (*height - logical.1 * BODY_SIZE / graphics::MATH_BASE_FONT_SIZE as f32).abs() < 0.01
        );
        assert!(display_lines[0].centered);
        let fence = layout.fenced_math_lines("\\sum_{n=1}^{\\infty} n^{-2}", CONTENT_W);
        assert!(fence[0].centered);
        let [PlacedItem::Image { height, index, .. }] = fence[0].items.as_slice() else {
            panic!("fenced math image");
        };
        let logical_height = images.data[*index].logical_size.unwrap().1;
        assert!(
            (*height - logical_height * BODY_SIZE / graphics::MATH_BASE_FONT_SIZE as f32).abs()
                < 0.01
        );

        layout.draw_lines(&display_lines, MARGIN_X, CONTENT_W, None, 0.0);
        let contents = layout.page.content.finish();
        let contents = std::str::from_utf8(&contents).unwrap();
        let operands = contents
            .lines()
            .find_map(|line| line.strip_suffix(" cm"))
            .unwrap();
        let x = operands
            .split_whitespace()
            .nth(4)
            .unwrap()
            .parse::<f32>()
            .unwrap();
        assert!((x + *width / 2.0 - PAGE_W / 2.0).abs() < 0.01);
    }

    #[test]
    fn pdf_always_expands_the_full_details_body() {
        let markdown = "<details>\n<summary>Collapsed summary</summary>\n\n#### Expanded body\n\nA sentence only visible inside the closed disclosure.\n\n</details>\n";
        let parsed = parse_document_with_metadata(markdown);
        let bytes = render(&parsed.document, &parsed.front_matter, None).expect("PDF render");
        assert!(bytes.starts_with(b"%PDF-"));
        let path = std::env::temp_dir().join(format!(
            "inkling-details-pdf-test-{}.pdf",
            std::process::id()
        ));
        fs::write(&path, &bytes).unwrap();
        if let Some(output) = pdftotext(&path, &[]) {
            let text = String::from_utf8_lossy(&output.stdout);
            assert!(text.contains("Collapsed summary"), "{text}");
            assert!(text.contains("Expanded body"), "{text}");
            assert!(
                text.contains("A sentence only visible inside the closed disclosure."),
                "closed disclosure body must still print: {text}"
            );
        }
        let _ = fs::remove_file(path);
    }

    #[test]
    fn indirect_refs_are_allocated_monotonically_and_uniquely() {
        let mut refs = RefAllocator::new();
        let ids: Vec<i32> = (0..4096).map(|_| refs.alloc().get()).collect();
        assert_eq!(ids[0], 1, "zero is reserved for the PDF free entry");
        assert!(
            ids.windows(2).all(|pair| pair[1] == pair[0] + 1),
            "allocator must be monotonic"
        );
        assert_eq!(
            ids.iter().copied().collect::<BTreeSet<_>>().len(),
            ids.len(),
            "allocator must never repeat an id"
        );
    }

    #[test]
    fn pdf_with_more_than_a_thousand_pages_finishes_with_unique_ids() {
        // Fixed per-kind id ranges used to collide once the page count reached
        // 1001 (`Ref(2000)` was both a content stream and a page object).
        let pages: Vec<Page> = (0..1001).map(|_| Page::default()).collect();
        let fonts = FontSet {
            faces: Vec::new(),
            mono: None,
        };
        let bytes = write_pdf(
            &fonts,
            indexed_images(&[]),
            pages,
            &BTreeMap::new(),
            "large document",
            &FrontMatter::default(),
        )
        .expect("PDF write");
        assert!(bytes.starts_with(b"%PDF-"));

        // Cross-reference tables and streams contain binary bytes; object
        // headers are still ASCII and survive a lossy decode.
        let text = String::from_utf8_lossy(&bytes);
        let mut ids = text
            .lines()
            .filter_map(|line| {
                let mut fields = line.split_whitespace();
                let id = fields.next()?.parse::<i32>().ok()?;
                (fields.next() == Some("0") && fields.next() == Some("obj")).then_some(id)
            })
            .collect::<Vec<_>>();
        // pdf-writer panics on duplicates before returning, but assert the
        // emitted object table independently as well.
        assert!(ids.len() >= 1002, "expected at least one object per page");
        ids.sort_unstable();
        let unique = ids.iter().copied().collect::<BTreeSet<_>>();
        assert_eq!(ids.len(), unique.len(), "object ids must be unique");
    }
}
