//! GUI acceptance for the in-document Native Rich GFM table editor.
//!
//! The editor's Rich policy sends tables with many source rows to the Native
//! surface. These probes use GPUI's headless `TestAppContext`, so every click,
//! key command, scroll, source edit, and undo goes through the same hit testing
//! and transaction path as the application.

use std::time::{Duration, Instant};

use gpui::{Entity, EntityInputHandler, Modifiers, TestAppContext, VisualContext};
use inkling_qa_editor::editor::{Editor, Mode, RichSurface};

const TABLE_LINE: usize = 0;

fn draw(cx: &mut gpui::VisualTestContext) {
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
}

fn text(view: &Entity<Editor>, cx: &gpui::VisualTestContext) -> String {
    view.read_with(&cx.cx, |ed, app| ed.text(app))
}

fn type_text(view: &Entity<Editor>, cx: &mut gpui::VisualTestContext, value: &str) {
    cx.update_window_entity(view, |ed, window, cx| {
        EntityInputHandler::replace_text_in_range(ed, None, value, window, cx);
    });
    draw(cx);
}

fn native_editor(cx: &gpui::VisualTestContext, view: &Entity<Editor>) {
    assert_eq!(
        view.read_with(&cx.cx, |ed, _| ed.rich_surface()),
        Some(RichSurface::Native),
        "dense table fixtures must exercise the Native Rich surface"
    );
}

#[test]
fn native_table_click_navigation_escape_and_undo_are_source_exact() {
    let mut app = TestAppContext::single();
    let (view, mut cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    let mut original = String::from("| H1 | H2 |\n| --- | --- |\n| a | b |\n| c | d |\n");
    for row in 0..120 {
        original.push_str(&format!("| x{row} | y{row} |\n"));
    }
    original.push_str("\n\nafter unrelated\n");

    let started = Instant::now();
    cx.update_window_entity(&view, |ed, window, cx| {
        ed.load(original.clone(), window, cx);
        ed.set_mode(Mode::Rich, window, cx);
    });
    draw(&mut cx);
    let load = started.elapsed();
    native_editor(&cx, &view);

    let first = view
        .read_with(&cx.cx, |ed, _| ed.table_cell_bounds(TABLE_LINE, 1, 0))
        .expect("first body cell is painted at the table start");
    cx.simulate_click(first.center(), Modifiers::default());
    draw(&mut cx);

    // Seat the caret explicitly at the end of the clicked cell. This keeps the
    // assertion about the source byte stable if text shaping changes.
    let a_end = original.find("| a | b |").expect("first body row") + "| a".len();
    let a_end_utf16 = original[..a_end].encode_utf16().count();
    cx.update_window_entity(&view, |ed, window, cx| {
        EntityInputHandler::set_selected_text_range(ed, a_end_utf16..a_end_utf16, window, cx);
    });
    type_text(&view, &mut cx, "Z");

    let expected = original.replacen("| a | b |", "| aZ | b |", 1);
    assert_eq!(text(&view, &cx), expected);

    cx.simulate_keystrokes("tab");
    draw(&mut cx);
    type_text(&view, &mut cx, "Q");
    let expected = expected.replacen("| aZ | b |", "| aZ | bQ |", 1);
    assert_eq!(text(&view, &cx), expected);

    cx.simulate_keystrokes("enter");
    draw(&mut cx);
    type_text(&view, &mut cx, "E");
    let expected = expected.replacen("| c | d |", "| c | dE |", 1);
    assert_eq!(text(&view, &cx), expected);

    cx.simulate_keystrokes("shift-tab");
    draw(&mut cx);
    type_text(&view, &mut cx, "C");
    let expected = expected.replacen("| c | dE |", "| cC | dE |", 1);
    assert_eq!(text(&view, &cx), expected);

    cx.simulate_keystrokes("escape");
    draw(&mut cx);
    assert!(
        view.read_with(&cx.cx, |ed, _| ed.can_undo()),
        "cell edits must enter the shared document undo history"
    );
    let undone = cx.update_window_entity(&view, |ed, window, cx| ed.undo_command(window, cx));
    draw(&mut cx);
    assert!(undone);
    assert_eq!(
        text(&view, &cx),
        original
            .replacen("| a | b |", "| aZ | bQ |", 1)
            .replacen("| c | d |", "| c | dE |", 1),
        "undo after Escape must reverse the final cell transaction while preserving earlier edits"
    );

    eprintln!(
        "NATIVE_TABLE rows=121 bytes={} load_mode_ms={:.2} click_nav_undo_ms={:.2} surface=native fidelity=exact",
        original.len(),
        load.as_secs_f64() * 1000.0,
        started.elapsed().as_secs_f64() * 1000.0,
    );
    assert!(
        load < Duration::from_secs(2),
        "a 121-row native table should enter Rich within 2 s; got {load:?}"
    );
}

struct LargeTable {
    source: String,
    table_line: usize,
    table_row: usize,
    cell_range: std::ops::Range<usize>,
    rows: usize,
}

fn large_table() -> LargeTable {
    const PREFIX: &str = "# Large Native Table\n\nIntro before the table.\n\n";
    const SUFFIX: &str = "\n\nTrailing paragraph stays byte exact.\n";
    const ROWS: usize = 50_000;
    const TARGET_DATA_ROW: usize = ROWS - 64;

    let mut source = String::with_capacity(5 << 20);
    source.push_str(PREFIX);
    let table_line = PREFIX.bytes().filter(|byte| *byte == b'\n').count();
    source.push_str("| id | item | payload | note |\n| --- | --- | --- | --- |\n");
    let mut cell_range = 0..0;
    for row in 0..ROWS {
        if row == TARGET_DATA_ROW {
            source.push_str(&format!("| {row:05} | "));
            let start = source.len();
            source.push_str(&format!("目标{row:05}"));
            cell_range = start..source.len();
            source.push_str(&format!(
                " | payload-{row:05}-abcdefghijklmnopqrstuvwxyz0123456789 | note-{row:05} |\n"
            ));
        } else {
            source.push_str(&format!(
                "| {row:05} | item-{row:05} | payload-{row:05}-abcdefghijklmnopqrstuvwxyz0123456789 | note-{row:05} |\n"
            ));
        }
    }
    source.push_str(SUFFIX);

    LargeTable {
        source,
        table_line,
        // Header is visual row zero; delimiter rows are not rendered.
        table_row: TARGET_DATA_ROW + 1,
        cell_range,
        rows: ROWS + 1,
    }
}

#[test]
fn native_large_table_scrolls_near_end_and_edits_one_cell_with_exact_bytes() {
    let fixture = large_table();
    assert!(
        (4 << 20..7 << 20).contains(&fixture.source.len()),
        "large fixture should be roughly 5 MiB; got {} bytes",
        fixture.source.len()
    );
    let original = fixture.source;

    let mut app = TestAppContext::single();
    let (view, mut cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    let started = Instant::now();
    cx.update_window_entity(&view, |ed, window, cx| {
        ed.load(original.clone(), window, cx);
        ed.set_mode(Mode::Rich, window, cx);
    });
    draw(&mut cx);
    let load = started.elapsed();
    native_editor(&cx, &view);
    assert_eq!(
        view.read_with(&cx.cx, |ed, app| ed.line_count(app)),
        original.split('\n').count(),
        "Native Rich must retain the complete long table source"
    );
    assert_eq!(text(&view, &cx), original);

    // Move the target row to the viewport center. This uses the same public
    // scroll event and screen-to-source mapping as a wheel action.
    let first_body_row = view
        .read_with(&cx.cx, |ed, _| {
            ed.table_cell_bounds(fixture.table_line, 1, 0)
        })
        .expect("first body row is painted beside the table header");
    let second_body_row = view
        .read_with(&cx.cx, |ed, _| {
            ed.table_cell_bounds(fixture.table_line, 2, 0)
        })
        .expect("second body row is painted beside the table header");
    let row_height = f32::from(second_body_row.origin.y - first_body_row.origin.y);
    let viewport = cx.update(|window, _| {
        gpui::Bounds::new(
            gpui::point(gpui::px(0.), gpui::px(0.)),
            window.viewport_size(),
        )
    });
    let center_y = f32::from(viewport.center().y);
    let target_screen_y =
        f32::from(first_body_row.origin.y) + (fixture.table_row - 1) as f32 * row_height;
    let scroll_delta = target_screen_y - center_y;
    let scroll_started = Instant::now();
    cx.simulate_event(gpui::ScrollEvent {
        position: viewport.center(),
        delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.), -gpui::px(scroll_delta))),
        modifiers: Modifiers::default(),
        touch_phase: gpui::TouchPhase::Moved,
        source: gpui::ScrollSource::Pointer,
    });
    draw(&mut cx);

    assert!(
        view.read_with(&cx.cx, |ed, _| ed.table_cell_bounds(
            fixture.table_line,
            0,
            0
        ))
        .is_none(),
        "after scrolling near the 50,000th row the table header must be outside the painted viewport"
    );
    let mut target = None;
    for _ in 0..4 {
        let painted = view.read_with(&cx.cx, |ed, _| {
            ed.table_cell_bounds(fixture.table_line, fixture.table_row, 1)
        });
        let residual = if let Some(cell) = painted {
            if cell.top() >= viewport.top() && cell.bottom() <= viewport.bottom() {
                target = Some(cell);
                break;
            }
            f32::from(cell.center().y) - center_y
        } else {
            let nearest = view.read_with(&cx.cx, |ed, _| {
                (fixture.table_row.saturating_sub(100)..fixture.table_row + 100)
                    .filter(|&row| ed.table_cell_bounds(fixture.table_line, row, 1).is_some())
                    .min_by_key(|row| row.abs_diff(fixture.table_row))
            });
            let Some(nearest) = nearest else {
                break;
            };
            (fixture.table_row as isize - nearest as isize) as f32 * row_height
        };
        cx.simulate_event(gpui::ScrollEvent {
            position: viewport.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.), -gpui::px(residual))),
            modifiers: Modifiers::default(),
            touch_phase: gpui::TouchPhase::Moved,
            source: gpui::ScrollSource::Pointer,
        });
        draw(&mut cx);
    }
    let scroll = scroll_started.elapsed();
    eprintln!(
        "NATIVE_TABLE_LARGE rows={} bytes={} load_mode_ms={:.2} scroll_ms={:.2} target_painted={} surface=native fidelity=exact",
        fixture.rows,
        original.len(),
        load.as_secs_f64() * 1000.0,
        scroll.as_secs_f64() * 1000.0,
        target.is_some(),
    );
    let target = target.expect("the late target cell is fully visible after scrolling");
    assert!(target.left() >= viewport.left() && target.right() <= viewport.right());

    let edit_started = Instant::now();
    cx.simulate_click(target.center(), Modifiers::default());
    draw(&mut cx);
    let clicked = view.read_with(&cx.cx, |ed, app| ed.selection_range(app));
    assert!(clicked.is_empty());
    assert!(
        (fixture.cell_range.start..=fixture.cell_range.end).contains(&clicked.start),
        "clicked source selection {clicked:?} must be in {:?}",
        fixture.cell_range
    );
    let cell_start_utf16 = original[..fixture.cell_range.start].encode_utf16().count();
    let cell_end_utf16 = original[..fixture.cell_range.end].encode_utf16().count();
    cx.update_window_entity(&view, |ed, window, cx| {
        EntityInputHandler::set_selected_text_range(
            ed,
            cell_start_utf16..cell_end_utf16,
            window,
            cx,
        );
    });
    // The unescaped pipe must be normalized to a GFM cell-safe escaped pipe.
    type_text(&view, &mut cx, "中文|");
    let edit = edit_started.elapsed();

    let replacement = "中文\\|";
    let expected = format!(
        "{}{}{}",
        &original[..fixture.cell_range.start],
        replacement,
        &original[fixture.cell_range.end..]
    );
    let edited = text(&view, &cx);
    assert_eq!(edited, expected);
    assert_eq!(
        &edited[..fixture.cell_range.start],
        &original[..fixture.cell_range.start]
    );
    let suffix_start = fixture.cell_range.start + replacement.len();
    assert_eq!(&edited[suffix_start..], &original[fixture.cell_range.end..]);

    let undo_started = Instant::now();
    let undone = cx.update_window_entity(&view, |ed, window, cx| ed.undo_command(window, cx));
    let undo = undo_started.elapsed();
    draw(&mut cx);
    assert!(undone, "the late-table cell edit must be undoable");
    assert_eq!(text(&view, &cx), original);
    assert_eq!(text(&view, &cx).len(), original.len());

    eprintln!(
        "NATIVE_TABLE_LARGE rows={} bytes={} load_mode_ms={:.2} scroll_ms={:.2} edit_ms={:.2} undo_ms={:.2} painted_rows=bounded surface=native fidelity=exact",
        fixture.rows,
        original.len(),
        load.as_secs_f64() * 1000.0,
        scroll.as_secs_f64() * 1000.0,
        edit.as_secs_f64() * 1000.0,
        undo.as_secs_f64() * 1000.0,
    );
    assert!(
        load < Duration::from_secs(10),
        "a 50,000-row table should enter Rich within a bounded 10 s on the QA host; got {load:?}"
    );
    assert!(
        scroll < Duration::from_secs(2),
        "scrolling to a late table row should stay below 2 s; got {scroll:?}"
    );
    assert!(
        edit < Duration::from_secs(2),
        "one late-table cell edit should stay below 2 s; got {edit:?}"
    );
    assert!(
        undo < Duration::from_secs(2),
        "undoing one late-table cell edit should stay below 2 s; got {undo:?}"
    );
}
