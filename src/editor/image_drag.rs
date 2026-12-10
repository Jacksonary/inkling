// Derived from zorite-editor 0.11.7 (MIT); see THIRD_PARTY_NOTICES.
use gpui::{Pixels, Point};
use std::ops::Range;

/// Keep ordinary clicks separate from a move, even if the hand jitters.
pub fn passed_drag_threshold(start: Point<Pixels>, position: Point<Pixels>) -> bool {
    let delta = position - start;
    f32::from(delta.x).hypot(f32::from(delta.y)) >= 5.
}

pub struct ImageMove {
    pub range: Range<usize>,
    pub replacement: String,
    pub caret: usize,
}

/// Move exact source bytes, using one editor transaction for removal and insertion.
pub fn move_image_source(
    text: &str,
    source: Range<usize>,
    destination: usize,
    block_source: bool,
    block_destination: bool,
) -> Option<ImageMove> {
    if source.is_empty()
        || (source.start..=source.end).contains(&destination)
        || !text.is_char_boundary(destination)
    {
        return None;
    }
    let markup = text.get(source.clone())?;
    let source_starts_line = source.start == 0 || text.as_bytes()[source.start - 1] == b'\n';
    let (markup, removal_end) = if block_source && source_starts_line {
        let tail = &text[source.end..];
        if tail.starts_with("\r\n") {
            (markup, source.end + 2)
        } else if tail.starts_with('\n') {
            (markup.strip_suffix('\r').unwrap_or(markup), source.end + 1)
        } else {
            (markup, source.end)
        }
    } else {
        (markup.strip_suffix('\r').unwrap_or(markup), source.end)
    };
    if (source.start..=removal_end).contains(&destination) {
        return None;
    }
    let (range, prefix, suffix) = if destination < source.start {
        (
            destination..removal_end,
            &text[..destination],
            &text[destination..source.start],
        )
    } else {
        (
            source.start..destination,
            &text[..source.start],
            &text[destination..],
        )
    };
    let (before, after) = if destination < source.start {
        ("", suffix)
    } else {
        (&text[removal_end..destination], "")
    };
    let line_ending = if text
        .find('\n')
        .is_some_and(|first| text[..first].ends_with('\r'))
    {
        "\r\n"
    } else {
        "\n"
    };
    let mut replacement = String::with_capacity(range.len() + 4 * line_ending.len());
    replacement.push_str(before);
    if block_destination && !(prefix.is_empty() && before.is_empty()) {
        let existing = before
            .bytes()
            .rev()
            .chain(prefix.bytes().rev())
            .take_while(|byte| matches!(byte, b'\n' | b'\r'))
            .filter(|byte| *byte == b'\n')
            .take(2)
            .count();
        for _ in existing..2 {
            replacement.push_str(line_ending);
        }
    }
    replacement.push_str(markup);
    // Leave the caret at the image's edge.
    let caret = range.start + replacement.len();
    if block_destination && !(after.is_empty() && range.end == text.len()) {
        let existing = after
            .bytes()
            .chain(text[range.end..].bytes())
            .take_while(|byte| matches!(byte, b'\n' | b'\r'))
            .filter(|byte| *byte == b'\n')
            .take(2)
            .count();
        for _ in existing..2 {
            replacement.push_str(line_ending);
        }
    }
    replacement.push_str(after);
    (text.get(range.clone())? != replacement).then_some(ImageMove {
        range,
        replacement,
        caret,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moving_block_images_preserves_width_and_only_one_image() {
        let text = "上面\n![a](a.png){width=120}\n下面";
        let start = text.find("![").unwrap();
        let end = start + "![a](a.png){width=120}".len();
        let change = move_image_source(text, start..end, text.len(), true, true).unwrap();
        let mut result = text.to_owned();
        result.replace_range(change.range, &change.replacement);
        assert_eq!(result, "上面\n下面\n\n![a](a.png){width=120}");
        assert!(move_image_source(text, start..end, end + 1, true, true).is_none());
    }

    #[test]
    fn block_drop_keeps_crlf_and_stays_separate_from_prose_and_list_markers() {
        let text = "- ![a](a.png){width=120}\r\n- 留在列表\r\n\r\n正文";
        let start = text.find("![").unwrap();
        let end = text.find("\r\n").unwrap();
        let change = move_image_source(text, start..end, text.len(), true, true).unwrap();
        let mut result = text.to_owned();
        result.replace_range(change.range, &change.replacement);
        assert_eq!(
            result,
            "- \r\n- 留在列表\r\n\r\n正文\r\n\r\n![a](a.png){width=120}"
        );
    }

    #[test]
    fn moving_inline_image_keeps_the_surrounding_prose() {
        let text = "甲![a](a.png)乙丙";
        let start = "甲".len();
        let end = start + "![a](a.png)".len();
        let change = move_image_source(text, start..end, end + "乙".len(), false, false).unwrap();
        let mut result = text.to_owned();
        result.replace_range(change.range, &change.replacement);
        assert_eq!(result, "甲乙![a](a.png)丙");
    }
}
