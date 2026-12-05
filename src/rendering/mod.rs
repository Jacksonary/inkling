//! Native Markdown, HTML, PDF, math, and diagram rendering for Inkling.
//!
//! CommonMark/GFM parsing is done with pulldown-cmark, equations with RaTeX,
//! and diagrams with Merman or native layouts. Exports stay offline; Reading
//! can fetch explicitly referenced HTTPS images.

mod block_compat;
mod diagram_theme;
mod font;
mod front;
mod graphics;
mod html;
mod html_sanitize;
pub(crate) mod image_syntax;
pub(crate) mod link_target;
pub(crate) mod markdown_input;
pub(crate) mod markdown_targets;
mod markmap;
mod obsidian;
mod pdf;
mod plantuml;
mod source_lines;
mod syntax;

pub use front::FrontMatter;
pub(crate) use graphics::local_image_path;
pub(crate) use syntax::{CodeSpan, TokenKind, code_language_name, highlight as highlight_code};

use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::{self, Write},
    ops::Range,
    path::Path,
    sync::Arc,
};

use pulldown_cmark::{Alignment, CodeBlockKind, Event, Tag, TagEnd};

use self::{markdown_input::PositionedMarkdown, markdown_targets::TargetId};

/// Output supported by [`export`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportFormat {
    Html,
    Pdf,
}

/// A media kind understood by [`render_asset`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AssetKind {
    Math,
    Mermaid,
    PlantUml,
    Markmap,
    Image,
}

impl AssetKind {
    fn from_fence(language: Option<&str>) -> Option<Self> {
        let language = language?.trim();
        match language {
            "math" | "latex" | "katex" => Some(Self::Math),
            "mermaid" | "mmd" => Some(Self::Mermaid),
            "plantuml" | "puml" => Some(Self::PlantUml),
            "markmap" => Some(Self::Markmap),
            _ => None,
        }
    }

    fn fence_language(self) -> Option<&'static str> {
        match self {
            Self::Math => Some("math"),
            Self::Mermaid => Some("mermaid"),
            Self::PlantUml => Some("plantuml"),
            Self::Markmap => Some("markmap"),
            Self::Image => None,
        }
    }
}

/// Native appearance used for diagrams and media panels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AssetTheme {
    Light,
    Dark,
}

/// Desired representation of a rendered media asset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssetFormat {
    Svg,
    Png,
}

/// Bytes plus intrinsic dimensions for the editor's native image surface.
#[derive(Clone, Debug)]
pub struct RenderAsset {
    pub bytes: Vec<u8>,
    pub mime: &'static str,
    /// Raster pixels per intrinsic logical pixel.
    pub pixel_scale: f32,
    pub width: u32,
    pub height: u32,
}

/// A parsed Markdown document suitable for a native GPUI adapter.
#[derive(Clone, Debug, Default)]
pub struct Document {
    pub blocks: Vec<Block>,
    pub title: Option<String>,
}

/// A document plus the bounded metadata recovered from YAML front matter.
#[derive(Clone, Debug, Default)]
pub struct ParsedDocument {
    pub document: Document,
    pub front_matter: FrontMatter,
}

/// Immutable semantic projection for one exact, committed Markdown source.
/// Application revision ownership lives in the tab, not in this value.
pub(crate) struct SemanticDocument {
    pub source: Arc<str>,
    pub body_start: usize,
    pub document: Document,
    pub front_matter: FrontMatter,
    pub references: markdown_targets::ReferenceFacts,
    pub headings: Vec<SourceHeading>,
    pub html_anchors: Vec<(String, usize)>,
}

impl SemanticDocument {
    pub(crate) fn new(source: impl Into<Arc<str>>) -> Self {
        Self::from_positioned(&PositionedMarkdown::new(source.into()))
    }

    pub(crate) fn from_positioned(input: &PositionedMarkdown<Arc<str>>) -> Self {
        let source = input.shared_source();
        let body_start = input.body_span().start;
        let ParsedDocument {
            document,
            front_matter,
        } = parse_positioned_document(input);
        let headings = parsed_source_headings(&document, &source, usize::MAX);
        let html_anchors = positioned_html_anchors(input);
        let references = input.reference_facts();
        Self {
            source,
            body_start,
            document,
            front_matter,
            references,
            headings,
            html_anchors,
        }
    }

    pub(crate) fn image_range(&self, id: Option<TargetId>) -> Option<Range<usize>> {
        let fact = self.references.target(id?)?;
        (fact.kind == markdown_targets::TargetKind::Image).then(|| fact.range.clone())
    }
}

#[derive(Clone, Debug)]
pub enum Block {
    Heading {
        level: u8,
        inlines: Vec<Inline>,
        id: String,
        explicit_id: bool,
        /// Exact original Markdown range. A safe raw HTML heading has no range.
        source_range: Option<Range<usize>>,
    },
    Paragraph(Vec<Inline>),
    CodeBlock {
        language: Option<String>,
        text: String,
    },
    Quote {
        kind: Option<&'static str>,
        blocks: Vec<Block>,
    },
    List {
        ordered: bool,
        start: u64,
        items: Vec<ListItem>,
    },
    Table {
        alignments: Vec<Alignment>,
        headers: Vec<Vec<Inline>>,
        rows: Vec<Vec<Vec<Inline>>>,
        /// Both the header and data rows occupy consecutive source lines.
        source_range: Option<Range<usize>>,
        /// Committed layout metadata from a bound standalone table comment.
        column_widths: Option<Vec<f32>>,
    },
    Rule,
    Footnote {
        label: String,
        blocks: Vec<Block>,
    },
    /// A native `<details>` disclosure recovered from safe Markdown raw HTML.
    ///
    /// The summary carries only safe inline content. The body keeps the normal
    /// Markdown block tree, so links, images, tables, and nested disclosures all
    /// reuse the existing renderers. `open` reflects the HTML boolean attribute.
    Details {
        open: bool,
        summary: Vec<Inline>,
        blocks: Vec<Block>,
    },
}

#[derive(Clone, Debug)]
pub struct ListItem {
    pub checked: Option<bool>,
    pub blocks: Vec<Block>,
}

#[derive(Clone, Debug)]
pub enum Inline {
    Text(String),
    Code(String),
    Emphasis(Vec<Inline>),
    Strong(Vec<Inline>),
    Strikethrough(Vec<Inline>),
    Link {
        url: String,
        title: String,
        children: Vec<Inline>,
    },
    Image {
        url: String,
        title: String,
        alt: String,
        /// Optional HTML or Markdown-provided display width in logical pixels.
        width: Option<f32>,
        /// Identity in the original positioned Markdown, when this image
        /// came from a real Markdown event rather than an HTML projection.
        source_id: Option<TargetId>,
    },
    Math {
        source: String,
        display: bool,
    },
    Subscript(Vec<Inline>),
    Superscript(Vec<Inline>),
    Footnote(String),
    /// A safe, local HTML anchor such as `<a id="section"></a>`.
    Anchor(String),
    SoftBreak,
    HardBreak,
}

fn remote_image_description<'a>(url: &'a str, alt: &'a str) -> Option<&'a str> {
    let url = url.trim();
    let (scheme, _) = url.split_once("://")?;
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")) {
        return None;
    }
    let alt = alt.trim();
    Some(if alt.is_empty() { url } else { alt })
}

const REMOTE_IMAGE_OMITTED_EN: &str = "Remote image omitted";

fn remote_image_omitted_label() -> &'static str {
    match crate::i18n::lang() {
        crate::i18n::Lang::ZhHans => "已省略远程图片",
        crate::i18n::Lang::En => REMOTE_IMAGE_OMITTED_EN,
    }
}

/// Export `text` to `path`, refusing to replace an existing file.
///
/// HTML is generated from a sanitized native AST. PDF layout, font embedding,
/// pagination, and all media rendering happen locally in this process.
pub fn export(
    text: &str,
    source: Option<&Path>,
    path: &Path,
    kind: ExportFormat,
) -> io::Result<()> {
    export_output(source, path, kind, |kind, base, output_dir| {
        let parsed = parse_document_with_metadata(text);
        output_bytes(
            &parsed.document,
            &parsed.front_matter,
            kind,
            base,
            output_dir,
        )
    })
}

pub(crate) fn export_semantic(
    snapshot: &SemanticDocument,
    source: Option<&Path>,
    path: &Path,
    kind: ExportFormat,
) -> io::Result<()> {
    export_output(source, path, kind, |kind, base, output_dir| {
        output_bytes(
            &snapshot.document,
            &snapshot.front_matter,
            kind,
            base,
            output_dir,
        )
    })
}

fn export_output(
    source: Option<&Path>,
    path: &Path,
    kind: ExportFormat,
    render: impl FnOnce(ExportFormat, Option<&Path>, Option<&Path>) -> io::Result<Vec<u8>>,
) -> io::Result<()> {
    if path.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            trf!(
                "输出文件已存在，未覆盖：{path}",
                "The output file already exists and was not overwritten: {path}",
                path = path.display()
            ),
        ));
    }
    let bytes = render(kind, source.and_then(Path::parent), path.parent())?;
    let mut output = OpenOptions::new().write(true).create_new(true).open(path)?;
    output.write_all(&bytes)?;
    output.flush()
}

fn output_bytes(
    document: &Document,
    metadata: &FrontMatter,
    kind: ExportFormat,
    base: Option<&Path>,
    output_dir: Option<&Path>,
) -> io::Result<Vec<u8>> {
    match kind {
        ExportFormat::Html => Ok(html::render(document, metadata, base, output_dir).into_bytes()),
        ExportFormat::Pdf => pdf::render(document, metadata, base),
    }
}

/// Open a system PDF viewer for a temporary rendition of the document.
///
/// The print dialog is intentionally not invoked automatically: the user can
/// inspect the finished PDF and choose File > Print. This mirrors the macOS
/// document workflow and avoids printing without review on other desktops.
///
/// The PDF lives in a new private temporary directory so another local user
/// cannot guess or replace the path. A successful handoff intentionally keeps
/// the directory available to the external viewer; failed rendering, writing,
/// or handoff removes the complete directory.
pub(crate) fn print_semantic(snapshot: &SemanticDocument, source: Option<&Path>) -> io::Result<()> {
    let artifact = write_print_artifact(source, &std::env::temp_dir(), || {
        pdf::render(
            &snapshot.document,
            &snapshot.front_matter,
            source.and_then(Path::parent),
        )
    })?;
    handoff_print_artifact(artifact, open_path).map(drop)
}

const PRINT_TEMP_PREFIX: &str = "inkling-print-";

struct PrintArtifact {
    directory: tempfile::TempDir,
    path: std::path::PathBuf,
}

fn print_stem(source: Option<&Path>) -> String {
    let stem = source
        .and_then(Path::file_stem)
        .and_then(|value| value.to_str())
        .unwrap_or("document");
    let mut safe: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .take(64)
        .collect();
    if safe.is_empty() || safe.chars().all(|c| c == '-') {
        safe.clear();
        safe.push_str("document");
    }
    safe
}

fn write_print_artifact(
    source: Option<&Path>,
    temp_root: &Path,
    render: impl FnOnce() -> io::Result<Vec<u8>>,
) -> io::Result<PrintArtifact> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(PRINT_TEMP_PREFIX);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let directory = builder.tempdir_in(temp_root)?;
    let mut temporary = tempfile::Builder::new()
        .prefix(&format!("{}-", print_stem(source)))
        .suffix(".pdf")
        .tempfile_in(directory.path())?;
    let bytes = render()?;
    temporary.write_all(&bytes)?;
    temporary.flush()?;
    temporary.as_file().sync_all()?;
    let (file, path) = temporary.keep().map_err(|err| err.error)?;
    drop(file);
    Ok(PrintArtifact { directory, path })
}

#[cfg(test)]
fn deliver_print_document<F>(
    text: &str,
    source: Option<&Path>,
    temp_root: &Path,
    open: F,
) -> io::Result<std::path::PathBuf>
where
    F: FnOnce(&Path) -> io::Result<()>,
{
    let artifact = write_print_artifact(source, temp_root, || {
        let parsed = parse_document_with_metadata(text);
        pdf::render(
            &parsed.document,
            &parsed.front_matter,
            source.and_then(Path::parent),
        )
    })?;
    handoff_print_artifact(artifact, open)
}

fn handoff_print_artifact(
    artifact: PrintArtifact,
    open: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<std::path::PathBuf> {
    if let Err(error) = open(&artifact.path) {
        // Dropping the TempDir recursively removes the PDF.
        return Err(error);
    }
    let _kept_directory = artifact.directory.keep();
    Ok(artifact.path)
}

#[cfg(target_os = "macos")]
fn open_path(path: &Path) -> io::Result<()> {
    let status = std::process::Command::new("/usr/bin/open")
        .arg(path)
        .status()?;
    status.success().then_some(()).ok_or_else(|| {
        io::Error::other(trf!(
            "无法打开系统 PDF 查看器（退出码 {status}）",
            "Could not open the system PDF viewer (exit status {status})",
            status = status
        ))
    })
}

#[cfg(target_os = "windows")]
fn open_path(path: &Path) -> io::Result<()> {
    use std::{ffi::c_void, os::windows::ffi::OsStrExt, ptr};

    const SW_SHOWNORMAL: i32 = 1;
    const SHELL_EXECUTE_SUCCESS_MIN: isize = 32;

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn ShellExecuteW(
            hwnd: *mut c_void,
            operation: *const u16,
            file: *const u16,
            parameters: *const u16,
            directory: *const u16,
            show_command: i32,
        ) -> *mut c_void;
    }

    let operation: Vec<u16> = "open".encode_utf16().chain([0]).collect();
    let file: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: both strings are NUL-terminated and remain alive for the call.
    // ShellExecuteW performs a file-association handoff and does not invoke a
    // command shell, so viewer paths containing spaces or shell metacharacters
    // are passed as one filename.
    let result = unsafe {
        ShellExecuteW(
            ptr::null_mut(),
            operation.as_ptr(),
            file.as_ptr(),
            ptr::null(),
            ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    let code = result as isize;
    if code > SHELL_EXECUTE_SUCCESS_MIN {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "Windows ShellExecuteW could not open the print preview (code {code})"
        )))
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn open_path(path: &Path) -> io::Result<()> {
    let status = std::process::Command::new("xdg-open").arg(path).status()?;
    status.success().then_some(()).ok_or_else(|| {
        io::Error::other(trf!(
            "系统 PDF 查看器退出（状态码 {status}）",
            "The system PDF viewer exited (status {status})",
            status = status
        ))
    })
}

#[cfg(test)]
mod print_tests {
    use super::*;

    #[test]
    fn print_artifact_has_safe_name_private_permissions_and_real_pdf() {
        let temp_root = tempfile::tempdir().unwrap();
        let source = Path::new("/tmp/Quarterly Report: Q3?.md");
        let mut handed_off = None;
        let pdf = deliver_print_document(
            "# Print preview\n\nA generated PDF.",
            Some(source),
            temp_root.path(),
            |path| {
                handed_off = Some(path.to_path_buf());
                let bytes = fs::read(path)?;
                assert!(bytes.starts_with(b"%PDF-"));
                assert!(bytes.len() > 100);
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(handed_off.as_deref(), Some(pdf.as_path()));
        assert_eq!(
            pdf.extension().and_then(|value| value.to_str()),
            Some("pdf")
        );
        let name = pdf.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("Quarterly-Report--Q3--"));
        assert!(!name.contains(['/', ':', '?']));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let directory_mode = pdf
                .parent()
                .unwrap()
                .metadata()
                .unwrap()
                .permissions()
                .mode();
            let file_mode = pdf.metadata().unwrap().permissions().mode();
            assert_eq!(directory_mode & 0o777, 0o700);
            assert_eq!(file_mode & 0o777, 0o600);
        }

        fs::remove_dir_all(pdf.parent().unwrap()).unwrap();
    }

    #[test]
    fn failed_viewer_handoff_removes_the_private_artifact() {
        let temp_root = tempfile::tempdir().unwrap();
        let result = deliver_print_document(
            "content",
            Some(Path::new("note.md")),
            temp_root.path(),
            |_| Err(io::Error::other("fake viewer failed")),
        );

        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Other);
        assert_eq!(fs::read_dir(temp_root.path()).unwrap().count(), 0);
    }

    #[test]
    fn unsafe_or_empty_source_names_fall_back_to_document() {
        assert_eq!(print_stem(None), "document");
        assert_eq!(print_stem(Some(Path::new("???.md"))), "document");
        assert_eq!(print_stem(Some(Path::new("notes/final_v2.md"))), "final_v2");
    }
}

/// Render one media asset for the editor, without fetching remote resources.
///
/// `source` is LaTeX for math, Mermaid source for a diagram, or a local image
/// path. Relative image paths resolve against `base_dir`.
pub fn render_asset(
    source: &str,
    kind: AssetKind,
    base_dir: Option<&Path>,
    format: AssetFormat,
) -> io::Result<RenderAsset> {
    render_asset_themed(source, kind, base_dir, format, AssetTheme::Light)
}

/// Render one media asset with an explicit native theme.
///
/// Exports use [`render_asset`] and therefore stay deterministic and light.
/// Reading mode uses this entry point so a dark diagram has its own palette and
/// cache entry.
pub(crate) fn render_asset_themed(
    source: &str,
    kind: AssetKind,
    base_dir: Option<&Path>,
    format: AssetFormat,
    theme: AssetTheme,
) -> io::Result<RenderAsset> {
    match kind {
        AssetKind::Math => graphics::math_asset(source.trim(), format),
        AssetKind::Mermaid => graphics::mermaid_asset_themed(source, format, theme),
        AssetKind::PlantUml => plantuml::asset(source, format, theme),
        AssetKind::Markmap => markmap::asset(source, format, theme),
        AssetKind::Image => graphics::image_asset(source, base_dir),
    }
}

/// Decode bytes that came from a local file or an explicitly requested HTTPS
/// image. This is shared with Reading so remote and local images use the same
/// dimension, SVG, and format limits.
pub(crate) fn image_asset_from_bytes(bytes: Vec<u8>) -> io::Result<RenderAsset> {
    graphics::image_asset_from_bytes(bytes)
}

/// Validate one standalone raw HTML image for the Rich editor.
///
/// This is the same conservative allowlist used by Reading and export: only a
/// single `<img>` tag with a safe local or HTTPS `src` and a bounded numeric
/// `width` survives. The host is responsible for checking the document's
/// `render_html` setting before calling this helper.
pub(crate) fn html_image_preview(line: &str) -> Option<(String, Option<f32>)> {
    html_image_preview_with_alt(line).map(|(src, width, _)| (src, width))
}

/// Sanitized raw HTML image plus its optional alt text. The Rich block index
/// uses the alt text for the loading label while keeping the same validation
/// path as [`html_image_preview`].
pub(crate) fn html_image_preview_with_alt(line: &str) -> Option<(String, Option<f32>, String)> {
    let image = html_sanitize::image_from_html(line)?;
    Some((image.src, image.width, image.alt))
}

/// Whether safe raw HTML is enabled for a complete Markdown source.
///
/// The Rich block index needs the same `render_html: false` opt-out as the
/// Reading parser. This reads only the bounded front matter.
pub(crate) fn source_render_html(source: &str) -> bool {
    front::split(source).0.render_html()
}

/// Match standalone table metadata written by Zorite.
pub(crate) fn is_table_style_comment(raw: &str) -> bool {
    let raw = raw.trim();
    raw.strip_suffix("-->")
        .is_some_and(|body| !body.contains(['\n', '\r']) && !body.contains("-->"))
        && zorite_markdown::syntax::table_style_marker(raw).is_some()
}

/// Source byte ranges for the same standalone disclosures used by export.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SourceDisclosure {
    pub opener: Range<usize>,
    pub closer: Range<usize>,
    pub open: bool,
}

pub(crate) fn has_disclosure_markup(source: &str) -> bool {
    source
        .as_bytes()
        .windows(b"<details".len())
        .any(|part| part.eq_ignore_ascii_case(b"<details"))
}

fn positioned_source_disclosures(
    input: &PositionedMarkdown<impl AsRef<str>>,
) -> Vec<SourceDisclosure> {
    if !input.front_matter().render_html()
        || !has_disclosure_markup(&input.source()[input.body_span()])
    {
        return Vec::new();
    }
    let events = input.raw_events();
    source_disclosure_pairs(
        |at| events.get(at).map(|item| &item.event),
        |at| events.get(at).map(|item| &item.span),
    )
}

/// HTML anchor IDs with one-based source lines for navigation in the editor.
#[cfg(test)]
pub(crate) fn html_anchor_lines(source: &str) -> Vec<(String, usize)> {
    positioned_html_anchors(&PositionedMarkdown::new(source))
}

fn positioned_html_anchors(input: &PositionedMarkdown<impl AsRef<str>>) -> Vec<(String, usize)> {
    let source = input.source();
    if !input.front_matter().render_html() || !source[input.body_span()].contains('<') {
        return Vec::new();
    }
    let mut line = 1;
    let mut previous = 0;
    let mut anchors = Vec::new();
    for positioned in input.raw_events() {
        let id = match &positioned.event {
            Event::Html(html) => html_sanitize::isolated_anchor(html),
            Event::InlineHtml(html) => html_sanitize::anchor_from_html(html),
            _ => None,
        };
        if let Some(id) = id {
            let start = positioned.span.start.max(previous);
            line += source[previous..start]
                .bytes()
                .filter(|&b| b == b'\n')
                .count();
            previous = start;
            anchors.push((id, line));
        }
    }
    anchors
}

/// Whether a Markdown or HTML image destination is a safe local path or HTTPS
/// URL. This is the image half of the shared HTML allowlist.
pub(crate) fn safe_image_source(source: &str) -> bool {
    html_sanitize::safe_image_source(source)
}

/// Parse the safe inline content of a `<details><summary>` header.
///
/// The summary lives inside a CommonMark HTML block, so Markdown inline syntax
/// in it is not parsed by the outer parser. Re-running the same options against
/// only the summary bytes recovers emphasis, links, code, math, and the
/// sanitizer's safe inline HTML without ever exposing raw attributes.
fn summary_inlines(raw: &str, render_html: bool, depth: usize) -> Vec<Inline> {
    if raw.trim().is_empty() {
        return Vec::new();
    }
    let events = markdown_input::fragment_events(raw)
        .map(|(event, span)| markdown_input::PositionedEvent::new(event.into_static(), span))
        .collect::<Vec<_>>();
    let events: Vec<Event<'static>> = obsidian::synthesize_events(raw, &events)
        .unwrap_or(events)
        .into_iter()
        .map(|positioned| positioned.event)
        .collect();
    let events = if render_html {
        html_sanitize::sanitize_events(events)
    } else {
        events
    };
    let mut parser = AstParser {
        events,
        at: 0,
        used_ids: std::collections::BTreeSet::new(),
        id_suffixes: HashMap::new(),
        seen_explicit_ids: std::collections::BTreeSet::new(),
        render_html,
        details_ends: HashMap::new(),
        origins: HashMap::new(),
    };
    parser.inlines(None, depth)
}

/// Parse CommonMark plus the fixed Inkling Markdown extensions.
pub fn parse_document(text: &str) -> Document {
    parse_document_with_metadata(text).document
}

#[derive(Clone)]
pub(crate) struct SourceHeading {
    pub level: usize,
    pub text: String,
    pub id: String,
    pub explicit_id: bool,
    pub line: usize,
}

/// Source navigation uses the rendered heading IDs and visible text. Keep the
/// one-based source position even when parsing normalized image destinations or
/// when the rendered title contains inline markup.
pub(crate) fn source_headings(source: &str, limit: usize) -> Vec<SourceHeading> {
    parsed_source_headings(&parse_document(source), source, limit)
}

pub(crate) fn parsed_source_headings(
    document: &Document,
    source: &str,
    limit: usize,
) -> Vec<SourceHeading> {
    fn collect<'a>(blocks: &'a [Block], result: &mut Vec<(usize, &'a Block)>, limit: usize) {
        for block in blocks {
            if result.len() == limit {
                return;
            }
            match block {
                Block::Heading {
                    source_range: Some(range),
                    ..
                } => {
                    result.push((range.start, block));
                }
                Block::Quote { blocks, .. }
                | Block::Footnote { blocks, .. }
                | Block::Details { blocks, .. } => collect(blocks, result, limit),
                Block::List { items, .. } => {
                    for item in items {
                        collect(&item.blocks, result, limit);
                    }
                }
                _ => {}
            }
        }
    }

    let mut blocks = Vec::new();
    collect(&document.blocks, &mut blocks, limit);
    blocks.sort_unstable_by_key(|(offset, _)| *offset);
    let mut previous = 0;
    let mut line = 1;
    blocks
        .into_iter()
        .filter_map(|(offset, block)| {
            let Block::Heading {
                level,
                inlines,
                id,
                explicit_id,
                ..
            } = block
            else {
                return None;
            };
            line += source[previous..offset]
                .bytes()
                .filter(|&b| b == b'\n')
                .count();
            previous = offset;
            Some(SourceHeading {
                level: usize::from(*level),
                text: plain_inlines(inlines),
                id: id.clone(),
                explicit_id: *explicit_id,
                line,
            })
        })
        .collect()
}

/// Parse a document and retain YAML front matter metadata separately.
///
/// The front matter is never emitted as document content. This function is an
/// additive API; [`parse_document`] retains its original signature. Raw HTML
/// uses the conservative allowlist in [`html_sanitize`] by default. A document
/// can set `render_html: false` in front matter to keep every raw HTML event,
/// including isolated safe anchors, as literal text. Unsupported or unsafe
/// markup remains literal in either mode.
pub fn parse_document_with_metadata(text: &str) -> ParsedDocument {
    let input = PositionedMarkdown::new(text);
    parse_positioned_document(&input)
}

/// Project the raw Markdown facts into the Reading and export AST. Sanitizer
/// output belongs to this projection and does not replace source facts.
pub(crate) fn parse_positioned_document(
    input: &PositionedMarkdown<impl AsRef<str>>,
) -> ParsedDocument {
    let events = input
        .projected_events()
        .iter()
        .enumerate()
        .map(|(index, positioned)| {
            ast_input_event(
                index,
                positioned.event.clone(),
                positioned.span.clone(),
                positioned.image_width,
            )
        })
        .collect();
    project_document(
        events,
        input.source(),
        input.front_matter().clone(),
        input.source_disclosures(),
    )
}

enum AstOrigin {
    Heading(Range<usize>),
    Image(TargetId, Option<f32>),
    Table(Range<usize>, Option<Vec<f32>>),
    HtmlBlock(Range<usize>),
}

fn ast_input_event(
    raw_index: usize,
    event: Event<'static>,
    span: Range<usize>,
    image_width: Option<f32>,
) -> html_sanitize::PositionedEvent<AstOrigin> {
    // Capture the projected ordinal before the sanitizer can insert or remove
    // events. ReferenceFacts assigns IDs over the same projected sequence.
    let origin = match event {
        Event::Start(Tag::Heading { .. }) => Some(AstOrigin::Heading(span)),
        Event::Start(Tag::Image { .. }) => Some(AstOrigin::Image(TargetId(raw_index), image_width)),
        Event::Start(Tag::Table(_)) => Some(AstOrigin::Table(span, None)),
        Event::Start(Tag::HtmlBlock) => Some(AstOrigin::HtmlBlock(span)),
        _ => None,
    };
    (event, origin)
}

fn project_document(
    mut events: Vec<html_sanitize::PositionedEvent<AstOrigin>>,
    source: &str,
    front_matter: FrontMatter,
    disclosures: &[SourceDisclosure],
) -> ParsedDocument {
    let render_html = front_matter.render_html();
    let events = if render_html {
        bind_table_widths(&mut events, source);
        html_sanitize::sanitize_positioned_events(events)
    } else {
        events
    };
    let mut origins = HashMap::new();
    let mut html_event_at = HashMap::new();
    let mut used_ids = std::collections::BTreeSet::new();
    let events: Vec<_> = events
        .into_iter()
        .enumerate()
        .map(|(index, (event, origin))| {
            match origin {
                Some(AstOrigin::HtmlBlock(span)) if !disclosures.is_empty() => {
                    html_event_at.insert(span.start, index);
                }
                Some(AstOrigin::HtmlBlock(_)) | None => {}
                Some(origin) => {
                    origins.insert(index, origin);
                }
            }
            if let Event::Start(Tag::Heading { id: Some(id), .. }) = &event {
                used_ids.insert(id.to_string());
            }
            event
        })
        .collect();
    let details_ends = disclosures
        .iter()
        .filter_map(|pair| {
            // Only real HTML blocks that survive sanitizing have raw origins.
            // A synthesized event cannot become either end of a disclosure.
            let &opener = html_event_at.get(&pair.opener.start)?;
            let &closer = html_event_at.get(&pair.closer.start)?;
            let after = events[closer + 1..]
                .iter()
                .position(|event| matches!(event, Event::End(TagEnd::HtmlBlock)))?
                + closer
                + 2;
            Some((opener, (closer, after)))
        })
        .collect();
    let mut parser = AstParser {
        events,
        at: 0,
        used_ids,
        id_suffixes: HashMap::new(),
        seen_explicit_ids: std::collections::BTreeSet::new(),
        render_html,
        details_ends,
        origins,
    };
    let blocks = parser.blocks(None, 0);
    let title = front_matter.title().map(str::to_string).or_else(|| {
        blocks.iter().find_map(|block| match block {
            Block::Heading {
                level: 1, inlines, ..
            } => Some(plain_inlines(inlines)),
            _ => None,
        })
    });
    ParsedDocument {
        document: Document { blocks, title },
        front_matter,
    }
}

fn bind_table_widths(events: &mut [html_sanitize::PositionedEvent<AstOrigin>], source: &str) {
    let mut previous_comment = None;
    let mut html_block = None;
    for (event, origin) in events {
        match (event, origin) {
            (Event::Start(Tag::HtmlBlock), Some(AstOrigin::HtmlBlock(span))) => {
                html_block = source
                    .get(span.clone())
                    .filter(|raw| is_table_style_comment(raw))
                    .map(|raw| (span.end, raw.trim()));
                previous_comment = None;
            }
            (Event::End(TagEnd::HtmlBlock), _) => {
                previous_comment = html_block.take();
            }
            (Event::Html(_) | Event::Text(_), _) if html_block.is_some() => {}
            (Event::Start(Tag::Table(_)), Some(AstOrigin::Table(span, widths))) => {
                if let Some((end, raw)) = previous_comment.take()
                    && source
                        .get(end..span.start)
                        .is_some_and(|prefix| !prefix.contains(['\r', '\n']))
                {
                    *widths = zorite_markdown::syntax::table_col_widths(raw);
                }
            }
            _ => previous_comment = None,
        }
    }
}

pub(crate) fn plain_inlines(inlines: &[Inline]) -> String {
    let mut out = String::new();
    append_plain(inlines, &mut out);
    out.trim().to_string()
}

fn append_plain(inlines: &[Inline], out: &mut String) {
    for inline in inlines {
        match inline {
            Inline::Text(text) | Inline::Code(text) | Inline::Footnote(text) => out.push_str(text),
            Inline::Math { source, .. } => out.push_str(source),
            Inline::Emphasis(children)
            | Inline::Strong(children)
            | Inline::Strikethrough(children)
            | Inline::Subscript(children)
            | Inline::Superscript(children) => append_plain(children, out),
            Inline::Link { children, .. } => append_plain(children, out),
            Inline::Image { alt, .. } => out.push_str(alt),
            Inline::Anchor(_) | Inline::SoftBreak | Inline::HardBreak => {}
        }
    }
}

// Bound the shared tree before Reading, HTML/PDF export, or even recursive
// destruction can visit it. Blocks and inlines draw from the same budget.
const MAX_AST_NESTING: usize = 32;

struct AstParser {
    events: Vec<Event<'static>>,
    at: usize,
    used_ids: std::collections::BTreeSet<String>,
    id_suffixes: HashMap<String, usize>,
    seen_explicit_ids: std::collections::BTreeSet<String>,
    render_html: bool,
    details_ends: HashMap<usize, (usize, usize)>,
    /// Surviving provenance, keyed by the AST parser's cursor for lookup.
    /// Image values still refer to their pre-sanitizer event IDs.
    origins: HashMap<usize, AstOrigin>,
}

/// Match only standalone raw HTML blocks within the same Markdown container.
/// The resulting spans belong to the original input, not sanitizer output.
fn source_disclosure_pairs<'a>(
    event_at: impl Fn(usize) -> Option<&'a Event<'static>>,
    span_at: impl Fn(usize) -> Option<&'a Range<usize>>,
) -> Vec<SourceDisclosure> {
    const MAX_NESTED_DETAILS: usize = 64;
    let mut pairs = Vec::new();
    let mut openers = vec![Vec::new()];
    let mut at = 0;
    while let Some(event) = event_at(at) {
        match event {
            Event::Start(Tag::HtmlBlock) => {
                let start = at;
                at += 1;
                let mut raw = String::new();
                while let Some(event) = event_at(at) {
                    at += 1;
                    match event {
                        Event::Html(text) => raw.push_str(text),
                        Event::End(TagEnd::HtmlBlock) => break,
                        _ => {}
                    }
                }
                let Some(span) = span_at(start) else { continue };
                let current = openers.last_mut().expect("root Markdown container");
                if let Some(header) = html_sanitize::details_open(&raw) {
                    current.push((span.clone(), header.open));
                } else if html_sanitize::details_close(&raw)
                    && let Some((opener, open)) = current.pop()
                    && current.len() < MAX_NESTED_DETAILS
                {
                    pairs.push(SourceDisclosure {
                        opener,
                        closer: span.clone(),
                        open,
                    });
                }
                continue;
            }
            Event::Start(_) => openers.push(Vec::new()),
            Event::End(_) if openers.len() > 1 => {
                openers.pop();
            }
            _ => {}
        }
        at += 1;
    }
    pairs.sort_unstable_by_key(|pair| pair.opener.start);
    pairs
}

fn read_html_block(events: &[Event<'static>], mut at: usize) -> (String, usize) {
    let mut raw = String::new();
    while let Some(event) = events.get(at) {
        at += 1;
        match event {
            Event::Html(value) => raw.push_str(value),
            Event::End(TagEnd::HtmlBlock) => break,
            _ => {}
        }
    }
    (raw, at)
}

impl AstParser {
    fn blocks(&mut self, stop: Option<TagEnd>, depth: usize) -> Vec<Block> {
        self.blocks_until(stop, self.events.len(), depth)
    }

    fn blocks_until(&mut self, stop: Option<TagEnd>, limit: usize, depth: usize) -> Vec<Block> {
        if depth >= MAX_AST_NESTING {
            let inlines = self.flat_content(stop, limit);
            return if inlines.is_empty() {
                Vec::new()
            } else {
                vec![Block::Paragraph(inlines)]
            };
        }

        let mut blocks = Vec::new();
        while self.at < limit {
            let event = self.events[self.at].clone();
            if let Some(stop) = stop {
                if matches!(&event, Event::End(end) if end_matches(*end, stop)) {
                    self.at += 1;
                    break;
                }
            }
            self.at += 1;
            let block = match event {
                Event::Start(Tag::Paragraph) => self.paragraph(depth),
                Event::Start(Tag::Heading { level, id, .. }) => {
                    let source_range = match self.origins.remove(&(self.at - 1)) {
                        Some(AstOrigin::Heading(span)) => Some(span),
                        _ => None,
                    };
                    let inlines = self.inlines(Some(TagEnd::Heading(level)), depth);
                    let text = plain_inlines(&inlines);
                    let explicit_id = id.is_some();
                    let id = match id {
                        Some(id) if self.seen_explicit_ids.insert(id.to_string()) => id.to_string(),
                        Some(id) => self.unique_heading_id(id.into_string()),
                        None => self.unique_heading_id(heading_slug(&text)),
                    };
                    Some(Block::Heading {
                        level: level as u8,
                        inlines,
                        id,
                        explicit_id,
                        source_range,
                    })
                }
                Event::Start(Tag::CodeBlock(kind)) => {
                    let language = match kind {
                        CodeBlockKind::Fenced(info) => info.split_whitespace().next().map(|info| {
                            let lower = info.to_ascii_lowercase();
                            AssetKind::from_fence(Some(&lower))
                                .and_then(AssetKind::fence_language)
                                .map_or(lower, str::to_owned)
                        }),
                        CodeBlockKind::Indented => None,
                    };
                    let mut text = String::new();
                    while let Some(event) = self.events.get(self.at) {
                        match event {
                            Event::Text(value) | Event::Code(value) => text.push_str(value),
                            Event::End(TagEnd::CodeBlock) => {
                                self.at += 1;
                                break;
                            }
                            _ => {}
                        }
                        self.at += 1;
                    }
                    Some(Block::CodeBlock { language, text })
                }
                Event::Start(Tag::BlockQuote(kind)) => {
                    let kind = kind.map(|kind| match kind {
                        pulldown_cmark::BlockQuoteKind::Note => tr!("备注", "Note"),
                        pulldown_cmark::BlockQuoteKind::Tip => tr!("提示", "Tip"),
                        pulldown_cmark::BlockQuoteKind::Important => tr!("重要", "Important"),
                        pulldown_cmark::BlockQuoteKind::Warning => tr!("警告", "Warning"),
                        pulldown_cmark::BlockQuoteKind::Caution => tr!("谨慎", "Caution"),
                    });
                    let blocks = self.blocks(Some(TagEnd::BlockQuote(None)), depth + 1);
                    Some(Block::Quote { kind, blocks })
                }
                Event::Start(Tag::List(start)) => {
                    let ordered = start.is_some();
                    let start = start.unwrap_or(1);
                    let mut items = Vec::new();
                    while let Some(Event::Start(Tag::Item)) = self.events.get(self.at).cloned() {
                        self.at += 1;
                        let (checked, first_paragraph) = match self.events.get(self.at..) {
                            Some([Event::TaskListMarker(value), ..]) => {
                                self.at += 1;
                                (Some(*value), None)
                            }
                            // Pulldown wraps loose list text in a paragraph before
                            // emitting the marker that belongs to the item.
                            Some(
                                [
                                    Event::Start(Tag::Paragraph),
                                    Event::TaskListMarker(value),
                                    ..,
                                ],
                            ) => {
                                let checked = Some(*value);
                                self.at += 2;
                                (checked, self.paragraph(depth + 1))
                            }
                            _ => (None, None),
                        };
                        let mut item_blocks = self.blocks(Some(TagEnd::Item), depth + 1);
                        if let Some(paragraph) = first_paragraph {
                            item_blocks.insert(0, paragraph);
                        }
                        items.push(ListItem {
                            checked,
                            blocks: item_blocks,
                        });
                    }
                    if matches!(self.events.get(self.at), Some(Event::End(TagEnd::List(_)))) {
                        self.at += 1;
                    }
                    Some(Block::List {
                        ordered,
                        start,
                        items,
                    })
                }
                Event::Start(Tag::Table(alignments)) => Some(self.table(alignments, depth)),
                Event::Start(Tag::FootnoteDefinition(label)) => {
                    let label = label.to_string();
                    let blocks = self.blocks(Some(TagEnd::FootnoteDefinition), depth + 1);
                    Some(Block::Footnote { label, blocks })
                }
                Event::Rule => Some(Block::Rule),
                Event::Start(Tag::HtmlBlock) => self.html_block(depth),
                Event::Start(Tag::DefinitionList) => {
                    let _ = self.blocks(Some(TagEnd::DefinitionList), depth + 1);
                    None
                }
                event if is_inline_event(&event) => {
                    let inlines = self.leading_inlines(event, depth);
                    if inlines.is_empty() {
                        None
                    } else {
                        Some(Block::Paragraph(inlines))
                    }
                }
                Event::End(_) => None,
                _ => None,
            };
            if let Some(block) = block {
                blocks.push(block);
            }
        }
        blocks
    }

    /// Handle a single HTML block. A standalone `<details>` header becomes a
    /// native disclosure when a matching closer exists; everything else keeps
    /// the original escaped-text or image/anchor behavior.
    fn html_block(&mut self, depth: usize) -> Option<Block> {
        let opener = self.at - 1;
        let (escaped, after) = read_html_block(&self.events, self.at);
        self.at = after;
        if let Some(&(end, after_end)) = self.details_ends.get(&opener)
            && let Some(header) = html_sanitize::details_open(&escaped)
        {
            let blocks = self.blocks_until(None, end, depth + 1);
            self.at = after_end;
            let summary = summary_inlines(header.summary.as_deref().unwrap_or(""), true, depth + 1);
            return Some(Block::Details {
                open: header.open,
                summary,
                blocks,
            });
        }
        if escaped.trim().is_empty() || (self.render_html && is_table_style_comment(&escaped)) {
            None
        } else if self.render_html
            && let Some(image) = html_sanitize::image_from_html(&escaped)
        {
            Some(Block::Paragraph(vec![Inline::Image {
                url: image.src,
                title: String::new(),
                alt: image.alt,
                width: image.width,
                source_id: None,
            }]))
        } else if self.render_html
            && let Some(id) = html_sanitize::isolated_anchor(&escaped)
        {
            Some(Block::Paragraph(vec![Inline::Anchor(id)]))
        } else {
            // The sanitizer expands the safe block allowlist into native events
            // before this pass. Anything still here is unsupported markup and
            // is preserved as escaped, selectable text.
            Some(Block::Paragraph(vec![Inline::Text(escaped)]))
        }
    }

    fn paragraph(&mut self, depth: usize) -> Option<Block> {
        let inlines = self.inlines(Some(TagEnd::Paragraph), depth);
        (!inlines.is_empty()).then_some(Block::Paragraph(inlines))
    }

    fn leading_inlines(&mut self, first: Event<'static>, depth: usize) -> Vec<Inline> {
        let mut result = Vec::new();
        if let Some(inline) = self.inline_event(first, depth) {
            result.push(inline);
        }
        while let Some(event) = self.events.get(self.at).cloned() {
            if !is_inline_event(&event) {
                break;
            }
            self.at += 1;
            if let Some(inline) = self.inline_event(event, depth) {
                result.push(inline);
            }
        }
        result
    }

    fn inlines(&mut self, stop: Option<TagEnd>, depth: usize) -> Vec<Inline> {
        if depth >= MAX_AST_NESTING {
            return self.flat_content(stop, self.events.len());
        }

        let mut result = Vec::new();
        while let Some(event) = self.events.get(self.at).cloned() {
            if let Some(stop) = stop {
                if matches!(&event, Event::End(end) if *end == stop) {
                    self.at += 1;
                    break;
                }
            }
            self.at += 1;
            if let Some(inline) = self.inline_event(event, depth) {
                result.push(inline);
            }
        }
        result
    }

    /// Keep the text of an overdeep region. Only the outer closing event
    /// finishes the scan; a nested closer of the same kind must not do so.
    fn flat_content(&mut self, stop: Option<TagEnd>, limit: usize) -> Vec<Inline> {
        let mut nested = 0usize;
        let mut inlines = Vec::new();
        let mut section_break = false;
        while self.at < limit {
            let event = &self.events[self.at];
            self.at += 1;
            let inline = match event {
                Event::Start(_) => {
                    nested += 1;
                    continue;
                }
                Event::End(end) => {
                    if nested == 0 && stop.is_some_and(|stop| end_matches(*end, stop)) {
                        break;
                    }
                    nested = nested.saturating_sub(1);
                    section_break |= matches!(
                        end,
                        TagEnd::Paragraph
                            | TagEnd::Heading(_)
                            | TagEnd::CodeBlock
                            | TagEnd::Item
                            | TagEnd::TableCell
                    );
                    continue;
                }
                Event::Text(text)
                | Event::Code(text)
                | Event::InlineMath(text)
                | Event::DisplayMath(text)
                | Event::Html(text)
                | Event::InlineHtml(text)
                | Event::FootnoteReference(text) => Inline::Text(text.to_string()),
                Event::HardBreak => Inline::HardBreak,
                Event::SoftBreak => Inline::SoftBreak,
                Event::TaskListMarker(checked) => {
                    Inline::Text(if *checked { "☑ " } else { "☐ " }.into())
                }
                Event::Rule => {
                    section_break = true;
                    continue;
                }
            };
            if section_break
                && !inlines.is_empty()
                && !matches!(inlines.last(), Some(Inline::HardBreak))
                && !matches!(inline, Inline::HardBreak)
            {
                inlines.push(Inline::HardBreak);
            }
            section_break = false;
            inlines.push(inline);
        }
        inlines
    }

    fn inline_event(&mut self, event: Event<'static>, depth: usize) -> Option<Inline> {
        match event {
            Event::Text(value) => Some(Inline::Text(value.to_string())),
            Event::Code(value) => Some(Inline::Code(value.to_string())),
            Event::InlineMath(value) => Some(Inline::Math {
                source: value.to_string(),
                display: false,
            }),
            Event::DisplayMath(value) => Some(Inline::Math {
                source: value.to_string(),
                display: true,
            }),
            Event::InlineHtml(value) | Event::Html(value) => Some(if self.render_html {
                if let Some(image) = html_sanitize::image_from_html(&value) {
                    Inline::Image {
                        url: image.src,
                        title: String::new(),
                        alt: image.alt,
                        width: image.width,
                        source_id: None,
                    }
                } else if let Some(id) = html_sanitize::anchor_from_html(&value) {
                    Inline::Anchor(id)
                } else {
                    Inline::Text(value.to_string())
                }
            } else {
                Inline::Text(value.to_string())
            }),
            Event::Start(Tag::Emphasis) => Some(Inline::Emphasis(
                self.inlines(Some(TagEnd::Emphasis), depth + 1),
            )),
            Event::Start(Tag::Strong) => Some(Inline::Strong(
                self.inlines(Some(TagEnd::Strong), depth + 1),
            )),
            Event::Start(Tag::Strikethrough) => Some(Inline::Strikethrough(
                self.inlines(Some(TagEnd::Strikethrough), depth + 1),
            )),
            Event::Start(Tag::Subscript) => Some(Inline::Subscript(
                self.inlines(Some(TagEnd::Subscript), depth + 1),
            )),
            Event::Start(Tag::Superscript) => Some(Inline::Superscript(
                self.inlines(Some(TagEnd::Superscript), depth + 1),
            )),
            Event::Start(Tag::Link {
                dest_url, title, ..
            }) => {
                let children = self.inlines(Some(TagEnd::Link), depth + 1);
                Some(Inline::Link {
                    url: dest_url.to_string(),
                    title: title.to_string(),
                    children,
                })
            }
            Event::Start(Tag::Image {
                dest_url, title, ..
            }) => {
                let (source_id, width) = match self.origins.remove(&(self.at - 1)) {
                    Some(AstOrigin::Image(id, width)) => (Some(id), width),
                    _ => (None, None),
                };
                let children = self.inlines(Some(TagEnd::Image), depth + 1);
                Some(Inline::Image {
                    url: dest_url.to_string(),
                    title: title.to_string(),
                    alt: plain_inlines(&children),
                    width,
                    source_id,
                })
            }
            Event::FootnoteReference(label) => Some(Inline::Footnote(label.to_string())),
            Event::SoftBreak => Some(Inline::SoftBreak),
            Event::HardBreak => Some(Inline::HardBreak),
            Event::TaskListMarker(checked) => {
                Some(Inline::Text(if checked { "☑ " } else { "☐ " }.into()))
            }
            _ => None,
        }
    }

    fn table(&mut self, alignments: Vec<Alignment>, depth: usize) -> Block {
        let (source_range, column_widths) = match self.origins.remove(&(self.at - 1)) {
            Some(AstOrigin::Table(span, widths)) => (Some(span), widths),
            _ => (None, None),
        };
        let mut headers = Vec::new();
        let mut rows = Vec::new();
        let mut in_head = false;
        // pulldown-cmark emits a TableHead whose direct children are cells;
        // unlike body rows, there is no TableRow wrapper around the header.
        // Keep a separate header row so both layouts commit the same cells.
        let mut header_row = Vec::new();
        let mut row = Vec::new();
        while let Some(event) = self.events.get(self.at).cloned() {
            self.at += 1;
            match event {
                Event::Start(Tag::TableHead) => {
                    in_head = true;
                    header_row.clear();
                }
                Event::End(TagEnd::TableHead) => {
                    if !header_row.is_empty() {
                        headers = std::mem::take(&mut header_row);
                    }
                    in_head = false;
                }
                Event::Start(Tag::TableRow) => row.clear(),
                Event::End(TagEnd::TableRow) => {
                    if !row.is_empty() {
                        if in_head {
                            headers = std::mem::take(&mut row);
                        } else {
                            rows.push(std::mem::take(&mut row));
                        }
                    }
                }
                Event::Start(Tag::TableCell) => {
                    let cell = self.inlines(Some(TagEnd::TableCell), depth);
                    if in_head {
                        header_row.push(cell);
                    } else {
                        row.push(cell);
                    }
                }
                Event::End(TagEnd::Table) => break,
                _ => {}
            }
        }
        Block::Table {
            alignments,
            headers,
            rows,
            source_range,
            column_widths,
        }
    }
}

fn is_inline_event(event: &Event<'static>) -> bool {
    matches!(
        event,
        Event::Text(_)
            | Event::Code(_)
            | Event::InlineMath(_)
            | Event::DisplayMath(_)
            | Event::InlineHtml(_)
            | Event::Html(_)
            | Event::FootnoteReference(_)
            | Event::SoftBreak
            | Event::HardBreak
            | Event::TaskListMarker(_)
            | Event::Start(
                Tag::Emphasis
                    | Tag::Strong
                    | Tag::Strikethrough
                    | Tag::Subscript
                    | Tag::Superscript
                    | Tag::Link { .. }
                    | Tag::Image { .. }
            )
    )
}

fn end_matches(actual: TagEnd, expected: TagEnd) -> bool {
    match (actual, expected) {
        (TagEnd::BlockQuote(_), TagEnd::BlockQuote(_)) => true,
        _ => actual == expected,
    }
}

pub(crate) fn heading_slug(text: &str) -> String {
    let mut base = String::new();
    let mut dash = false;
    for c in text.chars().flat_map(char::to_lowercase) {
        if c.is_alphanumeric() || c == '_' || c == '-' {
            if dash && !base.is_empty() {
                base.push('-');
            }
            dash = false;
            base.push(c);
        } else {
            dash = true;
        }
    }
    base = base.trim_matches('-').to_string();
    if base.is_empty() {
        base.push_str("section");
    }
    base
}

impl AstParser {
    fn unique_heading_id(&mut self, base: String) -> String {
        if self.used_ids.insert(base.clone()) {
            return base;
        }
        let mut suffix = *self.id_suffixes.get(&base).unwrap_or(&2);
        loop {
            let candidate = format!("{base}-{suffix}");
            suffix += 1;
            if self.used_ids.insert(candidate.clone()) {
                self.id_suffixes.insert(base, suffix);
                return candidate;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deep_quotes_preserve_text_and_keep_following_blocks_in_html() {
        let prefix = ">".repeat(10_000);
        let source = format!("{prefix} first\n{prefix}\n{prefix} second\n\n# After");
        let document = parse_document(&source);
        let mut blocks = &document.blocks[..];
        let mut levels = 0;
        while let Some(Block::Quote {
            blocks: children, ..
        }) = blocks.first()
        {
            levels += 1;
            blocks = children;
        }
        assert_eq!(levels, MAX_AST_NESTING);
        assert!(matches!(blocks,
            [Block::Paragraph(inlines)] if matches!(inlines.as_slice(),
                [Inline::Text(first), Inline::HardBreak, Inline::Text(second)]
                    if first == "first" && second == "second")
        ));
        let exported = html::render(&document, &FrontMatter::default(), None, None);
        assert!(exported.contains("first<br>\nsecond"));
        assert!(exported.contains("</blockquote><h1 id=\"after\">After</h1>"));
    }

    #[test]
    fn mixed_lists_and_inline_html_share_the_nesting_limit() {
        let prefix = ">".repeat(MAX_AST_NESTING - 2);
        let inline = format!("{}inside{}", "<b>".repeat(80), "</b>".repeat(80));
        let source = format!("{prefix} - {inline} followed\n\nordinary **bold**");
        let document = parse_document(&source);
        let mut blocks = &document.blocks[..];
        while let Some(Block::Quote {
            blocks: children, ..
        }) = blocks.first()
        {
            blocks = children;
        }
        let [Block::List { items, .. }] = blocks else {
            panic!("list expected");
        };
        let [Block::Paragraph(inlines)] = items[0].blocks.as_slice() else {
            panic!("list paragraph expected");
        };
        assert!(matches!(inlines.as_slice(),
            [Inline::Strong(inner), Inline::Text(followed)]
                if matches!(inner.as_slice(), [Inline::Text(text)] if text == "inside")
                    && followed.trim() == "followed"
        ));
        assert!(
            matches!(document.blocks.last(), Some(Block::Paragraph(inlines))
                if matches!(inlines.as_slice(), [Inline::Text(_), Inline::Strong(_)])
            )
        );
    }

    #[test]
    fn parses_gfm_and_math() {
        let document =
            parse_document("# Demo\n\n- [x] done\n\n| A | B |\n| :- | -: |\n| 1 | 2 |\n\n$x^2$");
        assert!(matches!(
            document.blocks[0],
            Block::Heading { level: 1, .. }
        ));
        let has_table = document
            .blocks
            .iter()
            .any(|b| matches!(b, Block::Table { .. }));
        assert!(has_table);
        let html = html::render(&document, &FrontMatter::default(), None, None);
        assert!(html.contains("<table>"));
        assert!(html.contains("☑"));
        assert!(html.contains("class=\"math-inline\""));
    }

    #[test]
    fn fixed_profile_parses_heading_ids_and_footnotes() {
        let document = parse_document(
            "# Intro {#shared}\n\nRead this[^source].\n\n[^source]: Footnote body\n",
        );
        assert!(matches!(
            &document.blocks[0],
            Block::Heading { id, .. } if id == "shared"
        ));
        assert!(document.blocks.iter().any(|block| matches!(
            block,
            Block::Paragraph(inlines)
                if inlines.iter().any(|inline| matches!(inline, Inline::Footnote(label) if label == "source"))
        )));
        assert!(document.blocks.iter().any(|block| matches!(
            block,
            Block::Footnote { label, .. } if label == "source"
        )));
    }

    #[test]
    fn table_header_cells_are_parsed_without_a_table_row_wrapper() {
        let document = parse_document("| Name | Score |\n| :--- | ---: |\n| Ada | 42 |\n");
        let Block::Table {
            alignments,
            headers,
            rows,
            ..
        } = &document.blocks[0]
        else {
            panic!("table block");
        };
        assert_eq!(
            alignments,
            &[Alignment::Left, Alignment::Right],
            "column alignment must survive parsing"
        );
        assert_eq!(headers.len(), 2, "the semantic header row was dropped");
        assert_eq!(plain_inlines(&headers[0]), "Name");
        assert_eq!(plain_inlines(&headers[1]), "Score");
        assert_eq!(rows.len(), 1);
        assert_eq!(plain_inlines(&rows[0][0]), "Ada");
        assert_eq!(plain_inlines(&rows[0][1]), "42");
    }

    #[test]
    fn html_image_preview_uses_the_shared_allowlist_and_width() {
        assert_eq!(
            html_image_preview(
                r#"<img src="https://miaoyan.app/assets/notes/liaozhai.jpg" width="500">"#
            ),
            Some((
                "https://miaoyan.app/assets/notes/liaozhai.jpg".to_owned(),
                Some(500.0)
            ))
        );
        assert_eq!(
            html_image_preview(r#"<img src="/i/local.png" width="240px">"#),
            Some(("/i/local.png".to_owned(), Some(240.0)))
        );
        assert_eq!(
            html_image_preview(r#"<img src="https://example.com/a.png" onerror="alert(1)">"#),
            Some(("https://example.com/a.png".to_owned(), None))
        );
        assert!(html_image_preview(r#"<img src="javascript:alert(1)">"#).is_none());
        assert!(html_image_preview(r#"<img src="data:image/png;base64,AAAA">"#).is_none());
        assert!(
            html_image_preview(r#"<img src="https://example.com/a.png"> trailing text"#).is_none(),
            "HTML mixed with text must stay literal"
        );
    }

    #[test]
    fn source_render_html_reads_only_explicit_false_front_matter() {
        assert!(source_render_html(
            "---\nrender_html: true\n---\n<img src=\"/i/a.png\">\n"
        ));
        assert!(!source_render_html(
            "---\nrender_html: false\n---\n<img src=\"/i/a.png\">\n"
        ));
        assert!(source_render_html("<img src=\"/i/a.png\">\n"));
    }

    #[test]
    fn editor_anchor_lines_follow_rendered_html_and_preserve_source_offsets() {
        let source = "\u{feff}---\r\ntitle: Test\r\n---\r\n\r\n<a id=\"intro\"></a>\r\n\r\n\x60<a id=\"literal\"></a>\x60 and <a id=\"here\"></a> text\r\n\r\n\x60\x60\x60html\r\n<a id=\"code\"></a>\r\n\x60\x60\x60\r\n";
        assert_eq!(
            html_anchor_lines(source),
            [("intro".into(), 5), ("here".into(), 7)]
        );
        assert!(
            html_anchor_lines("---\nrender_html: false\n---\n\n<a id=\"disabled\"></a>").is_empty()
        );
    }

    #[test]
    fn markup_image_sources_match_the_html_allowlist() {
        assert!(safe_image_source("/i/architecture.png"));
        assert!(safe_image_source(
            "/Users/alice/Library/Application Support/app/picture.png"
        ));
        assert!(safe_image_source("https://example.com/a.png"));
        assert!(!safe_image_source("https://example.com/a picture.png"));
        assert!(!safe_image_source("http://example.com/a.png"));
        assert!(!safe_image_source("javascript:alert(1)"));
        assert!(!safe_image_source("data:image/png;base64,AAAA"));
        assert!(!safe_image_source("//example.com/a.png"));
    }

    #[test]
    fn parsing_an_absolute_image_path_with_spaces_produces_native_image_media() {
        let source = "![shot](/Users/alice/Library/Application Support/app/shot.png)\n";
        let document = parse_document(source);
        let Block::Paragraph(inlines) = &document.blocks[0] else {
            panic!("image paragraph");
        };
        assert!(matches!(
            &inlines[0],
            Inline::Image { url, alt, .. }
                if url == "/Users/alice/Library/Application%20Support/app/shot.png"
                    && alt == "shot"
        ));
    }

    #[test]
    fn tight_list_keeps_links_and_formatting() {
        let document = parse_document("- [top](#demo-top) with **bold** and `code`");
        let Block::List { items, .. } = &document.blocks[0] else {
            panic!("list");
        };
        let inlines = match &items[0].blocks[0] {
            Block::Paragraph(inlines) => inlines,
            other => panic!("unexpected block {other:?}"),
        };
        assert!(
            inlines
                .iter()
                .any(|inline| matches!(inline, Inline::Link { url, .. } if url == "#demo-top"))
        );
        assert!(
            inlines
                .iter()
                .any(|inline| matches!(inline, Inline::Strong(_)))
        );
        assert!(
            inlines
                .iter()
                .any(|inline| matches!(inline, Inline::Code(_)))
        );
    }

    #[test]
    fn loose_tasks_keep_state_and_all_item_paragraphs() {
        let source = "- [x] **First**\n\n  Continuation.\n\n- [ ] Second\n\n# Gap\n\n- [x] Tight\n";
        let document = parse_document(source);
        let [
            Block::List { items, .. },
            Block::Heading { .. },
            Block::List { items: tight, .. },
        ] = document.blocks.as_slice()
        else {
            panic!("expected two separate lists");
        };
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].checked, Some(true));
        assert!(matches!(
            items[0].blocks.as_slice(),
            [Block::Paragraph(first), Block::Paragraph(rest)]
                if matches!(first.as_slice(), [Inline::Strong(_)])
                    && plain_inlines(first) == "First"
                    && plain_inlines(rest) == "Continuation."
        ));
        for (item, checked, text) in [(&items[1], false, "Second"), (&tight[0], true, "Tight")] {
            assert_eq!(item.checked, Some(checked));
            assert!(matches!(
                item.blocks.as_slice(),
                [Block::Paragraph(inlines)] if plain_inlines(inlines) == text
            ));
        }
    }

    #[test]
    fn single_tilde_uses_gfm_strikethrough_instead_of_subscript() {
        let source = "~过期 scenarioSet暂时下个周期清理（过期9.5KW，共1.6亿）~";
        let document = parse_document(source);
        let Block::Paragraph(inlines) = &document.blocks[0] else {
            panic!("expected paragraph, got {:?}", document.blocks);
        };
        assert!(
            matches!(inlines.as_slice(), [Inline::Strikethrough(_)]),
            "single-tilde GFM deletion must not be interpreted as subscript: {inlines:?}"
        );
    }

    #[test]
    fn parses_details_summary_and_markdown_body_without_touching_source() {
        let source = "<details>\n<summary>Mac 上的快捷键</summary>\n\n#### 窗口操作\n\n- A **Markdown** item.\n\n</details>\n";
        let document = parse_document(source);
        let Block::Details {
            open,
            summary,
            blocks,
        } = &document.blocks[0]
        else {
            panic!("expected details block, got {:?}", document.blocks);
        };
        assert!(!open);
        assert_eq!(plain_inlines(summary), "Mac 上的快捷键");
        assert!(matches!(
            blocks.first(),
            Some(Block::Heading { level: 4, .. })
        ));
        assert!(
            blocks
                .iter()
                .any(|block| matches!(block, Block::List { .. }))
        );
        assert!(
            format!("{document:?}").contains("Markdown"),
            "body Markdown stays in the native tree"
        );
        assert_eq!(
            source,
            "<details>\n<summary>Mac 上的快捷键</summary>\n\n#### 窗口操作\n\n- A **Markdown** item.\n\n</details>\n"
        );
    }

    #[test]
    fn details_boolean_open_and_safe_inline_summary_are_native() {
        let source = "<details open onclick=\"alert(1)\">\n<summary>A <strong>bold</strong> **and** `code` [link](https://example.com)</summary>\n\nbody\n\n</details>\n";
        let document = parse_document(source);
        let Block::Details {
            open,
            summary,
            blocks,
        } = &document.blocks[0]
        else {
            panic!("expected details block");
        };
        assert!(open);
        assert_eq!(plain_inlines(summary), "A bold and code link");
        assert!(
            summary
                .iter()
                .any(|inline| matches!(inline, Inline::Strong(_)))
        );
        assert!(
            summary
                .iter()
                .any(|inline| matches!(inline, Inline::Code(_)))
        );
        assert!(summary.iter().any(|inline| matches!(
            inline,
            Inline::Link { url, .. } if url == "https://example.com"
        )));
        assert!(!format!("{document:?}").contains("onclick"));
        assert!(matches!(blocks.first(), Some(Block::Paragraph(_))));
    }

    #[test]
    fn nested_details_remain_native_disclosures() {
        let source = "<details open>\n<summary>Outer</summary>\n\nOuter body\n\n<details>\n<summary>Inner</summary>\n\nInner body\n\n</details>\n\n</details>\n";
        let document = parse_document(source);
        let Block::Details {
            open,
            summary,
            blocks,
        } = &document.blocks[0]
        else {
            panic!("expected outer details block");
        };
        assert!(open);
        assert_eq!(plain_inlines(summary), "Outer");
        let inner = blocks
            .iter()
            .find_map(|block| match block {
                Block::Details { open, summary, .. } => Some((*open, plain_inlines(summary))),
                _ => None,
            })
            .expect("nested details");
        assert!(!inner.0);
        assert_eq!(inner.1, "Inner");
        assert!(blocks.iter().any(|block| matches!(
            block,
            Block::Paragraph(inlines)
                if inlines.iter().any(|inline| matches!(inline, Inline::Text(text) if text.contains("Outer body")))
        )));
    }

    #[test]
    fn disclosure_tags_cannot_pair_across_markdown_containers() {
        let source = "> <details>\n> <summary>Quoted summary</summary>\n>\n> Quoted content\n\nUnquoted content\n\n</details>\n\nFollowing content";
        let document = parse_document(source);
        assert!(matches!(
            &document.blocks[..],
            [
                Block::Quote { blocks, .. },
                Block::Paragraph(unquoted),
                Block::Paragraph(closer),
                Block::Paragraph(following)
            ] if !blocks.iter().any(|block| matches!(block, Block::Details { .. }))
                && plain_inlines(unquoted) == "Unquoted content"
                && plain_inlines(closer).trim() == "</details>"
                && plain_inlines(following) == "Following content"
        ));
    }

    #[test]
    fn table_style_comments_stay_out_of_rendered_tables() {
        let source = concat!(
            "<!-- table:grid cols=125,102 -->\n| a | b |\n|---|---|\n| c | d |\n\n",
            "```html\n<!-- table:minimal -->\n```\n\n",
            "<!-- table:grid --> visible text\n"
        );
        let document = parse_document(source);
        assert!(matches!(
            &document.blocks[..],
            [Block::Table { .. }, Block::CodeBlock { text, .. }, Block::Paragraph(trailing)]
                if text.contains("<!-- table:minimal -->")
                    && plain_inlines(trailing).contains("visible text")
        ));
        assert!(matches!(
            &document.blocks[0],
            Block::Table { column_widths: Some(widths), .. } if widths == &[125., 102.]
        ));
        let exported = html::render(&document, &FrontMatter::default(), None, None);
        assert!(exported.contains("<table>"));
        assert!(!exported.contains("cols=125,102"));
    }

    #[test]
    fn table_column_widths_bind_only_an_adjacent_marker_in_the_same_container() {
        let table = "| a | b |\r\n|---|---|\r\n| c | d |\r\n";
        let marker = "<!-- table:grid cols=125,102 -->\r\n";
        let quoted = format!("{marker}{table}")
            .split_inclusive('\n')
            .map(|line| format!("> {line}"))
            .collect::<String>();
        let document = parse_document(&quoted);
        assert!(matches!(
            &document.blocks[..],
            [Block::Quote { blocks, .. }]
                if matches!(&blocks[..], [Block::Table { column_widths: Some(widths), .. }] if widths == &[125., 102.])
        ));
        for detached in [
            format!("{marker}\r\n{table}"),
            format!("> {marker}{table}"),
            format!("```html\r\n{marker}```\r\n{table}"),
            format!("---\r\nrender_html: false\r\n---\r\n{marker}{table}"),
        ] {
            let document = parse_document(&detached);
            assert!(
                document.blocks.iter().any(|block| matches!(
                    block,
                    Block::Table {
                        column_widths: None,
                        ..
                    }
                )),
                "{detached:?}: {:?}",
                document.blocks
            );
        }
    }

    #[test]
    fn details_stay_literal_for_disabled_html_fences_and_unbalanced_markup() {
        let disabled_source = "---\nrender_html: false\n---\n<details>\n<summary>Hidden</summary>\n\nbody\n\n</details>\n";
        let disabled = parse_document(disabled_source);
        assert!(
            !disabled
                .blocks
                .iter()
                .any(|block| matches!(block, Block::Details { .. }))
        );
        assert!(
            format!("{:?}", disabled.blocks).contains("<details>"),
            "render_html:false keeps the raw tags as selectable text"
        );

        let fenced =
            parse_document("```html\n<details>\n<summary>Code</summary>\n\n</details>\n```\n");
        let Block::CodeBlock { text, .. } = &fenced.blocks[0] else {
            panic!("expected code block");
        };
        assert!(text.contains("<details>"));
        assert!(!matches!(fenced.blocks[0], Block::Details { .. }));

        let unbalanced = parse_document("<details>\n<summary>Missing close</summary>\n\nbody\n");
        assert!(
            !unbalanced
                .blocks
                .iter()
                .any(|block| matches!(block, Block::Details { .. }))
        );
        assert!(format!("{:?}", unbalanced.blocks).contains("<details>"));
    }
}
