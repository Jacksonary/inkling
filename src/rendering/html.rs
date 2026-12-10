use std::{cell::RefCell, collections::HashMap, fmt::Write as _, path::Path};

use base64::Engine as _;
use sha2::{Digest as _, Sha256};

use super::{
    AssetKind, Block, Document, FrontMatter, Inline, ListItem, RenderAsset, graphics,
    html_sanitize, remote_image_description, remote_image_omitted_label, syntax,
};

/// Total bytes of inline `data:` URIs in one exported document. Larger than
/// any single image's 128 MiB limit, but bounded so a document cannot make the
/// exporter allocate without limit. Repeated references are served from the
/// content-hash cache and do not charge the budget again.
const DATA_URI_BUDGET: usize = 64 * 1024 * 1024;

#[derive(Default)]
struct AssetBudget {
    encoded_bytes: usize,
    limit: usize,
    /// Content hash to the already-encoded `data:` URI. The same diagram or
    /// image referenced repeatedly is encoded once.
    uris: HashMap<[u8; 32], String>,
}

#[derive(Clone, Copy)]
struct Context<'a> {
    base: Option<&'a Path>,
    output_dir: Option<&'a Path>,
    assets: &'a RefCell<AssetBudget>,
    /// Document-order footnote numbers shared with Reading and PDF export.
    footnotes: &'a HashMap<String, usize>,
}

pub(super) fn render(
    document: &Document,
    metadata: &FrontMatter,
    base: Option<&Path>,
    output_dir: Option<&Path>,
) -> String {
    render_with_budget(document, metadata, base, output_dir, DATA_URI_BUDGET)
}

fn render_with_budget(
    document: &Document,
    metadata: &FrontMatter,
    base: Option<&Path>,
    output_dir: Option<&Path>,
    budget: usize,
) -> String {
    let assets = RefCell::new(AssetBudget {
        encoded_bytes: 0,
        limit: budget,
        uris: HashMap::new(),
    });
    let footnotes = super::footnotes::footnote_numbers(&document.blocks);
    let context = Context {
        base,
        output_dir,
        assets: &assets,
        footnotes: &footnotes,
    };
    let title = metadata
        .title()
        .or(document.title.as_deref())
        .unwrap_or(tr!("轻墨文档", "Inkling document"));
    let mut out = String::with_capacity(16 * 1024);
    out.push_str("<!doctype html>\n<html lang=\"");
    escape_attr(
        metadata
            .language()
            .filter(|language| {
                (2..=16).contains(&language.len())
                    && language
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-')
            })
            .unwrap_or("en"),
        &mut out,
    );
    out.push_str("\"><head><meta charset=\"utf-8\">");
    out.push_str("<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">");
    out.push_str("<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; img-src 'self' data: file:; style-src 'unsafe-inline'; font-src 'none'; media-src 'none'\">");
    if let Some(author) = metadata.author() {
        out.push_str("<meta name=\"author\" content=\"");
        escape_attr(author, &mut out);
        out.push_str("\">");
    }
    if let Some(date) = metadata.date() {
        out.push_str("<meta name=\"date\" content=\"");
        escape_attr(date, &mut out);
        out.push_str("\">");
    }
    if let Some(summary) = metadata.summary() {
        out.push_str("<meta name=\"description\" content=\"");
        escape_attr(summary, &mut out);
        out.push_str("\">");
    }
    if !metadata.tags().is_empty() {
        out.push_str("<meta name=\"keywords\" content=\"");
        escape_attr(&metadata.tags().join(", "), &mut out);
        out.push_str("\">");
    }
    out.push_str("<title>");
    escape_text(title, &mut out);
    out.push_str("</title><style>");
    out.push_str(CSS);
    out.push_str("</style></head><body><main class=\"document\">");
    for block in &document.blocks {
        render_block(block, context, &mut out);
    }
    out.push_str("</main></body></html>\n");
    out
}

const CSS: &str = include_str!("html.css");

fn render_block(block: &Block, context: Context<'_>, out: &mut String) {
    match block {
        Block::Heading {
            level, inlines, id, ..
        } => {
            let level = (*level).clamp(1, 6);
            out.push_str(&format!("<h{level} id=\""));
            escape_attr(id, out);
            out.push_str("\">");
            render_inlines(inlines, context, out);
            out.push_str(&format!("</h{level}>"));
        }
        Block::Paragraph(inlines) => {
            if inlines.len() == 1
                && let Inline::Math {
                    source,
                    display: true,
                } = &inlines[0]
            {
                render_media_image(source, super::AssetKind::Math, "math", context, out);
                return;
            }
            // A paragraph that is only an image is a block figure, matching
            // Reading's block media with an alt/title caption. Images inline
            // with prose stay inline (and keep their alt text only).
            if let [Inline::Image { alt, title, .. }] = inlines.as_slice() {
                out.push_str("<figure class=\"image-figure\">");
                render_inlines(inlines, context, out);
                let caption = if alt.trim().is_empty() {
                    title.trim()
                } else {
                    alt.trim()
                };
                if !caption.is_empty() {
                    out.push_str("<figcaption>");
                    escape_text(caption, out);
                    out.push_str("</figcaption>");
                }
                out.push_str("</figure>");
                return;
            }
            out.push_str("<p>");
            render_inlines(inlines, context, out);
            out.push_str("</p>");
        }
        Block::Code { language, text } => {
            let lang = language.as_deref().unwrap_or("");
            if let Some(kind) = AssetKind::from_fence(language.as_deref())
                && let Some(class) = kind.fence_language()
            {
                render_media_image(text, kind, class, context, out);
            } else {
                out.push_str("<pre><code");
                out.push_str(" class=\"hljs");
                if !lang.is_empty() {
                    out.push_str(" language-");
                    escape_attr(&language_class(lang), out);
                }
                out.push('"');
                out.push('>');
                render_highlighted_code(text, language.as_deref(), out);
                out.push_str("</code></pre>");
            }
        }
        Block::Quote { kind, blocks } => {
            out.push_str("<blockquote");
            if let Some(kind) = kind {
                out.push_str(" class=\"callout\" data-kind=\"");
                escape_attr(kind, out);
                out.push('"');
            }
            out.push('>');
            if let Some(kind) = kind {
                out.push_str("<strong>");
                escape_text(kind, out);
                out.push_str("</strong>");
            }
            for block in blocks {
                render_block(block, context, out);
            }
            out.push_str("</blockquote>");
        }
        Block::List {
            ordered,
            start,
            items,
        } => {
            if *ordered {
                if *start == 1 {
                    out.push_str("<ol>");
                } else {
                    out.push_str(&format!("<ol start=\"{}\">", *start));
                }
            } else {
                out.push_str("<ul>");
            }
            for item in items {
                render_list_item(item, context, out);
            }
            out.push_str(if *ordered { "</ol>" } else { "</ul>" });
        }
        Block::Table {
            alignments,
            headers,
            rows,
            column_widths,
            ..
        } => {
            let columns = headers.len().max(alignments.len());
            let widths = column_widths
                .as_deref()
                .filter(|widths| widths.iter().all(|width| width.is_finite() && *width > 0.))
                .map(|widths| &widths[..columns.min(widths.len())])
                .filter(|widths| !widths.is_empty());
            out.push_str("<div class=\"table-wrap");
            if let Some(widths) = widths.filter(|widths| widths.len() == columns) {
                let total: f32 = widths.iter().map(|width| width.clamp(24., 4096.)).sum();
                let _ = write!(out, " table-wrap-sized\" style=\"--table-width:{total}px");
            }
            out.push_str("\" tabindex=\"0\" role=\"group\" aria-label=\"");
            escape_attr(tr!("表格", "Table"), out);
            out.push_str("\"><table>");
            if let Some(widths) = widths {
                out.push_str("<colgroup>");
                for width in widths {
                    let width = width.clamp(24., 4096.);
                    let _ = write!(out, "<col style=\"width:{width}px\">");
                }
                if widths.len() < columns {
                    let _ = write!(out, "<col span=\"{}\">", columns - widths.len());
                }
                out.push_str("</colgroup>");
            }
            if !headers.is_empty() {
                out.push_str("<thead><tr>");
                for (index, cell) in headers.iter().enumerate() {
                    out.push_str("<th");
                    write_alignment(alignments.get(index), out);
                    out.push('>');
                    render_inlines(cell, context, out);
                    out.push_str("</th>");
                }
                out.push_str("</tr></thead>");
            }
            out.push_str("<tbody>");
            for row in rows {
                out.push_str("<tr>");
                for (index, cell) in row.iter().enumerate() {
                    out.push_str("<td");
                    write_alignment(alignments.get(index), out);
                    out.push('>');
                    render_inlines(cell, context, out);
                    out.push_str("</td>");
                }
                out.push_str("</tr>");
            }
            out.push_str("</tbody></table></div>");
        }
        Block::Rule => out.push_str("<hr>"),
        Block::Details {
            open,
            summary,
            blocks,
        } => {
            out.push_str("<details");
            if *open {
                out.push_str(" open");
            }
            out.push('>');
            out.push_str("<summary>");
            render_inlines(summary, context, out);
            out.push_str("</summary>");
            for block in blocks {
                render_block(block, context, out);
            }
            out.push_str("</details>");
        }
        Block::Footnote { label, blocks } => {
            out.push_str("<aside class=\"footnote\" id=\"");
            escape_attr(&footnote_id(label), out);
            out.push_str("\"><strong>");
            let number = context
                .footnotes
                .get(&label.to_lowercase())
                .copied()
                .unwrap_or(1);
            escape_text(&format!("{number}."), out);
            out.push_str("</strong> ");
            for block in blocks {
                render_block(block, context, out);
            }
            out.push_str("</aside>");
        }
    }
}

fn render_list_item(item: &ListItem, context: Context<'_>, out: &mut String) {
    if let Some(checked) = item.checked {
        let state = if checked {
            tr!("已完成", "Completed")
        } else {
            tr!("未完成", "Not completed")
        };
        out.push_str("<li class=\"task\"><span class=\"task-marker\" role=\"img\" aria-label=\"");
        escape_attr(state, out);
        out.push_str("\">");
        out.push_str(if checked { "☑" } else { "☐" });
        out.push_str("</span><div class=\"task-content\">");
    } else {
        out.push_str("<li>");
    }
    for block in &item.blocks {
        render_block(block, context, out);
    }
    if item.checked.is_some() {
        out.push_str("</div>");
    }
    out.push_str("</li>");
}

fn render_inlines(inlines: &[Inline], context: Context<'_>, out: &mut String) {
    for inline in inlines {
        match inline {
            Inline::Text(text) => escape_text(text, out),
            Inline::Code(text) => {
                out.push_str("<code>");
                escape_text(text, out);
                out.push_str("</code>");
            }
            Inline::Emphasis(children) => {
                out.push_str("<em>");
                render_inlines(children, context, out);
                out.push_str("</em>");
            }
            Inline::Strong(children) => {
                out.push_str("<strong>");
                render_inlines(children, context, out);
                out.push_str("</strong>");
            }
            Inline::Strikethrough(children) => {
                out.push_str("<del>");
                render_inlines(children, context, out);
                out.push_str("</del>");
            }
            Inline::Subscript(children) => {
                out.push_str("<sub>");
                render_inlines(children, context, out);
                out.push_str("</sub>");
            }
            Inline::Superscript(children) => {
                out.push_str("<sup>");
                render_inlines(children, context, out);
                out.push_str("</sup>");
            }
            Inline::Link {
                url,
                title,
                children,
            } => {
                if let Some(url) = safe_link(url) {
                    out.push_str("<a href=\"");
                    escape_attr(&resolve_local_url(&url, context), out);
                    out.push('"');
                    if !title.is_empty() {
                        out.push_str(" title=\"");
                        escape_attr(title, out);
                        out.push('"');
                    }
                    out.push('>');
                    render_inlines(children, context, out);
                    out.push_str("</a>");
                } else {
                    render_inlines(children, context, out);
                }
            }
            Inline::Image {
                url,
                title,
                alt,
                width,
                ..
            } => {
                if let Some(description) = remote_image_description(url, alt) {
                    out.push_str("<span class=\"image-omitted\">[");
                    escape_text(remote_image_omitted_label(), out);
                    out.push_str(": ");
                    escape_text(description, out);
                    out.push_str("]</span>");
                    continue;
                }
                let Some(url) = safe_image(url) else {
                    escape_text(if alt.trim().is_empty() { url } else { alt }, out);
                    continue;
                };
                let normalized = normalized_html_image(&url, context);
                let must_rasterize =
                    context.base.is_some() && image_extension(&url).is_some_and(|ext| ext == "svg");
                let src = match &normalized {
                    Some((src, _, _)) => Some(src.clone()),
                    None if must_rasterize => None,
                    None => resolve_local_image_url(&url, context),
                };
                let Some(src) = src else {
                    escape_text(alt, out);
                    continue;
                };
                out.push_str("<img src=\"");
                escape_attr(&src, out);
                out.push_str("\" alt=\"");
                escape_attr(alt, out);
                out.push('"');
                if let Some((_, normalized_width, height)) = &normalized {
                    let (normalized_width, height) = if let Some(width) = width {
                        let scale = *width / (*normalized_width).max(1) as f32;
                        (
                            *width as u32,
                            (*height as f32 * scale).round().max(1.) as u32,
                        )
                    } else {
                        (*normalized_width, *height)
                    };
                    out.push_str(&format!(
                        " width=\"{normalized_width}\" height=\"{height}\""
                    ));
                } else if let Some(width) = width {
                    out.push_str(&format!(" width=\"{}\"", *width as u32));
                }
                if !title.is_empty() {
                    out.push_str(" title=\"");
                    escape_attr(title, out);
                    out.push('"');
                }
                out.push_str(" loading=\"lazy\">");
            }
            Inline::Math {
                source,
                display: false,
            } => {
                render_media_image(source, super::AssetKind::Math, "math-inline", context, out);
            }
            Inline::Math {
                source,
                display: true,
            } => {
                render_media_image(source, super::AssetKind::Math, "math", context, out);
            }
            Inline::Footnote(label) => {
                out.push_str("<sup class=\"footnote-ref\"><a href=\"#");
                escape_attr(&footnote_id(label), out);
                out.push_str("\">");
                let number = context
                    .footnotes
                    .get(&label.to_lowercase())
                    .copied()
                    .unwrap_or(1);
                escape_text(&super::footnotes::superscript_number(number), out);
                out.push_str("</a></sup>");
            }
            Inline::Anchor(id) => {
                if html_sanitize::safe_anchor_id(id) {
                    out.push_str("<a id=\"");
                    escape_attr(id, out);
                    out.push_str("\"></a>");
                }
            }
            Inline::SoftBreak | Inline::HardBreak => out.push_str("<br>\n"),
        }
    }
}

fn render_media_image(
    source: &str,
    kind: super::AssetKind,
    class: &str,
    context: Context<'_>,
    out: &mut String,
) {
    let assets = match kind {
        AssetKind::Math => {
            graphics::html_math_assets(source).map(|(light, dark)| (light, Some(dark)))
        }
        _ => super::render_asset(source, kind, context.base, super::AssetFormat::Svg)
            .map(|asset| (asset, None)),
    };
    match assets {
        Ok((asset, dark)) => {
            let Some(light_uri) = asset_data_uri(&asset, context) else {
                write_render_fallback(source, out);
                return;
            };
            let dark_uri = match dark.as_ref() {
                Some(dark) => match asset_data_uri(dark, context) {
                    Some(uri) => Some(uri),
                    None => {
                        write_render_fallback(source, out);
                        return;
                    }
                },
                None => None,
            };
            out.push_str("<span class=\"");
            escape_attr(class, out);
            out.push_str("\">");
            if let Some(dark_uri) = dark_uri.as_ref() {
                out.push_str(
                    "<picture><source media=\"screen and (prefers-color-scheme: dark)\" srcset=\"",
                );
                out.push_str(dark_uri);
                out.push_str("\">");
            }
            out.push_str("<img src=\"");
            out.push_str(&light_uri);
            out.push_str("\" alt=\"");
            escape_attr(source, out);
            out.push('"');
            let (width, height) = media_dimensions(&asset, kind, class == "math-inline");
            let _ = write!(out, " width=\"{width}\" height=\"{height}\">");
            if dark_uri.is_some() {
                out.push_str("</picture>");
            }
            out.push_str("</span>");
        }
        Err(_) => write_render_fallback(source, out),
    }
}

fn write_render_fallback(source: &str, out: &mut String) {
    out.push_str("<pre class=\"render-fallback\"><code>");
    escape_text(source, out);
    out.push_str("</code></pre>");
}

/// Encode one asset as a `data:` URI, reusing the cached encoding for identical
/// content and refusing to exceed the document's total embed budget.
fn asset_data_uri(asset: &RenderAsset, context: Context<'_>) -> Option<String> {
    let hash: [u8; 32] = Sha256::digest(&asset.bytes).into();
    if let Some(cached) = context.assets.borrow().uris.get(&hash) {
        return Some(cached.clone());
    }
    let mut uri = String::with_capacity(asset.bytes.len() * 4 / 3 + asset.mime.len() + 16);
    uri.push_str("data:");
    uri.push_str(asset.mime);
    uri.push_str(";base64,");
    base64::engine::general_purpose::STANDARD.encode_string(&asset.bytes, &mut uri);
    let mut budget = context.assets.borrow_mut();
    if budget.encoded_bytes.saturating_add(uri.len()) > budget.limit {
        return None;
    }
    budget.encoded_bytes += uri.len();
    budget.uris.insert(hash, uri.clone());
    Some(uri)
}

fn media_dimensions(asset: &RenderAsset, kind: AssetKind, inline: bool) -> (u32, u32) {
    // Generated SVGs can use percentages or pts. Give the outer image a
    // predictable intrinsic box and cap its height without changing its ratio.
    const BODY_SIZE: f64 = 15.;
    let (scale, maximum_height): (f64, f64) = match kind {
        AssetKind::Math => (
            BODY_SIZE / graphics::MATH_BASE_FONT_SIZE,
            if inline { BODY_SIZE * 3.2 } else { 360. },
        ),
        AssetKind::Mermaid => (1., 960.),
        AssetKind::PlantUml | AssetKind::Markmap => (1., 760.),
        AssetKind::Image => (1., 520.),
    };
    let width = f64::from(asset.width);
    let height = f64::from(asset.height);
    let scale =
        (scale / f64::from(asset.pixel_scale).max(0.01)).min(maximum_height / height.max(1.));
    (
        (width * scale).round().max(1.) as u32,
        (height * scale).round().max(1.) as u32,
    )
}

fn image_extension(url: &str) -> Option<String> {
    let (path, _) = split_url_suffix(url);
    Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
}

fn normalized_html_image(url: &str, context: Context<'_>) -> Option<(String, u32, u32)> {
    let base = context.base?;
    let extension = image_extension(url)?;
    if matches!(extension.as_str(), "png" | "jpg" | "jpeg") {
        return None;
    }
    let asset = super::render_asset(
        url,
        super::AssetKind::Image,
        Some(base),
        super::AssetFormat::Png,
    )
    .ok()?;
    let encoded = asset_data_uri(&asset, context)?;
    // The raster may be supersampled for sharpness (SVGs use 2x), but the HTML
    // box is the intrinsic CSS size: divide the raster back by its scale.
    let scale = f64::from(asset.pixel_scale).max(0.01);
    let width = (f64::from(asset.width) / scale).round().max(1.) as u32;
    let height = (f64::from(asset.height) / scale).round().max(1.) as u32;
    Some((encoded, width, height))
}

fn resolve_local_url(url: &str, context: Context<'_>) -> String {
    if url.starts_with('#')
        || url.starts_with('/')
        || (url.contains(':') && !(cfg!(windows) && windows_drive(url)))
    {
        return url.to_string();
    }
    let (Some(base), Some(output_dir)) = (context.base, context.output_dir) else {
        return url.to_string();
    };
    let (path, suffix) = split_url_suffix(url);
    let Ok(decoded) = graphics::percent_decode_path(path) else {
        return url.to_string();
    };
    let base = base
        .canonicalize()
        .unwrap_or_else(|_| absolute_lexical(base));
    relative_file_url(&base.join(decoded), output_dir, suffix)
}

fn resolve_local_image_url(url: &str, context: Context<'_>) -> Option<String> {
    let rebased = if graphics::is_miaoyan_image_source(url) {
        let output_dir = context.output_dir?;
        let target = graphics::local_image_path(url, context.base).ok()?;
        if !target.is_file() {
            return None;
        }
        relative_file_url(&target, output_dir, split_url_suffix(url).1)
    } else {
        resolve_local_url(url, context)
    };
    // Do not generate a URL that a browser would read as a network path (for
    // example, when canonical Windows paths end up on different drives).
    (!rebased.starts_with("//")).then_some(rebased)
}

fn relative_file_url(target: &Path, output_dir: &Path, suffix: &str) -> String {
    let target = target
        .canonicalize()
        .unwrap_or_else(|_| absolute_lexical(target));
    let from = output_dir
        .canonicalize()
        .unwrap_or_else(|_| absolute_lexical(output_dir));
    let relative = relative_lexical(&from, &target)
        .to_string_lossy()
        .replace('\\', "/");
    format!("{}{suffix}", encode_url_path(&relative))
}

fn split_url_suffix(url: &str) -> (&str, &str) {
    match url.find(['#', '?']) {
        Some(index) => (&url[..index], &url[index..]),
        None => (url, ""),
    }
}

fn encode_url_path(path: &str) -> String {
    let mut encoded = String::with_capacity(path.len());
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            encoded.push(byte as char);
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

pub(super) fn footnote_id(label: &str) -> String {
    let mut id = String::from("fn-");
    for c in label.to_lowercase().chars().take(96) {
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':') {
            id.push(c);
        } else {
            id.push('-');
        }
    }
    id
}

fn absolute_lexical(path: &Path) -> std::path::PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| std::path::PathBuf::from("."))
            .join(path)
    }
}

fn relative_lexical(from: &Path, to: &Path) -> std::path::PathBuf {
    use std::path::Component;
    let from: Vec<Component<'_>> = from.components().collect();
    let to: Vec<Component<'_>> = to.components().collect();
    let common = from
        .iter()
        .zip(&to)
        .take_while(|(left, right)| left == right)
        .count();
    let mut output = std::path::PathBuf::new();
    for _ in common..from.len() {
        output.push("..");
    }
    for component in &to[common..] {
        output.push(component.as_os_str());
    }
    if output.as_os_str().is_empty() {
        output.push(".");
    }
    output
}

fn safe_link(url: &str) -> Option<String> {
    let url = url.trim();
    if url.is_empty() || url.chars().any(char::is_control) || url.starts_with("//") {
        return None;
    }
    if let Some(colon) = url.find(':')
        && !(cfg!(windows) && windows_drive(url))
    {
        let scheme = &url[..colon];
        if !scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        {
            return None;
        }
        if !matches!(
            scheme.to_ascii_lowercase().as_str(),
            "http" | "https" | "mailto"
        ) {
            return None;
        }
    }
    Some(url.replace('\\', "%5C"))
}

fn safe_image(url: &str) -> Option<String> {
    let url = url.trim();
    if url.is_empty() || url.chars().any(char::is_control) || graphics::network_image_path(url) {
        return None;
    }
    if url.contains(':') && !(cfg!(windows) && windows_drive(url)) {
        return None;
    }
    let path = split_url_suffix(url).0;
    if path.contains('%')
        && graphics::percent_decode_path(path)
            .is_ok_and(|decoded| graphics::network_image_path(&decoded))
    {
        return None;
    }
    Some(url.replace('\\', "/"))
}

fn windows_drive(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

fn render_highlighted_code(text: &str, language: Option<&str>, out: &mut String) {
    let spans = syntax::highlight(language, text);
    if spans.is_empty() {
        escape_text(text, out);
        return;
    }
    let mut at = 0;
    for span in spans {
        if span.range.start < at
            || span.range.end > text.len()
            || !text.is_char_boundary(span.range.start)
            || !text.is_char_boundary(span.range.end)
        {
            continue;
        }
        escape_text(&text[at..span.range.start], out);
        out.push_str("<span class=\"");
        out.push_str(span.kind.css_class());
        out.push_str("\">");
        escape_text(&text[span.range.clone()], out);
        out.push_str("</span>");
        at = span.range.end;
    }
    escape_text(&text[at..], out);
}

fn language_class(language: &str) -> String {
    language
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+') {
                c
            } else {
                '-'
            }
        })
        .take(64)
        .collect()
}

fn write_alignment(alignment: Option<&pulldown_cmark::Alignment>, out: &mut String) {
    use pulldown_cmark::Alignment;
    match alignment {
        Some(Alignment::Left) => out.push_str(" style=\"text-align:left\""),
        Some(Alignment::Center) => out.push_str(" style=\"text-align:center\""),
        Some(Alignment::Right) => out.push_str(" style=\"text-align:right\""),
        _ => {}
    }
}

pub(super) fn escape_text(value: &str, out: &mut String) {
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
}

pub(super) fn escape_attr(value: &str, out: &mut String) {
    escape_text(value, out);
}

#[cfg(test)]
mod tests {
    use super::super::parse_document;
    use super::*;

    #[test]
    fn standalone_image_and_implicit_table_export_in_source_order() {
        let markdown =
            "![sample](asset.png){width=760}\nDescription\n\nDistribution\nA | B\n-|-\nx | y\n";
        let html = render(
            &parse_document(markdown),
            &FrontMatter::default(),
            None,
            None,
        );
        assert!(!html.contains("{width=760}"));
        assert!(html.contains("alt=\"sample\" width=\"760\""));
        assert!(html.contains("<figure class=\"image-figure\">"));
        assert!(html.contains("<figcaption>sample</figcaption>"));
        assert!(html.find("<img").unwrap() < html.find("<p>Description</p>").unwrap());
        assert!(html.find("<p>Distribution</p>").unwrap() < html.find("<table>").unwrap());
        assert!(html.contains("<th>A</th>") && html.contains("<td>y</td>"));
    }

    #[test]
    fn footnote_labels_match_case_insensitively_and_share_one_anchor() {
        let markdown = "A[^note]\n\n[^Note]: body\n";
        let html = render(
            &parse_document(markdown),
            &FrontMatter::default(),
            None,
            None,
        );
        assert_eq!(html.matches("class=\"footnote-ref\"").count(), 1, "{html}");
        assert_eq!(html.matches("class=\"footnote\"").count(), 1, "{html}");
        assert!(
            html.contains("<sup class=\"footnote-ref\"><a href=\"#fn-note\">¹</a></sup>"),
            "{html}"
        );
        assert!(
            html.contains("<aside class=\"footnote\" id=\"fn-note\"><strong>1.</strong> "),
            "{html}"
        );
        assert!(!html.contains("id=\"fn-Note\""), "{html}");
    }

    #[test]
    fn footnotes_use_document_order_numbers_like_reading() {
        let markdown =
            "First[^note] and second[^other].\n\n[^note]: Note body.\n\n[^other]: Other body.\n";
        let html = render(
            &parse_document(markdown),
            &FrontMatter::default(),
            None,
            None,
        );
        assert!(
            html.contains("<sup class=\"footnote-ref\"><a href=\"#fn-note\">¹</a></sup>"),
            "{html}"
        );
        assert!(
            html.contains("<sup class=\"footnote-ref\"><a href=\"#fn-other\">²</a></sup>"),
            "{html}"
        );
        assert!(
            html.contains("<aside class=\"footnote\" id=\"fn-note\"><strong>1.</strong> "),
            "{html}"
        );
        assert!(
            html.contains("<aside class=\"footnote\" id=\"fn-other\"><strong>2.</strong> "),
            "{html}"
        );
    }

    #[test]
    fn soft_breaks_keep_the_source_line_break() {
        let html = render(
            &parse_document("first\nsecond  \nthird"),
            &FrontMatter::default(),
            None,
            None,
        );
        assert!(html.contains("first<br>\nsecond<br>\nthird"), "{html}");
    }

    #[test]
    fn obsidian_links_and_width_embeds_use_the_safe_export_projection() {
        let markdown = concat!(
            "# Part\n\n",
            "[[#Part|jump]] [[Note#Part]] [[Other|Alias]]\n\n",
            "![[asset.png|240px]]\n\n",
            "[[javascript:alert(1)|shown]]\n",
        );
        let base = tempfile::tempdir().unwrap();
        image::RgbaImage::from_pixel(2, 1, image::Rgba([30, 60, 90, 255]))
            .save(base.path().join("asset.png"))
            .unwrap();
        let html = render(
            &parse_document(markdown),
            &FrontMatter::default(),
            Some(base.path()),
            Some(base.path()),
        );
        assert!(html.contains("href=\"#Part\">jump</a>"), "{html}");
        assert!(
            html.contains("href=\"Note#Part\">Note → Part</a>"),
            "{html}"
        );
        assert!(html.contains("href=\"Other\">Alias</a>"), "{html}");
        assert!(
            html.contains("src=\"asset.png\" alt=\"\" width=\"240\""),
            "{html}"
        );
        assert!(!html.contains("javascript:"), "{html}");
        assert!(html.contains("shown"), "{html}");
        assert!(!html.contains("![[asset.png|240px]]"), "{html}");
    }

    #[test]
    fn fenced_code_gets_native_syntax_colors_and_keeps_source() {
        let markdown =
            "```rust\nfn main() {\n    let message = \"<ok>\";\n    println!(\"{}\", 42);\n}\n```";
        let html = render(
            &parse_document(markdown),
            &FrontMatter::default(),
            None,
            None,
        );
        assert!(html.contains("<code class=\"hljs language-rust\">"));
        assert!(html.contains("<span class=\"hljs-keyword\">fn</span>"));
        assert!(html.contains("<span class=\"hljs-title\">main</span>"));
        assert!(html.contains("&lt;ok&gt;"));
        assert!(!html.contains("<ok>"));
        assert!(html.contains("<span class=\"hljs-number\">42</span>"));

        let plain = render(
            &parse_document("```text\n<raw> & safe\n```"),
            &FrontMatter::default(),
            None,
            None,
        );
        assert!(plain.contains("<code class=\"hljs language-text\">"));
        assert!(plain.contains("&lt;raw&gt; &amp; safe"));
    }

    #[test]
    fn sanitizes_raw_html_and_urls() {
        let markdown =
            "<script>alert(1)</script>\n\n[x](javascript:alert(2)) ![a](data:text/html,bad)";
        let html = render(
            &parse_document(markdown),
            &FrontMatter::default(),
            None,
            None,
        );
        assert!(!html.contains("<script>"));
        assert!(html.contains("&lt;script&gt;"));
        assert!(!html.contains("href=\"javascript:"));
        assert!(!html.contains("src=\"data:text/html"));
    }

    #[test]
    fn keeps_relative_image_and_safe_link() {
        let markdown = "[local](notes/next.md) ![pic](img/a.png) [web](https://example.com/x)";
        let html = render(
            &parse_document(markdown),
            &FrontMatter::default(),
            None,
            None,
        );
        assert!(html.contains("href=\"notes/next.md\""));
        assert!(html.contains("src=\"img/a.png\""));
        assert!(html.contains("href=\"https://example.com/x\""));
    }

    #[test]
    fn gfm_table_and_task_list_are_structural() {
        let markdown = "| left | right |\n| :-- | --: |\n| 一 | 二 |\n\n- [x] shipped";
        let html = render(
            &parse_document(markdown),
            &FrontMatter::default(),
            None,
            None,
        );
        assert!(html.contains("<table>"));
        assert!(html.contains("text-align:right"));
        assert!(html.contains("☑"));
        assert!(!html.contains("<del>"));
    }

    #[test]
    fn task_content_stays_with_the_marker_and_keeps_document_line_breaks() {
        let markdown = "- [x] first\n  second  \n  third\n\n  Separate paragraph.";
        let html = render(
            &parse_document(markdown),
            &FrontMatter::default(),
            None,
            None,
        );
        assert!(html.contains(
            "☑</span><div class=\"task-content\"><p>first<br>\nsecond<br>\nthird</p>\
             <p>Separate paragraph.</p></div></li>"
        ));
    }

    #[test]
    fn committed_table_widths_size_the_columns_inside_a_scroll_region() {
        let markdown = concat!(
            "<!-- table:grid cols=125,102 -->\n",
            "| first | second |\n|---|---|\n| α | β |\n\n",
            "<!-- table:grid cols=NaN,102 -->\n",
            "| first | second |\n|---|---|\n| α | β |\n"
        );
        let html = render(
            &parse_document(markdown),
            &FrontMatter::default(),
            None,
            None,
        );
        assert!(html.contains(
            "class=\"table-wrap table-wrap-sized\" style=\"--table-width:227px\" tabindex=\"0\""
        ));
        assert!(html.contains(
            "<table><colgroup><col style=\"width:125px\"><col style=\"width:102px\"></colgroup>"
        ));
        assert_eq!(html.matches("<colgroup>").count(), 1);
        assert!(!html.contains("NaN"));
    }

    #[test]
    fn math_has_readable_screen_variants_that_keep_author_colors() {
        let markdown = concat!(r"Inline $x+\textcolor{black}{y}$.", "\n\n$$z^2$$");
        let html = render(
            &parse_document(markdown),
            &FrontMatter::default(),
            None,
            None,
        );
        let inline = html.split("<span class=\"math-inline\">").nth(1).unwrap();
        let dark = inline
            .split("media=\"screen and (prefers-color-scheme: dark)\" srcset=\"data:image/svg+xml;base64,")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap();
        let light = inline
            .split("<img src=\"data:image/svg+xml;base64,")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap();
        let decode = |encoded| {
            String::from_utf8(
                base64::engine::general_purpose::STANDARD
                    .decode(encoded)
                    .unwrap(),
            )
            .unwrap()
        };
        let dark = decode(dark);
        let light = decode(light);
        assert!(light.contains("rgba(0,0,0,1)"));
        assert!(!light.contains("rgba(214,209,198,1)"));
        assert!(dark.contains("rgba(214,209,198,1)"));
        assert!(dark.contains("rgba(0,0,0,1)"));
        assert!(html.contains("<span class=\"math\"><picture>"));
    }

    #[test]
    fn tall_mermaid_exports_with_a_bounded_intrinsic_size() {
        let mut markdown = String::from("\x60\x60\x60mermaid\nflowchart TD\n");
        for index in 0..30 {
            let _ = writeln!(markdown, "A{index} --> A{}", index + 1);
        }
        markdown.push_str("\x60\x60\x60\n");
        let html = render(
            &parse_document(&markdown),
            &FrontMatter::default(),
            None,
            None,
        );
        let image = html
            .split("<span class=\"mermaid\"><img ")
            .nth(1)
            .unwrap()
            .split("</span>")
            .next()
            .unwrap();
        let width: u32 = image
            .split(" width=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert!(width > 0 && width < 960);
        assert!(image.contains(" height=\"960\""));
    }

    #[test]
    fn note_relative_root_images_are_rebased_to_the_export_directory() {
        let root = tempfile::tempdir().unwrap();
        let notes = root.path().join("notes");
        let exports = root.path().join("exports");
        std::fs::create_dir_all(notes.join("i")).unwrap();
        std::fs::create_dir(&exports).unwrap();
        std::fs::write(
            notes.join("i/图 像.png"),
            include_bytes!("fixtures/table-mark.png"),
        )
        .unwrap();
        let markdown = "[link](/i/page) ![note](/i/%E5%9B%BE%20%E5%83%8F.png?x=1#preview)";
        let html = render(
            &parse_document(markdown),
            &FrontMatter::default(),
            Some(&notes),
            Some(&exports),
        );
        assert!(html.contains("href=\"/i/page\""));
        assert!(
            html.contains("src=\"../notes/i/%E5%9B%BE%20%E5%83%8F.png?x=1#preview\""),
            "{html}"
        );
    }

    #[test]
    fn html_omits_missing_and_out_of_folder_miaoyan_images() {
        let root = tempfile::tempdir().unwrap();
        let notes = root.path().join("notes");
        let exports = root.path().join("exports");
        std::fs::create_dir_all(notes.join("i")).unwrap();
        std::fs::create_dir(&exports).unwrap();
        std::fs::write(
            root.path().join("outside.png"),
            include_bytes!("fixtures/table-mark.png"),
        )
        .unwrap();
        std::fs::write(
            root.path().join("outside.svg"),
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="2" height="2"><rect width="2" height="2"/></svg>"#,
        )
        .unwrap();
        let markdown = concat!(
            "![outside PNG](/i/../../outside.png)\n\n",
            "![outside SVG](/i/%2e%2e/%2e%2e/outside.svg)\n\n",
            "![missing](/i/missing.png)\n\n",
            "![ordinary reference](../outside.png)",
        );
        let html = render(
            &parse_document(markdown),
            &FrontMatter::default(),
            Some(&notes),
            Some(&exports),
        );
        assert_eq!(html.matches("<img src=").count(), 1, "{html}");
        assert!(html.contains("src=\"../outside.png\""), "{html}");
        for alt in [
            "outside PNG",
            "outside SVG",
            "missing",
            "ordinary reference",
        ] {
            assert!(html.contains(alt), "{html}");
        }
    }

    #[test]
    fn html_image_urls_refuse_network_paths_even_after_normalization() {
        for source in [
            "//example.com/a.png",
            r"\\example.com\a.png",
            r"/\example.com/a.png",
            "/%2fexample.com/a.png",
            "%5c%5cexample.com/a.png",
        ] {
            assert!(safe_image(source).is_none(), "{source}");
            assert!(
                graphics::local_image_path(source, None).is_err(),
                "{source}"
            );
        }
    }

    #[test]
    fn remote_images_have_visible_offline_placeholders_without_image_sources() {
        crate::i18n::with_lang(crate::i18n::Lang::En, || {
            let document = parse_document(concat!(
                "![A & B](https://example.com/with-alt.png)\n\n",
                "![](HTTPS://example.com/no-alt.png)",
            ));
            let html = render(&document, &FrontMatter::default(), None, None);
            assert!(html.contains("[Remote image omitted: A &amp; B]"));
            assert!(html.contains("[Remote image omitted: HTTPS://example.com/no-alt.png]"));
            assert!(!html.contains("<img"));
        });
    }

    #[test]
    fn plantuml_and_markmap_export_as_offline_svg() {
        let markdown = concat!(
            "```PUML\n@startuml\nclass Note\nclass Draft\nNote <|-- Draft\n@enduml\n```\n\n",
            "```markmap\n# Topic\n## Branch\n- Item\n```\n\n",
            "```plantuml\ninvalid <diagram>\n```\n",
        );
        let html = render(
            &parse_document(markdown),
            &FrontMatter::default(),
            None,
            None,
        );
        for class in ["plantuml", "markmap"] {
            assert!(
                html.contains(&format!(
                    "<span class=\"{class}\"><img src=\"data:image/svg+xml;base64,"
                )),
                "did not render {class}"
            );
        }
        assert!(html.contains("<pre class=\"render-fallback\"><code>invalid &lt;diagram&gt;"));
    }

    #[test]
    fn gfm_strike_exports_nested_text_and_one_semantic_rule() {
        let markdown = "~~plain~~ and ~~**bold** <em>italic</em>~~";
        let html = render(
            &parse_document(markdown),
            &FrontMatter::default(),
            None,
            None,
        );
        assert!(
            html.contains("<del>plain</del> and <del><strong>bold</strong> <em>italic</em></del>")
        );
        assert!(html.contains(
            "del{text-decoration-color:var(--strike);text-decoration-thickness:1px;text-decoration-skip-ink:none}"
        ));
        assert!(html.contains("--strike: #6b6a64"));
        assert!(html.contains("--strike: #8e8b83"));
    }
    #[test]
    fn front_matter_anchors_and_safe_html_are_metadata_and_structure() {
        let markdown = "---\ntitle: Metadata title\nauthor: Ada\nlang: zh-CN\nsummary: A summary\ntags: [native, pdf]\n---\n<a id=\"top\"></a>\n\n# Visible\n\n<strong>safe</strong> <script>alert(1)</script> [go](#top)";
        let parsed = super::super::parse_document_with_metadata(markdown);
        let html = render(&parsed.document, &parsed.front_matter, None, None);
        assert!(html.contains("<title>Metadata title</title>"));
        assert!(html.contains("<meta name=\"author\" content=\"Ada\">"));
        assert!(html.contains("<html lang=\"zh-CN\">"));
        assert!(html.contains("<a id=\"top\"></a>"));
        assert!(html.contains("<strong>safe</strong>"));
        assert!(!html.contains("<script>"));
        assert!(html.contains("href=\"#top\""));
        assert!(!html.contains("title: Metadata title"));
    }

    #[test]
    fn local_svg_image_is_embedded_as_bounded_png() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("mark.svg"),
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="16"><rect width="32" height="16" fill="#b44b35"/></svg>"##,
        )
        .unwrap();
        let markdown = "![mark](mark.svg)";
        let parsed = super::super::parse_document_with_metadata(markdown);
        let html = render(
            &parsed.document,
            &parsed.front_matter,
            Some(dir.path()),
            Some(dir.path()),
        );
        assert!(html.contains("src=\"data:image/png;base64,"));
        // The 32x16 SVG rasterizes at 2x, but the exported HTML box stays at
        // the intrinsic 32x16 CSS size.
        assert!(html.contains("width=\"32\" height=\"16\""));
    }

    #[test]
    fn percent_encoded_local_links_survive_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let markdown = "[next](notes/a%20b.md#part)";
        let parsed = super::super::parse_document_with_metadata(markdown);
        let html = render(
            &parsed.document,
            &parsed.front_matter,
            Some(dir.path()),
            Some(dir.path()),
        );
        assert!(html.contains("href=\"notes/a%20b.md#part\""));
    }
    #[test]
    fn unsafe_local_svg_is_not_linked_into_html_export() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("unsafe.svg"),
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><image href="file:///etc/passwd"/></svg>"#,
        )
        .unwrap();
        let parsed = super::super::parse_document_with_metadata("![unsafe](unsafe.svg)");
        let html = render(
            &parsed.document,
            &parsed.front_matter,
            Some(dir.path()),
            Some(dir.path()),
        );
        assert!(!html.contains("src=\"unsafe.svg\""));
        assert!(!html.contains("src=\"data:image/png"));
        assert!(html.contains("unsafe"));
    }

    #[test]
    fn safe_block_html_is_structural_and_unsafe_blocks_escape() {
        let markdown = "<div>\n<h2>Raw <em>heading</em></h2>\n<p onclick=\"drop()\">Hello <strong>world</strong> and <a href=\"https://example.com\">link</a>.</p>\n<hr>\n<p>Tail<br>end</p>\n</div>\n\n<blockquote><p>not allowed</p></blockquote>\n\n<img src=\"https://example.com/x.png\">\n\n<div><p>unbalanced</div>\n\n<div><script>alert(1)</script></div>";
        let html = render(
            &parse_document(markdown),
            &FrontMatter::default(),
            None,
            None,
        );
        assert!(html.contains("<h2 id=\"raw-heading\">Raw <em>heading</em></h2>"));
        assert!(html.contains(
            "<p>Hello <strong>world</strong> and <a href=\"https://example.com\">link</a>.</p>"
        ));
        assert!(html.contains("<p>Tail<br>\nend</p>"));
        assert!(html.contains("<hr>"));
        assert!(!html.contains("onclick"));
        assert!(html.contains("&lt;blockquote&gt;"));
        assert!(!html.contains("<blockquote><p>not allowed"));
        assert!(
            html.contains("https://example.com/x.png"),
            "offline exports keep a plain URL fallback for remote images: {html}"
        );
        assert!(!html.contains("src=\"https://example.com/x.png\""));
        assert!(!html.contains("onerror"));
        assert!(!html.contains("data:image"));
        assert!(html.contains("&lt;div&gt;&lt;p&gt;unbalanced&lt;/div&gt;"));
        assert!(!html.contains("<script>"));
        assert!(html.contains("&lt;script&gt;"));
    }

    #[test]
    fn render_html_false_keeps_the_same_safe_html_fixture_literal() {
        let fixture = r#"<div class="frame" onclick="evil()">
<h2>Allowed <strong>safe</strong> and <em>nested <b>bold</b></em></h2>
<p>Body <a href="https://example.com" onclick="evil()">link</a></p>
</div>

<a id="mark"></a>

<script>alert(1)</script>"#;

        let enabled = super::super::parse_document_with_metadata(fixture);
        let enabled_html = render(&enabled.document, &enabled.front_matter, None, None);
        assert!(enabled_html.contains(
            "<h2 id=\"allowed-safe-and-nested-bold\">Allowed <strong>safe</strong> and <em>nested <strong>bold</strong></em></h2>"
        ));
        assert!(enabled_html.contains("<p>Body <a href=\"https://example.com\">link</a></p>"));
        assert!(enabled_html.contains("<a id=\"mark\"></a>"));
        assert!(!enabled_html.contains("class=\"frame\""));
        assert!(!enabled_html.contains("onclick=\""));
        assert!(!enabled_html.contains("<script>"));
        assert!(enabled_html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));

        let disabled_source = format!("---\nrender_html: false\n---\n{fixture}");
        let disabled = super::super::parse_document_with_metadata(&disabled_source);
        let disabled_html = render(&disabled.document, &disabled.front_matter, None, None);
        assert!(
            disabled_html
                .contains("&lt;div class=&quot;frame&quot; onclick=&quot;evil()&quot;&gt;")
        );
        assert!(disabled_html.contains(
            "&lt;h2&gt;Allowed &lt;strong&gt;safe&lt;/strong&gt; and &lt;em&gt;nested &lt;b&gt;bold&lt;/b&gt;&lt;/em&gt;&lt;/h2&gt;"
        ));
        assert!(disabled_html.contains("&lt;a id=&quot;mark&quot;&gt;&lt;/a&gt;"));
        assert!(!disabled_html.contains("<h2"));
        assert!(!disabled_html.contains("<strong>"));
        assert!(!disabled_html.contains("<a id=\"mark\""));
        assert!(!disabled_html.contains("href=\"https://example.com\""));
        assert!(!disabled_html.contains("<script>"));
        assert!(disabled_html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    }

    #[test]
    fn priority_mermaid_families_render_into_embedded_svg() {
        let sources = [
            "pie title Pets\n  \"Dogs\": 386\n  \"Cats\": 85",
            "mindmap\n  root((mindmap))\n    Origins\n      Long history",
            "gitGraph\n  commit id: \"A\"\n  branch develop\n  checkout develop\n  commit id: \"B\"",
            "timeline\n  title Release history\n  2023 : Launch\n  2024 : Growth",
            "quadrantChart\n  title Reach\n  x-axis Low --> High\n  y-axis Low --> High\n  quadrant-1 Expand\n  quadrant-2 Promote\n  quadrant-3 Re-evaluate\n  quadrant-4 Improve\n  Campaign A: [0.3, 0.6]",
            "xychart-beta\n  title Sales\n  x-axis [jan, feb, mar]\n  y-axis \"Revenue\" 0 --> 100\n  bar [20, 50, 80]\n  line [30, 60, 90]",
        ];
        let mut markdown = String::new();
        for source in sources {
            markdown.push_str("```mermaid\n");
            markdown.push_str(source);
            markdown.push_str("\n```\n\n");
        }
        let html = render(
            &parse_document(&markdown),
            &FrontMatter::default(),
            None,
            None,
        );
        assert_eq!(
            html.matches("src=\"data:image/svg+xml;base64,").count(),
            6,
            "{html}"
        );
        assert!(!html.contains("render-fallback"));
        assert!(!html.contains("https://"));
    }

    #[test]
    fn repeated_diagrams_reuse_the_cached_data_uri_within_budget() {
        let markdown = "```mermaid\npie title Pets\n  \"Dogs\": 386\n```\n\n\
                        ```mermaid\npie title Pets\n  \"Dogs\": 386\n```";
        let document = parse_document(markdown);
        let full = render(&document, &FrontMatter::default(), None, None);
        let start = full
            .find("data:image/svg+xml;base64,")
            .expect("diagram data URI");
        let end = start + full[start..].find('"').expect("URI terminator");
        let uri_len = end - start;

        // Enough for one encoded asset, not two. The duplicate reference must
        // reuse the content-hash cache instead of charging the budget twice.
        let html = render_with_budget(&document, &FrontMatter::default(), None, None, uri_len + 32);
        assert_eq!(html.matches("src=\"data:image/svg+xml;base64,").count(), 2);
        assert!(!html.contains("render-fallback"), "{html}");
    }

    #[test]
    fn data_uri_budget_falls_back_instead_of_embedding() {
        let document = parse_document("```mermaid\npie title Pets\n  \"Dogs\": 386\n```");
        let html = render_with_budget(&document, &FrontMatter::default(), None, None, 64);
        assert!(!html.contains("data:image/svg+xml;base64,"));
        assert!(html.contains("<pre class=\"render-fallback\">"));
    }

    #[test]
    fn invalid_mermaid_falls_back_to_escaped_source() {
        let html = render(
            &parse_document("```mermaid\nnot a diagram\n```"),
            &FrontMatter::default(),
            None,
            None,
        );
        assert!(html.contains("<pre class=\"render-fallback\">"));
        assert!(!html.contains("data:image/svg+xml"));
        assert!(html.contains("not a diagram"));
    }

    #[test]
    fn details_export_native_summary_body_and_safe_open_attribute_only() {
        let markdown = "<details open onclick=\"alert(1)\" data-x=\"y\">\n<summary>Show <strong>more</strong></summary>\n\n#### 窗口操作\n\n- A **Markdown** item.\n\n</details>\n";
        let html = render(
            &parse_document(markdown),
            &FrontMatter::default(),
            None,
            None,
        );
        assert!(html.contains("<details open><summary>Show <strong>more</strong></summary>"));
        assert!(html.contains("</details>"));
        assert!(html.contains("<h4"));
        assert!(html.contains("Markdown"));
        assert!(!html.contains("onclick"));
        assert!(!html.contains("data-x"));
        assert!(!html.contains("alert(1)"));
    }

    #[test]
    fn details_without_open_attribute_export_closed_and_expand_markdown() {
        let markdown = "<details>\n<summary>Mac 上的快捷键</summary>\n\n#### 窗口操作\n\n- A **Markdown** item.\n\n</details>\n";
        let html = render(
            &parse_document(markdown),
            &FrontMatter::default(),
            None,
            None,
        );
        assert!(html.contains("<details><summary>Mac 上的快捷键</summary>"));
        assert!(!html.contains("<details open"));
        assert!(html.contains("<strong>Markdown</strong>"));
    }

    #[test]
    fn details_export_stays_literal_with_render_html_false() {
        let markdown = "---\nrender_html: false\n---\n<details open>\n<summary>Hidden</summary>\n\nbody\n\n</details>\n";
        let parsed = super::super::parse_document_with_metadata(markdown);
        let html = render(&parsed.document, &parsed.front_matter, None, None);
        assert!(!html.contains("<details"));
        assert!(html.contains("&lt;details open&gt;"));
        assert!(html.contains("&lt;/details&gt;"));
    }
}
