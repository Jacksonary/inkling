//! Shared media geometry for Reading, Rich previews, and exports.
//!
//! Reading and the native editor preview must agree on the box reserved for
//! block/inline media. The caps below were duplicated (and had started to
//! drift) between `reader.rs` and `editor/native_blocks.rs`.

use crate::editor::prose;
use crate::rendering::text_metrics;

/// RaTeX's logical bitmap em.
pub const MATH_EM: f32 = 32.;
pub const MATH_MAX_HEIGHT: f32 = 360.;
pub const MERMAID_MAX_HEIGHT: f32 = 960.;
pub const DIAGRAM_MAX_HEIGHT: f32 = 760.;
/// Inline math may use up to this many body ems of height.
pub const INLINE_MATH_HEIGHT_EM: f32 = 3.2;
/// Inline math may use this share of the writing column, with a floor.
pub const INLINE_MATH_WIDTH_SHARE: f32 = 0.78;
pub const INLINE_MATH_MIN_WIDTH: f32 = 80.;
/// Inline images with an explicit width, and width-less images, share these
/// height caps. Media on one flex row uses the tallest box.
pub const INLINE_IMAGE_MAX_HEIGHT: f32 = 160.;
pub const INLINE_IMAGE_WIDTHLESS_MAX_HEIGHT: f32 = 40.;
/// Block media leaves this much horizontal inset; the box never gets narrower
/// than the floor even in a very narrow pane.
pub const BLOCK_MEDIA_INSET: f32 = 64.;
pub const MIN_BLOCK_MEDIA_WIDTH: f32 = 120.;
/// Block media sit in a `my_2` wrapper; diagrams add `p_3` padding on top.
pub const MEDIA_BLOCK_MARGIN: f32 = 16.;
pub const MEDIA_DIAGRAM_PADDING: f32 = 24.;
/// Native preview cards add this padding around diagrams.
pub const PREVIEW_PADDING: f32 = 12.;
pub const MEDIA_CAPTION_FONT_SIZE: f32 = 12.;
/// Explicit caption line height. The caption div previously inherited the
/// reader's absolute line height (~2x the 12px font), while the estimate
/// charged a fixed 16.8px per line. Pinning the painted line height to the
/// estimate keeps multi-line captions and the virtual-list height in sync.
pub const MEDIA_CAPTION_LINE: f32 = 16.8;
pub const MEDIA_CAPTION_GAP: f32 = 4.;

pub fn block_media_width(content_width: f32) -> f32 {
    (content_width - BLOCK_MEDIA_INSET).max(MIN_BLOCK_MEDIA_WIDTH)
}

pub fn inline_media_width_limit(content_width: f32) -> f32 {
    (content_width * INLINE_MATH_WIDTH_SHARE).max(INLINE_MATH_MIN_WIDTH)
}

/// Fit a natural media box into a width/height cap without enlarging it.
pub fn fit_media_box(
    natural_width: f32,
    natural_height: f32,
    width_limit: f32,
    height_limit: f32,
) -> (f32, f32) {
    let natural_width = natural_width.max(1.);
    let natural_height = natural_height.max(1.);
    let scale = (width_limit.max(1.) / natural_width)
        .min(height_limit.max(1.) / natural_height)
        .clamp(0.01, 1.0);
    (
        (natural_width * scale).max(1.),
        (natural_height * scale).max(1.),
    )
}

pub fn block_image_size(
    natural_width: f32,
    natural_height: f32,
    requested_width: Option<f32>,
    available: f32,
) -> (f32, f32) {
    prose::block_image_size(natural_width, natural_height, requested_width, available)
}

/// Height charged by an image caption below its media box.
pub fn caption_height(caption: &str, width: f32) -> f32 {
    if caption.trim().is_empty() {
        return 0.;
    }
    MEDIA_CAPTION_GAP
        + text_metrics::wrapped_lines(caption, MEDIA_CAPTION_FONT_SIZE, width) * MEDIA_CAPTION_LINE
}

/// Media content width inside a table cell.
pub fn table_cell_content_width(column_width: f32) -> f32 {
    (column_width - 2. * prose::TABLE_CELL_X).max(1.)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_boxes_never_enlarge_and_keep_the_aspect_ratio() {
        let (width, height) = fit_media_box(200., 100., 100., 1_000.);
        assert_eq!((width, height), (100., 50.));
        let (width, height) = fit_media_box(100., 50., 1_000., 1_000.);
        assert_eq!((width, height), (100., 50.));
    }

    #[test]
    fn caption_height_grows_with_wrapped_lines() {
        let wide = caption_height("a short caption", 1_000.);
        let narrow = caption_height("a short caption", 20.);
        assert!(narrow > wide);
        assert_eq!(caption_height("   ", 100.), 0.);
    }
}
