// Derived from zorite-editor 0.11.7 (MIT); see THIRD_PARTY_NOTICES.
//! Markdown list marker parsing shared by the Native editing paths.

/// The source edit for Enter on a Markdown list item.
pub(crate) enum ListNewline {
    Continue(String),
    /// Remove the empty marker and indentation after any quote prefix.
    Exit {
        keep: usize,
    },
}

/// Continue the item marker, preserving quoting, indentation and delimiter.
/// The caller first checks the caret is on a list item, outside literal code.
pub(crate) fn list_newline(line: &str, caret: usize) -> Option<ListNewline> {
    let mut quoted = 0;
    while let Some(rest) = line.as_bytes().get(quoted..) {
        let spaces = rest
            .iter()
            .take(3)
            .take_while(|byte| **byte == b' ')
            .count();
        if rest.get(spaces) != Some(&b'>') {
            break;
        }
        quoted += spaces + 1 + usize::from(matches!(rest.get(spaces + 1), Some(b' ' | b'\t')));
    }
    let (quote, line) = line.split_at(quoted);
    let (prefix, indent, ordered, number) = list_prefix(line)?;
    let task = task_prefix(line);
    let body = task.map_or(prefix, |(offset, ..)| offset);
    if line[body..].trim().is_empty() {
        return Some(ListNewline::Exit { keep: quoted });
    }
    if caret < quoted + body {
        return None;
    }
    let marker = if ordered {
        format!(
            "{}{}",
            number.checked_add(1)?,
            char::from(line.as_bytes()[prefix - 2])
        )
    } else {
        char::from(line.as_bytes()[indent]).to_string()
    };
    let task = if task.is_some() { "[ ] " } else { "" };
    Some(ListNewline::Continue(format!(
        "\n{quote}{}{marker} {task}",
        &line[..indent]
    )))
}

/// If `line` is a list item, return `(prefix_len, indent, ordered, number)`.
/// `prefix_len` is the byte length of the leading whitespace plus the marker
/// (a bullet `-`/`*`/`+`, or digits then `.`/`)`) plus one space; `indent` is the
/// leading-whitespace length (nesting depth); `ordered`/`number` describe an
/// ordered item. The editor hides this prefix and paints a bullet/number,
/// revealing the raw prefix on caret.
pub(crate) fn list_prefix(line: &str) -> Option<(usize, usize, bool, u32)> {
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() && (b[i] == b' ' || b[i] == b'\t') {
        i += 1;
    }
    let indent = i;
    // Unordered: `-`/`*`/`+` then a space.
    if i < b.len()
        && matches!(b[i], b'-' | b'*' | b'+')
        && matches!(b.get(i + 1), Some(b' ' | b'\t'))
    {
        return Some((i + 2, indent, false, 0));
    }
    // Ordered: one or more digits, then `.` or `)`, then a space.
    let ds = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    if i > ds && matches!(b.get(i), Some(b'.' | b')')) && matches!(b.get(i + 1), Some(b' ' | b'\t'))
    {
        let num = line[ds..i].parse::<u32>().unwrap_or(1);
        return Some((i + 2, indent, true, num));
    }
    None
}

/// If `line` is a task-list item, return `(body_offset, indent, checked)`.
fn task_prefix(line: &str) -> Option<(usize, usize, bool)> {
    let (list_len, indent, ..) = list_prefix(line)?;
    let rest = &line.as_bytes()[list_len..];
    if rest.len() >= 4
        && rest[0] == b'['
        && rest[2] == b']'
        && rest[3] == b' '
        && matches!(rest[1], b' ' | b'x' | b'X')
    {
        return Some((list_len + 4, indent, matches!(rest[1], b'x' | b'X')));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    // Migrated from the deleted vendored editor's `markdown_syntax` tests,
    // minus the parts that depended on that editor's hidden-run state.
    #[test]
    fn list_prefix_detection() {
        assert_eq!(list_prefix("- item"), Some((2, 0, false, 0)));
        assert_eq!(list_prefix("* item"), Some((2, 0, false, 0)));
        assert_eq!(list_prefix("+ item"), Some((2, 0, false, 0)));
        assert_eq!(list_prefix("  - nested"), Some((4, 2, false, 0)));
        assert_eq!(list_prefix("3. third"), Some((3, 0, true, 3)));
        assert_eq!(list_prefix("  10) tenth"), Some((6, 2, true, 10)));
        // Not lists: italic, a bare dash, indented prose.
        assert_eq!(list_prefix("*italic*"), None);
        assert_eq!(list_prefix("-no space"), None);
        assert_eq!(list_prefix("  just indented"), None);
    }

    #[test]
    fn task_prefix_detection() {
        assert_eq!(task_prefix("- [ ] todo"), Some((6, 0, false)));
        assert_eq!(task_prefix("- [x] done"), Some((6, 0, true)));
        assert_eq!(task_prefix("- [X] done"), Some((6, 0, true)));
        assert_eq!(task_prefix("  - [ ] nested"), Some((8, 2, false)));
        // A plain list item is not a task.
        assert_eq!(task_prefix("- item"), None);
    }
}
