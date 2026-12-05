//! Bounded Rich surface selection and exact task-marker edits.
//!
//! Zorite is the preferred rich implementation for small, ordinary notes. Its
//! whole-document layout cost grows with rows and every interaction, so longer
//! prose and documents with enough structure switch to a virtualized native
//! surface even while they remain below the retained-copy caps.
//!
//! [`profile_source`] is a read-only, single pass over a capped source string.
//! Call it when a document is loaded or when Rich is entered, then retain the
//! resulting [`RichProfile`]. In live Zorite edits, rescan only when a change
//! can affect the structural counts. Capacity uses existing source counts.

use std::ops::Range;

/// Zorite retains a full normalized copy up to this size.
pub(crate) const RICH_BYTE_LIMIT: usize = 256 * 1024;
/// Zorite lays out its complete logical row range at this point.
pub(crate) const RICH_LINE_LIMIT: usize = 1_500;
/// Zorite remains interactive at the 33 ms typing budget up to roughly this
/// size on representative prose. Larger notes use the virtualized surface
/// before whole-document layout becomes the dominant interaction cost.
///
/// A release harness curve on this machine measured prose typing p95 at
/// 23.6 ms for 32.1 KiB, 38.4 ms for 40.1 KiB, and 125.7 ms for the 80,250-byte
/// / 1,001-line fixture when forced through Zorite. Native measured 0.35 ms on
/// that last fixture. This boundary therefore stays below the first observed
/// 33 ms crossing while retaining Zorite for genuinely small notes.
pub(crate) const ZORITE_EAGER_BYTE_LIMIT: usize = 32 * 1024;
/// A single note with this many table rows is table-heavy in practice.
pub(crate) const TABLE_ROW_LIMIT: usize = 96;
/// Density is evaluated only after this many table rows.
pub(crate) const DENSE_TABLE_MIN_ROWS: usize = 32;
/// Table rows as a percentage of all source lines.
pub(crate) const DENSE_TABLE_PERCENT: usize = 40;
/// Structured-row pressure starts at this many source lines.
pub(crate) const STRUCTURED_LINE_MIN: usize = 600;
/// Table plus task rows that make a long note structured rather than prose.
pub(crate) const STRUCTURED_ROW_MIN: usize = 160;
/// Mermaid, math and image blocks are weighted into one bounded budget.
pub(crate) const RICH_MEDIA_COST_LIMIT: usize = 18;

const MERMAID_COST: usize = 6;
const MATH_COST: usize = 3;
const IMAGE_COST: usize = 2;

/// The preferred implementation for [`super::Mode::Rich`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SurfacePreference {
    Zorite,
    Native,
}

/// Why the native virtualized surface was selected. Exposed for diagnostics and
/// deterministic tests; it is not presentation state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NativeReason {
    ByteLimit,
    LineLimit,
    TableRows,
    MathInContainer,
    InlineImages,
    DocumentMarkup,
    CrosslineInlineMarkup,
    TableDensity,
    StructuredRows,
    RichMedia,
    BytePressure,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RichDecision {
    pub(crate) surface: SurfacePreference,
    pub(crate) native_reason: Option<NativeReason>,
}

/// Cheap structural facts gathered once per load or Rich entry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RichProfile {
    pub(crate) bytes: usize,
    pub(crate) lines: usize,
    pub(crate) table_blocks: usize,
    /// Includes table header and data rows, excluding the delimiter row.
    pub(crate) table_rows: usize,
    pub(crate) task_rows: usize,
    pub(crate) mermaid_blocks: usize,
    pub(crate) math_blocks: usize,
    pub(crate) image_blocks: usize,
    pub(crate) code_blocks: usize,
}

impl RichProfile {
    pub(crate) fn structured_rows(self) -> usize {
        self.table_rows.saturating_add(self.task_rows)
    }

    pub(crate) fn rich_media_cost(self) -> usize {
        self.mermaid_blocks
            .saturating_mul(MERMAID_COST)
            .saturating_add(self.math_blocks.saturating_mul(MATH_COST))
            .saturating_add(self.image_blocks.saturating_mul(IMAGE_COST))
    }

    pub(crate) fn table_density_percent(self) -> usize {
        if self.lines == 0 {
            0
        } else {
            self.table_rows.saturating_mul(100) / self.lines
        }
    }
}

/// Decide which Rich implementation should receive a newly loaded note.
pub(crate) fn decide(profile: RichProfile) -> RichDecision {
    let native = |native_reason| RichDecision {
        surface: SurfacePreference::Native,
        native_reason: Some(native_reason),
    };

    let capacity = live_capacity_reason(profile.bytes, profile.lines);
    if let Some(reason @ (NativeReason::ByteLimit | NativeReason::LineLimit)) = capacity {
        return native(reason);
    }
    if profile.table_rows >= TABLE_ROW_LIMIT {
        return native(NativeReason::TableRows);
    }
    if profile.table_rows >= DENSE_TABLE_MIN_ROWS
        && profile.table_density_percent() >= DENSE_TABLE_PERCENT
    {
        return native(NativeReason::TableDensity);
    }
    if profile.lines >= STRUCTURED_LINE_MIN && profile.structured_rows() >= STRUCTURED_ROW_MIN {
        return native(NativeReason::StructuredRows);
    }
    if profile.rich_media_cost() >= RICH_MEDIA_COST_LIMIT {
        return native(NativeReason::RichMedia);
    }
    if let Some(reason) = capacity {
        return native(reason);
    }
    RichDecision {
        surface: SurfacePreference::Zorite,
        native_reason: None,
    }
}

/// Capacity ceilings a live Zorite document must still honor after an edit.
/// The caller already has these counts; there is no need to scan the note.
pub(crate) fn live_capacity_reason(bytes: usize, lines: usize) -> Option<NativeReason> {
    if bytes > RICH_BYTE_LIMIT {
        Some(NativeReason::ByteLimit)
    } else if lines > RICH_LINE_LIMIT {
        Some(NativeReason::LineLimit)
    } else if bytes > ZORITE_EAGER_BYTE_LIMIT {
        Some(NativeReason::BytePressure)
    } else {
        None
    }
}

/// These are the only line-local tokens read by the structural profile.
/// When neither version of a line contains one and its blankness is
/// unchanged, a same-line edit only affects the byte count.
pub(crate) fn may_change_single_line_profile(
    before: &str,
    after: &str,
    lf_terminated: bool,
) -> bool {
    super::is_commonmark_blank_text(before, lf_terminated)
        != super::is_commonmark_blank_text(after, lf_terminated)
        || before.contains(['|', '!', '$', '`', '~', '['])
        || after.contains(['|', '!', '$', '`', '~', '['])
}

/// Scan exact Markdown once and return bounded structural facts.
///
/// This intentionally recognizes only constructs that affect Zorite's layout
/// pressure. It never normalizes, rewrites, or retains Markdown text. Documents
/// beyond either retained-copy cap short-circuit before their lines are walked.
pub(crate) fn profile_source(source: &str) -> RichProfile {
    let bytes = source.len();
    if bytes > RICH_BYTE_LIMIT {
        return RichProfile {
            bytes,
            ..RichProfile::default()
        };
    }
    let lines = source.bytes().filter(|byte| *byte == b'\n').count() + 1;
    let mut profile = RichProfile {
        bytes,
        lines,
        ..RichProfile::default()
    };
    if lines > RICH_LINE_LIMIT {
        return profile;
    }

    let mut fence: Option<(u8, usize)> = None;
    let mut math_open = false;
    let mut table_open = false;
    let mut previous_nonblank: Option<&str> = None;

    for (index, raw) in source.split('\n').enumerate() {
        let lf_terminated = index + 1 < lines;
        let line = if lf_terminated {
            raw.strip_suffix('\r').unwrap_or(raw)
        } else {
            raw
        };
        let trimmed = line.trim_start();

        if let Some((fence_byte, fence_len)) = fence {
            if is_fence_close(trimmed, fence_byte, fence_len) {
                fence = None;
            }
            continue;
        }
        if let Some((fence_byte, fence_len, info)) = fence_open(trimmed) {
            fence = Some((fence_byte, fence_len));
            table_open = false;
            let is_mermaid = info
                .split_ascii_whitespace()
                .next()
                .is_some_and(|word| word.eq_ignore_ascii_case("mermaid"));
            if is_mermaid {
                profile.mermaid_blocks += 1;
            } else {
                profile.code_blocks += 1;
            }
            continue;
        }

        if super::is_commonmark_blank_text(raw, lf_terminated) {
            table_open = false;
            previous_nonblank = None;
            continue;
        }

        if math_open {
            if trimmed == "$$" {
                math_open = false;
            }
            continue;
        }
        if trimmed == "$$" {
            math_open = true;
            profile.math_blocks += 1;
            table_open = false;
            previous_nonblank = None;
            continue;
        }

        if is_table_delimiter_line(line)
            && previous_nonblank.is_some_and(|previous| has_unescaped_pipe(previous))
        {
            profile.table_blocks += 1;
            // The preceding header row belongs to this table. The delimiter
            // itself is markup and does not add visual table rows.
            profile.table_rows += 1;
            table_open = true;
            previous_nonblank = Some(line);
            continue;
        }
        if table_open {
            if has_unescaped_pipe(line) {
                profile.table_rows += 1;
                previous_nonblank = Some(line);
                continue;
            }
            table_open = false;
        }

        if is_standalone_image(trimmed) {
            profile.image_blocks += 1;
        }
        if task_marker_offset(line).is_some() {
            profile.task_rows += 1;
        }
        previous_nonblank = Some(line);
    }

    profile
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

fn fence_open(trimmed: &str) -> Option<(u8, usize, &str)> {
    let bytes = trimmed.as_bytes();
    let fence_byte = match bytes.first().copied()? {
        b'`' | b'~' => bytes[0],
        _ => return None,
    };
    let fence_len = bytes.iter().take_while(|byte| **byte == fence_byte).count();
    if fence_len < 3 {
        return None;
    }
    Some((fence_byte, fence_len, trimmed[fence_len..].trim()))
}

fn is_fence_close(trimmed: &str, fence_byte: u8, fence_len: usize) -> bool {
    let bytes = trimmed.as_bytes();
    let run = bytes.iter().take_while(|byte| **byte == fence_byte).count();
    run >= fence_len && trimmed[run..].trim().is_empty()
}

fn has_unescaped_pipe(line: &str) -> bool {
    let mut escaped = false;
    for byte in line.bytes() {
        if escaped {
            escaped = false;
        } else if byte == b'\\' {
            escaped = true;
        } else if byte == b'|' {
            return true;
        }
    }
    false
}

fn is_table_delimiter_line(line: &str) -> bool {
    let trimmed = line.trim();
    if !trimmed.contains('|') {
        return false;
    }
    let mut cells = 0;
    for cell in trimmed.split('|') {
        let cell = cell.trim();
        if cell.is_empty() && (trimmed.starts_with('|') || trimmed.ends_with('|')) {
            continue;
        }
        let cell = cell.strip_prefix(':').unwrap_or(cell);
        let cell = cell.strip_suffix(':').unwrap_or(cell);
        if cell.is_empty() || !cell.bytes().all(|byte| byte == b'-') {
            return false;
        }
        cells += 1;
    }
    cells > 0
}

fn is_standalone_image(trimmed: &str) -> bool {
    trimmed.starts_with("![") && trimmed.contains("](") && trimmed.trim_end().ends_with(')')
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
    fn profile_blankness_is_commonmark_ascii_only() {
        assert!(!may_change_single_line_profile("", " ", true));
        assert!(!may_change_single_line_profile("", "\t", true));
        for content in ["\u{00a0}", "\u{3000}", "\u{000c}"] {
            assert!(
                may_change_single_line_profile("", content, true),
                "{content:?}"
            );
        }
        let mixed_tables = profile_source(
            "| A | B |\n| --- | --- |\n| 1 | 2 |\n\u{00a0}\n| C | D |\n| --- | --- |\n| 3 | 4 |\n",
        );
        assert_eq!(mixed_tables.table_blocks, 2);
    }

    #[test]
    fn simple_small_note_retains_zorite() {
        let source = "# 周会\n\n- [ ] 准备数据\n- [x] 发送邀请\n\n| 项目 | 状态 |\n| --- | --- |\n| 性能 | 进行中 |\n| 测试 | 待开始 |\n\n普通段落，保持 Zorite 的交互。\n";
        let profile = profile_source(source);
        let decision = decide(profile);
        assert_eq!(profile.table_blocks, 1);
        assert_eq!(profile.table_rows, 3);
        assert_eq!(profile.task_rows, 2);
        assert_eq!(decision.surface, SurfacePreference::Zorite);
        assert_eq!(decision.native_reason, None);
    }

    #[test]
    fn eager_zorite_byte_boundary_is_inclusive() {
        let at_limit = RichProfile {
            bytes: ZORITE_EAGER_BYTE_LIMIT,
            lines: 1,
            ..RichProfile::default()
        };
        assert_eq!(decide(at_limit).surface, SurfacePreference::Zorite);

        let over_limit = RichProfile {
            bytes: ZORITE_EAGER_BYTE_LIMIT + 1,
            ..at_limit
        };
        let decision = decide(over_limit);
        assert_eq!(decision.surface, SurfacePreference::Native);
        assert_eq!(decision.native_reason, Some(NativeReason::BytePressure));
    }

    #[test]
    fn qa_shaped_80_kib_tables_and_tasks_use_native() {
        let mut source = String::new();
        for section in 0..100 {
            source.push_str(&format!(
                "## 批次 {section}\n\n| 名称 | 数量 | 状态 | 备注 |\n| --- | --- | --- | --- |\n"
            ));
            for row in 0..7 {
                source.push_str(&format!(
                    "| 项目 {section}-{row} | {} | 待办 | 表格压力样本，含足够长的中英文 mixed description 1234567890 |\n",
                    row + 1
                ));
            }
            source.push_str("- [ ] 检查表格\n- [x] 记录结果\n\n");
        }
        let profile = profile_source(&source);
        let decision = decide(profile);
        assert!(
            (70_000..=100_000).contains(&source.len()),
            "{} bytes",
            source.len()
        );
        assert!(profile.lines <= RICH_LINE_LIMIT);
        assert_eq!(profile.table_blocks, 100);
        assert_eq!(profile.table_rows, 800);
        assert_eq!(profile.task_rows, 200);
        assert_eq!(decision.surface, SurfacePreference::Native);
        assert_eq!(decision.native_reason, Some(NativeReason::TableRows));
    }

    #[test]
    fn dense_tables_below_the_single_table_limit_use_native() {
        let mut source = String::from("| 项目 | 值 |\n| --- | --- |\n");
        for row in 0..40 {
            source.push_str(&format!("| row {row} | value |\n"));
        }
        source.push_str("\n短说明。\n");
        let profile = profile_source(&source);
        let decision = decide(profile);
        assert_eq!(profile.table_rows, 41);
        assert!(profile.table_density_percent() >= DENSE_TABLE_PERCENT);
        assert_eq!(decision.surface, SurfacePreference::Native);
        assert_eq!(decision.native_reason, Some(NativeReason::TableDensity));
    }

    #[test]
    fn total_structured_rows_use_native() {
        let mut source = String::new();
        for row in 0..650 {
            source.push_str(if row % 2 == 0 {
                "- [ ] 待办\n"
            } else {
                "- [x] 已完成\n"
            });
        }
        let profile = profile_source(&source);
        let decision = decide(profile);
        assert_eq!(profile.task_rows, 650);
        assert_eq!(decision.surface, SurfacePreference::Native);
        assert_eq!(decision.native_reason, Some(NativeReason::StructuredRows));
    }

    #[test]
    fn medium_prose_uses_native_before_zorite_interaction_degrades() {
        let paragraph = "普通正文与 English words，含 **粗体** 和 `code`。".repeat(8);
        let mut source = String::new();
        while source.len() <= ZORITE_EAGER_BYTE_LIMIT {
            source.push_str("## 小节\n\n");
            source.push_str(&paragraph);
            source.push_str("\n\n");
        }
        let profile = profile_source(&source);
        let decision = decide(profile);
        assert!(profile.bytes > ZORITE_EAGER_BYTE_LIMIT);
        assert!(profile.bytes < RICH_BYTE_LIMIT);
        assert!(profile.lines < RICH_LINE_LIMIT);
        assert_eq!(profile.table_rows, 0);
        assert_eq!(decision.surface, SurfacePreference::Native);
        assert_eq!(decision.native_reason, Some(NativeReason::BytePressure));
    }

    #[test]
    fn rich_media_cost_uses_native() {
        let mut source = String::new();
        for graph in 0..3 {
            source.push_str(&format!("```mermaid\ngraph TD\n  A{graph} --> B\n```\n\n"));
        }
        let profile = profile_source(&source);
        let decision = decide(profile);
        assert_eq!(profile.mermaid_blocks, 3);
        assert_eq!(profile.rich_media_cost(), RICH_MEDIA_COST_LIMIT);
        assert_eq!(decision.surface, SurfacePreference::Native);
        assert_eq!(decision.native_reason, Some(NativeReason::RichMedia));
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

    #[test]
    fn fences_and_math_are_not_counted_as_tables_or_tasks() {
        let source =
            "```md\n| fake | table |\n| --- | --- |\n- [ ] fake task\n```\n\n$$\n| math |\n$$\n";
        let profile = profile_source(source);
        assert_eq!(profile.table_blocks, 0);
        assert_eq!(profile.table_rows, 0);
        assert_eq!(profile.task_rows, 0);
        assert_eq!(profile.code_blocks, 1);
        assert_eq!(profile.math_blocks, 1);
        assert_eq!(decide(profile).surface, SurfacePreference::Zorite);
    }
}
