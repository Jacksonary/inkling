use std::{
    fs::File,
    io::{self, Cursor, Read},
    path::{Path, PathBuf},
};

use image::{DynamicImage, ImageDecoder as _, ImageFormat, ImageReader, Limits};
use merman::{
    MermaidEngine, OperationControl, RenderOutput, RenderRequest, Renderer,
    SourcePresentationConfig, SvgRequest, svg::SvgRenderOptions,
};
use ratex_layout::{LayoutOptions, layout, to_display_list};
use ratex_parser::parse;
use ratex_svg::SvgOptions;

use super::{AssetFormat, AssetTheme, RenderAsset, diagram_theme};

const MAX_IMAGE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_SVG_BYTES: usize = 8 * 1024 * 1024;
const MAX_IMAGE_DIMENSION: u32 = 16_384;
const MAX_IMAGE_PIXELS: u64 = 40_000_000;
const MAX_NORMALIZED_PIXELS: u64 = 16_000_000;
const MAX_SVG_RASTER_DIMENSION: u32 = 4096;
const MAX_SVG_RASTER_PIXELS: u64 = 16_000_000;
const MAX_GENERATED_SVG_BYTES: usize = 32 * 1024 * 1024;
const MAX_RASTER_PNG_BYTES: usize = 64 * 1024 * 1024;
const MAX_DECODE_ALLOC: u64 = 256 * 1024 * 1024;
pub(super) const MATH_BASE_FONT_SIZE: f64 = 32.0;

pub(super) fn math_asset(source: &str, format: AssetFormat) -> io::Result<RenderAsset> {
    catch_render("math", || {
        let [svg] = math_svgs(source, [None])?;
        asset_from_svg(svg, format)
    })
}

pub(super) fn html_math_assets(source: &str) -> io::Result<(RenderAsset, RenderAsset)> {
    catch_render("math", || {
        // Set the default foreground before layout. TeX color commands can
        // still choose their own ink, including black.
        let [light, dark] = math_svgs(source, [None, Some([214, 209, 198])])?;
        Ok((
            asset_from_svg(light, AssetFormat::Svg)?,
            asset_from_svg(dark, AssetFormat::Svg)?,
        ))
    })
}

fn math_svgs<const N: usize>(source: &str, inks: [Option<[u8; 3]>; N]) -> io::Result<[String; N]> {
    let source = source.trim();
    if source.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            tr!("公式源码为空", "empty math source"),
        ));
    }
    if source.len() > 256 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            tr!(
                "公式源码超过 256 KiB 的渲染上限",
                "math source exceeds the 256 KiB render budget"
            ),
        ));
    }
    let nodes = parse(source).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            trf!(
                "公式格式有误：{error}",
                "Invalid formula: {error}",
                error = error
            ),
        )
    })?;
    Ok(inks.map(|ink| {
        let mut options = LayoutOptions::default();
        if let Some([red, green, blue]) = ink {
            options.color.r = f32::from(red) / 255.;
            options.color.g = f32::from(green) / 255.;
            options.color.b = f32::from(blue) / 255.;
        }
        let laid_out = layout(&nodes, &options);
        let display = to_display_list(&laid_out);
        ratex_svg::render_to_svg(
            &display,
            &SvgOptions {
                font_size: MATH_BASE_FONT_SIZE,
                padding: 6.0,
                embed_glyphs: true,
                ..Default::default()
            },
        )
    }))
}

#[cfg(test)]
fn mermaid_asset(source: &str, format: AssetFormat) -> io::Result<RenderAsset> {
    mermaid_asset_themed(source, format, AssetTheme::Light)
}

pub(super) fn mermaid_asset_themed(
    source: &str,
    format: AssetFormat,
    theme: AssetTheme,
) -> io::Result<RenderAsset> {
    catch_render("Mermaid", move || {
        mermaid_asset_inner(source, format, theme)
    })
}

fn mermaid_site_config(theme: AssetTheme) -> SourcePresentationConfig {
    use serde_json::{Map, Value};

    const FONT: &str =
        "-apple-system, BlinkMacSystemFont, Segoe UI, Noto Sans CJK SC, Noto Sans, sans-serif";
    let c = diagram_theme::colors(theme);
    let mut variables = Map::new();
    variables.insert("darkMode".into(), Value::Bool(theme == AssetTheme::Dark));
    variables.insert("background".into(), Value::String("transparent".into()));
    variables.insert("fontFamily".into(), Value::String(FONT.into()));
    variables.insert("fontSize".into(), Value::String("16px".into()));
    for (key, value) in [
        ("primaryColor", c.node),
        ("primaryTextColor", c.text),
        ("primaryBorderColor", c.border),
        ("secondaryColor", c.node_alt),
        ("secondaryTextColor", c.text),
        ("secondaryBorderColor", c.border),
        ("tertiaryColor", c.panel),
        ("tertiaryTextColor", c.text),
        ("tertiaryBorderColor", c.border),
        ("lineColor", c.line),
        ("textColor", c.text),
        ("mainBkg", c.node),
        ("nodeBorder", c.border),
        ("nodeTextColor", c.text),
        ("clusterBkg", c.node_alt),
        ("clusterBorder", c.border),
        ("titleColor", c.text),
        ("edgeLabelBackground", c.node_alt),
        ("labelTextColor", c.text),
        ("actorBkg", c.node),
        ("actorBorder", c.border),
        ("actorTextColor", c.text),
        ("actorLineColor", c.line),
        ("signalColor", c.line),
        ("signalTextColor", c.text),
        ("labelBoxBkgColor", c.node_alt),
        ("labelBoxBorderColor", c.border),
        ("loopTextColor", c.text),
        ("noteBkgColor", c.node_alt),
        ("noteBorderColor", c.border),
        ("noteTextColor", c.text),
        ("activationBkgColor", c.node_alt),
        ("activationBorderColor", c.border),
        ("sequenceNumberColor", c.text),
    ] {
        variables.insert(key.into(), Value::String(value.into()));
    }
    let mut root = Map::new();
    root.insert("theme".into(), Value::String("base".into()));
    root.insert("securityLevel".into(), Value::String("strict".into()));
    root.insert("htmlLabels".into(), Value::Bool(false));
    root.insert("fontFamily".into(), Value::String(FONT.into()));
    root.insert("themeVariables".into(), Value::Object(variables));
    SourcePresentationConfig::from_value(Value::Object(root))
}

fn mermaid_asset_inner(
    source: &str,
    format: AssetFormat,
    theme: AssetTheme,
) -> io::Result<RenderAsset> {
    let source = source.trim();
    if source.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty Mermaid source",
        ));
    }
    if source.len() > 512 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Mermaid source exceeds the 512 KiB render budget",
        ));
    }
    let source = with_native_svg_labels(source);
    let renderer = Renderer::new().with_presentation_engine(
        MermaidEngine::new().with_site_config(mermaid_site_config(theme)),
    );
    let output = renderer
        .render(RenderRequest::svg(
            &source,
            OperationControl::new(),
            SvgRequest {
                options: SvgRenderOptions {
                    diagram_id: Some("merman".to_string()),
                    viewbox_padding: 8.0,
                },
                ..Default::default()
            },
        ))
        .map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                trf!(
                    "Mermaid 渲染失败：{error}",
                    "Mermaid rendering failed: {error}",
                    error = error
                ),
            )
        })?;
    let RenderOutput::Svg(Some(svg)) = output else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            tr!(
                "Mermaid 源码未能生成图表",
                "Mermaid source did not produce a diagram"
            ),
        ));
    };
    ensure_offline_svg(svg.svg())?;
    asset_from_svg(svg.svg().to_string(), format)
}

/// Merman's browser compatibility default wraps labels in `foreignObject`,
/// which native SVG rasterizers ignore. Ask for plain SVG text instead unless
/// the diagram already chooses its own `htmlLabels` setting. A leading YAML
/// front matter block keeps its required first-line position.
fn with_native_svg_labels(source: &str) -> String {
    if source.to_ascii_lowercase().contains("htmllabels") {
        return source.to_string();
    }
    let directive = "%%{init: {\"htmlLabels\": false}}%%\n";
    let offset = if source.starts_with("---") {
        let mut lines = source.split_inclusive('\n');
        let front = lines.next().unwrap_or_default();
        if front.trim_end_matches('\r').trim_end() == "---" {
            let mut offset = front.len();
            let mut closed = false;
            for line in lines {
                offset += line.len();
                if line.trim_end_matches('\r').trim_end() == "---" {
                    closed = true;
                    break;
                }
            }
            if closed { offset } else { 0 }
        } else {
            0
        }
    } else {
        0
    };
    let mut out = String::with_capacity(source.len() + directive.len());
    out.push_str(&source[..offset]);
    out.push_str(directive);
    out.push_str(&source[offset..]);
    out
}

/// Resolve and normalize one local image for the native bitmap and PDF paths.
///
/// The import UI accepts more formats than GPUI's `RenderImage` constructor can
/// decode directly. This function is the single normalization boundary: PNG and
/// JPEG retain their original bytes, while GIF, WebP, BMP, TIFF, ICO, and SVG
/// are converted to bounded PNG. No remote URL is ever opened.
pub(super) fn image_asset(source: &str, base_dir: Option<&Path>) -> io::Result<RenderAsset> {
    catch_render("image", || image_asset_inner(source, base_dir))
}

fn asset_library_error(kind: io::ErrorKind, error: impl std::fmt::Display) -> io::Error {
    eprintln!("asset render failed: {error}");
    io::Error::new(
        kind,
        tr!(
            "无法处理图片或图表",
            "Could not process the image or diagram"
        ),
    )
}

fn image_asset_inner(source: &str, base_dir: Option<&Path>) -> io::Result<RenderAsset> {
    let path = local_image_path(source, base_dir)?;
    let metadata = std::fs::metadata(&path)?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            tr!("图片源不是普通文件", "image source is not a regular file"),
        ));
    }
    if metadata.len() > MAX_IMAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            tr!(
                "图片超过 128 MiB，无法加载",
                "The image exceeds 128 MiB and cannot be loaded"
            ),
        ));
    }
    let mut bytes = Vec::with_capacity(metadata.len().min(1024 * 1024) as usize);
    File::open(&path)?
        .take(MAX_IMAGE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_IMAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            tr!(
                "图片超过 128 MiB 的渲染上限",
                "image exceeds the 128 MiB render budget"
            ),
        ));
    }

    if looks_like_svg(&bytes) {
        if bytes.len() > MAX_SVG_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                tr!(
                    "SVG 超过 8 MiB 的渲染上限",
                    "SVG exceeds the 8 MiB render budget"
                ),
            ));
        }
        let svg = std::str::from_utf8(&bytes).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                tr!("SVG 源码不是 UTF-8", "SVG source is not UTF-8"),
            )
        })?;
        validate_local_svg(svg)?;
        return rasterize_svg(svg);
    }

    normalize_raster(bytes)
}

fn normalize_raster(bytes: Vec<u8>) -> io::Result<RenderAsset> {
    let mut reader = ImageReader::new(Cursor::new(bytes.as_slice()))
        .with_guessed_format()
        .map_err(|error| asset_library_error(io::ErrorKind::InvalidData, error))?;
    reader.limits(decode_limits());
    let format = reader.format().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            tr!("无法识别图片格式", "image format could not be identified"),
        )
    })?;
    let mut decoder = reader
        .into_decoder()
        .map_err(|error| asset_library_error(io::ErrorKind::InvalidData, error))?;
    let (width, height) = decoder.dimensions();
    validate_dimensions(width, height)?;
    let orientation = decoder
        .orientation()
        .map_err(|error| asset_library_error(io::ErrorKind::InvalidData, error))?;

    if matches!(format, ImageFormat::Png | ImageFormat::Jpeg) {
        drop(decoder);
        // The bytes stay untouched so downstream decoders apply the EXIF
        // orientation themselves. Report the dimensions after that rotation:
        // callers derive the logical/Pdf box and the Reader's pixel scale from
        // these values, and a Rotate90/270 swaps the axes.
        let (width, height) = oriented_dimensions(width, height, orientation);
        return Ok(RenderAsset {
            bytes,
            mime: if matches!(format, ImageFormat::Png) {
                "image/png"
            } else {
                "image/jpeg"
            },
            pixel_scale: 1.0,
            width,
            height,
        });
    }

    let mut decoded = DynamicImage::from_decoder(decoder)
        .map_err(|error| asset_library_error(io::ErrorKind::InvalidData, error))?;
    decoded.apply_orientation(orientation);
    let decoded = super::image_decode::bound_image_pixels(decoded, MAX_NORMALIZED_PIXELS);
    let (width, height) = (decoded.width(), decoded.height());
    let mut png = Cursor::new(Vec::new());
    decoded
        .write_to(&mut png, ImageFormat::Png)
        .map_err(|error| asset_library_error(io::ErrorKind::InvalidData, error))?;
    let bytes = png.into_inner();
    if bytes.len() as u64 > MAX_IMAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            tr!(
                "转换后的图片超过 128 MiB 的渲染上限",
                "normalized image exceeds the 128 MiB render budget"
            ),
        ));
    }
    Ok(RenderAsset {
        bytes,
        mime: "image/png",
        pixel_scale: 1.0,
        width,
        height,
    })
}

/// Dimensions after applying an EXIF orientation. Rotations by 90 or 270
/// degrees (including their flipped variants) exchange the axes.
fn oriented_dimensions(
    width: u32,
    height: u32,
    orientation: image::metadata::Orientation,
) -> (u32, u32) {
    use image::metadata::Orientation;
    if matches!(
        orientation,
        Orientation::Rotate90
            | Orientation::Rotate270
            | Orientation::Rotate90FlipH
            | Orientation::Rotate270FlipH
    ) {
        (height, width)
    } else {
        (width, height)
    }
}

/// Normalize bytes obtained from a file or an explicitly requested HTTPS image.
/// The same byte, SVG safety, dimension, and decode limits apply to both.
pub(super) fn image_asset_from_bytes(bytes: Vec<u8>) -> io::Result<RenderAsset> {
    catch_render("image", move || {
        if bytes.len() as u64 > MAX_IMAGE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                tr!(
                    "图片超过 128 MiB 的渲染上限",
                    "image exceeds the 128 MiB render budget"
                ),
            ));
        }
        if looks_like_svg(&bytes) {
            if bytes.len() > MAX_SVG_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    tr!(
                        "SVG 超过 8 MiB 的渲染上限",
                        "SVG exceeds the 8 MiB render budget"
                    ),
                ));
            }
            let svg = std::str::from_utf8(&bytes).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    tr!("SVG 源码不是 UTF-8", "SVG source is not UTF-8"),
                )
            })?;
            validate_local_svg(svg)?;
            return rasterize_svg(svg);
        }
        normalize_raster(bytes)
    })
}

pub(crate) fn local_image_path(source: &str, base_dir: Option<&Path>) -> io::Result<PathBuf> {
    let source = source.trim();
    if source.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            tr!("图片路径为空", "empty image path"),
        ));
    }
    if source.contains(':') && !(cfg!(windows) && windows_drive(source)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            tr!(
                "已禁用远程和 URL 图片源",
                "remote and URL image sources are disabled"
            ),
        ));
    }
    let source = source.split(['#', '?']).next().unwrap_or(source).trim();
    if source.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            tr!("图片路径为空", "empty image path"),
        ));
    }
    let decoded = percent_decode_path(source)?;
    if network_image_path(&decoded) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            tr!(
                "已禁用远程和 URL 图片源",
                "remote and URL image sources are disabled"
            ),
        ));
    }
    let path = PathBuf::from(decoded);
    if let Some(relative) = miaoyan_image_path(&path) {
        let base = base_dir.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                tr!("图片需要位于笔记文件夹中", "image requires a note folder"),
            )
        })?;
        let base = base.canonicalize()?;
        let target = base.join(relative).canonicalize()?;
        if !target.starts_with(&base) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                tr!(
                    "图片超出了笔记所在文件夹",
                    "note-relative image is outside its note folder"
                ),
            ));
        }
        return Ok(target);
    }
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(base_dir.unwrap_or_else(|| Path::new(".")).join(path))
    }
}

// `/i/` is MiaoYan's note-relative image namespace. Other absolute paths and
// ordinary relative references (including `../`) keep their filesystem meaning.
fn miaoyan_image_path(path: &Path) -> Option<&Path> {
    let relative = path.strip_prefix("/").ok()?;
    relative.starts_with("i").then_some(relative)
}

pub(super) fn is_miaoyan_image_source(source: &str) -> bool {
    let path = source.split(['#', '?']).next().unwrap_or_default().trim();
    miaoyan_image_path(Path::new(path)).is_some()
        || (path.contains('%')
            && percent_decode_path(path)
                .is_ok_and(|decoded| miaoyan_image_path(Path::new(&decoded)).is_some()))
}

pub(super) fn network_image_path(path: &str) -> bool {
    let mut bytes = path.bytes();
    matches!(bytes.next(), Some(b'/' | b'\\')) && matches!(bytes.next(), Some(b'/' | b'\\'))
}

pub(super) fn percent_decode_path(source: &str) -> io::Result<String> {
    if !source.contains('%') {
        return Ok(source.to_string());
    }
    let bytes = source.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = bytes.get(index + 1).and_then(|byte| hex(*byte));
            let low = bytes.get(index + 2).and_then(|byte| hex(*byte));
            let (Some(high), Some(low)) = (high, low) else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    tr!(
                        "图片路径包含无效的转义字符",
                        "image path contains an invalid percent escape"
                    ),
                ));
            };
            let value = high << 4 | low;
            if value == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    tr!("图片路径包含空字符", "image path contains a NUL byte"),
                ));
            }
            decoded.push(value);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            tr!("图片路径不是 UTF-8", "image path is not UTF-8"),
        )
    })
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn windows_drive(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

fn looks_like_svg(bytes: &[u8]) -> bool {
    let probe = &bytes[..bytes.len().min(8192)];
    let Ok(text) = std::str::from_utf8(probe) else {
        return false;
    };
    let text = text.trim_start_matches(['\u{feff}', ' ', '\t', '\r', '\n']);
    let lower = text.to_ascii_lowercase();
    text.starts_with("<svg")
        || ((text.starts_with("<?xml") || text.starts_with("<!--")) && lower.contains("<svg"))
}

fn validate_local_svg(svg: &str) -> io::Result<()> {
    let lower = svg.to_ascii_lowercase();
    for forbidden in ["<script", "<foreignobject", "<iframe", "<object", "<embed"] {
        if lower.contains(forbidden) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                trf!(
                    "已禁用不安全的 SVG 元素 {element}",
                    "Unsafe SVG element {element} is disabled",
                    element = forbidden
                ),
            ));
        }
    }
    for forbidden in ["javascript:", "vbscript:", "file:", "data:text/html"] {
        if lower.contains(forbidden) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                trf!(
                    "已禁用不安全的 SVG 链接协议 {scheme}",
                    "Unsafe SVG URL scheme {scheme} is disabled",
                    scheme = forbidden
                ),
            ));
        }
    }
    Ok(())
}

fn catch_render<T>(
    label: &str,
    render: impl FnOnce() -> io::Result<T> + std::panic::UnwindSafe,
) -> io::Result<T> {
    std::panic::catch_unwind(render).unwrap_or_else(|_| {
        Err(io::Error::other(trf!(
            "{label} 渲染器无法处理该内容",
            "{label} renderer rejected malformed input",
            label = label,
        )))
    })
}

pub(super) fn ensure_offline_svg(svg: &str) -> io::Result<()> {
    let lower = svg.to_ascii_lowercase();
    for forbidden in [
        "<script",
        "<iframe",
        "<object",
        "<embed",
        "javascript:",
        "vbscript:",
        "file:",
        "data:text/html",
        "@import",
    ] {
        if lower.contains(forbidden) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                trf!(
                    "生成的 SVG 包含不安全的元素或链接协议 {value}",
                    "The generated SVG contains an unsafe element or scheme {value}",
                    value = forbidden
                ),
            ));
        }
    }
    if has_event_handler_attribute(&lower) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            tr!(
                "生成的 SVG 包含事件处理属性",
                "generated SVG contains an event handler attribute"
            ),
        ));
    }
    for reference in [
        "href=\"http",
        "href='http",
        "href=\"//",
        "href='//",
        "xlink:href=\"http",
        "xlink:href='http",
        "xlink:href=\"//",
        "xlink:href='//",
        "src=\"http",
        "src='http",
        "src=\"//",
        "src='//",
        "url(http",
        "url('http",
        "url(\"http",
        "url(//",
    ] {
        if lower.contains(reference) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "generated SVG references a remote resource",
            ));
        }
    }
    Ok(())
}

fn has_event_handler_attribute(svg: &str) -> bool {
    let mut cursor = 0;
    while let Some(start) = svg[cursor..].find('<') {
        let start = cursor + start;
        let Some(end) = svg[start + 1..].find('>') else {
            break;
        };
        let tag = &svg[start + 1..start + 1 + end];
        let mut at = 0;
        let tag_bytes = tag.as_bytes();
        while at < tag_bytes.len() && !tag_bytes[at].is_ascii_whitespace() {
            at += 1;
        }
        while at < tag_bytes.len() {
            while at < tag_bytes.len()
                && (tag_bytes[at].is_ascii_whitespace() || tag_bytes[at] == b'/')
            {
                at += 1;
            }
            let name_start = at;
            while at < tag_bytes.len()
                && !tag_bytes[at].is_ascii_whitespace()
                && !matches!(tag_bytes[at], b'=' | b'/' | b'>')
            {
                at += 1;
            }
            let name = &tag[name_start..at];
            while at < tag_bytes.len() && tag_bytes[at].is_ascii_whitespace() {
                at += 1;
            }
            if name.len() > 2
                && name.as_bytes()[..2].eq_ignore_ascii_case(b"on")
                && name.as_bytes()[2].is_ascii_alphabetic()
                && name.as_bytes()[2..].iter().all(u8::is_ascii_alphabetic)
                && at < tag_bytes.len()
                && tag_bytes[at] == b'='
            {
                return true;
            }
            if at < tag_bytes.len() && tag_bytes[at] == b'=' {
                at += 1;
                while at < tag_bytes.len() && tag_bytes[at].is_ascii_whitespace() {
                    at += 1;
                }
                if at < tag_bytes.len() && matches!(tag_bytes[at], b'"' | b'\'') {
                    let quote = tag_bytes[at];
                    at += 1;
                    while at < tag_bytes.len() && tag_bytes[at] != quote {
                        at += 1;
                    }
                    at = (at + 1).min(tag_bytes.len());
                } else {
                    while at < tag_bytes.len() && !tag_bytes[at].is_ascii_whitespace() {
                        at += 1;
                    }
                }
            } else if name.is_empty() {
                at += 1;
            }
        }
        cursor = start + end + 2;
    }
    false
}

pub(super) fn asset_from_svg(svg: String, format: AssetFormat) -> io::Result<RenderAsset> {
    if svg.len() > MAX_GENERATED_SVG_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "generated SVG exceeds the 32 MiB render budget",
        ));
    }
    match format {
        AssetFormat::Svg => {
            let tree = parse_svg(&svg)?;
            let size = tree.size().to_int_size();
            Ok(RenderAsset {
                bytes: svg.into_bytes(),
                mime: "image/svg+xml",
                pixel_scale: 1.0,
                width: size.width().max(1),
                height: size.height().max(1),
            })
        }
        AssetFormat::Png => rasterize_svg(&svg),
    }
}

fn safe_svg_options() -> resvg::usvg::Options<'static> {
    let mut options = resvg::usvg::Options::default();
    options.fontdb_mut().load_system_fonts();
    // usvg would otherwise read arbitrary local files referenced from an SVG.
    // Keep data: images, but reject every string/file/URL href.
    options.image_href_resolver.resolve_string = Box::new(|_, _| None);
    options
}

fn parse_svg(svg: &str) -> io::Result<resvg::usvg::Tree> {
    resvg::usvg::Tree::from_str(svg, &safe_svg_options())
        .map_err(|error| asset_library_error(io::ErrorKind::InvalidData, error))
}

/// Raster dimensions and the one scale shared by both axes.
///
/// The pixmap has to use integer dimensions, so each axis rounds up
/// independently. Rendering with the pre-rounding `scale` on both axes keeps
/// the drawing itself undistorted and lets `pixel_scale` describe both logical
/// dimensions consistently; using one axis' post-rounding effective scale for
/// the other axis sheared wide/tall SVGs near the raster limits.
fn svg_raster_layout(natural_width: u32, natural_height: u32) -> (u32, u32, f32) {
    let preferred_scale = if natural_width > 2048 || natural_height > 2048 {
        1.0f32
    } else {
        2.0f32
    };
    let dimension_scale = (MAX_SVG_RASTER_DIMENSION as f32 / natural_width as f32)
        .min(MAX_SVG_RASTER_DIMENSION as f32 / natural_height as f32)
        .min(preferred_scale);
    let area_scale = (MAX_SVG_RASTER_PIXELS as f64
        / (u64::from(natural_width) * u64::from(natural_height)).max(1) as f64)
        .sqrt() as f32;
    let scale = preferred_scale.min(dimension_scale).min(area_scale);
    let width = ((natural_width as f32 * scale).ceil() as u32).clamp(1, MAX_SVG_RASTER_DIMENSION);
    let height = ((natural_height as f32 * scale).ceil() as u32).clamp(1, MAX_SVG_RASTER_DIMENSION);
    (width, height, scale)
}

fn rasterize_svg(svg: &str) -> io::Result<RenderAsset> {
    let tree = parse_svg(svg)?;
    let size = tree.size();
    if !size.width().is_finite() || !size.height().is_finite() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            tr!("SVG 图表的尺寸无效", "The SVG has invalid dimensions"),
        ));
    }
    let natural = size.to_int_size();
    let natural_width = natural.width().max(1);
    let natural_height = natural.height().max(1);
    let (width, height, scale) = svg_raster_layout(natural_width, natural_height);
    let mut pixmap = resvg::tiny_skia::Pixmap::new(width, height).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::OutOfMemory,
            tr!("无法分配 SVG 位图", "cannot allocate SVG raster"),
        )
    })?;
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    let bytes = pixmap
        .encode_png()
        .map_err(|error| asset_library_error(io::ErrorKind::Other, error))?;
    if bytes.len() > MAX_RASTER_PNG_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            tr!(
                "SVG 位图超过 64 MiB 的渲染上限",
                "SVG raster exceeds the 64 MiB render budget"
            ),
        ));
    }
    Ok(RenderAsset {
        bytes,
        mime: "image/png",
        pixel_scale: scale,
        width,
        height,
    })
}

fn validate_dimensions(width: u32, height: u32) -> io::Result<()> {
    if width == 0 || height == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            tr!("图片没有可显示的像素", "image has no drawable pixels"),
        ));
    }
    if width > MAX_IMAGE_DIMENSION || height > MAX_IMAGE_DIMENSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            trf!(
                "图片尺寸 {width}×{height} 超过 {limit}px 上限",
                "Image dimensions {width}×{height} exceed the {limit}px limit",
                width = width,
                height = height,
                limit = MAX_IMAGE_DIMENSION
            ),
        ));
    }
    if u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            tr!(
                "图片超过 4000 万像素的渲染上限",
                "image exceeds the 40 megapixel render budget"
            ),
        ));
    }
    Ok(())
}

fn decode_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIMENSION);
    limits.max_image_height = Some(MAX_IMAGE_DIMENSION);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    limits
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn representative_math_renders_svg_and_png() {
        let svg =
            math_asset(r"\frac{-b \pm \sqrt{b^2 - 4ac}}{2a}", AssetFormat::Svg).expect("math SVG");
        assert!(svg.bytes.starts_with(b"<svg"));
        assert!(svg.width > 0 && svg.height > 0);
        let png = math_asset(r"\sum_{i=0}^{n} i^2", AssetFormat::Png).expect("math PNG");
        assert_eq!(&png.bytes[..8], b"\x89PNG\r\n\x1a\n");
    }

    #[test]
    fn representative_mermaid_renders_svg_and_png() {
        let source = "flowchart TD\nA[Start] --> B{Wide?}\nB -->|yes| C[Ship 中文]";
        let svg = mermaid_asset(source, AssetFormat::Svg).expect("Mermaid SVG");
        assert!(svg.bytes.starts_with(b"<svg"));
        let png = mermaid_asset(source, AssetFormat::Png).expect("Mermaid PNG");
        assert_eq!(&png.bytes[..8], b"\x89PNG\r\n\x1a\n");
    }

    fn mermaid_cases() -> [(&'static str, &'static str); 14] {
        [
            (
                "class",
                "classDiagram\nclass Note {\n +String title\n +save()\n}\nNote <|-- Draft",
            ),
            (
                "state",
                "stateDiagram-v2\n[*] --> Draft\nDraft --> Saved\nSaved --> [*]",
            ),
            (
                "er",
                "erDiagram\nNOTE ||--o{ TAG : has\nNOTE { string title }",
            ),
            (
                "gantt",
                "gantt\n  title Offline schedule\n  dateFormat YYYY-MM-DD\n  section Render\n  Native :active, a1, 2026-01-01, 2d\n  PDF :a2, after a1, 3d",
            ),
            (
                "pie",
                "pie title Pets\n  \"Dogs\": 386\n  \"Cats\": 85\n  \"Rats\": 15",
            ),
            (
                "mindmap",
                "mindmap\n  root((mindmap))\n    Origins\n      Long history\n    Research\n      Effectiveness",
            ),
            (
                "gitGraph",
                "gitGraph\n  commit id: \"A\"\n  branch develop\n  checkout develop\n  commit id: \"B\"\n  checkout main\n  merge develop",
            ),
            (
                "timeline",
                "timeline\n  title Release history\n  2023 : Launch\n  2024 : Growth",
            ),
            (
                "quadrantChart",
                "quadrantChart\n  title Reach and engagement\n  x-axis Low --> High\n  y-axis Low --> High\n  quadrant-1 Expand\n  quadrant-2 Promote\n  quadrant-3 Re-evaluate\n  quadrant-4 Improve\n  Campaign A: [0.3, 0.6]",
            ),
            (
                "xychart",
                "xychart-beta\n  title Sales\n  x-axis [jan, feb, mar]\n  y-axis \"Revenue\" 0 --> 100\n  bar [20, 50, 80]\n  line [30, 60, 90]",
            ),
            (
                "journey",
                "journey\n  title My working day\n  section Work\n    Wake up: 5: Me\n    Write code: 4: Me",
            ),
            ("sankey", "sankey-beta\n\nSource,Target,10\nA,B,5"),
            (
                "block",
                "block-beta\n  columns 2\n  a[\"Start\"] b[\"Render\"]\n  a --> b",
            ),
            (
                "packet",
                "packet-beta\n  0-7: \"Source\"\n  8-15: \"Destination\"",
            ),
        ]
    }

    #[test]
    fn expanded_mermaid_families_render_offline() {
        let mut failures = Vec::new();
        for (name, source) in mermaid_cases() {
            match mermaid_asset(source, AssetFormat::Svg) {
                Ok(asset) => {
                    assert!(asset.bytes.starts_with(b"<svg"), "{name} SVG");
                    let svg = std::str::from_utf8(&asset.bytes).unwrap();
                    assert!(svg.contains("id=\"merman\""), "{name} has a stable SVG id");
                    assert!(!svg.contains("https://"), "{name} embeds a remote URL");
                    if svg.contains("foreignObject") {
                        assert!(
                            svg.contains("<switch>"),
                            "{name} needs native text fallback"
                        );
                    }
                    assert!(svg.contains("<text"), "{name} emits native SVG text");
                    let png = mermaid_asset(source, AssetFormat::Png)
                        .unwrap_or_else(|error| panic!("{name} Mermaid PNG failed: {error}"));
                    assert_eq!(&png.bytes[..8], b"\x89PNG\r\n\x1a\n", "{name}");
                }
                Err(error) => failures.push(format!("{name}: {error}")),
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("; "));
    }

    #[test]
    fn generated_svg_must_stay_offline_and_script_free() {
        assert!(
            ensure_offline_svg(
                "<svg xmlns=\"http://www.w3.org/2000/svg\"><rect width=\"2\" height=\"2\"/></svg>"
            )
            .is_ok()
        );
        for svg in [
            "<svg><image href=\"https://example.com/a.png\"/></svg>",
            "<svg><style>@import url(http://example.com/a.css)</style></svg>",
            "<svg><script>alert(1)</script></svg>",
            "<svg><rect style=\"fill:url(//example.com/a)\"/></svg>",
            "<svg><rect onload=\"alert(1)\"/></svg>",
        ] {
            assert!(ensure_offline_svg(svg).is_err(), "{svg}");
        }
        assert!(ensure_offline_svg("<svg><text>on=off</text></svg>").is_ok());
        assert!(ensure_offline_svg("<svg><text title=\"on=off\">ok</text></svg>").is_ok());
    }

    #[test]
    fn mermaid_label_default_preserves_front_matter_and_user_choice() {
        let with_front =
            with_native_svg_labels("---\nconfig:\n  theme: dark\n---\nmindmap\n  root((x))");
        assert!(with_front.starts_with("---\nconfig:\n  theme: dark\n---\n%%{init:"));
        let user_choice = "%%{init: {\"htmlLabels\": true}}%%\nmindmap\n  root((x))";
        assert_eq!(with_native_svg_labels(user_choice), user_choice);
        let plain = with_native_svg_labels("mindmap\n  root((x))");
        assert!(plain.starts_with("%%{init: {\"htmlLabels\": false}}%%\n"));
    }

    #[test]
    fn invalid_mermaid_source_is_rejected() {
        let error = mermaid_asset("not a diagram", AssetFormat::Svg).expect_err("bad Mermaid");
        assert!(error.to_string().contains("Mermaid"));
        let oversized = "x".repeat(512 * 1024 + 1);
        assert!(mermaid_asset(&oversized, AssetFormat::Svg).is_err());
    }

    #[test]
    fn normalizes_imported_raster_formats_to_png() {
        let dir = tempfile::tempdir().unwrap();
        let image = image::DynamicImage::ImageRgba8(image::RgbaImage::from_fn(5, 3, |x, y| {
            image::Rgba([x as u8 * 40, y as u8 * 70, 180, 255])
        }));
        for format in [
            image::ImageFormat::Bmp,
            image::ImageFormat::Gif,
            image::ImageFormat::WebP,
            image::ImageFormat::Tiff,
            image::ImageFormat::Ico,
        ] {
            let extension = format.extensions_str()[0];
            let path = dir.path().join(format!("sample.{extension}"));
            image
                .write_to(&mut std::fs::File::create(&path).unwrap(), format)
                .unwrap();
            let asset = image_asset(&format!("sample.{extension}"), Some(dir.path()))
                .unwrap_or_else(|error| panic!("{format:?}: {error}"));
            assert_eq!(asset.mime, "image/png", "{format:?}");
            assert_eq!(&asset.bytes[..8], b"\x89PNG\r\n\x1a\n", "{format:?}");
        }
    }

    #[test]
    fn raster_dimensions_follow_exif_orientation() {
        // EXIF orientation 6 rotates 40x20 by 90 degrees; the logical box the
        // renderers consume is 20x40 even though the JPEG bytes keep 40x20.
        let rotated = image_asset_from_bytes(jpeg_with_orientation(40, 20, 6)).unwrap();
        assert_eq!((rotated.width, rotated.height), (20, 40));
        let rotated = image_asset_from_bytes(jpeg_with_orientation(40, 20, 8)).unwrap();
        assert_eq!((rotated.width, rotated.height), (20, 40));
        // A 180-degree rotation keeps the axes.
        let upright = image_asset_from_bytes(jpeg_with_orientation(40, 20, 3)).unwrap();
        assert_eq!((upright.width, upright.height), (40, 20));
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
    fn svg_raster_size_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("huge.svg"),
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="100000" height="100000"><rect width="100000" height="100000" fill="#123456"/></svg>"##,
        )
        .unwrap();
        let asset = image_asset("huge.svg", Some(dir.path())).unwrap();
        assert!(asset.width <= MAX_SVG_RASTER_DIMENSION);
        assert!(asset.height <= MAX_SVG_RASTER_DIMENSION);
        assert!(u64::from(asset.width) * u64::from(asset.height) <= MAX_SVG_RASTER_PIXELS);
    }

    #[test]
    fn svg_raster_uses_one_scale_for_both_axes() {
        // Near the raster limits the two axes round up by different amounts.
        // The layout keeps one shared scale, so both logical dimensions stay
        // within one raster pixel of the natural size instead of one axis
        // borrowing the other axis' post-rounding effective scale.
        for (natural_width, natural_height) in [(10_000u32, 100u32), (9_001, 101), (5_000, 10)] {
            let (width, height, scale) = svg_raster_layout(natural_width, natural_height);
            assert!(scale.is_finite() && scale > 0.);
            assert_eq!(
                width,
                ((natural_width as f32 * scale).ceil() as u32).clamp(1, MAX_SVG_RASTER_DIMENSION)
            );
            assert_eq!(
                height,
                ((natural_height as f32 * scale).ceil() as u32).clamp(1, MAX_SVG_RASTER_DIMENSION)
            );
            let logical_width = width as f32 / scale;
            let logical_height = height as f32 / scale;
            assert!(
                logical_width >= natural_width as f32 - 0.01
                    && logical_width <= natural_width as f32 + 1.0 / scale + 0.01,
                "width {logical_width} must stay within one pixel of {natural_width} at {scale}"
            );
            assert!(
                logical_height >= natural_height as f32 - 0.01
                    && logical_height <= natural_height as f32 + 1.0 / scale + 0.01,
                "height {logical_height} must stay within one pixel of {natural_height} at {scale}"
            );
        }
    }

    #[test]
    fn svg_file_href_is_blocked_before_parsing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("absolute.svg"),
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><image href="/etc/passwd"/></svg>"#,
        )
        .unwrap();
        // usvg's default resolver can read local paths. The renderer replaces it
        // with a resolver that rejects every string href.
        let asset = image_asset("absolute.svg", Some(dir.path())).unwrap();
        assert_eq!(&asset.bytes[..8], b"\x89PNG\r\n\x1a\n");
    }

    #[test]
    fn rejects_remote_images() {
        assert!(image_asset("https://example.com/x.png", None).is_err());
    }

    #[test]
    fn rasterizes_safe_local_svg_and_blocks_external_hrefs() {
        let dir = tempfile::tempdir().unwrap();
        let safe = dir.path().join("safe.svg");
        std::fs::write(
            &safe,
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="32"><rect width="64" height="32" fill="#b44b35"/></svg>"##,
        )
        .unwrap();
        let asset = image_asset("safe.svg", Some(dir.path())).expect("safe SVG");
        assert_eq!(asset.mime, "image/png");
        assert_eq!(&asset.bytes[..8], b"\x89PNG\r\n\x1a\n");
        assert!(asset.width >= 64 && asset.height >= 32);

        let unsafe_svg = dir.path().join("unsafe.svg");
        std::fs::write(
            &unsafe_svg,
            r#"<svg xmlns="http://www.w3.org/2000/svg"><image href="file:///etc/passwd"/></svg>"#,
        )
        .unwrap();
        assert!(image_asset("unsafe.svg", Some(dir.path())).is_err());
    }

    #[test]
    fn decodes_percent_encoded_local_paths() {
        let dir = tempfile::tempdir().unwrap();
        let name = "local image.svg";
        std::fs::write(
            dir.path().join(name),
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><rect width="10" height="10"/></svg>"#,
        )
        .unwrap();
        assert!(image_asset("local%20image.svg", Some(dir.path())).is_ok());
    }

    #[test]
    fn root_relative_miaoyan_images_resolve_inside_the_note_folder() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("i")).unwrap();
        std::fs::write(
            dir.path().join("i/picture.png"),
            b"\x89PNG\r\n\x1a\nnot-a-real-image",
        )
        .unwrap();
        let path = local_image_path("/i/picture.png", Some(dir.path())).unwrap();
        assert_eq!(
            path,
            dir.path().join("i/picture.png").canonicalize().unwrap()
        );
    }

    #[test]
    fn miaoyan_images_cannot_fall_back_to_paths_outside_the_note_folder() {
        let root = tempfile::tempdir().unwrap();
        let notes = root.path().join("notes");
        let outside = root.path().join("outside.svg");
        std::fs::create_dir_all(notes.join("i")).unwrap();
        std::fs::write(
            &outside,
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="2" height="2"><rect width="2" height="2"/></svg>"#,
        )
        .unwrap();

        for source in ["/i/../../outside.svg", "/%69/%2E%2E/%2e%2e/outside.svg"] {
            assert!(image_asset(source, Some(&notes)).is_err(), "{source}");
        }
        assert_eq!(
            local_image_path("/i/missing.svg", Some(&notes))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        assert!(local_image_path("/i/outside.svg", None).is_err());
        assert!(image_asset("../outside.svg", Some(&notes)).is_ok());
        let absolute = outside.to_string_lossy().replace('\\', "/");
        assert!(image_asset(&absolute, Some(&notes)).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn miaoyan_images_follow_symlinks_only_within_the_note_folder() {
        let root = tempfile::tempdir().unwrap();
        let notes = root.path().join("notes");
        let images = notes.join("i");
        std::fs::create_dir_all(&images).unwrap();
        let inside = notes.join("inside.png");
        let outside = root.path().join("outside.png");
        std::fs::write(&inside, []).unwrap();
        std::fs::write(&outside, []).unwrap();
        std::os::unix::fs::symlink(&inside, images.join("in.png")).unwrap();
        std::os::unix::fs::symlink(&outside, images.join("out.png")).unwrap();

        assert_eq!(
            local_image_path("/i/in.png", Some(&notes)).unwrap(),
            inside.canonicalize().unwrap()
        );
        assert!(local_image_path("/i/out.png", Some(&notes)).is_err());
    }

    #[test]
    fn image_bytes_follow_the_same_safe_svg_boundary_as_local_files() {
        let png = {
            let image = image::RgbaImage::from_pixel(2, 2, image::Rgba([20, 140, 100, 255]));
            let mut out = Cursor::new(Vec::new());
            DynamicImage::ImageRgba8(image)
                .write_to(&mut out, ImageFormat::Png)
                .unwrap();
            out.into_inner()
        };
        let asset = image_asset_from_bytes(png).unwrap();
        assert_eq!((asset.width, asset.height), (2, 2));
        assert_eq!(asset.mime, "image/png");
        assert!(
            image_asset_from_bytes(
                br#"<svg xmlns="http://www.w3.org/2000/svg"><script>alert(1)</script></svg>"#
                    .to_vec()
            )
            .is_err()
        );
        let svg = image_asset_from_bytes(
            br##"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="5"><rect width="10" height="5" fill="#b44b35"/></svg>"##
                .to_vec(),
        )
        .unwrap();
        assert_eq!((svg.width, svg.height), (20, 10));
        assert_eq!(svg.pixel_scale, 2.0);
    }

    #[test]
    fn mermaid_theme_changes_native_svg_and_cache_identity() {
        let source = "flowchart LR\nA[Start] --> B[Finish]";
        let light = mermaid_asset_themed(source, AssetFormat::Svg, AssetTheme::Light).unwrap();
        let dark = mermaid_asset_themed(source, AssetFormat::Svg, AssetTheme::Dark).unwrap();
        assert_ne!(light.bytes, dark.bytes);
        let dark_text = std::str::from_utf8(&dark.bytes)
            .unwrap()
            .to_ascii_lowercase();
        assert!(dark_text.contains("#e8e2d8") || dark_text.contains("#343230"));
    }
}
