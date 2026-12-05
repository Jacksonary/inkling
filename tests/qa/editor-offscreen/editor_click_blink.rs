//! Focused headless checks for blank-area caret seating and the Source/Native
//! caret blink state. Zorite's internal caret remains vendor-owned; the host
//! check covers only its surrounding scroll viewport fallback.

use std::time::Duration;

use crate::editor::{Editor, Mode, RichSurface};
use gpui::{
    Entity, EntityInputHandler, Focusable, Modifiers, TestAppContext, VisualContext, point, px,
};

fn draw(cx: &mut gpui::VisualTestContext) {
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
}

fn text(view: &Entity<Editor>, cx: &TestAppContext) -> String {
    view.read_with(cx, |editor, app| editor.text(app))
}

fn selection(view: &Entity<Editor>, cx: &mut gpui::VisualTestContext) -> std::ops::Range<usize> {
    cx.update_window_entity(view, |editor, window, cx| {
        EntityInputHandler::selected_text_range(editor, false, window, cx)
            .expect("editor exposes its exact source selection")
            .range
    })
}

fn focused(view: &Entity<Editor>, cx: &mut gpui::VisualTestContext) -> bool {
    cx.update(|window, app| view.read(app).focus_handle(app).is_focused(window))
}

fn load(view: &Entity<Editor>, cx: &mut gpui::VisualTestContext, source: &str, mode: Mode) {
    cx.update_window_entity(view, |editor, window, cx| {
        window.activate_window();
        editor.load(source.to_owned(), window, cx);
        editor.set_mode(mode, window, cx);
    });
    cx.run_until_parked();
    draw(cx);
}

fn scroll_to_bottom(cx: &mut gpui::VisualTestContext) {
    let center = cx.update(|window, _| window.bounds().center());
    cx.simulate_event(gpui::ScrollEvent {
        position: center,
        delta: gpui::ScrollDelta::Pixels(point(px(0.), -px(1_000_000.))),
        modifiers: Modifiers::default(),
        touch_phase: gpui::TouchPhase::Moved,
        source: gpui::ScrollSource::Pointer,
    });
    draw(cx);
}

fn click_blank_bottom_center(cx: &mut gpui::VisualTestContext) {
    let viewport = cx.update(|window, _| window.viewport_size());
    let target = point(
        px(f32::from(viewport.width) * 0.5),
        viewport.height - px(5.),
    );
    cx.simulate_mouse_move(target, None, Modifiers::default());
    draw(cx);
    cx.simulate_click(target, Modifiers::default());
    draw(cx);
}

fn assert_blank_click_seats_document_end(mode: Mode) {
    let mut app = TestAppContext::single();
    let (view, mut cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    let source = if mode == Mode::Rich {
        (0..1_650)
            .map(|line| format!("line {line:04} native rich\n"))
            .collect::<String>()
    } else {
        (0..120)
            .map(|line| format!("line {line:03} source\n"))
            .collect::<String>()
    };
    load(&view, &mut cx, &source, mode);
    assert_eq!(
        view.read_with(&cx.cx, |editor, _| editor.rich_surface()),
        (mode == Mode::Rich).then_some(RichSurface::Native)
    );
    scroll_to_bottom(&mut cx);
    click_blank_bottom_center(&mut cx);

    let byte_end = source.len();
    let utf16_end = source.encode_utf16().count();
    assert_eq!(selection(&view, &mut cx), utf16_end..utf16_end);
    assert!(focused(&view, &mut cx));
    view.read_with(&cx.cx, |editor, app| {
        assert_eq!(editor.selection_range(app), byte_end..byte_end);
        assert_eq!(editor.persistable_text(app).as_bytes(), source.as_bytes());
    });
    assert!(
        view.read_with(&cx.cx, |editor, _| editor.caret_blink_visible()),
        "{mode:?} caret starts visible after a click"
    );
}

#[test]
fn source_blank_click_focuses_and_seats_the_end() {
    assert_blank_click_seats_document_end(Mode::Source);
}

#[test]
fn native_rich_blank_click_focuses_and_seats_the_end() {
    assert_blank_click_seats_document_end(Mode::Rich);
}

fn assert_blink_lifecycle(mode: Mode) {
    let mut app = TestAppContext::single();
    let (view, mut cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    let source = if mode == Mode::Rich {
        (0..1_650)
            .map(|line| format!("line {line:04} blink\n"))
            .collect::<String>()
    } else {
        "first line\nsecond line\n".to_owned()
    };
    load(&view, &mut cx, &source, mode);
    if mode == Mode::Rich {
        scroll_to_bottom(&mut cx);
    }
    click_blank_bottom_center(&mut cx);
    assert!(focused(&view, &mut cx));
    assert!(view.read_with(&cx.cx, |editor, _| editor.caret_blink_visible()));

    cx.executor().advance_clock(Duration::from_millis(600));
    cx.run_until_parked();
    assert!(!view.read_with(&cx.cx, |editor, _| editor.caret_blink_visible()));

    // Restart the phase repeatedly; only the replacement timer may advance it.
    for _ in 0..3 {
        cx.update_window_entity(&view, |editor, window, cx| {
            EntityInputHandler::replace_text_in_range(editor, None, "", window, cx);
        });
    }
    assert!(view.read_with(&cx.cx, |editor, _| editor.caret_blink_visible()));
    cx.executor().advance_clock(Duration::from_millis(600));
    cx.run_until_parked();
    assert!(
        !view.read_with(&cx.cx, |editor, _| editor.caret_blink_visible()),
        "reset must not leave duplicate timers behind"
    );

    let selected = selection(&view, &mut cx);
    let select_end = selected.start.max(1);
    cx.update_window_entity(&view, |editor, window, cx| {
        EntityInputHandler::set_selected_text_range(
            editor,
            select_end.saturating_sub(1)..select_end,
            window,
            cx,
        );
    });
    draw(&mut cx);
    assert_eq!(
        selection(&view, &mut cx).len(),
        1,
        "the lifecycle check needs a non-empty selection"
    );
    assert!(!view.read_with(&cx.cx, |editor, _| editor.caret_blink_visible()));
    cx.executor().advance_clock(Duration::from_millis(600));
    cx.run_until_parked();
    assert!(
        !view.read_with(&cx.cx, |editor, _| editor.caret_blink_visible()),
        "a non-empty selection hides the caret"
    );

    cx.update(|window, app| window.blur(app));
    draw(&mut cx);
    assert!(!view.read_with(&cx.cx, |editor, _| editor.caret_blink_visible()));
}

#[test]
fn source_blink_resets_and_stops_for_selection_and_blur() {
    assert_blink_lifecycle(Mode::Source);
}

#[test]
fn native_rich_blink_resets_and_stops_for_selection_and_blur() {
    assert_blink_lifecycle(Mode::Rich);
}

#[test]
fn empty_source_and_native_rich_click_seat_zero() {
    let mut app = TestAppContext::single();
    let (view, mut cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    load(&view, &mut cx, "", Mode::Source);
    let viewport = cx.update(|window, _| window.viewport_size());
    cx.simulate_click(viewport.center(), Modifiers::default());
    draw(&mut cx);
    assert_eq!(selection(&view, &mut cx), 0..0);
    assert!(focused(&view, &mut cx));

    let (rich_view, mut rich_cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    load(&rich_view, &mut rich_cx, "", Mode::Rich);
    assert_eq!(
        rich_view.read_with(&rich_cx.cx, |editor, _| editor.rich_surface()),
        Some(RichSurface::Native)
    );
    let viewport = rich_cx.update(|window, _| window.viewport_size());
    rich_cx.simulate_click(viewport.center(), Modifiers::default());
    draw(&mut rich_cx);
    assert_eq!(selection(&rich_view, &mut rich_cx), 0..0);
    assert_eq!(text(&rich_view, &rich_cx.cx), "");
}

#[test]
fn zorite_below_document_click_seats_text_end() {
    let mut app = TestAppContext::single();
    let (view, mut cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    let source = "short Zorite note\nwith two lines\n";
    cx.update_window_entity(&view, |editor, _, _| editor.enable_zorite_comparison());
    load(&view, &mut cx, source, Mode::Rich);
    assert_eq!(
        view.read_with(&cx.cx, |editor, _| editor.rich_surface()),
        Some(RichSurface::Zorite)
    );
    scroll_to_bottom(&mut cx);
    click_blank_bottom_center(&mut cx);
    let byte_end = source.len();
    let utf16_end = source.encode_utf16().count();
    assert_eq!(selection(&view, &mut cx), utf16_end..utf16_end);
    view.read_with(&cx.cx, |editor, app| {
        assert_eq!(editor.selection_range(app), byte_end..byte_end);
        assert_eq!(editor.persistable_text(app).as_bytes(), source.as_bytes());
    });
}

#[test]
fn zorite_outer_gutter_click_uses_the_host_fallback() {
    let mut app = TestAppContext::single();
    let (view, mut cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    let source = "first Zorite line\nsecond line\n";
    cx.update_window_entity(&view, |editor, _, _| editor.enable_zorite_comparison());
    load(&view, &mut cx, source, Mode::Rich);
    let target = point(px(2.), px(40.));
    cx.simulate_click(target, Modifiers::default());
    draw(&mut cx);
    assert_eq!(selection(&view, &mut cx), 0..0);
    assert_eq!(text(&view, &cx.cx), source);
}
