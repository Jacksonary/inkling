//! Local Markdown links, heading anchors and image property parsing.

use std::{
    ops::{ControlFlow, Range},
    path::{Path, PathBuf},
};

use crate::rendering::{
    image_syntax::width_suffix_prefix,
    link_target::{LinkTarget, classify, percent_decode},
    markdown_input::PositionedMarkdown,
    markdown_targets::scan_targets,
};

pub(super) use crate::rendering::markdown_targets::{
    TargetFact as MarkdownItem, TargetKind as ItemKind,
};

/// Visit raw targets in the supplied source window. Editor commands below
/// continue to supply only the caret line until a revision cache is available.
fn document_items(text: &str, limit: usize) -> Vec<MarkdownItem> {
    let mut items = Vec::new();
    let input = PositionedMarkdown::new(text);
    let _: ControlFlow<()> = scan_targets(text, input.projected_events(), |item| {
        items.push(item);
        if items.len() == limit.max(1) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    });
    items
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct HeadingRef {
    pub text: String,
    pub line: usize,
    pub id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Navigation {
    SameDocument {
        line: usize,
        anchor: String,
    },
    LocalFile {
        path: PathBuf,
        line: Option<usize>,
        anchor: Option<String>,
    },
    External(String),
    Unsupported(String),
}

pub(super) fn resolve_link(
    current_path: Option<&Path>,
    destination: &str,
    headings: &[HeadingRef],
) -> Navigation {
    resolve_link_with(current_path, destination, |fragment| {
        find_heading(headings, fragment)
    })
}

pub(super) fn resolve_link_with(
    current_path: Option<&Path>,
    destination: &str,
    find_heading: impl FnOnce(&str) -> Option<usize>,
) -> Navigation {
    let destination = destination.trim();
    if destination.is_empty() {
        return Navigation::Unsupported(tr!("链接缺少目标地址", "The link has no target").into());
    }
    if classify(destination) == LinkTarget::External {
        return Navigation::External(destination.to_owned());
    }
    let (raw_path, raw_fragment) = match destination.split_once('#') {
        Some((path, fragment)) => (path, Some(fragment)),
        None => (destination, None),
    };
    let fragment = raw_fragment
        .map(percent_decode)
        .filter(|fragment| !fragment.trim().is_empty());
    let file = percent_decode(raw_path.split('?').next().unwrap_or(raw_path));
    if file.is_empty() {
        let Some(fragment) = fragment else {
            return Navigation::Unsupported(
                tr!(
                    "文档内链接没有指定标题",
                    "The in-document link does not name a heading"
                )
                .into(),
            );
        };
        return match find_heading(&fragment) {
            Some(line) => Navigation::SameDocument {
                line,
                anchor: fragment,
            },
            None => Navigation::Unsupported(trf!(
                "当前文档中找不到标题“{fragment}”",
                "Couldn't find the heading “{fragment}” in this document",
                fragment = fragment
            )),
        };
    }
    let Some(parent) = current_path.and_then(Path::parent) else {
        return Navigation::Unsupported(
            tr!(
                "请先保存当前笔记，再打开此链接",
                "Save the current note before opening this link"
            )
            .into(),
        );
    };
    let mut path = parent.join(file);
    if path.extension().is_none() {
        path.set_extension("md");
    }
    Navigation::LocalFile {
        path,
        line: None,
        anchor: fragment,
    }
}

pub(super) fn find_heading(headings: &[HeadingRef], fragment: &str) -> Option<usize> {
    find_heading_view(
        headings
            .iter()
            .map(|heading| (heading.text.as_str(), heading.id.as_deref(), heading.line)),
        fragment,
    )
}

pub(super) fn find_heading_view<'a>(
    headings: impl Iterator<Item = (&'a str, Option<&'a str>, usize)> + Clone,
    fragment: &str,
) -> Option<usize> {
    let fragment = fragment.trim().trim_start_matches('#');
    if fragment.is_empty() {
        return None;
    }
    let exact = |fragment: &str| headings.clone().find(|(_, id, _)| *id == Some(fragment));
    // Resolve the actual rendered ID first, including explicit case-sensitive
    // IDs and duplicate suffixes. Human-readable names also work in wikilinks.
    let display = fragment.strip_prefix("user-content-").unwrap_or(fragment);
    exact(fragment)
        .or_else(|| exact(display))
        .or_else(|| headings.clone().find(|(text, _, _)| *text == display))
        .or_else(|| exact(crate::rendering::heading_slug(display).as_str()))
        .or_else(|| {
            headings
                .clone()
                .find(|(text, _, _)| crate::rendering::heading_slug(text) == display)
        })
        .map(|(_, _, line)| line)
}

#[cfg(test)]
pub(super) fn link_around(text: &str, offset: usize) -> Option<MarkdownItem> {
    let offset = floor_boundary(text, offset);
    let line_start = text[..offset].rfind('\n').map_or(0, |index| index + 1);
    let line_end = text[offset..]
        .find('\n')
        .map_or(text.len(), |index| offset + index);
    let relative = offset - line_start;
    let mut item = document_items(&text[line_start..line_end], 128)
        .into_iter()
        .filter(|item| item.range.contains(&relative) || item.range.end == relative)
        .min_by_key(|item| {
            (
                !item.range.contains(&relative),
                item.range.start.abs_diff(relative),
            )
        })?;
    item.range.start += line_start;
    item.range.end += line_start;
    item.line += text[..line_start]
        .bytes()
        .filter(|&byte| byte == b'\n')
        .count();
    Some(item)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ImageTarget {
    pub range: Range<usize>,
    pub alt: String,
    pub destination: String,
    raw_destination: String,
    pub width: Option<u32>,
}

impl ImageTarget {
    pub(super) fn replace(&self, alt: &str, width: Option<u32>) -> String {
        let alt = alt
            .trim()
            .replace('\\', "\\\\")
            .replace('[', "\\[")
            .replace(']', "\\]");
        match width.filter(|width| *width > 0) {
            Some(width) => format!("![{alt}]({}){{width={width}}}", self.raw_destination),
            None => format!("![{alt}]({})", self.raw_destination),
        }
    }
}

/// Find the nearest whole inline Markdown image on the caret's line.
pub(super) fn image_around(text: &str, offset: usize) -> Option<ImageTarget> {
    let offset = floor_boundary(text, offset);
    let line_start = text[..offset].rfind('\n').map_or(0, |index| index + 1);
    let line_end = text[offset..]
        .find('\n')
        .map_or(text.len(), |index| offset + index);
    let parsed_items = document_items(&text[line_start..line_end], usize::MAX);
    let mut best = None;
    let mut cursor = line_start;
    while let Some(found) = text[cursor..line_end].find("![") {
        let start = cursor + found;
        let Some((end, alt, raw_destination, mut destination)) =
            parse_image_at(text, start, line_end)
        else {
            cursor = start + 2;
            continue;
        };
        // Rendering and navigation must agree on the destination identity,
        // while replacement keeps the exact original path and optional title.
        if let Some(parsed) = parsed_items.iter().find(|item| {
            item.kind == ItemKind::Image
                && item.range.start + line_start == start
                && item.range.end + line_start == end
        }) {
            destination.clone_from(&parsed.destination);
        }
        let (full_end, width) = width_suffix_prefix(&text[end..line_end], end)
            .map(|width| (width.attribute.end, Some(width.value as u32)))
            .unwrap_or((end, None));
        let target = ImageTarget {
            range: start..full_end,
            alt,
            destination,
            raw_destination,
            width,
        };
        let distance = if target.range.contains(&offset) {
            0
        } else {
            target
                .range
                .start
                .abs_diff(offset)
                .min(target.range.end.abs_diff(offset))
        };
        if best
            .as_ref()
            .is_none_or(|(best_distance, _): &(usize, ImageTarget)| distance < *best_distance)
        {
            best = Some((distance, target));
        }
        cursor = full_end.max(start + 2);
    }
    best.map(|(_, target)| target)
}

pub(super) fn image_at_source_offset(
    text: &str,
    offset: usize,
    source: &str,
) -> Option<ImageTarget> {
    let target = image_around(text, offset)?;
    (target.destination == source.trim() || target.raw_destination == source.trim())
        .then_some(target)
}

/// Resolve editable syntax only in a known source occurrence. The caller
/// already has its parsed destination, so no line-wide Markdown parse or
/// nearest-image search is needed.
pub(super) fn image_in_occurrence(
    text: &str,
    span: &Range<usize>,
    destination: &str,
) -> Option<ImageTarget> {
    let raw = text.get(span.clone())?;
    let marker = raw.find("![")?;
    if raw[..marker].contains('<') {
        // Do not turn markup in a raw HTML attribute into an edit target.
        return None;
    }
    let start = span.start + marker;
    let (end, alt, raw_destination, _) = parse_image_at(text, start, span.end)?;
    if text[start..end].contains(['\r', '\n']) {
        return None;
    }
    let (full_end, width) = width_suffix_prefix(&text[end..], end)
        .map(|width| (width.attribute.end, Some(width.value as u32)))
        .unwrap_or((end, None));
    Some(ImageTarget {
        range: start..full_end,
        alt,
        destination: destination.to_owned(),
        raw_destination,
        width,
    })
}

fn parse_image_at(
    text: &str,
    start: usize,
    line_end: usize,
) -> Option<(usize, String, String, String)> {
    let bytes = text.as_bytes();
    if !text[start..].starts_with("![") {
        return None;
    }
    let alt_start = start + 2;
    let mut index = alt_start;
    let mut bracket_depth = 0usize;
    while index < line_end {
        match bytes[index] {
            b'\\' => index += 2,
            b'[' => {
                bracket_depth += 1;
                index += 1;
            }
            b']' if bracket_depth > 0 => {
                bracket_depth -= 1;
                index += 1;
            }
            b']' => break,
            _ => index += 1,
        }
    }
    if index >= line_end || bytes.get(index) != Some(&b']') {
        return None;
    }
    let alt_end = index;
    index += 1;
    if bytes.get(index) != Some(&b'(') {
        return None;
    }
    index += 1;
    let dest_start = index;
    let mut depth = 1usize;
    while index < line_end {
        match bytes[index] {
            b'\\' => index += 2,
            b'(' => {
                depth += 1;
                index += 1;
            }
            b')' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
                index += 1;
            }
            _ => index += 1,
        }
    }
    if index >= line_end || bytes.get(index) != Some(&b')') {
        return None;
    }
    let raw_destination = text[dest_start..index].trim().to_owned();
    let destination = raw_destination
        .split_whitespace()
        .next()
        .unwrap_or(raw_destination.as_str())
        .trim_matches(['<', '>'])
        .to_owned();
    Some((
        index + 1,
        text[alt_start..alt_end].to_owned(),
        raw_destination,
        destination,
    ))
}

fn floor_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headings() -> Vec<HeadingRef> {
        vec![
            HeadingRef {
                text: "Hello World".into(),
                line: 1,
                id: Some("intro".into()),
            },
            HeadingRef {
                text: "中文 标题".into(),
                line: 8,
                id: None,
            },
        ]
    }

    #[test]
    fn resolves_anchors_and_local_notes_without_network() {
        assert_eq!(
            resolve_link(Some(Path::new("/tmp/a.md")), "#hello-world", &headings()),
            Navigation::SameDocument {
                line: 1,
                anchor: "hello-world".into()
            }
        );
        assert_eq!(find_heading(&headings(), "intro"), Some(1));
        assert_eq!(
            resolve_link(
                Some(Path::new("/tmp/notes/a.md")),
                "b.md#%E4%B8%AD%E6%96%87-%E6%A0%87%E9%A2%98",
                &headings()
            ),
            Navigation::LocalFile {
                path: PathBuf::from("/tmp/notes/b.md"),
                line: None,
                anchor: Some("中文-标题".into())
            }
        );
        assert_eq!(
            resolve_link(None, "https://example.com", &[]),
            Navigation::External("https://example.com".into())
        );
        assert_eq!(classify("C:\\notes\\a.md"), LinkTarget::LocalFile);
    }

    #[test]
    fn unsupported_uri_schemes_do_not_become_local_note_paths() {
        for target in [
            "ftp://example.com/file",
            "file:///tmp/note.md",
            "zotero:open",
        ] {
            assert_eq!(
                resolve_link(Some(Path::new("/tmp/note.md")), target, &[]),
                Navigation::External(target.to_owned())
            );
        }
        assert!(matches!(
            resolve_link(Some(Path::new("/tmp/note.md")), "folder/a:b.md", &[]),
            Navigation::LocalFile { path, .. } if path == Path::new("/tmp/folder/a:b.md")
        ));
    }

    #[test]
    fn parses_links_and_images_with_offsets() {
        let text = "[next](notes/b.md#part)\n\n![Cat](cat.png)\n";
        let items = document_items(text, 10);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].kind, ItemKind::Link);
        assert_eq!(items[0].label, "next");
        assert_eq!(items[0].destination, "notes/b.md#part");
        assert_eq!(items[1].kind, ItemKind::Image);
        assert_eq!(items[1].label, "Cat");
    }

    #[test]
    fn wiki_links_keep_exact_source_ranges_targets_and_aliases() {
        let text = "前文 [[Note#Part|Alias]] 后文 [[Note#Part]]";
        let items = document_items(text, 10);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].kind, ItemKind::Link);
        assert_eq!(items[0].destination, "Note#Part");
        assert_eq!(items[0].label, "Alias");
        assert_eq!(&text[items[0].range.clone()], "[[Note#Part|Alias]]");
        assert_eq!(items[0].line, 1);
        assert_eq!(items[1].destination, "Note#Part");
        assert_eq!(&text[items[1].range.clone()], "[[Note#Part]]");
        assert_ne!(items[0].id, items[1].id);

        let found = link_around(text, text.find("Alias").unwrap()).unwrap();
        assert_eq!(found.kind, ItemKind::Link);
        assert_eq!(&text[found.range], "[[Note#Part|Alias]]");
        assert_eq!(
            resolve_link(
                Some(Path::new("/notes/current.md")),
                &found.destination,
                &[]
            ),
            Navigation::LocalFile {
                path: PathBuf::from("/notes/Note.md"),
                line: None,
                anchor: Some("Part".into()),
            }
        );
    }

    #[test]
    fn width_targets_use_the_shared_markdown_width_parser() {
        let text = "![a](a.png){width= 120px} ![b](b.png){width=0}";
        let first = image_around(text, 3).unwrap();
        assert_eq!(first.width, Some(120));
        assert_eq!(&text[first.range], "![a](a.png){width= 120px}");
        let second = image_around(text, text.find("![b]").unwrap() + 2).unwrap();
        assert_eq!(second.width, None);
        assert_eq!(&text[second.range], "![b](b.png)");
    }

    #[test]
    fn caret_can_find_nested_image_and_outer_link_independently() {
        let text = "前一行\n[![alt](img.png)](target.md) [again](target.md)";
        let image = link_around(text, text.find("alt").unwrap()).unwrap();
        let link = link_around(text, text.find("target.md").unwrap()).unwrap();
        let repeated = link_around(text, text.find("again").unwrap()).unwrap();
        assert_eq!(image.kind, ItemKind::Image);
        assert_eq!(link.kind, ItemKind::Link);
        assert_eq!(link.label, "alt");
        assert_eq!(link.line, 2);
        assert_eq!(&text[image.range.clone()], "![alt](img.png)");
        assert_eq!(&text[link.range.clone()], "[![alt](img.png)](target.md)");
        assert_eq!(
            link_around(text, image.range.end).unwrap().range,
            link.range
        );
        assert_eq!(repeated.destination, link.destination);
        assert_eq!(&text[repeated.range], "[again](target.md)");
    }

    #[test]
    fn image_round_trip_preserves_destination() {
        let text = "before ![Old](a%20b.png){width=120} after";
        let target = image_around(text, 12).unwrap();
        assert_eq!(target.alt, "Old");
        assert_eq!(target.width, Some(120));
        assert_eq!(
            target.replace("New [alt]", Some(320)),
            "![New \\[alt\\]](a%20b.png){width=320}"
        );
        assert_eq!(target.replace("New", None), "![New](a%20b.png)");

        let titled = "![old](photo.png \"caption\")";
        let target = image_around(titled, 4).unwrap();
        assert_eq!(
            target.replace("new", Some(240)),
            "![new](photo.png \"caption\"){width=240}"
        );
    }

    #[test]
    fn image_source_offset_selects_the_clicked_duplicate() {
        let text = "![first](same.png) and ![second](same.png)";
        let second = text.rfind("![second]").unwrap();
        let target = image_at_source_offset(text, second, "same.png").unwrap();
        assert_eq!(target.alt, "second");
        assert_eq!(&text[target.range.clone()], "![second](same.png)");
    }

    #[test]
    fn image_properties_find_the_rendered_typora_destination_and_preserve_its_source() {
        let path = "/Users/alice/Application Support/typora-user-images/shot.png";
        let rendered = path.replace(' ', "%20");
        let text = format!("笔记\r\n\r\n![original]({path} \"caption\"){{width=160}}\r\n");
        let start = text.find("![").unwrap();
        let target = image_at_source_offset(&text, start, &rendered).unwrap();
        assert_eq!(target.width, Some(160));
        assert_eq!(&text[target.range.clone()], text[start..].trim_end());
        assert_eq!(
            target.replace("updated", Some(320)),
            format!("![updated]({path} \"caption\"){{width=320}}"),
        );
    }
}
