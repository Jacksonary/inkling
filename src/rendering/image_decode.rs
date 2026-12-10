//! Shared image decode normalization.
//!
//! Reading and the native editor both decode the PNG/JPEG produced by
//! [`super::render_asset`] into a GPUI `RenderImage`. Keeping the EXIF
//! orientation, pixel budget, and dark-theme math recolor in one place means
//! both views report the same logical media box.

use std::io::Cursor;

use image::{DynamicImage, ImageDecoder as _, ImageFormat, RgbaImage};

use super::RenderAsset;

/// A decoded RGBA raster plus the oriented source dimensions. Callers derive
/// the logical box from these and the asset's `pixel_scale`.
pub(crate) struct DecodedRgba {
    pub rgba: RgbaImage,
    /// Oriented source width, before any pixel-budget downscale.
    pub source_width: u32,
    /// Oriented source height, before any pixel-budget downscale.
    pub source_height: u32,
}

/// Pixels at or below this channel value are treated as black ink and
/// recolored to the document's body color in dark mode.
pub(crate) const MATH_INK_BLACK_MAX: u8 = 16;

/// Decode one normalized PNG/JPEG asset, apply EXIF orientation, bound the
/// raster to `max_pixels`, and optionally recolor black math ink.
pub(crate) fn decode_render_asset(
    asset: &RenderAsset,
    max_pixels: u64,
    math_ink: Option<[u8; 3]>,
) -> Result<DecodedRgba, String> {
    let format = image::guess_format(&asset.bytes).map_err(|error| error.to_string())?;
    if !matches!(format, ImageFormat::Png | ImageFormat::Jpeg) {
        return Err(format!("Unsupported media format: {format:?}"));
    }
    let mut decoder = image::ImageReader::with_format(Cursor::new(asset.bytes.as_slice()), format)
        .into_decoder()
        .map_err(|error| error.to_string())?;
    let orientation = decoder.orientation().map_err(|error| error.to_string())?;
    let mut decoded = DynamicImage::from_decoder(decoder).map_err(|error| error.to_string())?;
    decoded.apply_orientation(orientation);
    // Measure the scale against the oriented image. EXIF Rotate90/270 swaps
    // the axes, so the JPEG header width would otherwise misstate the ratio and
    // rescale the Reader media box.
    let source_width = decoded.width().max(1);
    let source_height = decoded.height().max(1);
    let decoded = bound_image_pixels(decoded, max_pixels);
    let mut rgba = decoded.into_rgba8();
    if let Some(ink) = math_ink {
        recolor_math_ink(&mut rgba, ink);
    }
    Ok(DecodedRgba {
        rgba,
        source_width,
        source_height,
    })
}

pub(crate) fn recolor_math_ink(rgba: &mut RgbaImage, ink: [u8; 3]) {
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

/// Downscale to at most `max_pixels` while preserving the aspect ratio.
pub(crate) fn bound_image_pixels(mut image: DynamicImage, max_pixels: u64) -> DynamicImage {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn png_asset(width: u32, height: u32, ink: [u8; 2]) -> RenderAsset {
        let mut bytes = Cursor::new(Vec::new());
        let image = RgbaImage::from_fn(width, height, |x, _| {
            if x == 0 {
                image::Rgba([ink[0], ink[0], ink[0], 255])
            } else {
                image::Rgba([200, 100, 50, 255])
            }
        });
        DynamicImage::ImageRgba8(image)
            .write_to(&mut bytes, ImageFormat::Png)
            .unwrap();
        RenderAsset {
            bytes: bytes.into_inner(),
            mime: "image/png",
            pixel_scale: 1.0,
            width,
            height,
        }
    }

    #[test]
    fn decodes_orientation_and_pixel_budget() {
        let asset = png_asset(8, 4, [0, 0]);
        let decoded = decode_render_asset(&asset, 8, None).expect("decode");
        assert_eq!(decoded.source_width, 8);
        assert_eq!(decoded.source_height, 4);
        assert!(u64::from(decoded.rgba.width()) * u64::from(decoded.rgba.height()) <= 8);
    }

    #[test]
    fn recolors_black_ink_only() {
        let asset = png_asset(2, 1, [0, 0]);
        let decoded = decode_render_asset(&asset, 100, Some([9, 8, 7])).expect("decode");
        assert_eq!(decoded.rgba.get_pixel(0, 0).0, [9, 8, 7, 255]);
        assert_eq!(decoded.rgba.get_pixel(1, 0).0, [200, 100, 50, 255]);
    }

    #[test]
    fn rejects_non_normalized_formats() {
        let asset = RenderAsset {
            bytes: b"GIF89a".to_vec(),
            mime: "image/gif",
            pixel_scale: 1.0,
            width: 1,
            height: 1,
        };
        assert!(decode_render_asset(&asset, 100, None).is_err());
    }
}
