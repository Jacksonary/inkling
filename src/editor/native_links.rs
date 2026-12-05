//! Source slices for the small Rich surface's wiki aliases, tags and URLs.

use std::ops::Range;

use zorite_markdown::syntax::{LinkHit, links, wiki_target_display};

use super::LinkKind;

#[derive(Clone, Debug)]
pub(super) struct Link {
    pub source: Range<usize>,
    pub label: Range<usize>,
    pub target: String,
    pub kind: LinkKind,
}

pub(super) fn has_candidates(line: &str) -> bool {
    line.contains("[[")
        || line.contains('#')
        || line.contains("http://")
        || line.contains("https://")
}

pub(super) fn find(line: &str, mut protected: Vec<Range<usize>>) -> Vec<Link> {
    if !has_candidates(line) {
        return Vec::new();
    }
    // An index can be between edits. Do not turn uncertain offsets into
    // link targets or write through part of a UTF-8 character.
    if protected
        .iter()
        .any(|range| line.get(range.clone()).is_none())
    {
        return Vec::new();
    }
    if line.contains('<') {
        protect_html_attributes(line, &mut protected);
    }
    // The dependency's scanner treats backticks one at a time. Give it a
    // byte-aligned line in which the actual parsed code and other opaque
    // constructs are already removed. Raw unmatched backticks remain URL
    // terminators rather than hiding links later in the line.
    let masked = (!protected.is_empty() || line.contains('\x60')).then(|| {
        let mut bytes = line.as_bytes().to_vec();
        for range in &protected {
            bytes[range.clone()].fill(b' ');
        }
        for byte in &mut bytes {
            if *byte == b'\x60' {
                *byte = b' ';
            }
        }
        String::from_utf8(bytes).expect("parsed ranges start and end on UTF-8 boundaries")
    });
    links(masked.as_deref().unwrap_or(line))
        .into_iter()
        .filter_map(|(source, hit)| {
            if protected
                .iter()
                .any(|range| range.start < source.end && source.start < range.end)
                || line.as_bytes()[..source.start]
                    .iter()
                    .rev()
                    .take_while(|&&byte| byte == b'\\')
                    .count()
                    % 2
                    != 0
            {
                return None;
            }
            let markup = &line[source.clone()];
            let (label, target, kind) = match hit {
                LinkHit::Page(_) if markup.starts_with("[[") => {
                    if source.start > 0 && line.as_bytes()[source.start - 1] == b'!' {
                        return None;
                    }
                    let inner = markup.strip_prefix("[[")?.strip_suffix("]]")?;
                    let (target, label) = wiki_target_display(inner);
                    if label.is_empty() {
                        return None;
                    }
                    let start = label.as_ptr() as usize - line.as_ptr() as usize;
                    (
                        start..start + label.len(),
                        target.to_owned(),
                        LinkKind::WikiLink,
                    )
                }
                LinkHit::Page(_) if markup.starts_with('#') => {
                    (source.clone(), markup[1..].to_owned(), LinkKind::WikiLink)
                }
                LinkHit::Url(_)
                    if markup.starts_with("http://") || markup.starts_with("https://") =>
                {
                    (source.clone(), markup.to_owned(), LinkKind::Link)
                }
                _ => return None,
            };
            Some(Link {
                source,
                label,
                target,
                kind,
            })
        })
        .collect()
}

/// Delimiter edits may form an opaque span extending to other rows; a
/// line-only rebase is insufficient even when there was no previous span.
pub(super) fn literal_boundary_may_change(before: &str, after: &str) -> bool {
    if before == after {
        return false;
    }
    // A block quote's own '>' is already tracked by the editor. Avoid a
    // rebuild on ordinary typing inside it.
    let may_open_or_close_tag = |line: &str| {
        let body = super::native_markup::quote_prefixes(line)
            .last()
            .map_or(0, |range| range.end);
        line[body..].contains(['<', '>'])
    };
    (before.contains('`') || after.contains('`'))
        || ((before.contains(['<', '>']) || after.contains(['<', '>']))
            && (may_open_or_close_tag(before) || may_open_or_close_tag(after)))
}

/// Map an indexed opaque span onto this source line.
pub(super) fn overlap(line: &Range<usize>, span: &Range<usize>) -> Option<Range<usize>> {
    let start = span.start.max(line.start);
    let end = span.end.min(line.end);
    (start < end).then(|| start - line.start..end - line.start)
}

// Complete tags and comments come from the row's CommonMark events. During
// typing an unfinished attribute is still literal: the upstream link scanner
// only skips tags with a '>' and doesn't account for '>' inside quotes.
fn protect_html_attributes(line: &str, protected: &mut Vec<Range<usize>>) {
    let bytes = line.as_bytes();
    let mut cursor = 0;
    while let Some(relative) = line[cursor..].find('<') {
        let start = cursor + relative;
        cursor = start + 1;
        // Parsed tags and code already supply the exact range.
        if let Some(range) = protected.iter().find(|range| range.contains(&start)) {
            cursor = range.end;
            continue;
        }
        if let Some(comment) = line[cursor..].strip_prefix("!--") {
            cursor = comment
                .find("-->")
                .map_or(line.len(), |end| cursor + 3 + end + 3);
            protected.push(start..cursor);
            continue;
        }
        let name = cursor + usize::from(bytes.get(cursor) == Some(&b'/'));
        if !bytes.get(name).is_some_and(u8::is_ascii_alphabetic) {
            continue;
        }
        let end_name = name
            + bytes[name..]
                .iter()
                .take_while(|byte| byte.is_ascii_alphanumeric() || **byte == b'-')
                .count();
        if !bytes.get(end_name).is_some_and(u8::is_ascii_whitespace) {
            continue; // Includes the ':' in a CommonMark autolink.
        }
        // Valid tags already arrive from the parser. For a malformed or
        // unfinished tag, require at least one attribute assignment to
        // distinguish it from prose such as "x <y and #tag".
        let attributes = line[end_name..].trim_start_matches([' ', '\t']);
        let name_len = attributes
            .bytes()
            .take_while(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b':' | b'.')
            })
            .count();
        if name_len == 0
            || !attributes[name_len..]
                .trim_start_matches([' ', '\t'])
                .starts_with('=')
        {
            continue;
        }
        let mut quote = None;
        let mut end = end_name;
        while let Some(&byte) = bytes.get(end) {
            match (quote, byte) {
                (Some(open), close) if open == close => quote = None,
                (None, b'\'' | b'"') => quote = Some(byte),
                (None, b'>') => {
                    end += 1;
                    break;
                }
                (None, b'<') => break,
                _ => {}
            }
            end += 1;
        }
        cursor = end;
        protected.push(start..end);
    }
}

#[cfg(test)]
mod tests;
