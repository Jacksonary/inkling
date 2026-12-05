//! Compatibility parsing for standalone Markdown images whose destination
//! contains literal spaces.
//!
//! Typora writes local images such as
//! `![shot](/Users/name/Application Support/app/shot.png)` without wrapping the
//! destination in angle brackets or percent-encoding its spaces. CommonMark
//! therefore parses that line as ordinary text. We feed the parser a temporary
//! copy with `%20` in those destinations, then translate every event range back
//! to the untouched source. The document model and saved Markdown never change.

use std::{borrow::Cow, ops::Range};

use super::source_lines::lines_with_endings;

pub(crate) struct WidthSuffix {
    pub value: f32,
    pub attribute: Range<usize>,
    pub number: Range<usize>,
}

/// The one numeric display-width grammar used by Markdown image attributes,
/// the editor's width handles, gallery metadata, and Obsidian embeds.
pub(crate) fn parse_display_width(value: &str) -> Option<f32> {
    let width = value.parse::<f32>().ok()?;
    (width.is_finite() && (1.0..=4096.0).contains(&width)).then_some(width)
}

/// Match an immediate numeric image attribute and retain its edit addresses,
/// even when the rest of the source line contains another image or prose.
pub(crate) fn width_suffix_prefix(suffix: &str, start: usize) -> Option<WidthSuffix> {
    let leading = suffix.len() - suffix.trim_start().len();
    let rest = &suffix[leading..];
    let close = rest.find('}')?;
    width_suffix(&suffix[..leading + close + 1], start)
}

/// Match an entire numeric image attribute and retain its edit addresses.
pub(crate) fn width_suffix(suffix: &str, start: usize) -> Option<WidthSuffix> {
    let attribute = suffix.trim();
    let value = attribute.strip_prefix("{width=")?.strip_suffix('}')?;
    let numeric = value.strip_suffix("px").unwrap_or(value).trim();
    let width = parse_display_width(numeric)?;
    let start = start + suffix.len() - suffix.trim_start().len();
    let number = start + "{width=".len() + value.len() - value.trim_start().len();
    Some(WidthSuffix {
        value: width,
        attribute: start..start + attribute.len(),
        number: number..number + numeric.len(),
    })
}

/// Parse the standalone Obsidian image form recognized by the visual editor.
pub(crate) fn obsidian_embed(paragraph: &str) -> Option<(&str, Option<f32>)> {
    super::obsidian::standalone_embed(paragraph).map(|embed| (embed.target, embed.width))
}

#[derive(Clone, Copy, Debug)]
struct Replacement {
    original: usize,
    transformed: usize,
}

/// A parser input and the offset map for its temporary replacements.
pub(crate) struct PreparedMarkdown<'a> {
    text: Cow<'a, str>,
    replacements: Vec<Replacement>,
    original_len: usize,
}

impl<'a> PreparedMarkdown<'a> {
    pub(crate) fn text(&self) -> &str {
        self.text.as_ref()
    }

    /// Map a parser byte range back to the exact source range.
    pub(crate) fn original_range(&self, range: Range<usize>) -> Range<usize> {
        self.original_offset(range.start)..self.original_offset(range.end)
    }

    fn original_offset(&self, transformed: usize) -> usize {
        let completed = self
            .replacements
            .partition_point(|replacement| replacement.transformed + 3 <= transformed);
        let mut original = transformed.saturating_sub(completed * 2);
        if let Some(replacement) = self.replacements.get(completed)
            && transformed >= replacement.transformed
            && transformed < replacement.transformed + 3
        {
            original = replacement.original + (transformed - replacement.transformed).min(1);
        }
        original.min(self.original_len)
    }
}

pub(crate) fn prepare(source: &str) -> PreparedMarkdown<'_> {
    let spaces = standalone_image_destination_spaces(source);
    if spaces.is_empty() {
        return PreparedMarkdown {
            text: Cow::Borrowed(source),
            replacements: Vec::new(),
            original_len: source.len(),
        };
    }

    let mut text = String::with_capacity(source.len() + spaces.len() * 2);
    let mut replacements = Vec::with_capacity(spaces.len());
    let mut previous = 0;
    for original in spaces {
        text.push_str(&source[previous..original]);
        let transformed = text.len();
        text.push_str("%20");
        replacements.push(Replacement {
            original,
            transformed,
        });
        previous = original + 1;
    }
    text.push_str(&source[previous..]);
    PreparedMarkdown {
        text: Cow::Owned(text),
        replacements,
        original_len: source.len(),
    }
}

/// Space byte offsets inside a standalone image's unquoted destination.
///
/// Fenced code is skipped so literal Markdown examples retain their exact text.
fn standalone_image_destination_spaces(source: &str) -> Vec<usize> {
    let mut spaces = Vec::new();
    let mut fence: Option<(u8, usize)> = None;
    let mut offset = 0;
    for line_with_ending in lines_with_endings(source) {
        let line = line_with_ending.trim_end_matches(['\r', '\n']);
        let trimmed = line.trim_start_matches(' ');
        let indent = line.len() - trimmed.len();

        if let Some((marker, length)) = fence {
            if indent <= 3 && fence_closes(trimmed, marker, length) {
                fence = None;
            }
            offset += line_with_ending.len();
            continue;
        }
        if indent > 3 {
            offset += line_with_ending.len();
            continue;
        }
        if let Some(opener) = fence_opens(trimmed) {
            fence = Some(opener);
            offset += line_with_ending.len();
            continue;
        }

        if let Some(destination) = standalone_image_destination(trimmed) {
            let line_start = line.len() - trimmed.len();
            let destination_start = destination.start;
            spaces.extend(
                trimmed[destination]
                    .bytes()
                    .enumerate()
                    .filter_map(|(index, byte)| {
                        (byte == b' ').then_some(offset + line_start + index + destination_start)
                    }),
            );
        }
        offset += line_with_ending.len();
    }
    spaces
}

fn standalone_image_destination(line: &str) -> Option<Range<usize>> {
    let rest = line.strip_prefix("![")?;
    let close_alt = 2 + rest.find("](")?;
    let start = close_alt + 2;
    let end = line.rfind(')')?;
    if end <= start {
        return None;
    }
    let tail = line[end + 1..].trim();
    let width_ok = tail.is_empty()
        || (tail.starts_with("{width=")
            && tail.ends_with('}')
            && !tail[7..tail.len() - 1].trim().is_empty());
    if !width_ok {
        return None;
    }
    let destination = without_quoted_title(&line[start..end]).trim_end();
    // Angle destinations already accept spaces. An unmatched close inside
    // the candidate ends the first image, so the last close belongs to
    // other markup on the same line.
    if destination.is_empty() || destination.starts_with('<') || !balanced_parentheses(destination)
    {
        return None;
    }
    Some(start..start + destination.len())
}

fn balanced_parentheses(destination: &str) -> bool {
    let mut depth = 0usize;
    let mut bytes = destination.bytes();
    while let Some(byte) = bytes.next() {
        match byte {
            b'\\' => {
                bytes.next();
            }
            b'(' => depth += 1,
            b')' if depth == 0 => return false,
            b')' => depth -= 1,
            _ => {}
        }
    }
    depth == 0
}

/// Exclude a CommonMark quoted title from the destination temporarily encoded
/// for parsing. The parser can already separate a title written after an
/// otherwise valid or percent-encoded destination.
fn without_quoted_title(inside_parens: &str) -> &str {
    let trimmed = inside_parens.trim_end();
    for quote in ['"', '\''] {
        let Some(before_closing) = trimmed.strip_suffix(quote) else {
            continue;
        };
        let Some(open) = before_closing.rfind(quote) else {
            continue;
        };
        let before_title = &before_closing[..open];
        if before_title.ends_with(char::is_whitespace) {
            return before_title;
        }
    }
    inside_parens
}

fn fence_opens(line: &str) -> Option<(u8, usize)> {
    let marker = *line.as_bytes().first()?;
    if !matches!(marker, b'`' | b'~') {
        return None;
    }
    let length = line.bytes().take_while(|byte| *byte == marker).count();
    if length < 3 {
        return None;
    }
    if marker == b'`' && line[length..].contains('`') {
        return None;
    }
    Some((marker, length))
}

fn fence_closes(line: &str, marker: u8, opening_length: usize) -> bool {
    let length = line.bytes().take_while(|byte| *byte == marker).count();
    length >= opening_length && line[length..].trim().is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standalone_image_spaces_get_a_reversible_parser_encoding() {
        let source = "before\n\n![shot](/Users/alice/Application Support/app/shot.png){width=320}\n\nafter\n";
        let prepared = prepare(source);
        assert!(prepared.text().contains("Application%20Support"));
        let expected = "(/Users/alice/Application Support/app/shot.png)";
        let transformed = "(/Users/alice/Application%20Support/app/shot.png)";
        let image = prepared.text().find(transformed).unwrap();
        assert_eq!(
            &source[prepared.original_range(image..image + transformed.len())],
            expected
        );
        let after = prepared.text().find("after").unwrap();
        assert_eq!(&source[prepared.original_range(after..after + 5)], "after");
    }

    #[test]
    fn typora_space_compatibility_leaves_two_images_on_one_line_untouched() {
        for source in [
            "![one](one.png) ![two](two.png)",
            "![one](one.png) ![two](two.png){width=320}",
        ] {
            let prepared = prepare(source);
            assert_eq!(prepared.text(), source);
            let images = pulldown_cmark::Parser::new(prepared.text())
                .filter_map(|event| match event {
                    pulldown_cmark::Event::Start(pulldown_cmark::Tag::Image {
                        dest_url, ..
                    }) => Some(dest_url.to_string()),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(images, ["one.png", "two.png"]);
        }
        assert_eq!(
            prepare("![one](Picture Folder/shot (copy).png){width=320}").text(),
            "![one](Picture%20Folder/shot%20(copy).png){width=320}",
        );
    }

    #[test]
    fn fenced_examples_and_quoted_titles_keep_literal_spaces() {
        let source = "```md\n![shot](/Users/alice/Application Support/shot.png)\n```\n\n    ![code](/Users/alice/Application Support/code.png)\n\n![shot](/Users/alice/Application Support/shot.png \"A shot\")\n";
        let prepared = prepare(source);
        assert_eq!(prepared.text().matches("Application%20Support").count(), 1);
        let first = source.find("Application Support").unwrap();
        assert_eq!(
            &prepared.text()[first..first + "Application Support".len()],
            "Application Support"
        );
        assert!(prepared.text().contains("shot.png \"A shot\""));
    }
}
