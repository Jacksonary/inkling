//! Shaping limits and exact task-marker edits for the Native Rich surface.

use std::ops::Range;

/// Native Rich shapes one logical line in bounded time. Source has no such
/// cap: it paints and edits the exact line. A document with any line above this
/// byte count must stay in Source, otherwise the Native surface would shape
/// only the prefix while the caret could still move into the hidden tail.
pub(crate) const SHAPE_LINE_LIMIT: usize = 16 * 1024;

/// Why the editor pinned a document to Source instead of honoring a Rich
/// request. Exposed so the application can show one notice; it is not
/// presentation state inside the editor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SourceForceReason {
    /// One logical line exceeds the Native shaping cap. Source can display and
    /// edit the exact line, while Native Rich would silently hide its tail.
    OverlongLine,
}

/// True when any line in `source` exceeds the Native shaping cap.
///
/// This mirrors the exact line model: only `\n` terminates a line, so a
/// retained `\r` counts toward the same bytes Native Rich would shape.
#[cfg(test)]
pub(crate) fn overlong_line(source: &str) -> bool {
    overlong_lines(source.split('\n'))
}

/// Allocation-free form for callers that already retain individual lines.
#[cfg(test)]
pub(crate) fn overlong_lines<'a>(lines: impl IntoIterator<Item = &'a str>) -> bool {
    lines.into_iter().any(|line| line.len() > SHAPE_LINE_LIMIT)
}

/// Exact edit for toggling a GFM task marker on one source line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TaskToggle {
    /// The complete `[ ]`, `[x]`, or `[X]` marker, for click hit testing.
    pub(crate) marker_range: Range<usize>,
    /// The single state byte inside `[ ]`, `[x]`, or `[X]`.
    pub(crate) range: Range<usize>,
    /// `"x"` for unchecked to checked, or `" "` for the reverse.
    pub(crate) replacement: &'static str,
    pub(crate) checked_after: bool,
}

/// Return the one-byte task-state edit for the line beginning at `line_start`.
///
/// The caller applies this through the shared exact source transaction stack,
/// so one click is one undo unit. Block quote prefixes, indentation, unordered
/// markers, and ordered markers are recognized. Every byte outside
/// [`TaskToggle::range`] is left untouched.
#[cfg(test)]
pub(crate) fn toggle_task_marker_at(source: &str, line_start: usize) -> Option<TaskToggle> {
    if line_start > source.len()
        || !source.is_char_boundary(line_start)
        || (line_start > 0 && source.as_bytes()[line_start - 1] != b'\n')
    {
        return None;
    }
    let tail = &source[line_start..];
    let line_end = tail
        .find('\n')
        .map(|offset| line_start + offset)
        .unwrap_or(source.len());
    let line = &source[line_start..line_end];
    toggle_task_marker_in_line(line, line_start)
}

/// Same exact edit as [`toggle_task_marker_at`], for callers that already have
/// one exact [`LineDoc`] line and its absolute byte start. This avoids cloning
/// the document from a click handler.
pub(crate) fn toggle_task_marker_in_line(line: &str, line_start: usize) -> Option<TaskToggle> {
    let state_offset = task_marker_offset(line)?;
    let checked = matches!(line.as_bytes()[state_offset], b'x' | b'X');
    let marker_start = line_start + state_offset - 1;
    Some(TaskToggle {
        marker_range: marker_start..marker_start + 3,
        range: line_start + state_offset..line_start + state_offset + 1,
        replacement: if checked { " " } else { "x" },
        checked_after: !checked,
    })
}

/// Byte offset of the state character inside a task marker, relative to `line`.
fn task_marker_offset(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut offset = 0;
    skip_spaces(bytes, &mut offset);

    // Nested block quotes may precede a list marker.
    loop {
        if bytes.get(offset) != Some(&b'>') {
            break;
        }
        offset += 1;
        skip_spaces(bytes, &mut offset);
    }

    match bytes.get(offset).copied()? {
        b'-' | b'*' | b'+' => offset += 1,
        b'0'..=b'9' => {
            while matches!(bytes.get(offset), Some(b'0'..=b'9')) {
                offset += 1;
            }
            if !matches!(bytes.get(offset), Some(b'.' | b')')) {
                return None;
            }
            offset += 1;
        }
        _ => return None,
    }
    if !matches!(bytes.get(offset), Some(b' ' | b'\t')) {
        return None;
    }
    skip_spaces(bytes, &mut offset);

    if bytes.get(offset) == Some(&b'[')
        && bytes.get(offset + 2) == Some(&b']')
        && matches!(bytes.get(offset + 1), Some(b' ' | b'x' | b'X'))
    {
        Some(offset + 1)
    } else {
        None
    }
}

fn skip_spaces(bytes: &[u8], offset: &mut usize) {
    while matches!(bytes.get(*offset), Some(b' ' | b'\t')) {
        *offset += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(source: &str, toggle: &TaskToggle) -> String {
        let mut edited = source.to_owned();
        edited.replace_range(toggle.range.clone(), toggle.replacement);
        edited
    }

    #[test]
    fn overlong_line_uses_the_native_shaping_cap() {
        let at_limit = "x".repeat(SHAPE_LINE_LIMIT);
        let over_limit = "x".repeat(SHAPE_LINE_LIMIT + 1);
        assert!(!overlong_line(&at_limit));
        assert!(overlong_line(&over_limit));
        assert!(!overlong_line(&format!("short\n{at_limit}\nshort")));
        assert!(overlong_line(&format!("short\n{over_limit}\nshort")));
        // Only `\n` terminates a line, so a retained CR counts like it does in
        // the exact line model Native Rich shapes.
        assert!(!overlong_line(&format!(
            "{}\r\nnext",
            "x".repeat(SHAPE_LINE_LIMIT - 1)
        )));
        assert!(overlong_line(&format!(
            "{}\r\nnext",
            "x".repeat(SHAPE_LINE_LIMIT)
        )));
    }

    #[test]
    fn task_toggle_is_one_exact_state_byte() {
        let source = "开头\r\n> - [ ] 检查中文 👩‍💻\r\n- [x] 已完成\r\n1. [X] 有序\r\n末尾";
        let first_line_start = source.find("> -").unwrap();
        let unchecked = toggle_task_marker_at(source, first_line_start).unwrap();
        assert_eq!(
            unchecked.marker_range,
            first_line_start + 4..first_line_start + 7
        );
        assert_eq!(unchecked.range, first_line_start + 5..first_line_start + 6);
        assert_eq!(unchecked.replacement, "x");
        assert!(unchecked.checked_after);
        let once = apply(source, &unchecked);
        assert_eq!(
            once,
            "开头\r\n> - [x] 检查中文 👩‍💻\r\n- [x] 已完成\r\n1. [X] 有序\r\n末尾"
        );

        let checked_line_start = source.find("- [x]").unwrap();
        let checked = toggle_task_marker_at(source, checked_line_start).unwrap();
        assert_eq!(checked.replacement, " ");
        assert!(!checked.checked_after);
        assert_eq!(
            apply(source, &checked),
            "开头\r\n> - [ ] 检查中文 👩‍💻\r\n- [ ] 已完成\r\n1. [X] 有序\r\n末尾"
        );

        let ordered_line_start = source.find("1. [X]").unwrap();
        let ordered = toggle_task_marker_at(source, ordered_line_start).unwrap();
        assert_eq!(ordered.replacement, " ");
        assert_eq!(
            apply(source, &ordered),
            "开头\r\n> - [ ] 检查中文 👩‍💻\r\n- [x] 已完成\r\n1. [ ] 有序\r\n末尾"
        );
    }

    #[test]
    fn task_toggle_rejects_non_line_starts_and_plain_markers() {
        let source = "- [ ] task\n普通 [ ] 文本\n- [] malformed";
        assert!(toggle_task_marker_at(source, 2).is_none());
        let plain = source.find("普通").unwrap();
        assert!(toggle_task_marker_at(source, plain).is_none());
        let malformed = source.find("- []").unwrap();
        assert!(toggle_task_marker_at(source, malformed).is_none());
    }
}
