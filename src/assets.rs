//! Local image import for Markdown documents.
//!
//! Imports are blocking filesystem operations, so callers should run them on a
//! background executor. Inputs are read-only. Identical images reuse an existing
//! file in the sibling `<document-stem>.assets` directory; new images are
//! published under unique names.

use std::{
    fs,
    io::{self, Read, Seek, SeekFrom},
    path::{Component, Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use pulldown_cmark::{Event, Options, Parser, Tag};

use crate::durability::sync_directory;

const MAX_IMPORT_BYTES: u64 = 128 * 1024 * 1024;
const MAX_UNIQUE_ATTEMPTS: usize = 256;
static NEXT_ASSET: AtomicU64 = AtomicU64::new(0);
static ASSET_IMPORT_LOCK: Mutex<()> = Mutex::new(());

/// Imports a local image beside `document_path` and returns a Markdown image
/// link relative to the document directory. The input file is never modified.
pub fn import_file(document_path: &Path, input_path: &Path) -> io::Result<String> {
    let document_dir = document_directory(document_path)?;
    let metadata = fs::symlink_metadata(input_path)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(invalid(tr!(
            "只能导入图片文件（不支持文件夹或快捷方式）",
            "Only image files can be imported (folders and shortcuts are not supported)"
        )));
    }
    if metadata.len() > MAX_IMPORT_BYTES {
        return Err(invalid(tr!(
            "图片超过 128 MiB，请压缩或缩小后重试",
            "The image exceeds 128 MiB; compress or resize it and try again"
        )));
    }
    let extension = input_path
        .extension()
        .and_then(|extension| extension.to_str())
        .ok_or_else(|| {
            invalid(tr!(
                "无法识别图片格式，请使用 PNG、JPEG、WebP 或 GIF",
                "Unrecognized image format; use PNG, JPEG, WebP, or GIF"
            ))
        })?;
    let extension = normalize_image_extension(extension)?;
    let prefix = input_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(sanitize_component)
        .unwrap_or_else(|| "image".into());
    let file = fs::File::open(input_path)?;
    let opened = file.metadata()?;
    if !opened.is_file()
        || opened.len() != metadata.len()
        || opened.modified().ok() != metadata.modified().ok()
    {
        return Err(invalid(tr!(
            "图片在导入期间被替换，请重试",
            "The image was replaced during import; try again"
        )));
    }
    import_reader(
        &document_dir,
        document_path,
        file,
        opened.len(),
        &prefix,
        &extension,
    )
}

/// Returns the existing sibling asset directory for a document without
/// creating it. Symlinked or misplaced asset directories are rejected.
pub(crate) fn managed_assets_directory(document_path: &Path) -> io::Result<Option<PathBuf>> {
    let document_dir = document_directory(document_path)?;
    let directory = asset_directory_path(&document_dir, document_path);
    match fs::symlink_metadata(&directory) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(invalid(tr!(
                    "图片目录位置被其他文件占用",
                    "The image folder location is used by another file"
                )));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    let canonical = directory.canonicalize()?;
    if !canonical.starts_with(&document_dir) {
        return Err(invalid(tr!(
            "图片目录超出文档文件夹",
            "The image folder is outside the document folder"
        )));
    }
    Ok(Some(canonical))
}

#[cfg(test)]
pub fn existing_assets_directory(document_path: &Path) -> io::Result<Option<PathBuf>> {
    managed_assets_directory(document_path)
}

/// Rewrites relative Markdown link destinations that point into the managed
/// `<stem>.assets` directory named `old_name` so they use `new_name` instead.
///
/// Only Markdown inline link/image destinations (`[...](...)`), reference
/// definitions (`[label]: ...`) and quoted URL-bearing HTML attributes (`src`,
/// `href`, `srcset`, `poster`, …) are touched. Each Markdown construct is
/// parsed as a whole, so a `](` inside a destination or its title is preserved,
/// and every relevant attribute of an HTML tag is visited. Prose, fenced and
/// indented code blocks, HTML `<pre>`/`<code>` elements, HTML comments and
/// inline code spans keep their text, and absolute URLs never match because the
/// old name must start the destination. Inline code spans are paired only
/// within one Markdown paragraph, so stray backticks in separate paragraphs
/// cannot hide a real link. The first path component is percent-decoded before
/// comparison, so raw, mixed-case and partially encoded spellings all match;
/// both `/` and `\` separators are accepted.
pub(crate) fn rewrite_asset_links(text: &str, old_name: &str, new_name: &str) -> String {
    let new_encoded = percent_encode_component(new_name);
    rewrite_asset_links_with(text, old_name, new_name, &new_encoded)
}

/// Rewrites destinations that start with `old_name` so the relative path
/// `prefix` replaces it. Unlike [`rewrite_asset_links`], `prefix` may contain
/// `..` components, which is what a sibling note needs after the asset folder
/// moves to a different folder under the same name.
pub(crate) fn rewrite_asset_links_to_prefix(text: &str, old_name: &str, prefix: &Path) -> String {
    match encode_relative_prefix(prefix) {
        Some((raw, encoded)) => rewrite_asset_links_with(text, old_name, &raw, &encoded),
        None => text.to_owned(),
    }
}

/// Joins `prefix` with `/` and builds both raw and percent-encoded spellings.
fn encode_relative_prefix(prefix: &Path) -> Option<(String, String)> {
    let mut raw = String::new();
    let mut encoded = String::new();
    for (index, component) in prefix.components().enumerate() {
        if index > 0 {
            raw.push('/');
            encoded.push('/');
        }
        match component {
            Component::ParentDir => {
                raw.push_str("..");
                encoded.push_str("..");
            }
            Component::Normal(name) => {
                let name = name.to_str()?;
                raw.push_str(&raw_prefix_component(name));
                encoded.push_str(&percent_encode_component(name));
            }
            _ => return None,
        }
    }
    (!raw.is_empty()).then_some((raw, encoded))
}

/// Keeps a component readable when it is already safe inside a Markdown link
/// destination, and percent-encodes it otherwise (spaces, parentheses, quotes,
/// escapes, reserved delimiters, or control characters).
fn raw_prefix_component(name: &str) -> String {
    let safe = name.chars().all(|character| {
        !character.is_whitespace()
            && !character.is_control()
            && !matches!(
                character,
                '(' | ')' | '<' | '>' | '"' | '\'' | '\\' | '#' | '?' | '%' | '[' | ']' | ':'
            )
    });
    if safe {
        name.to_owned()
    } else {
        percent_encode_component(name)
    }
}

fn rewrite_asset_links_with(
    text: &str,
    old_name: &str,
    new_raw: &str,
    new_encoded: &str,
) -> String {
    if old_name == new_raw {
        return text.to_owned();
    }
    let protected = protected_ranges(text);
    // One parser pass for all reference-definition candidates, so renaming a
    // folder with many definitions stays linear instead of reparsing per line.
    let inline_events = paragraph_inline_ranges(text);
    let mut output = String::with_capacity(text.len());
    let mut cursor = 0;
    let mut protected_cursor = 0;
    while cursor < text.len() {
        while protected_cursor < protected.len() && protected[protected_cursor].1 <= cursor {
            protected_cursor += 1;
        }
        if let Some(&(start, end)) = protected.get(protected_cursor)
            && start <= cursor
        {
            output.push_str(&text[cursor..end]);
            cursor = end;
            continue;
        }
        // Consume a whole HTML tag once so `srcset` and the other URL-bearing
        // attributes are rewritten, while attribute values (alt text, titles)
        // are never scanned as Markdown or as further attributes.
        if text.as_bytes()[cursor] == b'<'
            && text
                .as_bytes()
                .get(cursor + 1)
                .is_some_and(|byte| byte.is_ascii_alphabetic())
            && let Some(tag_end) = html_tag_end(text, cursor)
        {
            output.push_str(&rewrite_html_tag(
                &text[cursor..tag_end + 1],
                old_name,
                new_raw,
                new_encoded,
            ));
            cursor = tag_end + 1;
            continue;
        }
        // Consume a complete Markdown link or reference definition, rewriting
        // only the destination and copying its title verbatim.
        if let Some((end, rewritten)) = rewrite_markdown_construct(
            text,
            cursor,
            &protected,
            &inline_events,
            old_name,
            new_raw,
            new_encoded,
        ) {
            output.push_str(&rewritten);
            cursor = end;
            continue;
        }
        let character = text[cursor..]
            .chars()
            .next()
            .expect("cursor is a char boundary");
        output.push(character);
        cursor += character.len_utf8();
    }
    output
}

/// Attributes whose quoted values name a URL that may point into the managed
/// asset directory. `srcset` carries a candidate list instead of one URL.
fn is_url_attribute(name: &str) -> bool {
    [
        "src",
        "href",
        "srcset",
        "poster",
        "data",
        "action",
        "formaction",
        "cite",
        "background",
        "longdesc",
        "usemap",
        "xlink:href",
        "manifest",
    ]
    .iter()
    .any(|candidate| name.eq_ignore_ascii_case(candidate))
}

/// Rewrites every quoted URL-bearing attribute of one opening HTML tag.
fn rewrite_html_tag(tag: &str, old_name: &str, new_raw: &str, new_encoded: &str) -> String {
    let bytes = tag.as_bytes();
    let mut output = String::with_capacity(tag.len());
    output.push('<');
    let mut position = 1;
    while position < bytes.len()
        && !bytes[position].is_ascii_whitespace()
        && !matches!(bytes[position], b'/' | b'>')
    {
        position += 1;
    }
    output.push_str(&tag[1..position]);
    while position < bytes.len() {
        let whitespace_start = position;
        while position < bytes.len() && bytes[position].is_ascii_whitespace() {
            position += 1;
        }
        output.push_str(&tag[whitespace_start..position]);
        if position >= bytes.len() {
            break;
        }
        if matches!(bytes[position], b'/' | b'>') {
            output.push_str(&tag[position..]);
            return output;
        }
        let name_start = position;
        while position < bytes.len()
            && !bytes[position].is_ascii_whitespace()
            && !matches!(bytes[position], b'=' | b'/' | b'>')
        {
            position += 1;
        }
        let name = &tag[name_start..position];
        output.push_str(name);
        let spacer_start = position;
        while position < bytes.len() && bytes[position].is_ascii_whitespace() {
            position += 1;
        }
        if bytes.get(position) != Some(&b'=') {
            // Boolean attribute, or whitespace before the next attribute.
            output.push_str(&tag[spacer_start..position]);
            continue;
        }
        output.push_str(&tag[spacer_start..=position]);
        position += 1;
        let spacer_start = position;
        while position < bytes.len() && bytes[position].is_ascii_whitespace() {
            position += 1;
        }
        output.push_str(&tag[spacer_start..position]);
        let quote = match bytes.get(position) {
            Some(&quote) if matches!(quote, b'"' | b'\'') => quote,
            _ => {
                // HTML permits unquoted attribute values. A managed asset URL
                // is rewritten the same way as a quoted one, but the value
                // stays unquoted and cannot contain whitespace.
                let value_start = position;
                while position < bytes.len()
                    && !bytes[position].is_ascii_whitespace()
                    && bytes[position] != b'>'
                {
                    position += 1;
                }
                let value = &tag[value_start..position];
                if is_url_attribute(name) {
                    if name.eq_ignore_ascii_case("srcset") {
                        output.push_str(&rewrite_srcset(value, old_name, new_raw, new_encoded));
                    } else {
                        output.push_str(&rewrite_asset_value(
                            value,
                            old_name,
                            new_raw,
                            new_encoded,
                        ));
                    }
                } else {
                    output.push_str(value);
                }
                continue;
            }
        };
        position += 1;
        let value_start = position;
        while position < bytes.len() && bytes[position] != quote {
            position += 1;
        }
        let value = &tag[value_start..position];
        output.push(quote as char);
        if is_url_attribute(name) {
            if name.eq_ignore_ascii_case("srcset") {
                output.push_str(&rewrite_srcset(value, old_name, new_raw, new_encoded));
            } else {
                output.push_str(&rewrite_asset_value(value, old_name, new_raw, new_encoded));
            }
        } else {
            output.push_str(value);
        }
        if position < bytes.len() {
            output.push(quote as char);
            position += 1;
        }
    }
    output
}

/// Replaces `old_name` at the start of `value` (after an optional `./`) with
/// the new raw or encoded spelling. Anything else keeps the value verbatim.
fn rewrite_asset_value(value: &str, old_name: &str, new_raw: &str, new_encoded: &str) -> String {
    let mut name_start = 0;
    skip_current_directory_prefix(value, &mut name_start);
    let Some((length, encoded)) = match_asset_name(&value[name_start..], old_name) else {
        return value.to_owned();
    };
    let mut output = String::with_capacity(value.len());
    output.push_str(&value[..name_start]);
    output.push_str(if encoded { new_encoded } else { new_raw });
    output.push_str(&value[name_start + length..]);
    output
}

/// Rewrites each `URL [descriptor]` candidate of a `srcset` value, preserving
/// whitespace, separators and descriptors.
fn rewrite_srcset(value: &str, old_name: &str, new_raw: &str, new_encoded: &str) -> String {
    let mut output = String::with_capacity(value.len());
    let mut rest = value;
    let mut first = true;
    loop {
        let (segment, tail) = match rest.find(',') {
            Some(index) => (&rest[..index], Some(&rest[index + 1..])),
            None => (rest, None),
        };
        if !first {
            output.push(',');
        }
        output.push_str(&rewrite_srcset_candidate(
            segment,
            old_name,
            new_raw,
            new_encoded,
        ));
        first = false;
        match tail {
            Some(tail) => rest = tail,
            None => break,
        }
    }
    output
}

fn rewrite_srcset_candidate(
    segment: &str,
    old_name: &str,
    new_raw: &str,
    new_encoded: &str,
) -> String {
    let leading = segment.len() - segment.trim_start().len();
    let body = segment[leading..].trim_end();
    let trailing = &segment[leading + body.len()..];
    let url_end = body.find(char::is_whitespace).unwrap_or(body.len());
    let url = &body[..url_end];
    let descriptor = &body[url_end..];
    let mut output = String::with_capacity(segment.len());
    output.push_str(&segment[..leading]);
    output.push_str(&rewrite_asset_value(url, old_name, new_raw, new_encoded));
    output.push_str(descriptor);
    output.push_str(trailing);
    output
}

/// Rewrites one complete Markdown inline link/image or reference definition,
/// returning the index just past it and the preserved text.
///
/// Parsing the whole construct (destination plus optional title and closing
/// parenthesis) means a `](` inside the URL or title is never mistaken for the
/// start of another link. When the destination does not name the asset being
/// renamed, the construct is left to the ordinary scanner so a real image or
/// link swallowed by malformed Markdown is still rewritten.
fn rewrite_markdown_construct(
    text: &str,
    index: usize,
    protected: &[(usize, usize)],
    inline_events: &[(usize, usize)],
    old_name: &str,
    new_raw: &str,
    new_encoded: &str,
) -> Option<(usize, String)> {
    if text[index..].starts_with("](") {
        // A literal `](` can appear in prose, a tilde fence, or an escaped
        // bracket. Only rewrite when an unescaped `[` opens the link text and
        // the whole construct parses as an inline link.
        if is_escaped(text.as_bytes(), index)
            || find_inline_link_opener(text, index, protected).is_none()
        {
            return None;
        }
        return rewrite_inline_link(text, index, old_name, new_raw, new_encoded);
    }
    if text.as_bytes().get(index) == Some(&b'[') && at_reference_line_start(text, index) {
        return rewrite_reference_definition(
            text,
            index,
            inline_events,
            old_name,
            new_raw,
            new_encoded,
        );
    }
    None
}

/// True when the byte at `index` is escaped by an odd run of backslashes.
fn is_escaped(bytes: &[u8], index: usize) -> bool {
    let mut backslashes = 0;
    let mut position = index;
    while position > 0 && bytes[position - 1] == b'\\' {
        backslashes += 1;
        position -= 1;
    }
    backslashes % 2 == 1
}

/// Finds the unescaped `[` matching the `]` at `close`.
///
/// Bracket pairs inside link text nest, so a `]` encountered while scanning
/// backwards increments the depth and a `[` decrements it. Protected ranges
/// (code spans, code blocks, opaque HTML) cannot open a link and are skipped.
/// A blank line ends the enclosing paragraph and therefore the search.
fn find_inline_link_opener(
    text: &str,
    close: usize,
    protected: &[(usize, usize)],
) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut index = close;
    while index > 0 {
        index -= 1;
        if let Some((start, _)) = protected
            .iter()
            .find(|(start, end)| *start <= index && index < *end)
        {
            index = *start;
            if index == 0 {
                break;
            }
            continue;
        }
        match bytes[index] {
            b'\n' if ends_blank_paragraph(text, index) => return None,
            b']' if !is_escaped(bytes, index) => depth += 1,
            b'[' if !is_escaped(bytes, index) => {
                if depth == 0 {
                    return Some(index);
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    None
}

/// True when the newline at `index` is preceded by a blank line, which makes
/// it a paragraph boundary rather than a line break inside link text.
///
/// A blank line may carry block-quote markers (`>`), including nested and
/// spaced forms such as `> >`. Those lines are blank within their container
/// and must end the backward link-text search just like an empty line.
fn ends_blank_paragraph(text: &str, index: usize) -> bool {
    let bytes = text.as_bytes();
    let mut line_start = index;
    while line_start > 0 && !matches!(bytes[line_start - 1], b'\n' | b'\r') {
        line_start -= 1;
    }
    text[line_start..index]
        .bytes()
        .all(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'>'))
}

fn rewrite_inline_link(
    text: &str,
    index: usize,
    old_name: &str,
    new_raw: &str,
    new_encoded: &str,
) -> Option<(usize, String)> {
    let bytes = text.as_bytes();
    let mut position = index + 2;
    if !skip_destination_space(text, &mut position) {
        return None;
    }
    // An angle-bracketed destination closes with `>`, which is not part of the
    // destination proper and must be skipped before looking for a title.
    let angle_bracketed = bytes.get(position) == Some(&b'<');
    let (destination_start, destination_end) = markdown_destination(text, position)?;
    let mut after = destination_end + usize::from(angle_bracketed);
    if !skip_destination_space(text, &mut after) {
        return None;
    }
    let end = if bytes.get(after) == Some(&b')') {
        after + 1
    } else {
        let title_end = match bytes.get(after) {
            Some(b'"') => find_quoted_end(text, after, b'"'),
            Some(b'\'') => find_quoted_end(text, after, b'\''),
            Some(b'(') => find_parenthesized_end(text, after),
            _ => None,
        }?;
        let mut close = title_end + 1;
        if !skip_destination_space(text, &mut close) {
            return None;
        }
        if bytes.get(close) != Some(&b')') {
            return None;
        }
        close + 1
    };
    let mut name_start = destination_start;
    skip_current_directory_prefix(text, &mut name_start);
    // A destination that names another path is not this construct's business.
    // Returning `None` (rather than consuming the span unchanged) keeps the
    // scanner running so a real link hidden inside a malformed construct is
    // not swallowed.
    match_asset_name(&text[name_start..destination_end], old_name)?;
    Some((
        end,
        rewrite_asset_span(text, index, end, name_start, old_name, new_raw, new_encoded),
    ))
}

fn rewrite_reference_definition(
    text: &str,
    index: usize,
    inline_events: &[(usize, usize)],
    old_name: &str,
    new_raw: &str,
    new_encoded: &str,
) -> Option<(usize, String)> {
    let bytes = text.as_bytes();
    // A footnote definition (`[^1]: ...`) is not a link reference definition.
    // Its body may contain an inline link or image that the scanner must still
    // visit, so leave the whole line to the ordinary scan.
    if text[index..].starts_with("[^") {
        return None;
    }
    let after_label = reference_label_end(text, index)? + 1;
    if bytes.get(after_label) != Some(&b':') {
        return None;
    }
    // CommonMark allows one line ending after the colon, then horizontal
    // whitespace before the destination. pulldown-cmark's `scan_refdef_space`
    // consumes all of it (the first four columns only govern container
    // detection), so indentation beyond four spaces still produces a valid
    // definition.
    let destination = reference_destination_start(text, index, after_label + 1)?;
    let angle_bracketed = bytes.get(destination) == Some(&b'<');
    let (destination_start, destination_end) = markdown_destination(text, destination)?;
    if destination_start == destination_end {
        return None;
    }
    // Consume this construct only when the destination is the asset the caller
    // rewrites. A line such as `[note]: see [here](note.assets/x.png)` is not a
    // definition for this asset, so returning `None` lets the scanner reach the
    // inline link instead of swallowing the whole line unchanged.
    let mut name_start = destination_start;
    skip_current_directory_prefix(text, &mut name_start);
    match_asset_name(&text[name_start..destination_end], old_name)?;
    // "A link reference definition cannot interrupt a paragraph." The block
    // parser removes a genuine definition from the event stream, so any inline
    // event covering this `[` means the line is prose continuation and must be
    // left alone.
    if reference_definition_is_paragraph_text(inline_events, index) {
        return None;
    }
    // After the destination CommonMark allows only whitespace and an optional
    // title before the line ending. Anything else means this is prose (or a
    // malformed definition), and the scanner must be free to inspect it for
    // inline links.
    let after_destination = destination_end + usize::from(angle_bracketed);
    let definition_end = reference_definition_line_end(text, after_destination, index)?;
    Some((
        definition_end,
        rewrite_asset_span(
            text,
            index,
            definition_end,
            name_start,
            old_name,
            new_raw,
            new_encoded,
        ),
    ))
}

/// Returns where the line holding a reference definition ends, or `None` when
/// the bytes after the destination are neither whitespace nor a valid title.
///
/// A title may follow on the same line or on the next line (indented through
/// the same containers). Titles may themselves span lines. When no title is
/// present the definition still ends on the destination line, matching
/// pulldown-cmark's backup behavior.
fn reference_definition_line_end(
    text: &str,
    after_destination: usize,
    index: usize,
) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut position = after_destination;
    skip_horizontal_space(text, &mut position);
    let title_separated = position > after_destination;
    if !matches!(bytes.get(position), None | Some(b'\r') | Some(b'\n')) {
        // A title on the destination line.
        if !title_separated {
            return None;
        }
        let close = match bytes.get(position) {
            Some(b'"') => find_quoted_end(text, position, b'"')?,
            Some(b'\'') => find_quoted_end(text, position, b'\'')?,
            Some(b'(') => find_parenthesized_end(text, position)?,
            _ => return None,
        };
        return finish_reference_title_line(text, close + 1);
    }
    let destination_end = line_ending_at(text, position);
    if bytes.get(position).is_none() {
        return Some(destination_end);
    }
    // A single line ending may introduce a title. If the next line is blank,
    // resumes prose, or has no title, the definition simply has no title.
    let mut next = position + 1;
    if bytes.get(position) == Some(&b'\r') && bytes.get(next) == Some(&b'\n') {
        next += 1;
    }
    let line_start = text[..index].rfind('\n').map_or(0, |newline| newline + 1);
    let Some((blockquotes, list_indent)) = reference_container_layout(&text[line_start..index])
    else {
        return Some(destination_end);
    };
    let Some(after_containers) = skip_reference_continuation_containers(text, next, blockquotes)
    else {
        return Some(destination_end);
    };
    let mut indented = after_containers;
    if !scan_indentation(text, &mut indented, list_indent) {
        indented = after_containers;
    }
    let mut title = indented;
    let all_four = scan_indentation(text, &mut title, 4);
    if !all_four && line_interrupts_paragraph(text, title) {
        return Some(destination_end);
    }
    // As with the destination, pulldown-cmark consumes the rest of the
    // continuation line's horizontal whitespace, so a title indented five or
    // six columns is still part of the definition.
    skip_horizontal_space(text, &mut title);
    let close = match bytes.get(title) {
        Some(b'"') => find_quoted_end(text, title, b'"'),
        Some(b'\'') => find_quoted_end(text, title, b'\''),
        Some(b'(') => find_parenthesized_end(text, title),
        _ => None,
    };
    let Some(close) = close else {
        return Some(destination_end);
    };
    Some(finish_reference_title_line(text, close + 1).unwrap_or(destination_end))
}

/// Only horizontal whitespace may follow a reference-definition title before
/// the line ending.
fn finish_reference_title_line(text: &str, after_title: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut position = after_title;
    skip_horizontal_space(text, &mut position);
    match bytes.get(position) {
        None | Some(b'\r') | Some(b'\n') => Some(line_ending_at(text, position)),
        _ => None,
    }
}

/// Returns the byte index of the line ending at `position`, or the end of the
/// text. The line ending itself is left for the scanner to copy verbatim.
fn line_ending_at(text: &str, position: usize) -> usize {
    match text.as_bytes().get(position) {
        Some(b'\r') | Some(b'\n') => position,
        _ => text.len(),
    }
}

/// Source ranges of inline events the block parser kept as literal content.
///
/// A genuine reference definition is removed from the event stream entirely.
/// Container spans (list, item, block quote, paragraph) are deliberately
/// ignored: a valid definition inside a list item still sits inside those
/// spans. An inline range covering the `[` means the parser kept the text,
/// which is exactly the paragraph-interruption case.
fn paragraph_inline_ranges(text: &str) -> Vec<(usize, usize)> {
    let mut ranges = Parser::new_ext(text, Options::empty())
        .into_offset_iter()
        .filter_map(|(event, range)| {
            matches!(
                event,
                Event::Text(_)
                    | Event::Code(_)
                    | Event::InlineHtml(_)
                    | Event::Html(_)
                    | Event::Start(Tag::Link { .. })
                    | Event::Start(Tag::Image { .. })
            )
            .then_some((range.start, range.end))
        })
        .collect::<Vec<_>>();
    ranges.sort_unstable();
    ranges
}

/// True when `index` falls inside one of the literal inline ranges.
fn reference_definition_is_paragraph_text(ranges: &[(usize, usize)], index: usize) -> bool {
    let position = ranges.partition_point(|(_, end)| *end <= index);
    ranges
        .get(position)
        .is_some_and(|(start, end)| *start <= index && index < *end)
}

/// Returns where a reference definition destination starts after the colon
/// following its label.
///
/// Horizontal whitespace and at most one line ending are allowed. A destination
/// on the next line continues the definition-line containers and may be
/// indented by any amount of horizontal whitespace, matching pulldown-cmark's
/// `scan_refdef_space` (the first four columns only decide whether the line
/// belongs to the enclosing containers, not whether it is a definition).
/// Returns `None` when the line does not start a destination.
fn reference_destination_start(text: &str, index: usize, after_colon: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut position = after_colon;
    skip_horizontal_space(text, &mut position);
    match bytes.get(position) {
        Some(b'\r') => {
            position += 1;
            if bytes.get(position) == Some(&b'\n') {
                position += 1;
            }
        }
        Some(b'\n') => position += 1,
        _ => return Some(position),
    }
    let line_start = text[..index].rfind('\n').map_or(0, |newline| newline + 1);
    if let Some((blockquotes, list_indent)) = reference_container_layout(&text[line_start..index])
        && let Some(after_containers) =
            skip_reference_continuation_containers(text, position, blockquotes)
    {
        let mut indented = after_containers;
        if !scan_indentation(text, &mut indented, list_indent) {
            indented = after_containers;
        }
        return reference_destination_after_indent(text, indented);
    }
    // The container did not continue. pulldown-cmark restores the failed
    // `scan_containers` scan and applies the four-space rule at the outer
    // level, so the destination may still parse there.
    reference_destination_after_indent(text, position)
}

/// Applies the four-space rule after a definition-line container prefix.
///
/// pulldown-cmark's `scan_refdef_space` consumes *all* horizontal whitespace on
/// the continuation line after the first four columns used for container
/// detection, so five or six leading spaces still reach a destination
/// (CommonMark spec example 193). Skip that remainder before deciding whether
/// the line has a destination or is empty.
fn reference_destination_after_indent(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut destination = start;
    let all_four = scan_indentation(text, &mut destination, 4);
    if !all_four && line_interrupts_paragraph(text, destination) {
        return None;
    }
    skip_horizontal_space(text, &mut destination);
    match bytes.get(destination) {
        None | Some(b'\r') | Some(b'\n') => None,
        Some(_) => Some(destination),
    }
}

/// Parses the container prefix before a definition label into its block-quote
/// depth and the indentation a continuation line must supply for list items.
fn reference_container_layout(prefix: &str) -> Option<(usize, usize)> {
    let mut rest = prefix;
    let mut blockquotes = 0usize;
    let mut list_indent = 0usize;
    loop {
        let indent = rest.len() - rest.trim_start_matches(' ').len();
        if indent > 3 {
            return None;
        }
        rest = &rest[indent..];
        if rest.is_empty() {
            return Some((blockquotes, list_indent));
        }
        if let Some(tail) = rest.strip_prefix('>') {
            blockquotes += 1;
            rest = tail
                .strip_prefix(' ')
                .or_else(|| tail.strip_prefix('\t'))
                .unwrap_or(tail);
            continue;
        }
        let bytes = rest.as_bytes();
        let marker_len = match bytes.first()? {
            b'-' | b'+' | b'*' => 1,
            first if first.is_ascii_digit() => {
                let mut length = 0;
                while length < 9 && bytes.get(length).is_some_and(u8::is_ascii_digit) {
                    length += 1;
                }
                match bytes.get(length) {
                    Some(b'.') | Some(b')') => length + 1,
                    _ => return None,
                }
            }
            _ => return None,
        };
        let after_marker = &rest[marker_len..];
        let whitespace = after_marker.len() - after_marker.trim_start_matches([' ', '\t']).len();
        if whitespace == 0 {
            return None;
        }
        // CommonMark treats more than four spaces after a marker as one space
        // of indentation plus content.
        let effective = if whitespace > 4 { 1 } else { whitespace };
        list_indent += indent + marker_len + effective;
        rest = &after_marker[whitespace..];
    }
}

/// Consumes the same block-quote markers on a continuation line.
fn skip_reference_continuation_containers(
    text: &str,
    mut position: usize,
    blockquotes: usize,
) -> Option<usize> {
    let bytes = text.as_bytes();
    for _ in 0..blockquotes {
        let mut marker = position;
        let mut spaces = 0;
        while spaces < 3 && bytes.get(marker) == Some(&b' ') {
            marker += 1;
            spaces += 1;
        }
        if bytes.get(marker) != Some(&b'>') {
            return None;
        }
        marker += 1;
        if matches!(bytes.get(marker), Some(b' ') | Some(b'\t')) {
            marker += 1;
        }
        position = marker;
    }
    Some(position)
}

/// Scans up to `spaces` columns of spaces and tabs, returning whether all of
/// them were consumed. Tabs advance to the next four-column tab stop.
fn scan_indentation(text: &str, position: &mut usize, spaces: usize) -> bool {
    let bytes = text.as_bytes();
    let mut remaining = spaces;
    while remaining > 0 {
        match bytes.get(*position) {
            Some(b' ') => {
                *position += 1;
                remaining -= 1;
            }
            Some(b'\t') => {
                let line_start = text[..*position]
                    .rfind('\n')
                    .map_or(0, |newline| newline + 1);
                let mut column = 0usize;
                for byte in text[line_start..*position].bytes() {
                    column = if byte == b'\t' {
                        column + 4 - column % 4
                    } else {
                        column + 1
                    };
                }
                *position += 1;
                remaining = remaining.saturating_sub(4 - column % 4);
            }
            _ => return false,
        }
    }
    true
}

/// True when `index` points at a `[` that starts a reference definition line,
/// including definitions nested in a block quote or list item.
fn at_reference_line_start(text: &str, index: usize) -> bool {
    let line_start = text[..index].rfind('\n').map_or(0, |newline| newline + 1);
    reference_container_prefix(&text[line_start..index])
}

/// True when `prefix` (the bytes before a `[` on its line) consists only of
/// CommonMark container markers and indentation.
///
/// A reference definition is still a definition inside `> [ref]: ...` or
/// `- [ref]: ...`, so those lines must be rewritten too. Ordinary prose keeps
/// a non-empty prefix after the markers and is rejected.
fn reference_container_prefix(prefix: &str) -> bool {
    let mut rest = prefix;
    loop {
        let indent = rest.len() - rest.trim_start_matches(' ').len();
        if indent > 3 {
            return false;
        }
        rest = &rest[indent..];
        if rest.is_empty() {
            return true;
        }
        if let Some(tail) = rest.strip_prefix('>') {
            // Block quote marker, optionally followed by one space.
            rest = tail.strip_prefix(' ').unwrap_or(tail);
            continue;
        }
        if let Some(tail) = strip_list_marker(rest) {
            rest = tail;
            continue;
        }
        return false;
    }
}

/// Strip one list item marker (`-`, `+`, `*`, or `1.`/`1)`) and the required
/// following space or tab, returning the item content.
fn strip_list_marker(text: &str) -> Option<&str> {
    let bytes = text.as_bytes();
    let marker_len = match bytes.first()? {
        b'-' | b'+' | b'*' => 1,
        first if first.is_ascii_digit() => {
            let mut length = 0;
            while length < 9 && bytes.get(length).is_some_and(u8::is_ascii_digit) {
                length += 1;
            }
            match bytes.get(length) {
                Some(b'.') | Some(b')') => length + 1,
                _ => return None,
            }
        }
        _ => return None,
    };
    let rest = &text[marker_len..];
    // CommonMark requires whitespace between the marker and its content.
    if rest.starts_with(' ') || rest.starts_with('\t') {
        Some(&rest[1..])
    } else {
        None
    }
}

/// Returns the byte index of the `]` that closes a reference-definition label
/// beginning at `index`, honoring backslash escapes.
fn reference_label_end(text: &str, index: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut position = index + 1;
    while position < bytes.len() {
        match bytes[position] {
            b'\\' if position + 1 < bytes.len() => position += 2,
            b']' => return Some(position),
            b'\r' | b'\n' => return None,
            _ => position += 1,
        }
    }
    None
}

/// Parses a Markdown link destination beginning at `position`, returning the
/// byte where the destination proper begins (just past an opening `<`) and
/// where it ends (just before a closing `>`, whitespace, or the closing `)`).
fn markdown_destination(text: &str, position: usize) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    if bytes.get(position) == Some(&b'<') {
        let start = position + 1;
        let mut index = start;
        while index < bytes.len() {
            match bytes[index] {
                b'\\' if index + 1 < bytes.len() => index += 2,
                b'>' => return Some((start, index)),
                b'\n' | b'\r' => return None,
                _ => index += 1,
            }
        }
        return None;
    }
    let start = position;
    let mut depth = 0usize;
    let mut index = position;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' if index + 1 < bytes.len() => index += 2,
            b'(' => {
                depth += 1;
                index += 1;
            }
            b')' => {
                if depth == 0 {
                    return Some((start, index));
                }
                depth -= 1;
                index += 1;
            }
            b' ' | b'\t' | b'\r' | b'\n' if depth == 0 => return Some((start, index)),
            _ => index += 1,
        }
    }
    Some((start, index))
}

/// True when the line ending at `index` is followed by a blank line.
///
/// A Markdown link title may span lines, but it may not cross a paragraph
/// boundary. An unclosed quote or parenthesis in a malformed construct must
/// not keep scanning into the next paragraph and consume real links there.
/// Blank block-quote lines (`>` with optional indentation) are paragraph
/// boundaries too, so they terminate the scan like an empty line.
fn line_ending_starts_blank_line(bytes: &[u8], index: usize) -> bool {
    let mut next = index + 1;
    if bytes.get(index) == Some(&b'\r') && bytes.get(next) == Some(&b'\n') {
        next += 1;
    }
    while next < bytes.len() {
        match bytes[next] {
            b' ' | b'\t' | b'>' => next += 1,
            b'\r' | b'\n' => return true,
            _ => return false,
        }
    }
    false
}

/// Returns the byte index of the closing `quote` for a title that starts at
/// `open`, honoring backslash escapes and stopping at a paragraph boundary.
fn find_quoted_end(text: &str, open: usize, quote: u8) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut index = open + 1;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' if index + 1 < bytes.len() => {
                // A backslash before a line ending must not skip past a
                // paragraph boundary while looking for the closing delimiter.
                if matches!(bytes[index + 1], b'\r' | b'\n')
                    && line_ending_starts_blank_line(bytes, index + 1)
                {
                    return None;
                }
                index += 2;
            }
            byte if byte == quote => return Some(index),
            b'\r' | b'\n' if line_ending_starts_blank_line(bytes, index) => return None,
            _ => index += 1,
        }
    }
    None
}

/// Returns the byte index of the `)` closing a parenthesized title at `open`,
/// stopping at a paragraph boundary like [`find_quoted_end`].
fn find_parenthesized_end(text: &str, open: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 1usize;
    let mut index = open + 1;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' if index + 1 < bytes.len() => {
                if matches!(bytes[index + 1], b'\r' | b'\n')
                    && line_ending_starts_blank_line(bytes, index + 1)
                {
                    return None;
                }
                index += 2;
            }
            b'(' => {
                depth += 1;
                index += 1;
            }
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
                index += 1;
            }
            b'\r' | b'\n' if line_ending_starts_blank_line(bytes, index) => return None,
            _ => index += 1,
        }
    }
    None
}

/// Builds the replacement for `text[start..end]`, swapping the asset name that
/// begins at `name_start` while copying every other byte verbatim.
fn rewrite_asset_span(
    text: &str,
    start: usize,
    end: usize,
    name_start: usize,
    old_name: &str,
    new_raw: &str,
    new_encoded: &str,
) -> String {
    let Some((length, encoded)) = match_asset_name(&text[name_start..], old_name) else {
        return text[start..end].to_owned();
    };
    let mut output = String::with_capacity(end - start);
    output.push_str(&text[start..name_start]);
    output.push_str(if encoded { new_encoded } else { new_raw });
    output.push_str(&text[name_start + length..end]);
    output
}

/// Skips spaces, tabs and at most one line ending, matching what
/// pulldown-cmark accepts inside an inline link between `](`, the destination,
/// an optional title, and the closing `)`.
///
/// Horizontal whitespace (indentation) is allowed on either side of the line
/// ending. A second line ending means a blank line, which ends the paragraph
/// and therefore cannot be part of the same link. Returns `false` in that case
/// so the caller leaves the malformed construct to the ordinary scanner
/// instead of consuming everything up to some later `)`.
fn skip_destination_space(text: &str, position: &mut usize) -> bool {
    let bytes = text.as_bytes();
    let mut line_ending = false;
    while let Some(byte) = bytes.get(*position) {
        match *byte {
            b' ' | b'\t' => *position += 1,
            b'\r' => {
                if line_ending {
                    return false;
                }
                line_ending = true;
                *position += 1;
                if bytes.get(*position) == Some(&b'\n') {
                    *position += 1;
                }
            }
            b'\n' => {
                if line_ending {
                    return false;
                }
                line_ending = true;
                *position += 1;
            }
            _ => break,
        }
    }
    true
}

fn skip_horizontal_space(text: &str, position: &mut usize) {
    while let Some(byte) = text.as_bytes().get(*position) {
        if matches!(*byte, b' ' | b'\t') {
            *position += 1;
        } else {
            break;
        }
    }
}

fn skip_current_directory_prefix(text: &str, position: &mut usize) {
    if text[*position..].starts_with("./") {
        *position += 2;
    }
}

/// Matches `old_name` as one complete path component followed by `/` or `\`.
/// Returns the number of bytes consumed and whether the spelling was
/// percent-encoded.
fn match_asset_name(rest: &str, old_name: &str) -> Option<(usize, bool)> {
    let bytes = rest.as_bytes();
    let mut end = 0;
    while end < bytes.len() {
        match bytes[end] {
            b'/' | b'\\' => break,
            b' ' | b'\t' | b'\r' | b'\n' | b'(' | b')' | b'<' | b'>' | b'"' | b'\'' | b'#'
            | b'?' => return None,
            _ => end += 1,
        }
    }
    if end == 0 || !matches!(bytes.get(end), Some(&b'/') | Some(&b'\\')) {
        return None;
    }
    let component = &rest[..end];
    let encoded = component.contains('%');
    (percent_decode_component(component)? == old_name).then_some((end, encoded))
}

/// Decodes `%XX` escapes (mixed case included). Malformed escapes stay literal
/// and invalid UTF-8 makes the component unmatchable.
fn percent_decode_component(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let (Some(high), Some(low)) = (
                bytes.get(index + 1).copied().and_then(hex_value),
                bytes.get(index + 2).copied().and_then(hex_value),
            )
        {
            decoded.push((high << 4) | low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Returns the byte offset of the `>` that closes the HTML tag beginning at
/// `index`, honoring quoted attribute values so a `>` inside a single- or
/// double-quoted value does not end the tag. Entities such as `&gt;` are plain
/// text here and never close a quote. Unclosed quotes and stray `<` characters
/// make the tag unparseable and return `None`, so it is left untouched.
///
/// Inline HTML cannot cross a blank line or a paragraph-ending block. Without
/// that bound an unclosed `<letter` in prose would swallow every later `>` —
/// including a real link in the next paragraph.
fn html_tag_end(text: &str, index: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut position = index + 1;
    let mut quote = None;
    while position < bytes.len() {
        let byte = bytes[position];
        if matches!(byte, b'\r' | b'\n') {
            let mut next_line = position + 1;
            if byte == b'\r' && bytes.get(next_line) == Some(&b'\n') {
                next_line += 1;
            }
            let crosses_boundary = match quote {
                Some(_) => line_is_blank(text, next_line),
                None => line_interrupts_paragraph(text, next_line),
            };
            if crosses_boundary {
                return None;
            }
        }
        match quote {
            Some(open) => {
                if byte == open {
                    quote = None;
                }
            }
            None => match byte {
                b'>' => return Some(position),
                b'"' | b'\'' => quote = Some(byte),
                b'<' => return None,
                _ => {}
            },
        }
        position += 1;
    }
    None
}

/// True when the line starting at `start` contains only spaces and tabs.
fn line_is_blank(text: &str, start: usize) -> bool {
    let bytes = text.as_bytes();
    let mut position = start;
    while matches!(bytes.get(position), Some(b' ') | Some(b'\t')) {
        position += 1;
    }
    matches!(bytes.get(position), None | Some(b'\r') | Some(b'\n'))
}

/// True when the line starting at `start` is blank or opens a block that ends
/// the preceding paragraph. Used to keep inline HTML and reference-definition
/// continuation inside one paragraph.
fn line_interrupts_paragraph(text: &str, start: usize) -> bool {
    let bytes = text.as_bytes();
    let mut position = start;
    let mut indent = 0;
    while indent < 4 && bytes.get(position) == Some(&b' ') {
        position += 1;
        indent += 1;
    }
    let Some(&first) = bytes.get(position) else {
        return true;
    };
    if matches!(first, b'\r' | b'\n') {
        return true;
    }
    if first == b'#' {
        let mut marker = position;
        while bytes.get(marker) == Some(&b'#') {
            marker += 1;
        }
        return marker - position <= 6
            && matches!(bytes.get(marker), None | Some(b' ' | b'\t' | b'\r' | b'\n'));
    }
    if first == b'>' {
        return true;
    }
    if matches!(first, b'`' | b'~') {
        let mut marker = position;
        while bytes.get(marker) == Some(&first) {
            marker += 1;
        }
        return marker - position >= 3;
    }
    if matches!(first, b'-' | b'+' | b'*') {
        let mut marker = position;
        let mut count = 0;
        let mut only_marker_and_space = true;
        while let Some(&byte) = bytes.get(marker) {
            match byte {
                b' ' | b'\t' => marker += 1,
                byte if byte == first => {
                    count += 1;
                    marker += 1;
                }
                b'\r' | b'\n' => break,
                _ => {
                    only_marker_and_space = false;
                    break;
                }
            }
        }
        if only_marker_and_space && count >= 3 {
            return true;
        }
        return count > 0
            && matches!(
                bytes.get(position + 1),
                None | Some(b' ' | b'\t' | b'\r' | b'\n')
            );
    }
    if first == b'_' {
        let mut marker = position;
        let mut count = 0;
        while let Some(&byte) = bytes.get(marker) {
            match byte {
                b' ' | b'\t' => marker += 1,
                b'_' => {
                    count += 1;
                    marker += 1;
                }
                b'\r' | b'\n' => break,
                _ => return false,
            }
        }
        return count >= 3;
    }
    if first == b'=' {
        let mut marker = position;
        let mut count = 0;
        while let Some(&byte) = bytes.get(marker) {
            match byte {
                b' ' | b'\t' => marker += 1,
                b'=' => {
                    count += 1;
                    marker += 1;
                }
                b'\r' | b'\n' => break,
                _ => return false,
            }
        }
        return count > 0;
    }
    if first.is_ascii_digit() {
        let mut marker = position;
        while marker - position < 9 && bytes.get(marker).is_some_and(u8::is_ascii_digit) {
            marker += 1;
        }
        return matches!(bytes.get(marker), Some(b'.') | Some(b')'))
            && matches!(
                bytes.get(marker + 1),
                None | Some(b' ' | b'\t' | b'\r' | b'\n')
            );
    }
    false
}

/// Byte ranges whose text must be preserved verbatim because they are code or
/// HTML comments rather than prose: fenced and indented code blocks, code spans
/// paired within one paragraph, HTML `<pre>`/`<code>`/`<script>`/`<style>`/
/// `<textarea>` blocks and HTML comments. Ranges are sorted, non-overlapping
/// and half-open.
fn protected_ranges(text: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    for (event, range) in Parser::new_ext(text, Options::empty()).into_offset_iter() {
        let protect = match event {
            Event::Code(_) | Event::Start(Tag::CodeBlock(_)) => true,
            Event::Start(Tag::HtmlBlock) => html_block_is_opaque(&text[range.clone()]),
            _ => false,
        };
        if protect && range.start < range.end {
            ranges.push((range.start, range.end));
        }
    }
    // The block parser only reports whole HTML blocks. A comment or an inline
    // `<code>` element may also live in a paragraph or in an otherwise
    // rewritable HTML block, so protect those occurrences too.
    html_embedded_protected_ranges(text, &mut ranges);
    merge_ranges(ranges)
}

/// Returns whether an HTML block consists only of markup whose text must not be
/// rewritten. Generic HTML blocks (images, anchors, ...) stay rewritable so
/// their `src`/`href` attributes can follow a renamed asset folder.
fn html_block_is_opaque(block: &str) -> bool {
    let block = block.trim_start();
    if block.starts_with("<!--") {
        return true;
    }
    ["pre", "code", "script", "style", "textarea"]
        .iter()
        .any(|tag| html_tag_named_at(block, tag))
}

/// Returns true when `text` starts with an opening `<tag` whose name is exactly
/// `name`, compared ASCII case-insensitively.
fn html_tag_named_at(text: &str, name: &str) -> bool {
    let Some(rest) = text.strip_prefix('<') else {
        return false;
    };
    let bytes = rest.as_bytes();
    if bytes.len() < name.len() || !bytes[..name.len()].eq_ignore_ascii_case(name.as_bytes()) {
        return false;
    }
    matches!(
        bytes.get(name.len()),
        None | Some(b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'/')
    )
}

/// Adds protected ranges for HTML comments and `<pre>`/`<code>`/`<script>`/
/// `<style>`/`<textarea>` elements that the block parser did not already cover,
/// skipping text that is protected.
///
/// The block parser only reports whole HTML blocks, so an element nested in a
/// generic block (`<div><textarea>…`) or inline in a paragraph is not protected
/// by [`html_block_is_opaque`]. Scanning for every raw-text element keeps their
/// contents verbatim regardless of where the block boundaries fall.
fn html_embedded_protected_ranges(text: &str, ranges: &mut Vec<(usize, usize)>) {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if let Some(end) = ranges
            .iter()
            .find(|(start, end)| *start <= index && index < *end)
            .map(|(_, end)| *end)
        {
            index = end;
            continue;
        }
        if bytes[index] != b'<' {
            index += 1;
            continue;
        }
        if bytes[index..].starts_with(b"<!--") {
            let end = text[index + 4..]
                .find("-->")
                .map_or(text.len(), |offset| index + 4 + offset + 3);
            ranges.push((index, end));
            index = end;
            continue;
        }
        if let Some((tag, content_start)) = html_code_element_open(text, index) {
            let end = find_html_closing_tag(text, content_start, tag)
                .unwrap_or_else(|| paragraph_end(text, content_start));
            if end > index {
                ranges.push((index, end));
                index = end;
                continue;
            }
        }
        // Skip a complete tag so quotes and comment markers inside attribute
        // values are never mistaken for markup.
        if let Some(end) = html_tag_end(text, index) {
            index = end + 1;
            continue;
        }
        index += 1;
    }
}

/// Returns the element name and the byte just past the opening tag when
/// `index` starts one of the raw-text elements whose contents must never be
/// rewritten as Markdown: `<pre>`, `<code>`, `<script>`, `<style>`, or
/// `<textarea>`.
fn html_code_element_open(text: &str, index: usize) -> Option<(&'static str, usize)> {
    if text.as_bytes().get(index) != Some(&b'<') {
        return None;
    }
    for tag in ["pre", "code", "script", "style", "textarea"] {
        let rest = &text[index + 1..];
        let rest_bytes = rest.as_bytes();
        if rest_bytes.len() < tag.len()
            || !rest_bytes[..tag.len()].eq_ignore_ascii_case(tag.as_bytes())
            || !matches!(
                rest_bytes.get(tag.len()),
                Some(b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'/')
            )
        {
            continue;
        }
        let end = html_tag_end(text, index)?;
        if text.as_bytes().get(end - 1) == Some(&b'/') {
            return None;
        }
        return Some((tag, end + 1));
    }
    None
}

/// Finds `</tag>` after `from`, returning the byte just past its `>`.
fn find_html_closing_tag(text: &str, from: usize, tag: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut needle = Vec::with_capacity(tag.len() + 2);
    needle.extend_from_slice(b"</");
    needle.extend_from_slice(tag.as_bytes());
    let mut index = from;
    while index + needle.len() <= bytes.len() {
        if bytes[index..index + needle.len()].eq_ignore_ascii_case(&needle)
            && bytes
                .get(index + needle.len())
                .is_none_or(|byte| byte.is_ascii_whitespace() || *byte == b'>')
        {
            let after = index + needle.len();
            return Some(
                text[after..]
                    .find('>')
                    .map_or(bytes.len(), |offset| after + offset + 1),
            );
        }
        index += 1;
    }
    None
}

/// Returns the start of the first blank line at or after `from`, or the end of
/// the text. Used as a conservative boundary for an unclosed inline element.
fn paragraph_end(text: &str, from: usize) -> usize {
    let bytes = text.as_bytes();
    let mut index = from;
    while index < bytes.len() && bytes[index] != b'\n' {
        index += 1;
    }
    while index < bytes.len() {
        let line_start = index + 1;
        let mut line_end = line_start;
        while line_end < bytes.len() && bytes[line_end] != b'\n' {
            line_end += 1;
        }
        if text[line_start..line_end].trim().is_empty() {
            return line_start;
        }
        index = line_end;
    }
    bytes.len()
}

/// Sorts ranges and folds overlapping or adjacent ones together.
fn merge_ranges(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        match merged.last_mut() {
            Some((_, last_end)) if start <= *last_end => *last_end = (*last_end).max(end),
            _ => merged.push((start, end)),
        }
    }
    merged
}

/// Stores pasted bytes beside `document_path` and returns a Markdown image link.
/// `extension` may be `png` or `.png`.
pub fn import_bytes(document_path: &Path, bytes: &[u8], extension: &str) -> io::Result<String> {
    if bytes.len() as u64 > MAX_IMPORT_BYTES {
        return Err(invalid(tr!(
            "图片超过 128 MiB",
            "The image exceeds 128 MiB"
        )));
    }
    let document_dir = document_directory(document_path)?;
    let extension = normalize_image_extension(extension)?;
    import_reader(
        &document_dir,
        document_path,
        io::Cursor::new(bytes),
        bytes.len() as u64,
        "image",
        &extension,
    )
}

fn document_directory(document_path: &Path) -> io::Result<PathBuf> {
    if document_path.file_name().is_none() {
        return Err(invalid(tr!(
            "无法确定文档位置，请先保存文档后再插入图片",
            "Could not determine the document location; save the document before inserting an image"
        )));
    }
    let directory = document_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .canonicalize()?;
    if !fs::metadata(&directory)?.is_dir() {
        return Err(invalid(tr!(
            "无法确定文档所在文件夹，请检查文档保存位置",
            "Could not determine the document folder; check where the document is saved"
        )));
    }
    Ok(directory)
}

fn import_reader(
    document_dir: &Path,
    document_path: &Path,
    mut reader: impl Read + Seek,
    size: u64,
    prefix: &str,
    extension: &str,
) -> io::Result<String> {
    let asset_dir = asset_directory(document_dir, document_path)?;
    // Checking and publishing together prevents concurrent drops or pastes from
    // each creating a new copy of the same file.
    let _import = ASSET_IMPORT_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if let Some(asset) = find_identical_asset(&asset_dir, &mut reader, size)? {
        return markdown_link(document_dir, &asset);
    }
    reader.seek(SeekFrom::Start(0))?;
    let asset = write_unique_asset(&asset_dir, &mut reader, prefix, extension)?;
    markdown_link(document_dir, &asset)
}

fn find_identical_asset(
    asset_dir: &Path,
    reader: &mut (impl Read + Seek),
    size: u64,
) -> io::Result<Option<PathBuf>> {
    for entry in fs::read_dir(asset_dir)?.flatten() {
        let path = entry.path();
        let Some(extension) = path.extension().and_then(|ext| ext.to_str()) else {
            continue;
        };
        if path.file_name().and_then(|name| name.to_str()).is_none()
            || !is_supported_canonical_image_extension(&canonical_image_extension(extension))
        {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() || metadata.len() != size {
            continue;
        }
        let Ok(asset) = fs::File::open(&path) else {
            continue;
        };
        reader.seek(SeekFrom::Start(0))?;
        if contents_match(&mut *reader, asset, size).unwrap_or(false)
            && let Ok(canonical) = path.canonicalize()
            && canonical.parent() == Some(asset_dir)
        {
            return Ok(Some(canonical));
        }
    }
    Ok(None)
}

fn contents_match(mut input: impl Read, mut asset: impl Read, size: u64) -> io::Result<bool> {
    let mut input_bytes = [0; 8192];
    let mut asset_bytes = [0; 8192];
    let mut remaining = size;
    while remaining > 0 {
        let len = remaining.min(input_bytes.len() as u64) as usize;
        input.read_exact(&mut input_bytes[..len])?;
        asset.read_exact(&mut asset_bytes[..len])?;
        if input_bytes[..len] != asset_bytes[..len] {
            return Ok(false);
        }
        remaining -= len as u64;
    }
    // A file may have grown between reading its metadata and comparing it.
    Ok(input.read(&mut input_bytes[..1])? == 0 && asset.read(&mut asset_bytes[..1])? == 0)
}

fn asset_directory(document_dir: &Path, document_path: &Path) -> io::Result<PathBuf> {
    let directory = asset_directory_path(document_dir, document_path);
    match fs::symlink_metadata(&directory) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(invalid(tr!(
                    "无法创建图片文件夹：同名位置已被其他文件占用",
                    "Could not create the image folder: the location is already used by another file"
                )));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let created = match fs::create_dir(&directory) {
                Ok(()) => true,
                Err(create_error) if create_error.kind() == io::ErrorKind::AlreadyExists => false,
                Err(create_error) => return Err(create_error),
            };
            if created {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&directory, fs::Permissions::from_mode(0o755))?;
                }
            }
        }
        Err(error) => return Err(error),
    }
    let metadata = fs::symlink_metadata(&directory)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(invalid(tr!(
            "图片目录位置被其他文件占用",
            "The image folder location is used by another file"
        )));
    }
    let canonical = directory.canonicalize()?;
    if !canonical.starts_with(document_dir) {
        return Err(invalid(tr!(
            "图片文件夹必须位于文档所在文件夹内，已取消导入",
            "The image folder must be inside the document folder; the import was cancelled"
        )));
    }
    Ok(canonical)
}

fn asset_directory_path(document_dir: &Path, document_path: &Path) -> PathBuf {
    document_dir.join(asset_directory_name(document_path))
}

pub(crate) fn asset_directory_name(document_path: &Path) -> String {
    let stem = document_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(sanitize_component)
        .unwrap_or_else(|| "document".into());
    format!("{stem}.assets")
}

fn write_unique_asset(
    asset_dir: &Path,
    reader: &mut impl Read,
    prefix: &str,
    extension: &str,
) -> io::Result<PathBuf> {
    let id = unique_id();
    let temporary = asset_dir.join(format!(".inkling-asset-{id}.tmp"));
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o644))?;
        }
        let copied = io::copy(&mut reader.take(MAX_IMPORT_BYTES + 1), &mut file)?;
        if copied > MAX_IMPORT_BYTES {
            return Err(invalid(tr!(
                "图片超过 128 MiB",
                "The image exceeds 128 MiB"
            )));
        }
        file.sync_all()?;
        drop(file);
        publish_unique(asset_dir, &temporary, prefix, extension)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn publish_unique(
    asset_dir: &Path,
    temporary: &Path,
    prefix: &str,
    extension: &str,
) -> io::Result<PathBuf> {
    let base = unique_id();
    for attempt in 0..MAX_UNIQUE_ATTEMPTS {
        let candidate = asset_dir.join(format!("{prefix}-{base}-{attempt}.{extension}"));
        match fs::hard_link(temporary, &candidate) {
            Ok(()) => {
                let _ = fs::remove_file(temporary);
                sync_directory(asset_dir)?;
                return candidate.canonicalize();
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => {
                // Filesystems without hard links still get a no-clobber target;
                // there is a small crash window where the reserved copy can be
                // partially written.
                let mut output = match fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&candidate)
                {
                    Ok(output) => output,
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => return Err(error),
                };
                let mut input = fs::File::open(temporary)?;
                if let Err(error) = io::copy(&mut input, &mut output) {
                    let _ = fs::remove_file(&candidate);
                    return Err(error);
                }
                if let Err(error) = output.sync_all() {
                    let _ = fs::remove_file(&candidate);
                    return Err(error);
                }
                drop(output);
                let _ = fs::remove_file(temporary);
                sync_directory(asset_dir)?;
                return candidate.canonicalize();
            }
        }
    }
    Err(io::Error::other(tr!(
        "无法保存图片，请稍后重试",
        "Could not save the image; try again"
    )))
}

fn markdown_link(document_dir: &Path, asset_path: &Path) -> io::Result<String> {
    let relative = asset_path.strip_prefix(document_dir).map_err(|_| {
        invalid(tr!(
            "图片必须保存在文档所在的文件夹中",
            "The image must be saved in the document folder"
        ))
    })?;
    if relative.components().count() != 2 {
        return Err(invalid(tr!(
            "图片保存路径无效，请检查文档位置后重试",
            "The image save path is invalid; check the document location and try again"
        )));
    }
    let encoded = encode_url_path(relative)?;
    Ok(format!("![]({encoded})"))
}

fn encode_url_path(path: &Path) -> io::Result<String> {
    let mut encoded = String::new();
    for (index, component) in path.components().enumerate() {
        let std::path::Component::Normal(component) = component else {
            return Err(invalid(tr!(
                "图片保存路径无效，请检查文档位置后重试",
                "The image save path is invalid; check the document location and try again"
            )));
        };
        let text = component.to_str().ok_or_else(|| {
            invalid(tr!(
                "图片路径包含无法识别的字符，请重命名文件后重试",
                "The image path contains unrecognized characters; rename the file and try again"
            ))
        })?;
        if index > 0 {
            encoded.push('/');
        }
        encoded.push_str(&percent_encode_component(text));
    }
    Ok(encoded)
}

/// Percent-encodes one path component with the same reserved-byte set used by
/// imported image links.
fn percent_encode_component(text: &str) -> String {
    use std::fmt::Write as _;

    let mut encoded = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(byte as char);
        } else {
            write!(&mut encoded, "%{byte:02X}").expect("writing to a String cannot fail");
        }
    }
    encoded
}

/// Returns whether `extension` names an image format accepted by the importer.
///
/// This is a format-only predicate for file pickers and drop targets. It
/// normalizes ASCII case, surrounding whitespace, and leading dots in the same
/// way as `import_file` and `import_bytes`; it does not inspect file contents
/// or metadata.
pub(crate) fn supported_image_extension(extension: &str) -> bool {
    is_supported_canonical_image_extension(&canonical_image_extension(extension))
}

fn normalize_image_extension(extension: &str) -> io::Result<String> {
    let extension = canonical_image_extension(extension);
    if extension.is_empty() || extension.len() > 8 {
        return Err(invalid(tr!(
            "无法识别图片格式，请使用常见的图片格式",
            "Unrecognized image format; use a common image format"
        )));
    }
    if extension == "avif" {
        return Err(invalid(tr!(
            "AVIF 图片暂不支持导入，请转换为 PNG、JPEG、WebP 或 GIF 后重试",
            "AVIF images cannot be imported yet; convert to PNG, JPEG, WebP, or GIF and try again"
        )));
    }
    if !is_supported_canonical_image_extension(&extension) {
        return Err(invalid(tr!(
            "不支持该图片格式，请使用 PNG、JPEG、WebP 或 GIF",
            "That image format is not supported; use PNG, JPEG, WebP, or GIF"
        )));
    }
    Ok(extension)
}

fn canonical_image_extension(extension: &str) -> String {
    extension
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase()
}

fn is_supported_canonical_image_extension(extension: &str) -> bool {
    matches!(
        extension,
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "bmp" | "tif" | "tiff" | "ico"
    )
}

fn sanitize_component(value: &str) -> String {
    let mut output = String::new();
    let mut pending_dash = false;
    for character in value.chars().take(48) {
        if character.is_alphanumeric() || matches!(character, '-' | '_') {
            if pending_dash && !output.is_empty() {
                output.push('-');
            }
            pending_dash = false;
            output.push(character);
        } else {
            pending_dash = true;
        }
    }
    let output = output.trim_matches(['-', '_']).to_owned();
    if output.is_empty() {
        "image".into()
    } else {
        output
    }
}

fn unique_id() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sequence = NEXT_ASSET.fetch_add(1, Ordering::Relaxed);
    format!("{now:020x}-{:08x}-{sequence:08x}", std::process::id())
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "inkling-assets-test-{}-{}",
                std::process::id(),
                unique_id()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn bytes_are_unique_relative_and_never_modified() {
        let dir = TempDir::new();
        let document = dir.path().join("note.md");
        fs::write(&document, "# note").unwrap();
        let first = import_bytes(&document, b"first-png", "png").unwrap();
        let second = import_bytes(&document, b"first-jpg", ".png").unwrap();
        assert_ne!(first, second);
        assert!(first.starts_with("![](note.assets/"));
        assert!(first.ends_with(".png)"));
        let first_name = first
            .strip_prefix("![](")
            .unwrap()
            .strip_suffix(')')
            .unwrap();
        let first_path = dir.path().join(first_name);
        assert_eq!(fs::read(first_path).unwrap(), b"first-png");
        let second_name = second.strip_prefix("![](").unwrap().trim_end_matches(')');
        assert_eq!(
            fs::read(dir.path().join(second_name)).unwrap(),
            b"first-jpg"
        );
        assert_eq!(fs::read(&document).unwrap(), b"# note");
    }

    #[test]
    fn file_and_clipboard_imports_reuse_identical_existing_assets() {
        let dir = TempDir::new();
        let document = dir.path().join("note.md");
        let source = dir.path().join("renamed.png");
        let asset_dir = dir.path().join("note.assets");
        fs::create_dir(&asset_dir).unwrap();
        let bytes = b"\x89PNG\r\n\x1a\nsame image payload";
        fs::write(asset_dir.join("previous-import-0.png"), bytes).unwrap();
        fs::write(&source, bytes).unwrap();

        let expected = "![](note.assets/previous-import-0.png)";
        assert_eq!(import_file(&document, &source).unwrap(), expected);
        assert_eq!(import_file(&document, &source).unwrap(), expected);
        assert_eq!(import_bytes(&document, bytes, "PNG").unwrap(), expected);
        assert_eq!(fs::read_dir(&asset_dir).unwrap().count(), 1);

        let other_document = dir.path().join("other.md");
        let other = import_file(&other_document, &source).unwrap();
        assert!(other.starts_with("![](other.assets/"));
    }

    #[test]
    fn simultaneous_imports_publish_one_shared_asset() {
        let dir = TempDir::new();
        let document = dir.path().join("note.md");
        let barrier = std::sync::Barrier::new(2);
        let import = || {
            barrier.wait();
            import_bytes(&document, b"identical-png", "png").unwrap()
        };
        let (first, second) = std::thread::scope(|scope| {
            let first = scope.spawn(import);
            let second = scope.spawn(import);
            (first.join().unwrap(), second.join().unwrap())
        });
        assert_eq!(first, second);
        assert_eq!(
            fs::read_dir(dir.path().join("note.assets"))
                .unwrap()
                .count(),
            1
        );
    }

    #[test]
    fn file_import_copies_exact_bytes_and_leaves_input_untouched() {
        let dir = TempDir::new();
        let document = dir.path().join("nested/中文 note.md");
        fs::create_dir_all(document.parent().unwrap()).unwrap();
        fs::write(&document, "# note").unwrap();
        let source = dir.path().join("截图 (1).PNG");
        let bytes = b"\x89PNG\r\n\x1a\npayload";
        fs::write(&source, bytes).unwrap();

        let link = import_file(&document, &source).unwrap();
        assert!(link.starts_with("![]("));
        assert!(!link.contains(' '));
        let relative = link
            .strip_prefix("![](")
            .unwrap()
            .strip_suffix(')')
            .unwrap();
        let imported = document.parent().unwrap().join(percent_decode(relative));
        assert_eq!(fs::read(&imported).unwrap(), bytes);
        assert_eq!(fs::read(&source).unwrap(), bytes);
        assert!(relative.contains("%E4%B8%AD%E6%96%87-note.assets/"));
    }

    fn percent_decode(value: &str) -> String {
        let bytes = value.as_bytes();
        let mut output = Vec::with_capacity(bytes.len());
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] == b'%' && index + 2 < bytes.len() {
                let high = (bytes[index + 1] as char).to_digit(16).unwrap();
                let low = (bytes[index + 2] as char).to_digit(16).unwrap();
                output.push((high * 16 + low) as u8);
                index += 3;
            } else {
                output.push(bytes[index]);
                index += 1;
            }
        }
        String::from_utf8(output).unwrap()
    }

    #[test]
    fn rejects_non_images_symlink_inputs_and_occupied_asset_directory() {
        let dir = TempDir::new();
        let document = dir.path().join("note.md");
        fs::write(&document, "").unwrap();
        let source = dir.path().join("payload.exe");
        fs::write(&source, b"not an image").unwrap();
        assert!(import_file(&document, &source).is_err());
        assert!(import_bytes(&document, b"x", "html").is_err());
        assert!(import_bytes(&document, b"x", "").is_err());
        assert!(!dir.path().join("note.assets").exists());

        #[cfg(unix)]
        {
            let link = dir.path().join("linked.png");
            std::os::unix::fs::symlink(&source, &link).unwrap();
            assert!(import_file(&document, &link).is_err());
        }
    }

    #[test]
    fn avif_is_rejected_explicitly_without_creating_assets() {
        let dir = TempDir::new();
        let document = dir.path().join("note.md");
        fs::write(&document, "").unwrap();

        for extension in [
            "png", "JPG", ".jpeg", "gif", "webp", "svg", "bmp", "tif", "TIFF", "ico",
        ] {
            assert!(supported_image_extension(extension), "{extension}");
        }
        for extension in ["avif", "AVIF", ".avif", "html", ""] {
            assert!(!supported_image_extension(extension), "{extension}");
        }

        let error = import_bytes(&document, b"avif payload", "AVIF").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("AVIF"));
        assert!(!dir.path().join("note.assets").exists());
    }

    #[test]
    fn url_encoding_makes_spaces_and_reserved_characters_safe() {
        assert_eq!(
            encode_url_path(Path::new("a b/(图)#.png")).unwrap(),
            "a%20b/%28%E5%9B%BE%29%23.png"
        );
    }

    #[test]
    fn link_rewriting_only_touches_real_link_targets() {
        let text = concat!(
            "images live in note.assets/ today\n",
            "\n",
            "[inline](note.assets/a.png)\n",
            "![image](<./note.assets/b.png>)\n",
            "\n",
            "[ref]: note.assets/c.png \"title\"\n",
            "<img src=\"note.assets/html.png\">\n",
            "<a href='./note.assets/page.html'>page</a>\n",
            "<span>note.assets/plain</span>\n",
            "\n",
            "```markdown\n",
            "![fenced](note.assets/d.png)\n",
            "```\n",
            "~~~\n",
            "note.assets/e.png\n",
            "~~~\n",
            "\n",
            "inline `![code](note.assets/f.png)` stays\n",
            "[external](https://example.com/note.assets/g.png)\n",
        );
        let rewritten = rewrite_asset_links(text, "note.assets", "other.assets");
        assert!(rewritten.contains("images live in note.assets/ today"));
        assert!(rewritten.contains("[inline](other.assets/a.png)"));
        assert!(rewritten.contains("![image](<./other.assets/b.png>)"));
        assert!(rewritten.contains("[ref]: other.assets/c.png \"title\""));
        assert!(rewritten.contains("<img src=\"other.assets/html.png\">"));
        assert!(rewritten.contains("<a href='./other.assets/page.html'>"));
        assert!(rewritten.contains("<span>note.assets/plain</span>"));
        assert!(rewritten.contains("![fenced](note.assets/d.png)"));
        assert!(rewritten.contains("note.assets/e.png"));
        assert!(rewritten.contains("inline `![code](note.assets/f.png)` stays"));
        assert!(rewritten.contains("https://example.com/note.assets/g.png"));
    }

    #[test]
    fn link_rewriting_accepts_reference_destinations_on_the_next_line() {
        let text = concat!(
            "[same]: note.assets/same.png\n",
            "[unindented]:\n",
            "note.assets/unindented.png\n",
            "[indented]:\n",
            "   note.assets/three.png \"title\"\n",
            "[four]:\n",
            "    note.assets/four.png\n",
            "[tab]:\n",
            "\tnote.assets/tabbed.png\n",
            "[angle]:\n",
            "   <note.assets/angle.png>\n",
            "[too-deep]:\n",
            "     note.assets/five.png\n",
            "[six]:\n",
            "      note.assets/six.png \"six title\"\n",
            "[six-title]:\n",
            "  note.assets/six-title.png\n",
            "      \"keeps [inner](note.assets/inner.png) literal\"\n",
            "[blank]:\n",
            "\n",
            "note.assets/after-blank.png\n",
        );
        let rewritten = rewrite_asset_links(text, "note.assets", "other.assets");
        for expected in [
            "[same]: other.assets/same.png",
            "[unindented]:\nother.assets/unindented.png",
            "[indented]:\n   other.assets/three.png \"title\"",
            // Four spaces and a tab are valid continuation indentation;
            // pulldown-cmark's `scan_refdef_space` consumes any additional
            // horizontal whitespace, so five or six spaces still parse.
            "[four]:\n    other.assets/four.png",
            "[tab]:\n\tother.assets/tabbed.png",
            "[angle]:\n   <other.assets/angle.png>",
            "[too-deep]:\n     other.assets/five.png",
            "[six]:\n      other.assets/six.png \"six title\"",
            // The indented title line is part of the definition, so the
            // asset-looking text inside the title stays literal instead of
            // being scanned and rewritten as an inline link.
            "[six-title]:\n  other.assets/six-title.png\n      \"keeps [inner](note.assets/inner.png) literal\"",
        ] {
            assert!(rewritten.contains(expected), "{rewritten}");
        }
        assert!(
            !rewritten.contains("keeps [inner](other.assets/inner.png)"),
            "a title consumed by the definition must not be scanned as prose: {rewritten}"
        );
        {
            let unchanged = "[blank]:\n\nnote.assets/after-blank.png";
            assert!(rewritten.contains(unchanged), "{rewritten}");
        }
        assert!(!rewritten.contains("note.assets/five.png"), "{rewritten}");
        assert!(
            !rewritten.contains("other.assets/after-blank.png"),
            "{rewritten}"
        );
    }

    #[test]
    fn reference_continuations_keep_containers_and_multiline_titles() {
        let text = concat!(
            "> [quoted]:\n",
            ">   note.assets/quoted.png\n",
            "- [listed]:\n",
            "      note.assets/listed.png\n",
            "1. [ordered]:\n",
            "     note.assets/ordered.png \"title\"\n",
            "[titled]:\n",
            "  note.assets/titled.png\n",
            "  \"next-line title\"\n",
        );
        let rewritten = rewrite_asset_links(text, "note.assets", "other.assets");
        for expected in [
            "> [quoted]:\n>   other.assets/quoted.png",
            "- [listed]:\n      other.assets/listed.png",
            "1. [ordered]:\n     other.assets/ordered.png \"title\"",
            "[titled]:\n  other.assets/titled.png\n  \"next-line title\"",
        ] {
            assert!(rewritten.contains(expected), "{rewritten}");
        }
    }

    #[test]
    fn a_reference_definition_cannot_interrupt_a_paragraph() {
        let text = concat!(
            "body text without a blank line\n",
            "[interrupting]: note.assets/interrupting.png\n",
            "\n",
            "# Heading\n",
            "[after-heading]: note.assets/after-heading.png\n",
            "\n",
            "- [in-list]: note.assets/in-list.png\n",
        );
        let rewritten = rewrite_asset_links(text, "note.assets", "other.assets");
        // A definition-looking line that lazily continues prose stays literal.
        assert!(
            rewritten.contains("[interrupting]: note.assets/interrupting.png"),
            "{rewritten}"
        );
        // A heading closes the previous block, so a definition may follow it.
        assert!(
            rewritten.contains("[after-heading]: other.assets/after-heading.png"),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("- [in-list]: other.assets/in-list.png"),
            "{rewritten}"
        );
    }

    #[test]
    fn unclosed_inline_html_stops_at_the_paragraph_boundary() {
        let text = concat!(
            "Prose keeps an unclosed <letter\n",
            "\n",
            "[real](note.assets/real.png) followed by <span>markup</span>\n",
            "\n",
            "<img\n",
            "  src=\"note.assets/multiline.png\">\n",
        );
        let rewritten = rewrite_asset_links(text, "note.assets", "other.assets");
        // Without a paragraph bound the scanner swallowed the real link while
        // looking for a `>` on a later line.
        assert!(
            rewritten.contains("[real](other.assets/real.png)"),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("Prose keeps an unclosed <letter"),
            "{rewritten}"
        );
        // A genuine multi-line tag still rewrites its URL attribute.
        assert!(
            rewritten.contains("  src=\"other.assets/multiline.png\">"),
            "{rewritten}"
        );
    }

    #[test]
    fn reference_definition_detection_does_not_swallow_inline_links() {
        let text = concat!(
            "[^1]: ![](note.assets/footnote.png)\n",
            "[note]: see [here](note.assets/prose.png)\n",
            "[mixed]: note.assets/first.png and [link](note.assets/second.png)\n",
            "[malformed]: note.assets/plain.png not-a-title\n",
            "[tight]: <note.assets/tight.png>\"title\"\n",
            "\n",
            "[ref]: note.assets/real.png \"title\"\n",
            "[next]:\n",
            "   <./note.assets/next.png>\n",
        );
        let rewritten = rewrite_asset_links(text, "note.assets", "other.assets");
        // A footnote label is not a reference definition, so the inline image
        // in its body is still rewritten.
        assert!(
            rewritten.contains("[^1]: ![](other.assets/footnote.png)"),
            "{rewritten}"
        );
        // Prose whose first token looks like a destination is left alone, but
        // the inline link later on the line is rewritten.
        assert!(
            rewritten.contains("[note]: see [here](other.assets/prose.png)"),
            "{rewritten}"
        );
        // The line is prose because of the trailing text, so the matching
        // first token stays literal while the real link is still reached.
        assert!(
            rewritten
                .contains("[mixed]: note.assets/first.png and [link](other.assets/second.png)"),
            "{rewritten}"
        );
        // A malformed title makes this not a reference definition; the strict
        // parser must not consume the line.
        assert!(
            rewritten.contains("[malformed]: note.assets/plain.png not-a-title"),
            "{rewritten}"
        );
        // A title must be separated from the destination by whitespace.
        assert!(
            rewritten.contains("[tight]: <note.assets/tight.png>\"title\""),
            "{rewritten}"
        );
        // Genuine definitions keep being rewritten, including a title and an
        // angle-bracketed destination on the next line.
        assert!(
            rewritten.contains("[ref]: other.assets/real.png \"title\""),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("[next]:\n   <./other.assets/next.png>"),
            "{rewritten}"
        );
    }

    #[test]
    fn reference_definitions_in_block_quotes_and_lists_are_rewritten() {
        let text = concat!(
            "> [quoted]: note.assets/quoted.png\n",
            "> > [nested]: note.assets/nested.png\n",
            "- [listed]: note.assets/listed.png\n",
            "1. [ordered]: note.assets/ordered.png\n",
            "   > - [mixed]: note.assets/mixed.png\n",
            "prose [ref]: note.assets/prose.png\n",
            "> prose [ref]: note.assets/prose-quoted.png\n",
        );
        let rewritten = rewrite_asset_links(text, "note.assets", "other.assets");
        for expected in [
            "> [quoted]: other.assets/quoted.png",
            "> > [nested]: other.assets/nested.png",
            "- [listed]: other.assets/listed.png",
            "1. [ordered]: other.assets/ordered.png",
            "   > - [mixed]: other.assets/mixed.png",
        ] {
            assert!(rewritten.contains(expected), "{rewritten}");
        }
        // Ordinary prose, even inside a block quote, is not a definition.
        assert!(
            rewritten.contains("prose [ref]: note.assets/prose.png"),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("> prose [ref]: note.assets/prose-quoted.png"),
            "{rewritten}"
        );
    }

    #[test]
    fn escaped_brackets_inside_a_reference_label_still_rewrite() {
        let text = concat!(
            "[a\\]b]: note.assets/escaped.png\n",
            "[a\\\\]: note.assets/even.png\n",
            "[plain]: note.assets/plain.png\n",
        );
        let rewritten = rewrite_asset_links(text, "note.assets", "other.assets");
        assert!(
            rewritten.contains("[a\\]b]: other.assets/escaped.png"),
            "{rewritten}"
        );
        // An even number of backslashes leaves `]` unescaped, so the label
        // closes as usual.
        assert!(
            rewritten.contains("[a\\\\]: other.assets/even.png"),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("[plain]: other.assets/plain.png"),
            "{rewritten}"
        );
    }

    #[test]
    fn unquoted_html_url_attributes_are_rewritten() {
        let text = concat!(
            "<img src=note.assets/unquoted.png alt=note.assets/alt.png>\n",
            "<img srcset=note.assets/candidate.png>\n",
            "<a href=./note.assets/page.html>x</a>\n",
            "<img src=\"note.assets/quoted.png\">\n",
        );
        let rewritten = rewrite_asset_links(text, "note.assets", "other.assets");
        assert!(
            rewritten.contains("<img src=other.assets/unquoted.png alt=note.assets/alt.png>"),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("<img srcset=other.assets/candidate.png>"),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("<a href=./other.assets/page.html>x</a>"),
            "{rewritten}"
        );
        // Quoted values keep working, and non-URL attributes stay verbatim.
        assert!(
            rewritten.contains("<img src=\"other.assets/quoted.png\">"),
            "{rewritten}"
        );
        assert!(rewritten.contains("alt=note.assets/alt.png"), "{rewritten}");
    }

    #[test]
    fn link_rewriting_ignores_inline_like_prose_without_an_opener() {
        let text = concat!(
            "prose](note.assets/prose.png) stays\n",
            "[a] b](note.assets/balanced.png) stays\n",
            "\\[escaped](note.assets/escaped.png) stays\n",
            "`code` b](note.assets/code.png) stays\n",
            "`[` b](note.assets/code-bracket.png) stays\n",
            "[nested [label]](note.assets/real.png)\n",
            "![image](note.assets/image.png)\n",
        );
        let rewritten = rewrite_asset_links(text, "note.assets", "other.assets");
        for unchanged in [
            "prose](note.assets/prose.png) stays",
            "[a] b](note.assets/balanced.png) stays",
            "\\[escaped](note.assets/escaped.png) stays",
            "`code` b](note.assets/code.png) stays",
            "`[` b](note.assets/code-bracket.png) stays",
        ] {
            assert!(rewritten.contains(unchanged), "{rewritten}");
        }
        assert!(
            rewritten.contains("[nested [label]](other.assets/real.png)"),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("![image](other.assets/image.png)"),
            "{rewritten}"
        );
    }

    #[test]
    fn inline_destination_whitespace_allows_one_line_ending_and_indentation() {
        // pulldown-cmark permits one line ending between `](` and the
        // destination (with optional indentation), so this is a real image.
        let text = "![image](\n   note.assets/next.png)\n";
        let rewritten = rewrite_asset_links(text, "note.assets", "other.assets");
        assert_eq!(rewritten, "![image](\n   other.assets/next.png)\n");
    }

    #[test]
    fn malformed_inline_link_does_not_swallow_a_later_image_after_a_blank_line() {
        // Two line endings are a paragraph boundary, not whitespace inside a
        // link. The malformed opener must be left to the scanner so the real
        // image below is still rewritten.
        let text = "![broken](\n\n![real](note.assets/real.png)\n";
        let rewritten = rewrite_asset_links(text, "note.assets", "other.assets");
        assert!(
            rewritten.contains("![real](other.assets/real.png)"),
            "{rewritten}"
        );

        // CRLF blank lines behave the same way.
        let text = "![broken](\r\n\r\n![real](note.assets/real.png)\r\n";
        let rewritten = rewrite_asset_links(text, "note.assets", "other.assets");
        assert!(
            rewritten.contains("![real](other.assets/real.png)"),
            "{rewritten}"
        );
    }

    #[test]
    fn non_asset_inline_destination_falls_back_to_the_ordinary_scanner() {
        // The outer construct parses as a destination that does not name the
        // asset. Falling back to the scanner must still reach the real link
        // nested in the malformed text.
        let text = "![outer](\n    [real](note.assets/real.png))\n";
        let rewritten = rewrite_asset_links(text, "note.assets", "other.assets");
        assert!(
            rewritten.contains("[real](other.assets/real.png)"),
            "{rewritten}"
        );

        // A well-formed external destination (and its title) stays verbatim.
        let text = concat!(
            "[external](https://example.com/x.png)\n",
            "[titled](https://example.com \"note.assets/title.png\")\n",
        );
        assert_eq!(
            rewrite_asset_links(text, "note.assets", "other.assets"),
            text
        );
    }

    #[test]
    fn link_rewriting_accepts_backslashes_and_normalized_percent_encoding() {
        let old = "旧-笔记.assets";
        let new = "新-笔记.assets";
        let new_encoded = percent_encode_component(new);
        let text = concat!(
            "![a](旧-笔记.assets\\图.png)\n",
            "![b](%E6%97%A7-%E7%AC%94%E8%AE%B0.assets/图.png)\n",
            "![c](%e6%97%a7-%e7%ac%94%e8%ae%b0.assets/图.png)\n",
            "![d](%E6%97%A7-%e7%ac%94%E8%AE%B0.assets\\%E5%9B%BE.png)\n",
        );
        let rewritten = rewrite_asset_links(text, old, new);
        assert!(
            rewritten.contains("![a](新-笔记.assets\\图.png)"),
            "{rewritten}"
        );
        for expected in [
            format!("![b]({new_encoded}/图.png)"),
            format!("![c]({new_encoded}/图.png)"),
            format!("![d]({new_encoded}\\%E5%9B%BE.png)"),
        ] {
            assert!(rewritten.contains(expected.as_str()), "{rewritten}");
        }
        assert!(!rewritten.contains("旧-笔记.assets"), "{rewritten}");
        assert!(
            !rewritten.to_ascii_lowercase().contains("%e6%97%a7"),
            "{rewritten}"
        );
    }

    #[test]
    fn prefix_rewriting_relocates_the_first_component() {
        let text = concat!(
            "[raw](note.assets/x.png)\n",
            "[encoded](%6Eote.assets/y.png)\n",
            "prose note.assets/ stays\n",
        );
        let rewritten =
            rewrite_asset_links_to_prefix(text, "note.assets", Path::new("../archive/note.assets"));
        assert!(
            rewritten.contains("[raw](../archive/note.assets/x.png)"),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("[encoded](../archive/note.assets/y.png)"),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("prose note.assets/ stays"),
            "{rewritten}"
        );

        // A destination folder with a space must still produce a valid link.
        let spaced = rewrite_asset_links_to_prefix(
            "[raw](note.assets/x.png)",
            "note.assets",
            Path::new("my archive/note.assets"),
        );
        assert_eq!(spaced, "[raw](my%20archive/note.assets/x.png)");
    }

    #[test]
    fn link_rewriting_keeps_a_path_component_match_exact() {
        let text = "[a](note.assets-extra/x.png)\n[b](notes.assets/y.png)\n";
        assert_eq!(
            rewrite_asset_links(text, "note.assets", "other.assets"),
            text
        );
    }

    #[test]
    fn html_attribute_scanning_honors_quoted_greater_than() {
        let text = concat!(
            "<img alt=\"1 > 0\" src=\"note.assets/a.png\">\n",
            "<img alt='2 > 1' src='./note.assets/b.png'>\n",
            "<img alt=\"x &gt; y\" src=\"note.assets/c.png\">\n",
            "<img src=\"note.assets/d.png\" alt=\"3 > 2\">\n",
        );
        let rewritten = rewrite_asset_links(text, "note.assets", "other.assets");
        assert!(
            rewritten.contains("<img alt=\"1 > 0\" src=\"other.assets/a.png\">"),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("<img alt='2 > 1' src='./other.assets/b.png'>"),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("<img alt=\"x &gt; y\" src=\"other.assets/c.png\">"),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("<img src=\"other.assets/d.png\" alt=\"3 > 2\">"),
            "{rewritten}"
        );
    }

    #[test]
    fn html_attribute_scanning_abandons_tags_with_unclosed_quotes() {
        let text = "<img alt=\"1 > 0 src=\"note.assets/a.png\">\n";
        assert_eq!(
            rewrite_asset_links(text, "note.assets", "other.assets"),
            text
        );
    }

    #[test]
    fn link_rewriting_handles_srcset_and_every_url_attribute_in_one_tag() {
        let text = concat!(
            "<img src=\"note.assets/a.png\" ",
            "srcset=\"note.assets/b.png 1x, ./note.assets/c.png 2x, ",
            "https://example.com/note.assets/d.png 3x\" ",
            "poster='./note.assets/e.png' data-src=\"note.assets/not-a-url.png\">\n",
            "<video src=\"note.assets/f.mp4\" poster=\"note.assets/g.png\"></video>\n",
            "<object data=\"note.assets/h.svg\"></object>\n",
            "<a href=\"note.assets/i.html\">link</a>\n",
        );
        let rewritten = rewrite_asset_links(text, "note.assets", "other.assets");
        assert!(
            rewritten.contains("src=\"other.assets/a.png\""),
            "{rewritten}"
        );
        assert!(
            rewritten.contains(
                "srcset=\"other.assets/b.png 1x, ./other.assets/c.png 2x, \
                 https://example.com/note.assets/d.png 3x\""
            ),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("poster='./other.assets/e.png'"),
            "{rewritten}"
        );
        // `data-src` is not a URL-bearing attribute and must stay verbatim.
        assert!(
            rewritten.contains("data-src=\"note.assets/not-a-url.png\""),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("<video src=\"other.assets/f.mp4\" poster=\"other.assets/g.png\">"),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("<object data=\"other.assets/h.svg\">"),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("<a href=\"other.assets/i.html\">link</a>"),
            "{rewritten}"
        );
    }

    #[test]
    fn link_titles_and_urls_keep_their_embedded_bracket_sequences() {
        let text = concat!(
            "[a](note.assets/a.png \"title ](note.assets/b.png)\")\n",
            "[b](note.assets/x](y).png)\n",
            "\n",
            "[ref]: note.assets/c.png 'title ](note.assets/d.png)'\n",
            "[plain](note.assets/e.png)\n",
        );
        let rewritten = rewrite_asset_links(text, "note.assets", "other.assets");
        // Only the destinations change; a `](` inside a title or destination is
        // part of that construct, not a new link.
        assert!(
            rewritten.contains("[a](other.assets/a.png \"title ](note.assets/b.png)\")"),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("[b](other.assets/x](y).png)"),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("[ref]: other.assets/c.png 'title ](note.assets/d.png)'"),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("[plain](other.assets/e.png)"),
            "{rewritten}"
        );
    }

    #[test]
    fn multiline_titles_without_a_blank_line_still_bind_the_destination() {
        let text = concat!(
            "[quoted](note.assets/quoted.png \"first line\n",
            "second line\")\n",
            "\n",
            "[parenthesized](note.assets/parenthesized.png (first line\n",
            "second line))\n",
            "\n",
            "[ref]: note.assets/ref.png \"first line\n",
            "second line\"\n",
        );
        let rewritten = rewrite_asset_links(text, "note.assets", "other.assets");
        // A title may span lines; the paragraph boundary is the only stop.
        assert!(
            rewritten.contains("[quoted](other.assets/quoted.png \"first line\nsecond line\")"),
            "{rewritten}"
        );
        assert!(
            rewritten.contains(
                "[parenthesized](other.assets/parenthesized.png (first line\nsecond line))"
            ),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("[ref]: other.assets/ref.png \"first line\nsecond line\""),
            "{rewritten}"
        );
    }

    #[test]
    fn unclosed_titles_stop_at_a_blank_line_instead_of_consuming_real_links() {
        let text = concat!(
            "[bad quote](note.assets/bad.png \"unclosed\n",
            "\n",
            "[real](note.assets/real.png) \")\n",
            "\n",
            "[bad paren](note.assets/bad-paren.png (unclosed\n",
            "\n",
            "[real2](note.assets/real2.png) ))\n",
            "\n",
            "[bad escape](note.assets/bad-escape.png \"unclosed\\\n",
            "\n",
            "[real3](note.assets/real3.png) \")\n",
        );
        let rewritten = rewrite_asset_links(text, "note.assets", "other.assets");
        // The malformed constructs stay verbatim, but the real links in the
        // next paragraph are still reachable: the unclosed title must not
        // consume them while searching for a closing delimiter.
        for unchanged in [
            "[bad quote](note.assets/bad.png \"unclosed",
            "[bad paren](note.assets/bad-paren.png (unclosed",
            "[bad escape](note.assets/bad-escape.png \"unclosed",
        ] {
            assert!(rewritten.contains(unchanged), "{rewritten}");
        }
        for rewritten_link in [
            "[real](other.assets/real.png)",
            "[real2](other.assets/real2.png)",
            "[real3](other.assets/real3.png)",
        ] {
            assert!(rewritten.contains(rewritten_link), "{rewritten}");
        }
    }

    #[test]
    fn unclosed_titles_stop_at_a_blank_block_quote_line() {
        // A line holding only block-quote markers is a blank line inside the
        // quote. The unclosed title must not scan past it, close on a later
        // quote, and swallow the real link on the next paragraph.
        let text = concat!(
            "[bad](note.assets/bad.png \"unclosed\n",
            ">\n",
            "[real](note.assets/real.png)\")\n",
        );
        let rewritten = rewrite_asset_links(text, "note.assets", "other.assets");
        assert!(
            rewritten.contains("[bad](note.assets/bad.png \"unclosed"),
            "the malformed construct must stay verbatim: {rewritten}"
        );
        assert!(
            rewritten.contains("[real](other.assets/real.png)"),
            "the real link after the blank quote line must still be rewritten: {rewritten}"
        );
        assert!(
            !rewritten.contains("[bad](other.assets/bad.png"),
            "an unclosed title must not bind across a block-quote blank line: {rewritten}"
        );
    }

    #[test]
    fn blank_block_quote_lines_end_the_backward_link_text_search() {
        // `[broken` is in an earlier paragraph, but the `>`-only line is a
        // paragraph boundary. The later `](...)` must not pair with that
        // opener and be rewritten as a link spanning both paragraphs.
        let text = "[broken\n>\n](note.assets/real.png)\n";
        assert_eq!(
            rewrite_asset_links(text, "note.assets", "other.assets"),
            text,
            "a link opener must not cross a blank block-quote line"
        );
        // Indented and nested block-quote markers are blank as well.
        for blank in ["> ", "  >", "> >", "\t>"] {
            let text = format!("[broken\n{blank}\n](note.assets/real.png)\n");
            assert_eq!(
                rewrite_asset_links(&text, "note.assets", "other.assets"),
                text,
                "a link opener must not cross the blank block-quote line {blank:?}"
            );
        }
    }

    #[test]
    fn non_url_attribute_values_are_never_treated_as_links() {
        let text = concat!(
            "<img alt=\"see ](note.assets/a.png)\" src=\"note.assets/b.png\">\n",
            "<span title=\"](note.assets/c.png)\">x</span>\n",
        );
        let rewritten = rewrite_asset_links(text, "note.assets", "other.assets");
        assert!(
            rewritten.contains("alt=\"see ](note.assets/a.png)\""),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("title=\"](note.assets/c.png)\""),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("src=\"other.assets/b.png\""),
            "{rewritten}"
        );
    }

    #[test]
    fn link_rewriting_respects_markdown_block_structure() {
        let text = concat!(
            "` first stray tick\n",
            "\n",
            "[real](note.assets/real.png)\n",
            "\n",
            "second stray tick `\n",
            "\n",
            "    ![indented](note.assets/indented.png)\n",
            "\n",
            "\t![tabbed](note.assets/tabbed.png)\n",
            "\n",
            "<pre>\n",
            "![pre](note.assets/pre.png)\n",
            "</pre>\n",
            "\n",
            "before <code>![inline](note.assets/inline-code.png)</code> after\n",
            "\n",
            "<!-- [comment](note.assets/comment.png) -->\n",
            "\n",
            "inline <!-- [inline comment](note.assets/inline-comment.png) --> tail\n",
            "\n",
            "```markdown\n",
            "![fenced](note.assets/fenced.png)\n",
            "```\n",
        );
        let rewritten = rewrite_asset_links(text, "note.assets", "other.assets");
        assert!(
            rewritten.contains("[real](other.assets/real.png)"),
            "{rewritten}"
        );
        for unchanged in [
            "[real](other.assets/real.png)",
            "![indented](note.assets/indented.png)",
            "![tabbed](note.assets/tabbed.png)",
            "![pre](note.assets/pre.png)",
            "![inline](note.assets/inline-code.png)",
            "[comment](note.assets/comment.png)",
            "[inline comment](note.assets/inline-comment.png)",
            "![fenced](note.assets/fenced.png)",
        ] {
            assert!(rewritten.contains(unchanged), "{rewritten}");
        }
        for untouched in [
            "other.assets/indented.png",
            "other.assets/tabbed.png",
            "other.assets/pre.png",
            "other.assets/inline-code.png",
            "other.assets/comment.png",
            "other.assets/inline-comment.png",
            "other.assets/fenced.png",
        ] {
            assert!(!rewritten.contains(untouched), "{rewritten}");
        }
    }

    #[test]
    fn link_rewriting_protects_nested_and_inline_raw_text_html() {
        let text = concat!(
            "<div>\n",
            "<textarea>[备注](note.assets/x.png)</textarea>\n",
            "</div>\n",
            "\n",
            "inline <script>const s = '[a](note.assets/script.png)';</script> tail\n",
            "\n",
            "inline <style>/* [b](note.assets/style.png) */</style> tail\n",
            "\n",
            "[normal](note.assets/ok.png)\n",
        );
        let rewritten = rewrite_asset_links(text, "note.assets", "other.assets");
        // Raw-text elements nested in a generic HTML block keep their content
        // verbatim even though the block itself starts with `<div>`.
        assert!(
            rewritten.contains("<textarea>[备注](note.assets/x.png)</textarea>"),
            "{rewritten}"
        );
        // Inline raw-text elements in a paragraph are protected too.
        assert!(
            rewritten.contains("const s = '[a](note.assets/script.png)'"),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("/* [b](note.assets/style.png) */"),
            "{rewritten}"
        );
        // Prose outside those elements is still rewritten.
        assert!(
            rewritten.contains("[normal](other.assets/ok.png)"),
            "{rewritten}"
        );
    }

    #[test]
    fn link_rewriting_protects_an_unclosed_inline_raw_text_element_to_paragraph_end() {
        let text = concat!(
            "<div>\n",
            "<textarea>[备注](note.assets/x.png)\n",
            "</div>\n",
            "\n",
            "[normal](note.assets/ok.png)\n",
        );
        let rewritten = rewrite_asset_links(text, "note.assets", "other.assets");
        assert!(
            rewritten.contains("<textarea>[备注](note.assets/x.png)\n"),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("[normal](other.assets/ok.png)"),
            "{rewritten}"
        );
    }

    #[test]
    fn existing_asset_directory_is_queryable_without_creating_or_following_links() {
        let dir = TempDir::new();
        let document = dir.path().join("note.md");
        fs::write(&document, "").unwrap();
        assert_eq!(existing_assets_directory(&document).unwrap(), None);
        assert!(!dir.path().join("note.assets").exists());

        let assets = dir.path().join("note.assets");
        fs::create_dir(&assets).unwrap();
        assert_eq!(
            existing_assets_directory(&document).unwrap(),
            Some(assets.canonicalize().unwrap())
        );

        #[cfg(unix)]
        {
            let other = dir.path().join("other.md");
            fs::write(&other, "").unwrap();
            let outside = dir.path().join("outside-assets");
            fs::create_dir(&outside).unwrap();
            std::os::unix::fs::symlink(&outside, dir.path().join("other.assets")).unwrap();
            assert!(existing_assets_directory(&other).is_err());
            assert!(import_bytes(&other, b"png", "png").is_err());
        }
    }
}
