//! Session-only draft state for a code fence typed in the Rich editor.
//!
//! CommonMark treats an unterminated fence as code through the end of the
//! document. That is correct for loaded source, but while an opener is being
//! typed it would immediately capture the following note. This module keeps
//! the source exact, masks only that line in derived Markdown views, and emits
//! the closed empty block on Return.

use std::ops::Range;

pub(crate) const MIN_FENCE_LEN: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DraftFence {
    /// Byte offset of the first marker character. The line is revalidated
    /// against the live source before every derived use.
    pub anchor: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Opener {
    pub marker: u8,
    pub length: usize,
    pub marker_start: usize,
    pub marker_end: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Commit {
    pub range: Range<usize>,
    pub replacement: String,
    /// Start of the empty body line between opener and closer.
    pub caret: usize,
}

/// Parse a top-level fence opener using CommonMark's three-space limit.
pub(crate) fn parse_opener(line: &str) -> Option<Opener> {
    let content = line.strip_suffix('\r').unwrap_or(line);
    let indent = content.bytes().take_while(|b| *b == b' ').count();
    if indent > 3 {
        return None;
    }
    let rest = &content[indent..];
    let marker = *rest.as_bytes().first()?;
    if marker != b'`' && marker != b'~' {
        return None;
    }
    let length = rest.bytes().take_while(|b| *b == marker).count();
    if length < MIN_FENCE_LEN {
        return None;
    }
    let info = &rest[length..];
    if marker == b'`' && info.contains('`') {
        return None;
    }
    Some(Opener {
        marker,
        length,
        marker_start: indent,
        marker_end: indent + length,
    })
}

pub(crate) fn is_closing_line(line: &str, marker: u8, length: usize) -> bool {
    let content = line.strip_suffix('\r').unwrap_or(line);
    let indent = content.bytes().take_while(|b| *b == b' ').count();
    if indent > 3 {
        return false;
    }
    let rest = &content[indent..];
    let close_len = rest.bytes().take_while(|b| *b == marker).count();
    close_len >= length && rest[close_len..].bytes().all(|b| b == b' ' || b == b'\t')
}

/// Whether `row` starts inside an existing fence. Both backtick and tilde
/// fences count here so a typed-looking line inside either remains verbatim.
pub(crate) fn row_inside_fence(source: &str, row: usize) -> bool {
    let mut fence: Option<Opener> = None;
    for (idx, line) in source.split('\n').enumerate() {
        if idx >= row {
            break;
        }
        match fence {
            Some(open) if is_closing_line(line, open.marker, open.length) => fence = None,
            Some(_) => {}
            None => fence = parse_opener(line),
        }
    }
    fence.is_some()
}

/// A typed edit starts a draft only when it turns an ordinary line into an
/// opener. A loaded opener being edited therefore never becomes a draft.
pub(crate) fn typed_opener(
    old_line: &str,
    new_line: &str,
    inserted: &str,
    inside_existing_code: bool,
) -> Option<Opener> {
    if inside_existing_code || inserted.is_empty() || inserted.contains('\n') {
        return None;
    }
    if parse_opener(old_line).is_some() {
        return None;
    }
    parse_opener(new_line)
}

/// Move a draft anchor across an already described edit.
pub(crate) fn rebase_anchor(
    anchor: usize,
    edit: &Range<usize>,
    inserted_len: usize,
    source_len: usize,
) -> usize {
    let removed = edit.end.saturating_sub(edit.start);
    let delta = inserted_len as isize - removed as isize;
    let moved = if edit.end <= anchor {
        anchor.checked_add_signed(delta).unwrap_or(edit.start)
    } else if edit.start > anchor {
        anchor
    } else {
        edit.start
    };
    moved.min(source_len)
}

/// The live row for a draft, or `None` once the line is no longer an opener or
/// is no longer outside code.
pub(crate) fn draft_row(source: &str, draft: DraftFence) -> Option<usize> {
    let anchor = draft.anchor.min(source.len());
    let row = source[..anchor].bytes().filter(|b| *b == b'\n').count();
    let start = line_start(source, row)?;
    let end = source[start..]
        .find('\n')
        .map_or(source.len(), |p| start + p);
    let line = &source[start..end];
    let opener = parse_opener(line)?;
    (anchor >= start + opener.marker_start
        && anchor <= start + opener.marker_end
        && !row_inside_fence(source, row))
    .then_some(row)
}

/// Parser input with the draft line replaced by inert text. Byte offsets
/// and line starts stay identical, so downstream headings and real fences
/// retain their normal meaning.
pub(crate) fn masked_source(source: &str, row: usize) -> Option<String> {
    let start = line_start(source, row)?;
    let end = source[start..]
        .find('\n')
        .map_or(source.len(), |p| start + p);
    let line = &source[start..end];
    parse_opener(line)?;
    let mut masked = String::with_capacity(source.len());
    masked.push_str(&source[..start]);
    masked.extend(
        line.bytes()
            .map(|byte| if byte == b'\r' { '\r' } else { 'x' }),
    );
    masked.push_str(&source[end..]);
    Some(masked)
}

/// The Return edit: insert an empty body line and a matching closer after the
/// existing opener. Bytes after the line are never consumed.
pub(crate) fn commit_edit(source: &str, row: usize) -> Option<Commit> {
    let start = line_start(source, row)?;
    let end = source[start..]
        .find('\n')
        .map_or(source.len(), |p| start + p);
    let line = &source[start..end];
    let opener = parse_opener(line)?;
    let line_break = if line.ends_with('\r') { "\r\n" } else { "\n" };
    let closer = (opener.marker as char).to_string().repeat(opener.length);
    let closer_cr = if line.ends_with('\r') && end < source.len() {
        "\r"
    } else {
        ""
    };
    let replacement = format!("\n{line_break}{closer}{closer_cr}");
    Some(Commit {
        range: end..end,
        replacement,
        caret: end + 1,
    })
}

fn line_start(source: &str, row: usize) -> Option<usize> {
    let mut start = 0;
    for _ in 0..row {
        start = source[start..].find('\n').map(|p| start + p + 1)?;
    }
    Some(start)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_newly_typed_opener_starts_a_draft() {
        assert!(typed_opener("``", "```", "`", false).is_some());
        assert!(typed_opener("", "~~~go", "~~~go", false).is_some());
        assert!(typed_opener("```go", "```go rust", " rust", false).is_none());
        assert!(typed_opener("", "```go", "```go", true).is_none());
        assert!(typed_opener("", "```go\nafter", "```go\nafter", false).is_none());
    }

    #[test]
    fn draft_masking_changes_only_the_opener_line() {
        let source = "intro\n```go\n# heading\n```js\nbody\n```\n";
        let masked = masked_source(source, 1).unwrap();
        assert_eq!(masked.len(), source.len());
        assert_eq!(masked, "intro\nxxxxx\n# heading\n```js\nbody\n```\n");
        assert_eq!(source, "intro\n```go\n# heading\n```js\nbody\n```\n");
    }

    #[test]
    fn return_commits_the_matching_pair_into_an_empty_body() {
        let before = "before\n```go\nafter\n";
        let commit = commit_edit(before, 1).unwrap();
        assert_eq!(commit.replacement, "\n\n```");
        let mut after = before.to_owned();
        after.replace_range(commit.range.clone(), &commit.replacement);
        assert_eq!(after, "before\n```go\n\n```\nafter\n");
        assert_eq!(&after[commit.caret..commit.caret + 1], "\n");
    }

    #[test]
    fn tilde_and_crlf_commit_preserve_their_syntax() {
        let before = "````go\r\nafter";
        let commit = commit_edit(before, 0).unwrap();
        assert_eq!(commit.range, 7..7);
        let mut after = before.to_owned();
        after.replace_range(commit.range, &commit.replacement);
        assert_eq!(after, "````go\r\n\r\n````\r\nafter");
        let before = "~~~rust\r\n";
        let commit = commit_edit(before, 0).unwrap();
        assert_eq!(commit.replacement, "\n\r\n~~~\r");
    }
}
