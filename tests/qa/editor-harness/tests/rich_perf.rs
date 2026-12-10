//! Release acceptance and performance probes using offscreen GPUI windows.
//!
//! This file includes the production `src/editor.rs` directly so it exercises
//! the same GPUI surface and source model without touching
//! the application's data directory or opening a visible window.
//!
//! These probes assert exact text fidelity. Timings are synchronous offscreen
//! load/paint and keystroke/paint work inside one test process; they are not
//! hardware event-to-display or input-method latency. RSS fields are whole
//! process snapshots, not incremental document allocations.
//! `check-full-integration.py` enforces the product first-key, steady, and
//! structural newline p95 budgets; repeated demotions remain diagnostic
//! evidence. Structural edits must also prove the local-rebase root/parser
//! path on every sample, so a full-parse fallback fails even if it is fast.

use std::time::{Duration, Instant};

use gpui::{Entity, EntityInputHandler, Focusable, TestAppContext, VisualContext};
use inkling_qa_editor::editor::harness_observation::{EditorProof, ObservedBlockKind};
use inkling_qa_editor::editor::{
    Editor, FindOptions, InlineFormat, Mode, RichSurface, SelectDocStart, ViewportAnchor,
};

const RICH_100K_BUDGET_MS: f64 = 33.0;
const RICH_1M_BUDGET_MS: f64 = 50.0;
const SOURCE_10M_BUDGET: Duration = Duration::from_millis(80);
/// Repeat opens so the report carries a distribution instead of one warm load.
const OPEN_SAMPLES: usize = 3;
/// The 5 MiB normal-edit class keeps enough samples for a useful p95.
const NORMAL_EDIT_SAMPLES: usize = 48;
/// Rotate distinct isolated fixture headings to repeat the demotion cost.
const REPEATED_HEADING_DEMOTIONS: usize = 8;
/// Structural newlines exclude the first sample and retain candidate-r4's 48
/// measured samples. The 30/75/120 ms p50/p95/max ceilings are the stricter
/// r6-local contract; a 50 ms single ceiling must not reappear beside them.
/// Keep the inclusive `<=` comparisons next to the assertions in sync with
/// PERF_STRUCTURAL_EDIT_CEILINGS_MS in scripts/check-full-integration.py.
const STRUCTURAL_EDIT_SAMPLES: usize = 48;
const STRUCTURAL_EDIT_P50_BUDGET_MS: f64 = 30.0;
const STRUCTURAL_EDIT_P95_BUDGET_MS: f64 = 75.0;
const RICH_5M_TARGET_P50_MS: f64 = 10.0;
const RICH_5M_FIRST_KEY_BUDGET_MS: f64 = 50.0;
const RICH_5M_TARGET_P95_MS: f64 = 50.0;
/// Hard regression ceilings, separate from the product targets above. The
/// product targets are reported as GAP by `check-full-integration.py` so
/// shared-runner noise does not fail every run. These ceilings are deliberately
/// wide (local baseline is roughly 23 ms first_key and 3 ms edit p95) but
/// finite: a 10-100x regression must fail the harness instead of silently
/// passing as a GAP. Keep these in sync with PERF_REGRESSION_CEILINGS in
/// scripts/check-full-integration.py.
const RICH_5M_FIRST_KEY_CEILING_MS: f64 = 500.0;
const RICH_5M_EDIT_P95_CEILING_MS: f64 = 300.0;

fn draw(cx: &mut gpui::VisualTestContext) {
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
}

fn percentile(samples: &mut [Duration], percent: usize) -> Duration {
    assert!(!samples.is_empty(), "timing samples must not be empty");
    samples.sort_unstable();
    let rank = (samples.len() * percent).div_ceil(100).max(1);
    samples[rank - 1]
}

fn p95(samples: &mut [Duration]) -> Duration {
    percentile(samples, 95)
}

fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

struct TimingSummary {
    first: Duration,
    p50: Duration,
    p95: Duration,
    max: Duration,
    samples: usize,
}

fn summarize(mut samples: Vec<Duration>) -> TimingSummary {
    assert!(!samples.is_empty(), "timing samples must not be empty");
    let first = samples[0];
    let count = samples.len();
    let p50 = percentile(&mut samples, 50);
    let p95 = p95(&mut samples);
    let max = *samples.last().expect("timing samples must not be empty");
    TimingSummary {
        first,
        p50,
        p95,
        max,
        samples: count,
    }
}

/// Current RSS for the whole test process and the probe that supplied it. The
/// external `ps` / procfs reads are snapshots outside the timed regions. A
/// sandboxed `ps` is reported as unavailable instead of inventing a value.
fn process_rss() -> (Option<u64>, &'static str) {
    #[cfg(target_os = "linux")]
    {
        let kib = std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|status| {
                status
                    .lines()
                    .find_map(|line| line.strip_prefix("VmRSS:"))?
                    .split_whitespace()
                    .next()?
                    .parse::<u64>()
                    .ok()
            })
            .filter(|kib| *kib > 0);
        (kib, "procfs")
    }
    #[cfg(target_os = "macos")]
    {
        let pid = std::process::id().to_string();
        let kib = std::process::Command::new("/bin/ps")
            .args(["-o", "rss=", "-p", &pid])
            .output()
            .ok()
            .filter(|output| output.status.success())
            .and_then(|output| String::from_utf8(output.stdout).ok())
            .and_then(|text| text.trim().parse::<u64>().ok())
            .filter(|kib| *kib > 0);
        (kib, "ps")
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        (None, "unavailable")
    }
}

fn rss_fields() -> String {
    let (rss, source) = process_rss();
    match (rss, source) {
        (Some(kib), source) => format!(
            "rss_kib={kib} rss_scope=process rss_source={source} platform={}",
            std::env::consts::OS
        ),
        (None, _) => format!(
            "rss_kib=unavailable rss_scope=process rss_source=unavailable platform={}",
            std::env::consts::OS
        ),
    }
}

fn surface_name(surface: Option<RichSurface>) -> &'static str {
    match surface {
        Some(RichSurface::Native) => "native",
        None => "none",
    }
}

fn actual_surface(cx: &gpui::VisualTestContext, view: &Entity<Editor>) -> RichSurface {
    assert_eq!(
        view.read_with(cx, |ed, _| ed.rich_surface()),
        Some(RichSurface::Native)
    );
    RichSurface::Native
}

fn type_text_once(
    cx: &mut gpui::VisualTestContext,
    view: &Entity<Editor>,
    surface: RichSurface,
    text: &str,
) {
    let RichSurface::Native = surface;
    cx.update_window_entity(view, |ed, window, cx| {
        EntityInputHandler::replace_text_in_range(ed, None, text, window, cx);
    });
    draw(cx);
}

fn type_once(cx: &mut gpui::VisualTestContext, view: &Entity<Editor>, surface: RichSurface) {
    type_text_once(cx, view, surface, "字");
}

fn measure_typing(
    cx: &mut gpui::VisualTestContext,
    view: &Entity<Editor>,
    surface: RichSurface,
    sample_count: usize,
) -> TimingSummary {
    let mut samples = Vec::with_capacity(sample_count);
    for _ in 0..sample_count {
        let started = Instant::now();
        type_once(cx, view, surface);
        samples.push(started.elapsed());
    }
    summarize(samples)
}

/// CommonMark blankness for a line stored around an LF delimiter. A CR retained
/// by `LineDoc` belongs to CRLF, not the line content. NBSP and other Unicode
/// whitespace remain content, matching the editor's local-rebase proof.
fn commonmark_blank_line(line: &str, lf_terminated: bool) -> bool {
    let line = if lf_terminated {
        line.strip_suffix('\r').unwrap_or(line)
    } else {
        line
    };
    line.bytes().all(|byte| matches!(byte, b' ' | b'\t'))
}

/// Byte and UTF-16 offsets of top-level ATX headings isolated by the same
/// CommonMark blank-line rule the product uses. The representative fixture
/// repeats one equivalent section, so rotating these headings measures fresh
/// demotions without changing the workload. Each selected line's parsed kind is
/// checked again against the live editor before it is used.
fn isolated_atx_heading_starts(text: &str) -> Vec<(usize, usize)> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut starts = Vec::new();
    let mut byte = 0usize;
    let mut utf16 = 0usize;
    for (index, line) in lines.iter().enumerate() {
        let previous_blank = index == 0 || commonmark_blank_line(lines[index - 1], true);
        let next_blank = index + 1 == lines.len()
            || commonmark_blank_line(lines[index + 1], index + 2 < lines.len());
        if line.starts_with("## ") && previous_blank && next_blank {
            starts.push((byte, utf16));
        }
        byte += line.len() + 1;
        utf16 += line.encode_utf16().count() + 1;
    }
    starts
}

fn rotated_heading_starts(text: &str, count: usize) -> Vec<(usize, usize)> {
    let starts = isolated_atx_heading_starts(text);
    assert!(
        starts.len() > count,
        "the representative fixture must contain more than {count} isolated headings; got {}",
        starts.len()
    );
    // Skip the document-start heading: the standalone first-demotion sample
    // already covers it, and every later heading is structurally equivalent.
    let candidates = &starts[1..];
    let stride = (candidates.len() / count).max(1);
    (0..count)
        .map(|index| candidates[(index * stride).min(candidates.len() - 1)])
        .collect()
}

fn set_caret_utf16(cx: &mut gpui::VisualTestContext, view: &Entity<Editor>, offset: usize) {
    cx.update_window_entity(view, |ed, window, cx| {
        EntityInputHandler::set_selected_text_range(ed, offset..offset, window, cx);
    });
}

fn line_of_byte(text: &str, byte: usize) -> usize {
    text[..byte].bytes().filter(|byte| *byte == b'\n').count()
}

fn editor_proof(view: &Entity<Editor>, cx: &gpui::VisualTestContext, line: usize) -> EditorProof {
    view.read_with(&cx.cx, |ed, _| ed.harness_proof(line))
}

fn heading_label(kind: Option<ObservedBlockKind>) -> &'static str {
    match kind {
        Some(ObservedBlockKind::Heading(2)) => "heading2",
        Some(ObservedBlockKind::Heading(_)) => "heading_other",
        Some(ObservedBlockKind::Paragraph) => "paragraph",
        Some(ObservedBlockKind::Other) => "other",
        None => "none",
    }
}

/// The measured demotion must mutate the existing root and the same indexed
/// block. A new parser root or rebuilt block list invalidates the claim.
fn assert_heading_local_rebase(
    label: &str,
    inserted_bytes: usize,
    before: &EditorProof,
    after: &EditorProof,
) {
    assert_eq!(
        before.line_block_kind,
        Some(ObservedBlockKind::Heading(2)),
        "{label}: the caret must start on a parsed H2"
    );
    assert_eq!(
        after.line_block_kind,
        Some(ObservedBlockKind::Paragraph),
        "{label}: inserting before the marker must demote the parsed H2"
    );
    assert_eq!(
        after.line_block_id, before.line_block_id,
        "{label}: the local demotion must preserve the existing block id"
    );
    assert_eq!(
        after.block_count, before.block_count,
        "{label}: the local demotion must preserve the block count"
    );
    assert_eq!(
        after.committed_root_id, before.committed_root_id,
        "{label}: the local demotion must preserve the committed parser root"
    );
    assert_eq!(
        after.parser_runs, before.parser_runs,
        "{label}: the local demotion must not run the committed parser"
    );
    assert_eq!(
        after.overlapping_parser_runs, before.overlapping_parser_runs,
        "{label}: the local demotion must not start a parser overlap"
    );
    assert_eq!(
        after.blocks_source_len,
        before.blocks_source_len + inserted_bytes,
        "{label}: the existing index must advance by the exact inserted bytes"
    );
    assert_eq!(
        after.document_bytes,
        before.document_bytes + inserted_bytes,
        "{label}: the document source must advance by the exact inserted bytes"
    );
    assert!(
        !after.blocks_dirty,
        "{label}: the demoted index must remain current"
    );
}

fn measure_open(
    cx: &mut gpui::VisualTestContext,
    view: &Entity<Editor>,
    text: &str,
    mode: Mode,
    sample_count: usize,
) -> TimingSummary {
    let mut samples = Vec::with_capacity(sample_count);
    for _ in 0..sample_count {
        // Start every sample from the same Source state; the measured region is
        // still the document load, mode switch, and offscreen paint.
        cx.update_window_entity(view, |ed, window, cx| {
            ed.set_mode(Mode::Source, window, cx);
        });
        let started = Instant::now();
        cx.update_window_entity(view, |ed, window, cx| {
            ed.load_for_mode(text.to_owned(), mode, window, cx);
            ed.set_mode(mode, window, cx);
        });
        draw(cx);
        samples.push(started.elapsed());
    }
    summarize(samples)
}

fn prose_fixture() -> String {
    let paragraph = "一段较长的中文 Markdown，含 **粗体**、`code` 与 English words。".repeat(4);
    let mut text = String::with_capacity(100 << 10);
    for _ in 0..250 {
        text.push_str("## 小节\n\n");
        text.push_str(&paragraph);
        text.push_str("\n\n");
    }
    text
}

fn dense_mixed_fixture() -> String {
    let paragraph =
        "这是一段用于密集表格、任务与代码混合样本的中文段落，包含 **粗体**、`inline code`、English words and punctuation。"
            .repeat(2);
    let mut text = String::with_capacity(110 << 10);
    for section in 0..105 {
        text.push_str(&format!("## 批次 {section}\n\n{paragraph}\n\n"));
        text.push_str("| 名称 | 数量 | 状态 | 备注 |\n| --- | ---: | --- | --- |\n");
        for row in 0..5 {
            text.push_str(&format!(
                "| 项目 {section}-{row} | {} | 待办 | 表格压力样本，含足够长的中英文 mixed description 1234567890 |\n",
                row + 1
            ));
        }
        text.push_str("- [ ] 检查表格\n- [x] 记录结果\n\n");
        if section % 40 == 0 {
            text.push_str("```rust\nfn batch() -> usize { 42 }\n```\n\n");
            text.push_str("```mermaid\nflowchart LR\n  A --> B\n```\n\n");
        }
    }
    text
}

/// One representative note section used across the 1, 5, and 10 MiB probes so
/// size is the main workload variable. It combines headings, mixed prose,
/// inline formatting, a quote, a link, tasks, a table, and a fenced block.
fn representative_markdown(min_bytes: usize) -> String {
    let mut text = String::with_capacity(min_bytes + 512);
    let mut section = 0usize;
    while text.len() < min_bytes {
        section += 1;
        text.push_str(&format!(
            "## 段落 {section}\n\n编辑几段中英混排文字：**你好**，Inkling，`Markdown`，和一段可以滚动的长正文。\n\n> A different line with a link to [CommonMark](https://commonmark.org/).\n\n- [ ] 输入中文后撤销\n- [x] 打开文件\n\n| 项目 | 状态 |\n| --- | --- |\n| 本地笔记 | 正常 |\n\n```text\nA small fenced block.\n```\n\n"
        ));
    }
    text
}

#[test]
fn native_rich_keeps_the_source_selection_used_by_wrap_commands() {
    let mut app = TestAppContext::single();
    let (view, cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    let text = "# Hi\n\nHello **world**\n";
    cx.update_window_entity(&view, |ed, window, cx| ed.load(text.into(), window, cx));
    draw(cx);
    let start = "# Hi\n\nHello ".len();
    let end = start + "**world**".len();
    cx.update_window_entity(&view, |ed, window, cx| {
        EntityInputHandler::set_selected_text_range(ed, start..end, window, cx);
    });
    cx.update_window_entity(&view, |ed, window, cx| ed.set_mode(Mode::Rich, window, cx));
    draw(cx);
    assert_eq!(actual_surface(cx, &view), RichSurface::Native);
    assert_eq!(
        view.read_with(cx, |ed, app| ed.selection_range(app)),
        start..end,
        "entering Native Rich must retain the source selection wrap commands consume"
    );
}

#[test]
fn reversed_selection_survives_modes_and_rich_uses_native() {
    let mut app = TestAppContext::single();
    let (view, cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    let text = "α中😀bcdef\nsecond line\n";
    cx.update_window_entity(&view, |ed, window, cx| {
        ed.load(text.into(), window, cx);
        ed.focus(window, cx);
    });
    draw(cx);

    // Seat the caret at the end, then extend backward to doc start so the
    // selection has a real reversed direction.
    let end_utf16 = "α中😀bcdef".encode_utf16().count();
    cx.update_window_entity(&view, |ed, window, cx| {
        EntityInputHandler::set_selected_text_range(ed, end_utf16..end_utf16, window, cx);
    });
    let focus = view.read_with(cx, |ed, app| ed.focus_handle(app));
    cx.update(|window, cx| focus.dispatch_action(&SelectDocStart, window, cx));
    draw(cx);
    let expected = 0..end_utf16;
    let selected = cx.update_window_entity(&view, |ed, window, cx| {
        EntityInputHandler::selected_text_range(ed, false, window, cx)
    });
    assert_eq!(
        selected.map(|selection| (selection.range, selection.reversed)),
        Some((expected.clone(), true))
    );

    cx.update_window_entity(&view, |ed, window, cx| ed.set_mode(Mode::Rich, window, cx));
    draw(cx);
    assert_eq!(
        view.read_with(cx, |ed, _| ed.rich_surface()),
        Some(RichSurface::Native)
    );
    assert_eq!(
        cx.update_window_entity(&view, |ed, window, cx| {
            EntityInputHandler::selected_text_range(ed, false, window, cx)
        })
        .map(|selection| (selection.range, selection.reversed)),
        Some((expected.clone(), true))
    );

    cx.update_window_entity(&view, |ed, window, cx| {
        ed.set_mode(Mode::Reading, window, cx)
    });
    cx.update_window_entity(&view, |ed, window, cx| {
        ed.set_mode(Mode::Source, window, cx)
    });
    draw(cx);
    assert_eq!(
        cx.update_window_entity(&view, |ed, window, cx| {
            EntityInputHandler::selected_text_range(ed, false, window, cx)
        })
        .map(|selection| (selection.range, selection.reversed)),
        Some((expected.clone(), true))
    );

    cx.update_window_entity(&view, |ed, window, cx| {
        EntityInputHandler::set_selected_text_range(ed, end_utf16..end_utf16, window, cx);
        ed.set_mode(Mode::Rich, window, cx);
    });
    draw(cx);
    assert_eq!(
        view.read_with(cx, |ed, _| ed.rich_surface()),
        Some(RichSurface::Native),
        "a caret-only re-entry to a short note must remain Native"
    );
}

#[test]
fn native_wrap_selection_survives_entering_source_without_a_frame_flush() {
    let mut app = TestAppContext::single();
    let (view, cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    // Keep the fixture local so the disposable harness can run anywhere.
    let text = r#"# 轻墨

这是一份用来试编辑手感的 Markdown：试试 **粗体**、*斜体*、~~删除线~~、`code`，再切换到源码。

> 用中文输入法输入一段文字，尝试跨段选择、撤销和重做。
"#;
    cx.update_window_entity(&view, |ed, window, cx| {
        ed.load(text.into(), window, cx);
        ed.set_mode(Mode::Rich, window, cx);
    });
    draw(cx);
    assert_eq!(
        view.read_with(cx, |ed, _| ed.rich_surface()),
        Some(RichSurface::Native)
    );

    let query = "试编辑手感";
    let start = text.find(query).unwrap();
    let expected = start + 2..start + 2 + query.len();
    let selected_start_utf16 = text[..start].encode_utf16().count();
    let expected_utf16 =
        selected_start_utf16 + 2..selected_start_utf16 + 2 + query.encode_utf16().count();

    // Keep the formatting and mode switch in one update. Source must reuse
    // the selection from the formatting transaction before the next draw.
    cx.update_window_entity(&view, |ed, window, cx| {
        assert!(ed.find_text(query, FindOptions::default(), window, cx));
        ed.toggle_inline_format(InlineFormat::Bold, window, cx);
        assert_eq!(
            EntityInputHandler::selected_text_range(ed, false, window, cx)
                .map(|selection| selection.range),
            Some(expected_utf16.clone()),
            "formatting must select the wrapped text, not the replacement end"
        );
        ed.set_mode(Mode::Source, window, cx);
        assert_eq!(
            EntityInputHandler::selected_text_range(ed, false, window, cx)
                .map(|selection| selection.range),
            Some(expected_utf16.clone()),
            "the formatted selection must survive entering Source"
        );
    });
    draw(cx);
    let wrapped = text.replacen(query, &format!("**{query}**"), 1);
    assert_eq!(view.read_with(cx, |ed, app| ed.text(app)), wrapped);
    assert_eq!(&wrapped[expected], query);
    assert_eq!(
        cx.update_window_entity(&view, |ed, window, cx| {
            EntityInputHandler::selected_text_range(ed, false, window, cx)
                .map(|selection| selection.range)
        }),
        Some(expected_utf16)
    );
}

#[test]
fn native_scroll_restore_uses_wrapped_rows_after_layout() {
    let mut app = TestAppContext::single();
    let (view, cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    let paragraph = "这是一段足够长的 Markdown 段落，用来在窄窗口里产生多行 soft wrap，并让每一行的实际高度明显大于固定行高。".repeat(4);
    let mut text = String::from("# 标题\n\n");
    for index in 0..40 {
        text.push_str(&format!("段落 {index}：{paragraph}\n\n"));
    }
    cx.update_window_entity(&view, |ed, window, cx| ed.load(text, window, cx));
    draw(cx);

    let target_line = 20;
    let target_fraction = 0.35;
    cx.update_window_entity(&view, |ed, window, cx| {
        ed.restore_viewport_anchor(
            ViewportAnchor {
                source_line: target_line,
                intra_row: target_fraction,
            },
            cx,
        );
        ed.set_mode(Mode::Rich, window, cx);
    });
    draw(cx);
    // Allow the visible rows to be measured before reading the new anchor.
    cx.update(|window, cx| {
        window.simulate_next_frame(cx);
        window.draw(cx).clear(cx);
    });

    assert_eq!(
        view.read_with(cx, |ed, _| ed.rich_surface()),
        Some(RichSurface::Native)
    );
    let anchor = cx.update_window_entity(&view, |ed, _, cx| ed.viewport_anchor(cx));
    assert_eq!(anchor.source_line, target_line);
    assert!(
        (anchor.intra_row - target_fraction).abs() < 0.06,
        "wrapped Native rows must restore their real row fraction; got {anchor:?}"
    );
}

#[test]
fn large_native_rich_keeps_exact_selection() {
    let mut app = TestAppContext::single();
    let (view, cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    let text = "line\n".repeat(1_600);
    cx.update_window_entity(&view, |ed, window, cx| ed.load(text, window, cx));
    draw(cx);
    cx.update_window_entity(&view, |ed, window, cx| {
        EntityInputHandler::set_selected_text_range(ed, 10..30, window, cx);
    });
    cx.update_window_entity(&view, |ed, window, cx| ed.set_mode(Mode::Rich, window, cx));
    draw(cx);
    assert_eq!(view.read_with(cx, |ed, _| ed.mode()), Mode::Rich);
    assert_eq!(
        view.read_with(cx, |ed, app| ed.selection_range(app)),
        10..30
    );
}

#[test]
fn source_ten_mib_typing_is_exact_and_interactive() {
    let mut app = TestAppContext::single();
    let (view, cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    let original = representative_markdown(10 << 20);
    let open = measure_open(cx, &view, &original, Mode::Source, OPEN_SAMPLES);
    assert_eq!(view.read_with(cx, |ed, app| ed.text(app)), original);

    let mut samples = Vec::with_capacity(12);
    for _ in 0..12 {
        let started = Instant::now();
        cx.update_window_entity(&view, |ed, window, cx| {
            EntityInputHandler::replace_text_in_range(ed, None, "字", window, cx);
        });
        draw(cx);
        samples.push(started.elapsed());
    }
    let edit = summarize(samples);
    eprintln!(
        "PERF source_10MiB surface=source load_ms={:.1} open_p50_ms={:.1} open_p95_ms={:.1} open_max_ms={:.1} open_samples={} open_kind=warm_reopen edit_p50_ms={:.2} edit_p95_ms={:.2} edit_max_ms={:.2} edit_samples={} bytes={} budget_ms={:.1} workload=representative_markdown fidelity=exact {}",
        millis(open.first),
        millis(open.p50),
        millis(open.p95),
        millis(open.max),
        open.samples,
        millis(edit.p50),
        millis(edit.p95),
        millis(edit.max),
        edit.samples,
        original.len(),
        SOURCE_10M_BUDGET.as_secs_f64() * 1000.0,
        rss_fields()
    );
    assert!(
        edit.p95 < SOURCE_10M_BUDGET,
        "one source keystroke+draw should stay below 80 ms; got {:?}",
        edit.p95
    );
    assert!(
        open.first < Duration::from_secs(3),
        "10 MiB source load should stay below 3 s; got {:?}",
        open.first
    );
    assert_eq!(
        view.read_with(cx, |ed, app| ed.text(app)),
        format!("{}{}", "字".repeat(12), original)
    );
}

#[test]
fn native_rich_one_mib_typing_is_exact_and_interactive() {
    let mut app = TestAppContext::single();
    let (view, cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    let original = representative_markdown(1 << 20);
    let open = measure_open(cx, &view, &original, Mode::Rich, OPEN_SAMPLES);
    let surface = actual_surface(&cx, &view);
    assert_eq!(surface, RichSurface::Native, "1 MiB must use Native Rich");

    let edit = measure_typing(cx, &view, surface, 24);
    eprintln!(
        "PERF rich_native_1MiB surface={} load_mode_ms={:.1} open_p50_ms={:.1} open_p95_ms={:.1} open_max_ms={:.1} open_samples={} open_kind=warm_reopen edit_p50_ms={:.2} edit_p95_ms={:.2} edit_max_ms={:.2} edit_samples={} bytes={} budget_ms={:.1} workload=representative_markdown fidelity=exact {}",
        surface_name(Some(surface)),
        millis(open.first),
        millis(open.p50),
        millis(open.p95),
        millis(open.max),
        open.samples,
        millis(edit.p50),
        millis(edit.p95),
        millis(edit.max),
        edit.samples,
        original.len(),
        RICH_1M_BUDGET_MS,
        rss_fields()
    );
    assert!(
        edit.p95 < Duration::from_millis(50),
        "one 1 MiB native-Rich keystroke+draw should stay below 50 ms; got {:?}",
        edit.p95
    );
    assert!(
        open.first < Duration::from_millis(1_500),
        "1 MiB Rich load+mode should stay below 1.5 s; got {:?}",
        open.first
    );
    assert_eq!(
        view.read_with(cx, |ed, app| ed.text(app)),
        format!("{}{}", "字".repeat(24), original)
    );
}

#[test]
fn native_rich_five_mib_typing_is_exact_and_measured() {
    let mut app = TestAppContext::single();
    let (view, cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    // App-owned tabs attach this before loading. The attachment has no edit
    // path of its own; all parser proof reads below occur outside timers.
    cx.update_window_entity(&view, |ed, _, _| {
        ed.harness_attach_committed_markdown();
    });
    let original = representative_markdown(5 << 20);
    assert!(
        original.len() >= 5 << 20,
        "the 5 MiB workload must reach its target size; got {} bytes",
        original.len()
    );
    let open = measure_open(cx, &view, &original, Mode::Rich, OPEN_SAMPLES);
    let surface = actual_surface(&cx, &view);
    assert_eq!(surface, RichSurface::Native, "5 MiB must use Native Rich");
    assert!(
        original.starts_with("## 段落 "),
        "the representative fixture must start with the heading whose first edit is measured"
    );
    assert_eq!(
        view.read_with(cx, |ed, app| ed.selection_range(app)),
        0..0,
        "the first measured edit must start at the document's first heading"
    );

    // At the document start this first edit demotes an isolated heading. Keep
    // it outside the normal-edit distribution so a larger sample cannot push
    // the one expensive first edit out of p95 on an unfast-pathed build.
    let first_before = editor_proof(&view, cx, 0);
    let first_demotion = {
        let started = Instant::now();
        type_once(cx, &view, surface);
        started.elapsed()
    };
    let first_after = editor_proof(&view, cx, 0);
    assert_heading_local_rebase(
        "first heading demotion",
        "字".len(),
        &first_before,
        &first_after,
    );
    // The product first-key target is 50 ms and is reported as a GAP by the
    // Python runner. This hard ceiling only catches a gross regression that
    // must not be allowed to pass as an informational gap.
    assert!(
        first_demotion <= Duration::from_millis(RICH_5M_FIRST_KEY_CEILING_MS as u64),
        "5 MiB Native Rich first key exceeded the {RICH_5M_FIRST_KEY_CEILING_MS} ms regression ceiling: {first_demotion:?}"
    );

    let edit = measure_typing(cx, &view, surface, NORMAL_EDIT_SAMPLES);
    assert!(
        edit.samples >= 40,
        "the 5 MiB normal-edit class needs at least 40 samples; got {}",
        edit.samples
    );
    assert!(
        edit.p95 <= Duration::from_millis(RICH_5M_EDIT_P95_CEILING_MS as u64),
        "5 MiB Native Rich steady-state edit p95 exceeded the {RICH_5M_EDIT_P95_CEILING_MS} ms regression ceiling: {:?}",
        edit.p95
    );
    assert_eq!(
        view.read_with(cx, |ed, app| ed.text(app)),
        format!("{}{}", "字".repeat(1 + NORMAL_EDIT_SAMPLES), original)
    );

    // Rotate fresh equivalent headings so the repeated expensive class is not
    // one lucky first keystroke. Resetting the caret/view is deliberately
    // outside the timer; each sample is only the demoting edit plus paint.
    cx.update_window_entity(&view, |ed, window, cx| {
        ed.load(original.clone(), window, cx);
        ed.set_mode(Mode::Rich, window, cx);
    });
    draw(cx);
    assert_eq!(actual_surface(&cx, &view), RichSurface::Native);
    let headings = rotated_heading_starts(&original, REPEATED_HEADING_DEMOTIONS);
    let mut demotion_samples = Vec::with_capacity(headings.len());
    let mut local_rebases = 0usize;
    let mut rotated_root_preserved = true;
    let mut demotion_before_kind = None;
    let mut demotion_after_kind = None;
    let mut demotion_parser_before = None;
    let mut demotion_parser_after = None;
    for (index, (byte_start, utf16_start)) in headings.iter().enumerate() {
        let line = line_of_byte(&original, *byte_start);
        set_caret_utf16(cx, &view, *utf16_start + index);
        let before = editor_proof(&view, cx, line);
        let started = Instant::now();
        type_once(cx, &view, surface);
        let elapsed = started.elapsed();
        demotion_samples.push(elapsed);
        let after = editor_proof(&view, cx, line);
        assert_heading_local_rebase(
            &format!("rotated heading {index}"),
            "字".len(),
            &before,
            &after,
        );
        local_rebases += 1;
        rotated_root_preserved &= before.committed_root_id == after.committed_root_id;
        if index == 0 {
            demotion_before_kind = before.line_block_kind;
            demotion_after_kind = after.line_block_kind;
            demotion_parser_before = Some(before.parser_runs);
            demotion_parser_after = Some(after.parser_runs);
        }
    }
    let demotions = summarize(demotion_samples);
    let mut demoted = original.clone();
    for (byte_start, _) in headings.iter().rev() {
        demoted.insert_str(*byte_start, "字");
    }
    assert_eq!(
        view.read_with(cx, |ed, app| ed.text(app)),
        demoted,
        "rotated heading demotions must stay byte-exact"
    );
    assert_eq!(
        local_rebases, REPEATED_HEADING_DEMOTIONS,
        "every rotated heading must take the local rebase proof"
    );

    // A leading blank line before an isolated top-level paragraph is a
    // structural edit whose parsed content is unchanged. Measure both a cold
    // root per sample and repeated edits on one warm root. Reload, caret setup,
    // proof reads and exact-text comparisons are outside every timer.
    let target = original
        .find("编辑几段中英混排文字：")
        .expect("the representative fixture must include its markup paragraph");
    let line_start = original[..target].rfind('\n').map_or(0, |index| index + 1);
    let target_line = original[line_start..].split('\n').next().unwrap_or("");
    assert!(
        !target_line.trim_start().starts_with('#'),
        "the structural edit must target a non-heading line"
    );
    assert!(
        target_line.contains("**"),
        "the structural edit must target a markup-bearing paragraph"
    );
    let structural_line = line_of_byte(&original, target);
    let target_utf16 = original[..target].encode_utf16().count();
    let mut structural_expected = original.clone();
    structural_expected.insert(target, '\n');

    let mut cold_samples = Vec::with_capacity(STRUCTURAL_EDIT_SAMPLES + 1);
    let mut cold_successes = 0usize;
    let mut cold_parser_deltas = 0usize;
    let mut cold_overlapping_parser_deltas = 0usize;
    let mut cold_layout_rebases = 0usize;
    let mut cold_root_preserved = true;
    let mut cold_parser_before = 0usize;
    let mut cold_parser_after = 0usize;
    for sample in 0..=STRUCTURAL_EDIT_SAMPLES {
        cx.update_window_entity(&view, |ed, window, cx| {
            ed.load(original.clone(), window, cx);
            ed.set_mode(Mode::Rich, window, cx);
        });
        draw(cx);
        set_caret_utf16(cx, &view, target_utf16);
        let before = editor_proof(&view, cx, structural_line);
        assert_eq!(before.line_block_kind, Some(ObservedBlockKind::Paragraph));
        let layout_before = view.read_with(cx, |ed, _| ed.harness_layout_incremental_rebases());
        let started = Instant::now();
        cx.update_window_entity(&view, |ed, window, cx| {
            EntityInputHandler::replace_text_in_range(ed, None, "\n", window, cx);
        });
        draw(cx);
        cold_samples.push(started.elapsed());
        let layout_after = view.read_with(cx, |ed, _| ed.harness_layout_incremental_rebases());
        let layout_delta = layout_after.saturating_sub(layout_before);
        assert!(
            layout_delta <= 1,
            "cold sample {sample} took multiple layout rebases"
        );
        cold_layout_rebases += usize::from(layout_delta == 1);
        let after = editor_proof(&view, cx, structural_line + 1);
        assert_eq!(after.line_block_kind, Some(ObservedBlockKind::Paragraph));
        assert_eq!(
            after.line_block_id, before.line_block_id,
            "cold sample {sample}"
        );
        assert_eq!(
            after.committed_root_id, before.committed_root_id,
            "cold structural edit {sample} must preserve the committed parser root"
        );
        cold_root_preserved &= after.committed_root_id == before.committed_root_id;
        if sample == 0 {
            cold_parser_before = before.parser_runs;
            cold_parser_after = after.parser_runs;
        }
        assert_eq!(
            after.parser_runs, before.parser_runs,
            "cold structural edit {sample} must not add a parser run"
        );
        assert_eq!(
            after.overlapping_parser_runs, before.overlapping_parser_runs,
            "cold structural edit {sample} must not overlap the parser"
        );
        cold_parser_deltas += after.parser_runs - before.parser_runs;
        cold_overlapping_parser_deltas +=
            after.overlapping_parser_runs - before.overlapping_parser_runs;
        assert_eq!(after.blocks_source_len, original.len() + 1);
        assert!(!after.blocks_dirty);
        assert_eq!(
            view.read_with(cx, |ed, app| ed.text(app)),
            structural_expected,
            "cold structural edit {sample} must be byte exact"
        );
        assert_eq!(
            view.read_with(cx, |ed, _| ed.harness_selected_utf16()),
            target_utf16 + 1..target_utf16 + 1
        );
        assert!(view.read_with(cx, |ed, _| ed.harness_index_matches_fresh_parse()));
        assert_eq!(
            view.read_with(cx, |ed, app| ed.harness_snapshot_parser_counts(app)),
            (0, 0),
            "the coalesced cold revision must remain lazy"
        );
        cold_successes += 1;
    }
    let cold_first = cold_samples[0];
    let cold = summarize(cold_samples[1..].to_vec());

    cx.update_window_entity(&view, |ed, window, cx| {
        ed.load(original.clone(), window, cx);
        ed.set_mode(Mode::Rich, window, cx);
    });
    draw(cx);
    set_caret_utf16(cx, &view, target_utf16);
    let mut warm_samples = Vec::with_capacity(STRUCTURAL_EDIT_SAMPLES + 1);
    let mut warm_successes = 0usize;
    let mut warm_parser_deltas = 0usize;
    let mut warm_overlapping_parser_deltas = 0usize;
    let mut warm_layout_rebases = 0usize;
    let mut warm_root_preserved = true;
    for sample in 0..=STRUCTURAL_EDIT_SAMPLES {
        let line = structural_line + sample;
        set_caret_utf16(cx, &view, target_utf16 + sample);
        let before = editor_proof(&view, cx, line);
        assert_eq!(before.line_block_kind, Some(ObservedBlockKind::Paragraph));
        let layout_before = view.read_with(cx, |ed, _| ed.harness_layout_incremental_rebases());
        let started = Instant::now();
        cx.update_window_entity(&view, |ed, window, cx| {
            EntityInputHandler::replace_text_in_range(ed, None, "\n", window, cx);
        });
        draw(cx);
        warm_samples.push(started.elapsed());
        let layout_after = view.read_with(cx, |ed, _| ed.harness_layout_incremental_rebases());
        let layout_delta = layout_after.saturating_sub(layout_before);
        assert!(
            layout_delta <= 1,
            "warm sample {sample} took multiple layout rebases"
        );
        warm_layout_rebases += usize::from(layout_delta == 1);
        let after = editor_proof(&view, cx, line + 1);
        assert_eq!(after.line_block_kind, Some(ObservedBlockKind::Paragraph));
        assert_eq!(
            after.line_block_id, before.line_block_id,
            "warm sample {sample}"
        );
        assert_eq!(
            after.committed_root_id, before.committed_root_id,
            "warm structural edit {sample} must preserve the committed parser root"
        );
        warm_root_preserved &= after.committed_root_id == before.committed_root_id;
        assert_eq!(
            after.parser_runs, before.parser_runs,
            "warm structural edit {sample} must not add a parser run"
        );
        assert_eq!(
            after.overlapping_parser_runs, before.overlapping_parser_runs,
            "warm structural edit {sample} must not overlap the parser"
        );
        warm_parser_deltas += after.parser_runs - before.parser_runs;
        warm_overlapping_parser_deltas +=
            after.overlapping_parser_runs - before.overlapping_parser_runs;
        assert_eq!(after.blocks_source_len, original.len() + sample + 1);
        assert!(!after.blocks_dirty);
        assert_eq!(
            view.read_with(cx, |ed, _| ed.harness_selected_utf16()),
            target_utf16 + sample + 1..target_utf16 + sample + 1
        );
        warm_successes += 1;
    }
    let warm_first = warm_samples[0];
    let warm = summarize(warm_samples[1..].to_vec());
    let cold_p95_ne_max = cold.p95 != cold.max;
    let warm_p95_ne_max = warm.p95 != warm.max;
    let mut warm_expected = original.clone();
    warm_expected.insert_str(target, &"\n".repeat(STRUCTURAL_EDIT_SAMPLES + 1));
    assert_eq!(
        view.read_with(cx, |ed, app| ed.text(app)),
        warm_expected,
        "the warm structural distribution must preserve every inserted byte"
    );
    assert!(
        view.read_with(cx, |ed, _| ed.harness_index_matches_fresh_parse()),
        "the rebased index must exactly match a fresh parse of the new source"
    );
    let semantic_parser_before =
        view.read_with(cx, |ed, app| ed.harness_snapshot_parser_counts(app));
    assert_eq!(
        semantic_parser_before,
        (0, 0),
        "the warm coalesced revision must remain lazy"
    );
    // This deliberately drives the production semantic initializer
    // synchronously from the harness. It measures parser work, not App worker
    // scheduling or event-to-display latency.
    view.read_with(cx, |ed, app| ed.harness_build_committed_semantics(app));
    let semantic_parser_after =
        view.read_with(cx, |ed, app| ed.harness_snapshot_parser_counts(app));
    assert_eq!(
        semantic_parser_after,
        (1, 0),
        "fold, outline and Rich must share exactly one coalesced semantic parse"
    );
    let semantic_parser_delta = semantic_parser_after.0 - semantic_parser_before.0;
    let semantic_overlapping_parser_delta = semantic_parser_after.1 - semantic_parser_before.1;
    let structural_ui_parser_deltas = cold_parser_deltas + warm_parser_deltas;
    let structural_ui_overlapping_parser_deltas =
        cold_overlapping_parser_deltas + warm_overlapping_parser_deltas;

    let demotion_before_kind = demotion_before_kind.expect("rotated kind proof");
    let demotion_after_kind = demotion_after_kind.expect("rotated kind proof");
    let demotion_parser_before = demotion_parser_before.expect("rotated parser proof");
    let demotion_parser_after = demotion_parser_after.expect("rotated parser proof");
    let first_root_preserved = first_before.committed_root_id == first_after.committed_root_id;
    assert!(
        cold_root_preserved && warm_root_preserved,
        "every structural sample must preserve the committed parser root"
    );
    let structural_root_preserved = cold_root_preserved && warm_root_preserved;
    let proof_fields = format!(
        "first_heading_before_kind={} first_heading_after_kind={} first_heading_parser_runs_before={} first_heading_parser_runs_after={} first_heading_root_preserved={} rotated_heading_before_kind={} rotated_heading_after_kind={} rotated_heading_local_rebases={}/{} rotated_heading_parser_runs_before={} rotated_heading_parser_runs_after={} rotated_heading_root_preserved={} structural_parser_runs_before={} structural_parser_runs_after={} structural_local_rebases={}/{} structural_root_preserved={} structural_cold_successes={} structural_warm_successes={} structural_cold_parser_runs={} structural_warm_parser_runs={} structural_cold_overlapping_parser_runs={} structural_warm_overlapping_parser_runs={} structural_cold_layout_rebases={}/{} structural_warm_layout_rebases={}/{}",
        heading_label(first_before.line_block_kind),
        heading_label(first_after.line_block_kind),
        first_before.parser_runs,
        first_after.parser_runs,
        first_root_preserved,
        heading_label(Some(demotion_before_kind)),
        heading_label(Some(demotion_after_kind)),
        local_rebases,
        headings.len(),
        demotion_parser_before,
        demotion_parser_after,
        rotated_root_preserved,
        cold_parser_before,
        cold_parser_after,
        cold_successes,
        warm_successes,
        structural_root_preserved,
        cold_successes,
        warm_successes,
        cold_parser_deltas,
        warm_parser_deltas,
        cold_overlapping_parser_deltas,
        warm_overlapping_parser_deltas,
        cold_layout_rebases,
        cold_successes,
        warm_layout_rebases,
        warm_successes,
    );

    eprintln!(
        "PERF rich_native_5MiB surface={} load_mode_ms={:.1} open_p50_ms={:.1} open_p95_ms={:.1} open_max_ms={:.1} open_samples={} open_kind=warm_reopen first_heading_demotion_ms={:.2} first_key_ms={:.2} first_key_budget_ms={:.1} edit_p50_ms={:.2} edit_p95_ms={:.2} edit_max_ms={:.2} edit_samples={} edit_kind=normal_after_demotion edit_target_p50_ms={:.1} edit_target_p95_ms={:.1} heading_demotion_first_ms={:.2} heading_demotion_p50_ms={:.2} heading_demotion_p95_ms={:.2} heading_demotion_max_ms={:.2} heading_demotion_samples={} heading_demotion_kind=rotated_isolated_atx {} heading_reset_excluded=true structural_edit_p50_ms={:.2} structural_edit_p95_ms={:.2} structural_edit_max_ms={:.2} structural_edit_samples={} structural_edit_distribution=warm structural_edit_path=paragraph_leading_blank_local_rebase structural_edit_p50_budget_ms={:.1} structural_edit_p95_budget_ms={:.1} structural_edit_max_budget_ms={:.1} structural_ui_parser_runs={} structural_ui_overlapping_parser_runs={} structural_background_parser_runs={} structural_semantic_parser_runs={} structural_semantic_overlapping_parser_runs={} structural_semantic_build_sync=true structural_cold_isolated=true structural_cold_first_ms={:.2} structural_cold_p50_ms={:.2} structural_cold_p95_ms={:.2} structural_cold_max_ms={:.2} structural_cold_samples={} structural_warm_first_ms={:.2} structural_warm_p50_ms={:.2} structural_warm_p95_ms={:.2} structural_warm_max_ms={:.2} structural_warm_samples={} structural_p95_ne_max={} structural_cold_p95_ne_max={} structural_warm_p95_ne_max={} structural_edit_bytes=1 structural_edit_kind=paragraph_newline structural_edit_fidelity=exact bytes={} budget_ms={:.1} workload=representative_markdown fidelity=exact {}",
        surface_name(Some(surface)),
        millis(open.first),
        millis(open.p50),
        millis(open.p95),
        millis(open.max),
        open.samples,
        millis(first_demotion),
        millis(first_demotion),
        RICH_5M_FIRST_KEY_BUDGET_MS,
        millis(edit.p50),
        millis(edit.p95),
        millis(edit.max),
        edit.samples,
        RICH_5M_TARGET_P50_MS,
        RICH_5M_TARGET_P95_MS,
        millis(demotions.first),
        millis(demotions.p50),
        millis(demotions.p95),
        millis(demotions.max),
        demotions.samples,
        proof_fields,
        millis(warm.p50),
        millis(warm.p95),
        millis(warm.max),
        warm.samples,
        STRUCTURAL_EDIT_P50_BUDGET_MS,
        STRUCTURAL_EDIT_P95_BUDGET_MS,
        120.0,
        structural_ui_parser_deltas,
        structural_ui_overlapping_parser_deltas,
        semantic_parser_delta,
        semantic_parser_delta,
        semantic_overlapping_parser_delta,
        millis(cold_first),
        millis(cold.p50),
        millis(cold.p95),
        millis(cold.max),
        cold.samples,
        millis(warm_first),
        millis(warm.p50),
        millis(warm.p95),
        millis(warm.max),
        warm.samples,
        warm_p95_ne_max,
        cold_p95_ne_max,
        warm_p95_ne_max,
        original.len(),
        RICH_5M_TARGET_P95_MS,
        rss_fields()
    );

    for (name, summary) in [("cold", &cold), ("warm", &warm)] {
        assert!(
            summary.samples >= 40,
            "{name} structural timing needs at least 40 samples; got {}",
            summary.samples
        );
        // Keep these comparisons inclusive, matching the `>` checks in
        // PERF_STRUCTURAL_EDIT_CEILINGS_MS in scripts/check-full-integration.py:
        // a sample exactly at 30/75/120 ms passes in both layers.
        assert!(
            summary.max <= Duration::from_millis(120),
            "{name} structural edit+draw max exceeded the 120 ms regression ceiling: {:?}",
            summary.max
        );
        assert!(
            summary.p50 <= Duration::from_millis(30),
            "{name} structural edit+draw p50 exceeded the 30 ms local-path budget: {:?}",
            summary.p50
        );
        assert!(
            summary.p95 <= Duration::from_millis(75),
            "{name} structural edit+draw p95 exceeded the 75 ms regression ceiling: {:?}",
            summary.p95
        );
    }
}

#[test]
fn rich_small_native_typing_is_exact_and_interactive() {
    let mut app = TestAppContext::single();
    let (view, cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    let original = "# 周会\n\n普通段落，含 **粗体** 与 English words。\n\n\
                | 项目 | 状态 |\n| --- | --- |\n| 性能 | 进行中 |\n\n\
                - [ ] 准备数据\n- [x] 发送邀请\n"
        .to_owned();
    assert!(
        original.len() < 2 << 10,
        "small sample should be genuinely small"
    );
    let open = measure_open(cx, &view, &original, Mode::Rich, OPEN_SAMPLES);
    let surface = actual_surface(&cx, &view);
    assert_eq!(
        surface,
        RichSurface::Native,
        "a short note must use Native Rich"
    );

    let edit = measure_typing(cx, &view, surface, 40);
    eprintln!(
        "PERF rich_small_native surface={} load_mode_ms={:.1} open_p50_ms={:.1} open_p95_ms={:.1} open_max_ms={:.1} open_samples={} open_kind=warm_reopen edit_p50_ms={:.2} edit_p95_ms={:.2} edit_max_ms={:.2} edit_samples={} bytes={} budget_ms={:.1} workload=small_structured_note fidelity=exact {}",
        surface_name(Some(surface)),
        millis(open.first),
        millis(open.p50),
        millis(open.p95),
        millis(open.max),
        open.samples,
        millis(edit.p50),
        millis(edit.p95),
        millis(edit.max),
        edit.samples,
        original.len(),
        RICH_100K_BUDGET_MS,
        rss_fields()
    );
    assert!(
        edit.p95 < Duration::from_millis(33),
        "small Native keystroke+draw must meet the 33 ms Rich p95 budget; got {:?}",
        edit.p95
    );
    assert_eq!(
        view.read_with(cx, |ed, app| ed.text(app)),
        format!("{}{}", "字".repeat(40), original)
    );
}

#[test]
fn rich_dense_mixed_typing_is_exact_and_interactive() {
    let mut app = TestAppContext::single();
    let (view, cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    let original = dense_mixed_fixture();
    assert!(
        (95 << 10..102 << 10).contains(&original.len()),
        "dense mixed sample should be about 100 KiB; got {} bytes",
        original.len()
    );
    let open = measure_open(cx, &view, &original, Mode::Rich, OPEN_SAMPLES);
    let surface = actual_surface(&cx, &view);
    let edit = measure_typing(cx, &view, surface, 40);
    eprintln!(
        "PERF rich_dense_mixed_100KiB surface={} load_mode_ms={:.1} open_p50_ms={:.1} open_p95_ms={:.1} open_max_ms={:.1} open_samples={} open_kind=warm_reopen edit_p50_ms={:.2} edit_p95_ms={:.2} edit_max_ms={:.2} edit_samples={} bytes={} budget_ms={:.1} workload=dense_mixed fidelity=exact {}",
        surface_name(Some(surface)),
        millis(open.first),
        millis(open.p50),
        millis(open.p95),
        millis(open.max),
        open.samples,
        millis(edit.p50),
        millis(edit.p95),
        millis(edit.max),
        edit.samples,
        original.len(),
        RICH_100K_BUDGET_MS,
        rss_fields()
    );
    assert!(
        edit.p95 < Duration::from_millis(33),
        "dense mixed Rich keystroke+draw must meet the 33 ms budget on the actual surface; got {:?}",
        edit.p95
    );
    assert_eq!(
        view.read_with(cx, |ed, app| ed.text(app)),
        format!("{}{}", "字".repeat(40), original)
    );
}

#[test]
fn rich_prose_typing_is_exact_on_the_editor_selected_surface() {
    let mut app = TestAppContext::single();
    let (view, cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    let original = prose_fixture();
    assert!(
        (80_000..=81_000).contains(&original.len()),
        "typical prose fixture should remain about 80,250 bytes; got {} bytes",
        original.len()
    );
    let open = measure_open(cx, &view, &original, Mode::Rich, OPEN_SAMPLES);
    let surface = actual_surface(&cx, &view);
    let edit = measure_typing(cx, &view, surface, 40);
    eprintln!(
        "PERF rich_prose_80KiB surface={} load_mode_ms={:.1} open_p50_ms={:.1} open_p95_ms={:.1} open_max_ms={:.1} open_samples={} open_kind=warm_reopen edit_p50_ms={:.2} edit_p95_ms={:.2} edit_max_ms={:.2} edit_samples={} bytes={} budget_ms={:.1} workload=prose fidelity=exact {}",
        surface_name(Some(surface)),
        millis(open.first),
        millis(open.p50),
        millis(open.p95),
        millis(open.max),
        open.samples,
        millis(edit.p50),
        millis(edit.p95),
        millis(edit.max),
        edit.samples,
        original.len(),
        RICH_100K_BUDGET_MS,
        rss_fields()
    );
    // The product target is 33 ms and is reported by the Python runner as a
    // parity gap when missed. Keep this harness ceiling pragmatic so ordinary
    // scheduler noise in one slow Rich backend does not turn a measurement
    // into an unrelated crash.
    assert!(
        edit.p95 < Duration::from_millis(400),
        "typical prose Rich typing exceeded the 400 ms regression ceiling; got {:?}",
        edit.p95
    );
    assert!(
        open.first < Duration::from_millis(1_500),
        "100 KiB Rich load+mode should stay below 1.5 s; got {:?}",
        open.first
    );
    assert_eq!(
        view.read_with(cx, |ed, app| ed.text(app)),
        format!("{}{}", "字".repeat(40), original)
    );
}

#[test]
fn cross_surface_undo_uses_one_document_history() {
    let mut app = TestAppContext::single();
    let (view, cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    cx.update_window_entity(&view, |ed, window, cx| {
        ed.load("alpha\n".into(), window, cx);
    });
    draw(cx);

    // Edit the same document in Source and Native Rich.
    cx.update_window_entity(&view, |ed, window, cx| {
        EntityInputHandler::replace_text_in_range(ed, None, "A", window, cx);
        ed.set_mode(Mode::Rich, window, cx);
    });
    draw(cx);
    cx.simulate_input("R");
    draw(cx);
    assert_eq!(view.read_with(cx, |ed, app| ed.text(app)), "ARalpha\n");

    // Undoing from the other surface must consume the shared document history.
    cx.update_window_entity(&view, |ed, window, cx| {
        ed.set_mode(Mode::Source, window, cx);
        assert!(ed.undo_command(window, cx));
    });
    draw(cx);
    assert_eq!(view.read_with(cx, |ed, app| ed.text(app)), "Aalpha\n");
    cx.update_window_entity(&view, |ed, window, cx| {
        assert!(ed.redo_command(window, cx));
    });
    draw(cx);
    assert_eq!(view.read_with(cx, |ed, app| ed.text(app)), "ARalpha\n");
    cx.update_window_entity(&view, |ed, window, cx| {
        assert!(ed.undo_command(window, cx));
        assert!(ed.undo_command(window, cx));
    });
    draw(cx);
    assert_eq!(view.read_with(cx, |ed, app| ed.text(app)), "alpha\n");
}

#[test]
fn native_leading_blank_newline_keeps_history_ime_fold_and_rich_on_one_parse() {
    let source = "# Head\n\nParagraph with **bold**, [link](note.md), and $x^2$.\n\n[ref]: https://example.com\n\n| A | B |\n| --- | --- |\n| one | two |\n\n```rust\nfn note() {}\n```\n";
    let target = source.find("Paragraph").unwrap();
    let target_utf16 = source[..target].encode_utf16().count();
    let mut app = TestAppContext::single();
    let (view, cx) = app.add_window_view(|view, cx| Editor::new(view, cx));
    cx.update_window_entity(&view, |ed, window, cx| {
        ed.harness_attach_committed_markdown();
        ed.load(source.into(), window, cx);
        ed.set_mode(Mode::Rich, window, cx);
    });
    draw(cx);
    set_caret_utf16(cx, &view, target_utf16);
    let before = editor_proof(&view, cx, 2);
    assert_eq!(before.line_block_kind, Some(ObservedBlockKind::Paragraph));

    cx.update_window_entity(&view, |ed, window, cx| {
        EntityInputHandler::replace_text_in_range(ed, None, "\n", window, cx);
    });
    draw(cx);
    let inserted = source.replacen("Paragraph", "\nParagraph", 1);
    assert_eq!(view.read_with(cx, |ed, app| ed.text(app)), inserted);
    assert_eq!(
        view.read_with(cx, |ed, _| ed.harness_selected_utf16()),
        target_utf16 + 1..target_utf16 + 1
    );
    assert!(view.read_with(cx, |ed, _| ed.harness_index_matches_fresh_parse()));
    let after = editor_proof(&view, cx, 3);
    assert_eq!(after.line_block_id, before.line_block_id);
    assert_eq!(after.parser_runs, before.parser_runs);
    assert_eq!(
        view.read_with(cx, |ed, app| ed.harness_snapshot_parser_counts(app)),
        (0, 0)
    );

    cx.update_window_entity(&view, |ed, window, cx| {
        assert!(ed.undo_command(window, cx));
    });
    draw(cx);
    assert_eq!(view.read_with(cx, |ed, app| ed.text(app)), source);
    assert!(view.read_with(cx, |ed, _| ed.harness_index_matches_fresh_parse()));
    assert_eq!(
        view.read_with(cx, |ed, app| ed.harness_snapshot_parser_counts(app)),
        (0, 0),
        "the exact inverse newline must also stay local"
    );

    cx.update_window_entity(&view, |ed, window, cx| {
        assert!(ed.redo_command(window, cx));
    });
    draw(cx);
    assert_eq!(view.read_with(cx, |ed, app| ed.text(app)), inserted);
    assert!(view.read_with(cx, |ed, _| ed.harness_index_matches_fresh_parse()));
    assert_eq!(
        view.read_with(cx, |ed, app| ed.harness_snapshot_parser_counts(app)),
        (0, 0)
    );

    // Commit a marked-text IME update, then let the coalesced revision build
    // its semantic projection once. Folding, outline lookup and a Rich round
    // trip must all reuse the same committed index.
    let ime_target = inserted.find("Paragraph").unwrap() + "Para".len();
    let ime_utf16 = inserted[..ime_target].encode_utf16().count();
    cx.update_window_entity(&view, |ed, window, cx| {
        EntityInputHandler::replace_and_mark_text_in_range(
            ed,
            Some(ime_utf16..ime_utf16),
            "音",
            Some(1..1),
            window,
            cx,
        );
        EntityInputHandler::unmark_text(ed, window, cx);
    });
    draw(cx);
    let ime_expected = inserted.replacen("Paragraph", "Para音graph", 1);
    assert_eq!(view.read_with(cx, |ed, app| ed.text(app)), ime_expected);
    assert!(view.read_with(cx, |ed, _| ed.harness_index_matches_fresh_parse()));
    assert_eq!(
        view.read_with(cx, |ed, app| ed.harness_snapshot_parser_counts(app)),
        (0, 0)
    );
    view.read_with(cx, |ed, app| ed.harness_build_committed_semantics(app));
    assert_eq!(
        view.read_with(cx, |ed, app| ed.harness_snapshot_parser_counts(app)),
        (1, 0)
    );
    assert!(cx.update_window_entity(&view, |ed, window, cx| {
        ed.toggle_heading_fold(0, window, cx)
    }));
    assert_eq!(
        view.read_with(cx, |ed, app| ed.harness_outline_len(app)),
        ime_expected.len()
    );
    cx.update_window_entity(&view, |ed, window, cx| {
        ed.set_mode(Mode::Source, window, cx);
        ed.set_mode(Mode::Rich, window, cx);
    });
    draw(cx);
    assert_eq!(
        view.read_with(cx, |ed, app| ed.harness_snapshot_parser_counts(app)),
        (1, 0),
        "IME, fold, outline and Rich entry must share one parse"
    );
}

#[test]
fn native_leading_blank_incremental_layout_matches_fresh_with_table_and_eof() {
    let source = "# Head\n\nParagraph with **bold** and [link](note.md).\n\n| A | B |\n| --- | --- |\n| one | two |\n| three | four |\n\nEOF tail stays exact.\n";
    let target = source.find("Paragraph").unwrap();
    let target_utf16 = source[..target].encode_utf16().count();
    let target_line = source[..target]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count();
    let table_line = source[..source.find("| A |").unwrap()]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count();
    let eof_line = source.split('\n').count() - 1;
    let inserted = source.replacen("Paragraph", "\nParagraph", 1);

    let mut app = TestAppContext::single();
    let (view, mut cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    cx.update_window_entity(&view, |ed, window, cx| {
        ed.harness_attach_committed_markdown();
        ed.load(source.into(), window, cx);
        ed.set_mode(Mode::Rich, window, cx);
    });
    draw(&mut cx);
    set_caret_utf16(&mut cx, &view, target_utf16);
    let (font_size, before_rows, before_total, before_current) =
        cx.update_window_entity(&view, |ed, _, _| ed.harness_layout_snapshot());
    assert!(before_current);
    let rebases_before = view.read_with(cx, |ed, _| ed.harness_layout_incremental_rebases());

    cx.update_window_entity(&view, |ed, window, cx| {
        EntityInputHandler::replace_text_in_range(ed, None, "\n", window, cx);
    });
    draw(&mut cx);
    let rebases_after = view.read_with(cx, |ed, _| ed.harness_layout_incremental_rebases());
    assert_eq!(
        rebases_after,
        rebases_before + 1,
        "the real editor edit must hit the incremental NativeLayout rebase"
    );
    let (incremental_font, incremental_rows, incremental_total, incremental_current) =
        cx.update_window_entity(&view, |ed, _, _| ed.harness_layout_snapshot());
    assert!(incremental_current);

    let (fresh_view, mut fresh_cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    fresh_cx.update_window_entity(&fresh_view, |ed, window, cx| {
        ed.harness_attach_committed_markdown();
        ed.load(inserted.clone(), window, cx);
        ed.set_mode(Mode::Rich, window, cx);
    });
    draw(&mut fresh_cx);
    let (fresh_font, fresh_rows, fresh_total, fresh_current) =
        fresh_cx.update_window_entity(&fresh_view, |ed, _, _| ed.harness_layout_snapshot());
    assert!(fresh_current);
    assert_eq!(incremental_font, fresh_font);
    assert_eq!(incremental_rows, fresh_rows);
    assert_eq!(incremental_total, fresh_total);

    let row = |rows: &[(usize, f32, f32)], line: usize| {
        *rows
            .iter()
            .find(|(candidate, _, _)| *candidate == line)
            .unwrap_or_else(|| panic!("layout row for line {line}"))
    };
    let blank_height = font_size * inkling_qa_editor::editor::prose::BODY_LINE_RATIO;
    let paragraph_before = row(&before_rows, target_line);
    let paragraph_after = row(&incremental_rows, target_line + 1);
    let table_before = row(&before_rows, table_line);
    let table_after = row(&incremental_rows, table_line + 1);
    let eof_before = row(&before_rows, eof_line);
    let eof_after = row(&incremental_rows, eof_line + 1);
    for (before, after, label) in [
        (paragraph_before, paragraph_after, "paragraph top"),
        (table_before, table_after, "following table top"),
        (eof_before, eof_after, "EOF row top"),
    ] {
        assert_eq!(before.2, after.2, "{label}: row height must remain exact");
        assert!(
            (after.1 - before.1 - blank_height).abs() < 0.01,
            "{label}: expected one blank-row shift, before={before:?} after={after:?}"
        );
    }
    assert!(
        (incremental_total - before_total - blank_height).abs() < 0.01,
        "the total layout height must grow by exactly one blank row"
    );
}

fn assert_leading_blank_incremental_keeps_suffix_lead(kind: &str, source: &str, suffix: &str) {
    let target = source.find("Paragraph").unwrap();
    let target_utf16 = source[..target].encode_utf16().count();
    let target_line = source[..target]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count();
    let suffix_line = source[..source.find(suffix).unwrap()]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count();
    let inserted = source.replacen("Paragraph", "\nParagraph", 1);

    let mut app = TestAppContext::single();
    let (view, mut cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    cx.update_window_entity(&view, |ed, window, cx| {
        ed.harness_attach_committed_markdown();
        ed.load(source.into(), window, cx);
        ed.set_mode(Mode::Rich, window, cx);
    });
    draw(&mut cx);
    set_caret_utf16(&mut cx, &view, target_utf16);
    let (_, before_rows, before_total, before_current) =
        cx.update_window_entity(&view, |ed, _, _| ed.harness_layout_snapshot());
    assert!(before_current);
    let rebases_before = view.read_with(cx, |ed, _| ed.harness_layout_incremental_rebases());

    cx.update_window_entity(&view, |ed, window, cx| {
        EntityInputHandler::replace_text_in_range(ed, None, "\n", window, cx);
    });
    draw(&mut cx);
    assert_eq!(
        view.read_with(cx, |ed, app| ed.text(app)),
        inserted,
        "{kind}: real edit text"
    );
    let rebases_after = view.read_with(cx, |ed, _| ed.harness_layout_incremental_rebases());
    assert_eq!(
        rebases_after,
        rebases_before + 1,
        "{kind}: the edit must hit the fast path"
    );
    let (_, incremental_rows, incremental_total, incremental_current) =
        cx.update_window_entity(&view, |ed, _, _| ed.harness_layout_snapshot());
    assert!(incremental_current);

    let (fresh_view, mut fresh_cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    fresh_cx.update_window_entity(&fresh_view, |ed, window, cx| {
        ed.harness_attach_committed_markdown();
        ed.load(inserted.clone(), window, cx);
        ed.set_mode(Mode::Rich, window, cx);
    });
    draw(&mut fresh_cx);
    let (_, fresh_rows, fresh_total, fresh_current) =
        fresh_cx.update_window_entity(&fresh_view, |ed, _, _| ed.harness_layout_snapshot());
    assert!(fresh_current);

    let row = |rows: &[(usize, f32, f32)], line: usize| {
        *rows
            .iter()
            .find(|(candidate, _, _)| *candidate == line)
            .unwrap_or_else(|| panic!("layout row for line {line}"))
    };
    let before_suffix = row(&before_rows, suffix_line);
    let incremental_suffix = row(&incremental_rows, suffix_line + 1);
    let fresh_suffix = row(&fresh_rows, suffix_line + 1);
    println!(
        "LEAD_REPRO kind={kind} target_line={target_line} suffix_line={suffix_line} before_suffix={before_suffix:?} incremental_suffix={incremental_suffix:?} fresh_suffix={fresh_suffix:?} before_total={before_total} incremental_total={incremental_total} fresh_total={fresh_total}"
    );
    assert_eq!(incremental_rows, fresh_rows, "{kind}: full row map");
    assert_eq!(incremental_total, fresh_total, "{kind}: total height");
}

#[test]
fn native_leading_blank_incremental_layout_keeps_following_heading_lead() {
    assert_leading_blank_incremental_keeps_suffix_lead(
        "heading",
        "# Head\n\nParagraph body.\n## Next\n\nTail.\n",
        "## Next",
    );
}

#[test]
fn native_leading_blank_incremental_layout_keeps_following_media_lead() {
    assert_leading_blank_incremental_keeps_suffix_lead(
        "media",
        "# Head\n\nParagraph body.\n![Alt](https://example.com/a.png)\n\nTail.\n",
        "![Alt]",
    );
}

#[test]
fn structural_newline_before_non_paragraph_roots_falls_back_exactly() {
    let cases = [
        ("heading", "# Heading\n\nBody\n"),
        ("list", "- item\n- second\n\nBody\n"),
        ("table", "| A | B |\n| --- | --- |\n| one | two |\n\nBody\n"),
        ("fenced", "```rust\nfn note() {}\n```\n\nBody\n"),
    ];
    for (name, source) in cases {
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
        // A live table consumes Enter as cell navigation. Exercise its leading
        // structural newline from Source, then enter Rich to prove the parser
        // fallback owns the exact new source.
        let initial_mode = if name == "table" {
            Mode::Source
        } else {
            Mode::Rich
        };
        cx.update_window_entity(&view, |ed, window, cx| {
            ed.harness_attach_committed_markdown();
            ed.load(source.into(), window, cx);
            ed.set_mode(initial_mode, window, cx);
        });
        draw(cx);
        set_caret_utf16(cx, &view, 0);
        let rebases_before = view.read_with(cx, |ed, _| ed.harness_layout_incremental_rebases());
        cx.update_window_entity(&view, |ed, window, cx| {
            EntityInputHandler::replace_text_in_range(ed, None, "\n", window, cx);
        });
        if initial_mode == Mode::Source {
            cx.update_window_entity(&view, |ed, window, cx| {
                ed.set_mode(Mode::Rich, window, cx);
            });
        }
        draw(cx);
        let expected = format!("\n{source}");
        assert_eq!(
            view.read_with(cx, |ed, app| ed.text(app)),
            expected,
            "{name}"
        );
        assert!(
            view.read_with(cx, |ed, _| ed.harness_index_matches_fresh_parse()),
            "{name}: the fallback index must exactly match the new source"
        );
        assert_eq!(
            view.read_with(cx, |ed, _| ed.harness_selected_utf16()),
            1..1,
            "{name}"
        );
        assert_eq!(
            view.read_with(cx, |ed, app| ed.harness_snapshot_parser_counts(app)),
            (1, 0),
            "{name}: the wider structural shape must commit exactly one parse"
        );
        assert_eq!(
            view.read_with(cx, |ed, _| ed.harness_layout_incremental_rebases()),
            rebases_before,
            "{name}: unsupported structural newlines must stay on full rebuild"
        );
        cx.update_window_entity(&view, |ed, window, cx| {
            assert!(ed.undo_command(window, cx));
        });
        draw(cx);
        assert_eq!(view.read_with(cx, |ed, app| ed.text(app)), source, "{name}");
        assert!(view.read_with(cx, |ed, _| ed.harness_index_matches_fresh_parse()));
        cx.update_window_entity(&view, |ed, window, cx| {
            assert!(ed.redo_command(window, cx));
        });
        draw(cx);
        assert_eq!(
            view.read_with(cx, |ed, app| ed.text(app)),
            expected,
            "{name}"
        );
        assert!(view.read_with(cx, |ed, _| ed.harness_index_matches_fresh_parse()));
    }
}

#[test]
fn native_leading_blank_newline_preserves_crlf_selection_scroll_and_history() {
    let source =
        "# 标题\r\n\r\nParagraph with **bold** and 中文.\r\n\r\n[ref]: https://example.com\r\n";
    let target = source.find("Paragraph").unwrap();
    let target_utf16 = source[..target].encode_utf16().count();
    let mut app = TestAppContext::single();
    let (view, cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    cx.update_window_entity(&view, |ed, window, cx| {
        ed.harness_attach_committed_markdown();
        ed.load(source.into(), window, cx);
        ed.set_mode(Mode::Rich, window, cx);
    });
    draw(cx);
    set_caret_utf16(cx, &view, target_utf16);
    let scroll_before = view.read_with(cx, |ed, _| ed.harness_scroll_y());
    let before = editor_proof(&view, cx, 2);
    cx.update_window_entity(&view, |ed, window, cx| {
        EntityInputHandler::replace_text_in_range(ed, None, "\r\n", window, cx);
    });
    draw(cx);
    let inserted = source.replacen("Paragraph", "\r\nParagraph", 1);
    assert_eq!(view.read_with(cx, |ed, app| ed.text(app)), inserted);
    assert_eq!(
        view.read_with(cx, |ed, _| ed.harness_selected_utf16()),
        target_utf16 + 2..target_utf16 + 2
    );
    assert_eq!(
        view.read_with(cx, |ed, _| ed.harness_scroll_y()),
        scroll_before,
        "a structural newline at the anchored paragraph must not jump the viewport"
    );
    let after = editor_proof(&view, cx, 3);
    assert_eq!(after.line_block_id, before.line_block_id);
    assert_eq!(after.parser_runs, before.parser_runs);
    assert!(view.read_with(cx, |ed, _| ed.harness_index_matches_fresh_parse()));
    assert_eq!(
        view.read_with(cx, |ed, app| ed.harness_snapshot_parser_counts(app)),
        (0, 0)
    );

    cx.update_window_entity(&view, |ed, window, cx| {
        assert!(ed.undo_command(window, cx));
    });
    draw(cx);
    assert_eq!(view.read_with(cx, |ed, app| ed.text(app)), source);
    assert_eq!(
        view.read_with(cx, |ed, _| ed.harness_scroll_y()),
        scroll_before
    );
    assert!(view.read_with(cx, |ed, _| ed.harness_index_matches_fresh_parse()));
    cx.update_window_entity(&view, |ed, window, cx| {
        assert!(ed.redo_command(window, cx));
    });
    draw(cx);
    assert_eq!(view.read_with(cx, |ed, app| ed.text(app)), inserted);
    assert_eq!(
        view.read_with(cx, |ed, _| ed.harness_scroll_y()),
        scroll_before
    );
    assert!(view.read_with(cx, |ed, _| ed.harness_index_matches_fresh_parse()));
}

#[test]
fn native_leading_blank_removal_rejects_nonblank_unowned_lines() {
    let cases = [
        ("reference", "[ref]: https://example.com\nParagraph\n"),
        ("footnote", "[^n]: note\nParagraph\n"),
        ("blockquote", "> \nParagraph\n"),
        ("list", "-\nParagraph\n"),
    ];
    for (name, source) in cases {
        let removed_utf16 = source[..source.find("Paragraph").unwrap()]
            .encode_utf16()
            .count();
        let mut app = TestAppContext::single();
        let (view, cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
        cx.update_window_entity(&view, |ed, window, cx| {
            ed.harness_attach_committed_markdown();
            ed.load(source.into(), window, cx);
            ed.set_mode(Mode::Rich, window, cx);
        });
        draw(cx);
        cx.update_window_entity(&view, |ed, window, cx| {
            EntityInputHandler::set_selected_text_range(ed, 0..removed_utf16, window, cx);
            EntityInputHandler::replace_text_in_range(ed, None, "", window, cx);
        });
        draw(cx);
        assert_eq!(
            view.read_with(cx, |ed, app| ed.text(app)),
            "Paragraph\n",
            "{name}"
        );
        assert!(
            view.read_with(cx, |ed, _| ed.harness_index_matches_fresh_parse()),
            "{name}: deleting a nonblank line must use the exact parser fallback"
        );
        assert_eq!(
            view.read_with(cx, |ed, app| ed.harness_snapshot_parser_counts(app)),
            (1, 0),
            "{name}: an unowned nonblank line cannot be certified as a blank-line rebase"
        );
        cx.update_window_entity(&view, |ed, window, cx| {
            assert!(ed.undo_command(window, cx), "{name}");
        });
        draw(cx);
        assert_eq!(view.read_with(cx, |ed, app| ed.text(app)), source, "{name}");
        assert!(view.read_with(cx, |ed, _| ed.harness_index_matches_fresh_parse()));
        cx.update_window_entity(&view, |ed, window, cx| {
            assert!(ed.redo_command(window, cx), "{name}");
        });
        draw(cx);
        assert_eq!(
            view.read_with(cx, |ed, app| ed.text(app)),
            "Paragraph\n",
            "{name}"
        );
        assert!(view.read_with(cx, |ed, _| ed.harness_index_matches_fresh_parse()));
    }
}

#[test]
fn native_blank_removal_rejects_unique_paragraph_separator() {
    let source = "p1\n\np2\n";
    let blank_start = source.find("\n\n").unwrap() + 1;
    let blank_utf16 = source[..blank_start].encode_utf16().count();
    let mut app = TestAppContext::single();
    let (view, cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    cx.update_window_entity(&view, |ed, window, cx| {
        ed.harness_attach_committed_markdown();
        ed.load(source.into(), window, cx);
        ed.set_mode(Mode::Rich, window, cx);
    });
    draw(cx);

    // Select the exact unique separator byte; setup is explicit so the test
    // cannot delete a neighboring byte.
    cx.update_window_entity(&view, |ed, window, cx| {
        EntityInputHandler::set_selected_text_range(ed, blank_utf16..blank_utf16 + 1, window, cx);
        EntityInputHandler::replace_text_in_range(ed, None, "", window, cx);
    });
    draw(cx);
    assert_eq!(view.read_with(cx, |ed, app| ed.text(app)), "p1\np2\n");
    let merged = editor_proof(&view, cx, 0);
    assert_eq!(merged.line_block_kind, Some(ObservedBlockKind::Paragraph));
    assert_eq!(merged.line_block_lines, Some(0..2));
    assert_eq!(
        merged.block_count, 1,
        "the parser must merge both paragraphs"
    );
    assert!(view.read_with(cx, |ed, _| ed.harness_index_matches_fresh_parse()));
    assert_eq!(
        view.read_with(cx, |ed, app| ed.harness_snapshot_parser_counts(app)),
        (1, 0),
        "the unique paragraph separator must use the exact parser fallback"
    );

    cx.update_window_entity(&view, |ed, window, cx| {
        assert!(ed.undo_command(window, cx));
    });
    draw(cx);
    assert_eq!(view.read_with(cx, |ed, app| ed.text(app)), source);
    assert!(view.read_with(cx, |ed, _| ed.harness_index_matches_fresh_parse()));
    cx.update_window_entity(&view, |ed, window, cx| {
        assert!(ed.redo_command(window, cx));
    });
    draw(cx);
    assert_eq!(view.read_with(cx, |ed, app| ed.text(app)), "p1\np2\n");
    assert!(view.read_with(cx, |ed, _| ed.harness_index_matches_fresh_parse()));
}

fn assert_unicode_blank_index_exact(
    view: &Entity<Editor>,
    cx: &gpui::VisualTestContext,
    context: &str,
) {
    assert!(
        view.read_with(cx, |ed, _| ed.harness_index_matches_fresh_parse()),
        "{context}: retained block, line, markup and link ranges must equal a fresh parse"
    );
}

#[test]
fn native_unicode_blank_exact_newline_splits_third_line() {
    let source = "alpha\n\u{00a0}\n\u{00a0}\n";
    // Locate the third line from its second NBSP instead of deriving a byte
    // offset from character widths.
    let target = source
        .rfind('\u{00a0}')
        .expect("the third line starts with NBSP");
    let target_utf16 = source[..target].encode_utf16().count();
    let mut expected = source.to_owned();
    expected.insert(target, '\n');

    let mut app = TestAppContext::single();
    let (view, cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    cx.update_window_entity(&view, |ed, window, cx| {
        ed.harness_attach_committed_markdown();
        ed.load(source.into(), window, cx);
        ed.set_mode(Mode::Rich, window, cx);
    });
    draw(cx);
    let before = editor_proof(&view, &cx, 0);
    assert_eq!(before.line_block_kind, Some(ObservedBlockKind::Paragraph));
    assert_eq!(before.line_block_lines, Some(0..3));
    assert_eq!(before.block_count, 1);

    set_caret_utf16(cx, &view, target_utf16);
    cx.update_window_entity(&view, |ed, window, cx| {
        EntityInputHandler::replace_text_in_range(ed, None, "\n", window, cx);
    });
    draw(cx);

    assert_eq!(view.read_with(cx, |ed, app| ed.text(app)), expected);
    assert_eq!(
        view.read_with(cx, |ed, _| ed.harness_selected_utf16()),
        target_utf16 + 1..target_utf16 + 1
    );
    let first = editor_proof(&view, &cx, 0);
    let second = editor_proof(&view, &cx, 3);
    assert_eq!(first.line_block_lines, Some(0..2));
    assert_eq!(second.line_block_lines, Some(3..4));
    assert_eq!(first.block_count, 2);
    assert_eq!(second.block_count, 2);
    eprintln!(
        "UNICODE_BLANK exact byte={target} utf16={target_utf16} before={:?} first={:?} second={:?} blocks={} index_exact={}",
        before.line_block_lines,
        first.line_block_lines,
        second.line_block_lines,
        first.block_count,
        view.read_with(cx, |ed, _| ed.harness_index_matches_fresh_parse())
    );
    assert_unicode_blank_index_exact(&view, &cx, "exact fixture after edit");

    cx.update_window_entity(&view, |ed, window, cx| {
        assert!(ed.undo_command(window, cx));
    });
    draw(cx);
    assert_eq!(view.read_with(cx, |ed, app| ed.text(app)), source);
    assert_unicode_blank_index_exact(&view, &cx, "exact fixture after undo");
    cx.update_window_entity(&view, |ed, window, cx| {
        assert!(ed.redo_command(window, cx));
    });
    draw(cx);
    assert_eq!(view.read_with(cx, |ed, app| ed.text(app)), expected);
    assert_unicode_blank_index_exact(&view, &cx, "exact fixture after redo");
}

fn assert_unicode_blank_fast_path_rejects(name: &str, source: &str, target: usize, blank: &str) {
    let eol = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let inserted = format!("{eol}{blank}");
    let mut expected = source.to_owned();
    expected.insert_str(target, &inserted);
    let target_utf16 = source[..target].encode_utf16().count();
    let inserted_utf16 = inserted.encode_utf16().count();
    let unicode_line = line_of_byte(&expected, target + eol.len());

    let mut app = TestAppContext::single();
    let (view, cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    cx.update_window_entity(&view, |ed, window, cx| {
        ed.harness_attach_committed_markdown();
        ed.load(source.into(), window, cx);
        ed.set_mode(Mode::Rich, window, cx);
    });
    draw(cx);
    set_caret_utf16(cx, &view, target_utf16);
    cx.update_window_entity(&view, |ed, window, cx| {
        EntityInputHandler::replace_text_in_range(ed, None, &inserted, window, cx);
    });
    draw(cx);

    assert_eq!(
        view.read_with(cx, |ed, app| ed.text(app)),
        expected,
        "{name}"
    );
    assert_eq!(
        view.read_with(cx, |ed, _| ed.harness_selected_utf16()),
        target_utf16 + inserted_utf16..target_utf16 + inserted_utf16,
        "{name}"
    );
    let adjacent = editor_proof(&view, &cx, unicode_line);
    let index_exact = view.read_with(cx, |ed, _| ed.harness_index_matches_fresh_parse());
    eprintln!(
        "UNICODE_BLANK case={name} byte={target} utf16={target_utf16} line={unicode_line} kind={:?} lines={:?} blocks={} parser_runs={} index_exact={index_exact}",
        adjacent.line_block_kind,
        adjacent.line_block_lines,
        adjacent.block_count,
        adjacent.parser_runs
    );
    assert!(
        index_exact,
        "{name}: retained index must equal a fresh parser"
    );
    assert_eq!(
        adjacent.line_block_kind,
        Some(ObservedBlockKind::Paragraph),
        "{name}: Unicode whitespace remains paragraph content"
    );
    assert_eq!(adjacent.line_block_lines, Some(0..2), "{name}");

    cx.update_window_entity(&view, |ed, window, cx| {
        assert!(ed.undo_command(window, cx), "{name}");
    });
    draw(cx);
    assert_eq!(view.read_with(cx, |ed, app| ed.text(app)), source, "{name}");
    assert_unicode_blank_index_exact(&view, &cx, name);
    cx.update_window_entity(&view, |ed, window, cx| {
        assert!(ed.redo_command(window, cx), "{name}");
    });
    draw(cx);
    assert_eq!(
        view.read_with(cx, |ed, app| ed.text(app)),
        expected,
        "{name}"
    );
    assert_unicode_blank_index_exact(&view, &cx, name);
}

#[test]
fn native_unicode_blank_fast_path_rejects_nbsp_after_alpha() {
    let source = "alpha\n";
    let target = source.find("alpha").expect("alpha") + "alpha".len();
    assert_unicode_blank_fast_path_rejects("NBSP", source, target, "\u{00a0}");
}

#[test]
fn native_unicode_blank_fast_path_rejects_ideographic_space_after_alpha() {
    let source = "alpha\n";
    let target = source.find("alpha").expect("alpha") + "alpha".len();
    assert_unicode_blank_fast_path_rejects("ideographic space", source, target, "\u{3000}");
}

#[test]
fn native_unicode_blank_fast_path_rejects_form_feed_after_alpha() {
    let source = "alpha\n";
    let target = source.find("alpha").expect("alpha") + "alpha".len();
    assert_unicode_blank_fast_path_rejects("form feed", source, target, "\u{000c}");
}

#[test]
fn native_unicode_blank_fast_path_rejects_crlf_nbsp_after_alpha() {
    let source = "alpha\r\n";
    let target = source.find("alpha").expect("alpha") + "alpha".len();
    assert_unicode_blank_fast_path_rejects("CRLF NBSP", source, target, "\u{00a0}");
}

#[test]
fn native_unicode_blank_ime_nbsp_commit_is_index_exact() {
    let source = "alpha\n";
    let target = source.find("alpha").expect("alpha") + "alpha".len();
    let target_utf16 = source[..target].encode_utf16().count();
    let inserted = "\n\u{00a0}";
    let mut expected = source.to_owned();
    expected.insert_str(target, inserted);

    let mut app = TestAppContext::single();
    let (view, cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    cx.update_window_entity(&view, |ed, window, cx| {
        ed.harness_attach_committed_markdown();
        ed.load(source.into(), window, cx);
        ed.set_mode(Mode::Rich, window, cx);
    });
    draw(cx);
    set_caret_utf16(cx, &view, target_utf16);
    cx.update_window_entity(&view, |ed, window, cx| {
        EntityInputHandler::replace_and_mark_text_in_range(
            ed,
            Some(target_utf16..target_utf16),
            inserted,
            Some(inserted.encode_utf16().count()..inserted.encode_utf16().count()),
            window,
            cx,
        );
        EntityInputHandler::unmark_text(ed, window, cx);
    });
    draw(cx);

    assert_eq!(view.read_with(cx, |ed, app| ed.text(app)), expected);
    let adjacent = editor_proof(&view, &cx, 1);
    eprintln!(
        "UNICODE_BLANK case=IME NBSP byte={target} utf16={target_utf16} line=1 kind={:?} lines={:?} blocks={} parser_runs={} index_exact={}",
        adjacent.line_block_kind,
        adjacent.line_block_lines,
        adjacent.block_count,
        adjacent.parser_runs,
        view.read_with(cx, |ed, _| ed.harness_index_matches_fresh_parse())
    );
    assert_eq!(adjacent.line_block_kind, Some(ObservedBlockKind::Paragraph));
    assert_unicode_blank_index_exact(&view, &cx, "IME NBSP commit");
    cx.update_window_entity(&view, |ed, window, cx| {
        assert!(ed.undo_command(window, cx));
    });
    draw(cx);
    assert_eq!(view.read_with(cx, |ed, app| ed.text(app)), source);
    assert_unicode_blank_index_exact(&view, &cx, "IME NBSP undo");
    cx.update_window_entity(&view, |ed, window, cx| {
        assert!(ed.redo_command(window, cx));
    });
    draw(cx);
    assert_eq!(view.read_with(cx, |ed, app| ed.text(app)), expected);
    assert_unicode_blank_index_exact(&view, &cx, "IME NBSP redo");
}
