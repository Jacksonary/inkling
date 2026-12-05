//! Session-only code-fence entry state for the native Rich surface.
//!
//! CommonMark treats an unterminated fence as code through the end of the
//! document. That is correct for an installed source string, but it is the
//! wrong transient view while somebody has just typed an opener in Rich: the
//! newly typed line would visually capture every following block. The editor
//! therefore remembers the marker anchor for the current draft, masks only
//! that line while building the display index, and commits a closed pair when
//! Return is pressed. The source text itself is never rewritten before then.

use std::ops::Range;

pub(crate) const MIN_FENCE_LEN: usize = 3;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FenceOpener {
    pub marker: u8,
    pub length: usize,
    pub info: String,
    pub language: String,
    /// Byte columns of the marker run in the source line.
    pub marker_start: usize,
    pub marker_end: usize,
}

impl FenceOpener {
    pub(crate) fn closing_line(&self) -> String {
        (self.marker as char).to_string().repeat(self.length)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FenceDraft {
    /// Byte offset of the first marker byte. It survives edits elsewhere in
    /// the source and is validated against the current line before use.
    pub anchor: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FenceCommit {
    pub range: Range<usize>,
    pub replacement: String,
    /// The start of the empty code line between the two fences.
    pub caret: usize,
}

/// Parse a top-level fenced-code opener. Up to three leading spaces are
/// accepted, matching CommonMark. A backtick opener's info string may not
/// contain another backtick; a tilde opener has no such restriction.
pub(crate) fn parse_opener(line: &str) -> Option<FenceOpener> {
    let content = line.strip_suffix('\r').unwrap_or(line);
    let indent = content.bytes().take_while(|byte| *byte == b' ').count();
    if indent > 3 {
        return None;
    }
    let rest = &content[indent..];
    let marker = *rest.as_bytes().first()?;
    if marker != b'`' && marker != b'~' {
        return None;
    }
    let length = rest.bytes().take_while(|byte| *byte == marker).count();
    if length < MIN_FENCE_LEN {
        return None;
    }
    let info = &rest[length..];
    if marker == b'`' && info.contains('`') {
        return None;
    }
    let info = info.trim().to_owned();
    let language = info
        .split_ascii_whitespace()
        .next()
        .unwrap_or("")
        .to_owned();
    Some(FenceOpener {
        marker,
        length,
        info,
        language,
        marker_start: indent,
        marker_end: indent + length,
    })
}

/// Whether `line` can close a fence opened with `marker` and `length`.
#[cfg(test)]
pub(crate) fn is_closing_line(line: &str, marker: u8, length: usize) -> bool {
    let content = line.strip_suffix('\r').unwrap_or(line);
    let indent = content.bytes().take_while(|byte| *byte == b' ').count();
    if indent > 3 {
        return false;
    }
    let rest = &content[indent..];
    let close_len = rest.bytes().take_while(|byte| *byte == marker).count();
    close_len >= length
        && rest[close_len..]
            .bytes()
            .all(|byte| byte == b' ' || byte == b'\t')
}

/// Return the exact Return edit for a draft opener at `line_start`.
///
/// The replacement starts at the end of the existing line, so a following
/// line keeps its original line ending and is never consumed by the new fence.
/// The closing fence uses the opener's own marker and run length.
pub(crate) fn commit_edit(source: &str, line_start: usize) -> Option<FenceCommit> {
    if line_start > source.len() {
        return None;
    }
    let content_end = source[line_start..]
        .find('\n')
        .map(|offset| line_start + offset)
        .unwrap_or(source.len());
    let line = &source[line_start..content_end];
    let opener = parse_opener(line)?;
    let line_break = if line.ends_with('\r') { "\r\n" } else { "\n" };
    let closer_cr = if line.ends_with('\r') && content_end < source.len() {
        "\r"
    } else {
        ""
    };
    let replacement = format!("\n{line_break}{}{closer_cr}", opener.closing_line());
    let caret = content_end + 1;
    Some(FenceCommit {
        range: content_end..content_end,
        replacement,
        caret,
    })
}

/// A parser input in which the draft opener line is replaced by inert text of
/// the same byte length. Byte offsets and line starts are unchanged, so the
/// resulting block index still describes the exact note while downstream
/// blocks keep their real meaning. Replacing the whole line also keeps an
/// info string from being interpreted as math, an image or another block.
pub(crate) fn masked_source(source: &str, line: usize) -> Option<String> {
    mask_line(source, line, 'x')
}

pub(crate) fn masked_outline_source(source: &str, line: usize) -> Option<String> {
    // Leave no text that could become a Setext heading before a divider.
    mask_line(source, line, ' ')
}

fn mask_line(source: &str, line: usize, fill: char) -> Option<String> {
    let line_start = line_start(source, line)?;
    let content_end = source[line_start..]
        .find('\n')
        .map(|offset| line_start + offset)
        .unwrap_or(source.len());
    parse_opener(&source[line_start..content_end])?;
    let mut masked = String::with_capacity(source.len());
    masked.push_str(&source[..line_start]);
    for byte in source[line_start..content_end].bytes() {
        masked.push(if byte == b'\r' { '\r' } else { fill });
    }
    masked.push_str(&source[content_end..]);
    Some(masked)
}

/// Decide whether this typed edit starts a new draft. Existing code-block
/// ancestry always wins, so a fence-looking line being edited inside a real
/// fenced block stays ordinary code text.
pub(crate) fn new_typed_opener(
    old_line: &str,
    new_line: &str,
    inserted: &str,
    inside_existing_code: bool,
) -> Option<FenceOpener> {
    if inside_existing_code || inserted.is_empty() || inserted.contains('\n') {
        return None;
    }
    if parse_opener(old_line).is_some() {
        return None;
    }
    parse_opener(new_line)
}

/// Move a draft marker anchor across an edit that has already been applied to
/// the source. The caller re-parses the line afterwards; this function only
/// keeps the anchor near the edited bytes.
pub(crate) fn rebase_anchor(
    anchor: usize,
    edit: &Range<usize>,
    inserted_len: usize,
    new_source_len: usize,
) -> usize {
    let removed_len = edit.end.saturating_sub(edit.start);
    let delta = inserted_len as isize - removed_len as isize;
    let moved = if edit.end <= anchor {
        anchor.checked_add_signed(delta).unwrap_or(edit.start)
    } else if edit.start > anchor {
        anchor
    } else {
        edit.start
    };
    moved.min(new_source_len)
}

fn line_start(source: &str, line: usize) -> Option<usize> {
    if line == 0 {
        return Some(0);
    }
    let mut seen = 0;
    for (offset, byte) in source.bytes().enumerate() {
        if byte == b'\n' {
            seen += 1;
            if seen == line {
                return Some(offset + 1);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opener_accepts_backticks_tildes_language_and_minimum_length() {
        assert_eq!(parse_opener("```").unwrap().length, 3);
        assert_eq!(parse_opener("````go").unwrap().length, 4);
        assert_eq!(parse_opener("   ~~~ rust extra").unwrap().language, "rust");
        assert_eq!(parse_opener("~~~ rust `ok`").unwrap().language, "rust");
        assert_eq!(parse_opener("```js").unwrap().language, "js");
        assert!(parse_opener("``").is_none());
        assert!(parse_opener("~~~").is_some());
        assert!(parse_opener("    ```go").is_none());
        assert!(parse_opener("```go ```").is_none());
        assert!(parse_opener("text ```go").is_none());
    }

    #[test]
    fn closing_line_matches_marker_and_run_length() {
        assert!(is_closing_line("```", b'`', 3));
        assert!(is_closing_line("   ````\t", b'`', 3));
        assert!(!is_closing_line("``", b'`', 3));
        assert!(!is_closing_line("~~~", b'`', 3));
        assert!(!is_closing_line("``` js", b'`', 3));
        assert!(is_closing_line("~~~~", b'~', 3));
    }

    #[test]
    fn typed_opener_starts_only_outside_existing_code() {
        assert!(new_typed_opener("``", "```go", "`g", false).is_some());
        assert!(new_typed_opener("", "~~~go", "~~~go", false).is_some());
        assert!(new_typed_opener("", "```go", "```go", true).is_none());
        assert!(new_typed_opener("```go", "```go rust", " rust", false).is_none());
        assert!(new_typed_opener("", "```go", "```go\n", false).is_none());
    }

    #[test]
    fn commit_keeps_following_lines_and_places_caret_in_empty_body() {
        let source = "before\n```go\nafter\n```js\nstill\n```\nend";
        let line_start = source.find("```go").unwrap();
        let commit = commit_edit(source, line_start).unwrap();
        assert_eq!(commit.replacement, "\n\n```");
        assert_eq!(
            commit_edit("~~~go\nbody", 0).unwrap().replacement,
            "\n\n~~~"
        );

        let mut edited = source.to_owned();
        edited.replace_range(commit.range.clone(), &commit.replacement);
        assert_eq!(
            edited,
            "before\n```go\n\n```\nafter\n```js\nstill\n```\nend"
        );
        let caret_line_start = edited[..commit.caret].rfind('\n').map_or(0, |i| i + 1);
        assert_eq!(&edited[caret_line_start..commit.caret], "");
        assert_eq!(edited[commit.caret..].chars().next(), Some('\n'));
    }

    #[test]
    fn commit_preserves_crlf_and_marker_length() {
        let source = "````go\r\nbody";
        let commit = commit_edit(source, 0).unwrap();
        assert_eq!(commit.range, 7..7);
        let mut actual = source.to_owned();
        actual.replace_range(commit.range, &commit.replacement);
        assert_eq!(actual, "````go\r\n\r\n````\r\nbody");
        assert_eq!(commit.caret, 8);
    }

    #[test]
    fn masking_changes_parser_input_without_changing_offsets_or_source() {
        let source = "intro\n```go\nbody\n```\nafter\n";
        let masked = masked_source(source, 1).unwrap();
        assert_eq!(masked.len(), source.len());
        assert_eq!(masked, "intro\nxxxxx\nbody\n```\nafter\n");
        assert_eq!(source, "intro\n```go\nbody\n```\nafter\n");
        assert!(masked_source(source, 0).is_none());
        assert_eq!(
            masked_source("   ```go\nbody\n", 0).unwrap(),
            "xxxxxxxx\nbody\n",
            "masking must not turn one to three spaces of indent into a code block"
        );
    }

    #[test]
    fn anchor_rebases_before_and_survives_edits_after() {
        assert_eq!(rebase_anchor(10, &(0..2), 4, 20), 12);
        assert_eq!(rebase_anchor(10, &(10..10), 3, 20), 13);
        assert_eq!(rebase_anchor(10, &(12..13), 1, 20), 10);
        assert_eq!(rebase_anchor(10, &(9..11), 0, 20), 9);
    }
}
