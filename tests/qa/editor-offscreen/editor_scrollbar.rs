//! Focused integration checks for the editor's right-edge vertical scrollbar.
//!
//! These use GPUI's headless window so the pointer goes through the same
//! overlay hitbox, drag capture, native prepaint, and EntityInputHandler path
//! as the application.

use std::ops::Range;

use crate::editor::{Editor, Mode, RichSurface};
use gpui::{Entity, EntityInputHandler, Modifiers, TestAppContext, VisualContext, point, px};

fn draw(cx: &mut gpui::VisualTestContext) {
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
}

fn prose(lines: usize) -> String {
    let mut text = String::with_capacity(lines * 28);
    for line in 0..lines {
        text.push_str(&format!("line {line:04} alpha beta gamma\n"));
    }
    text
}

fn utf16(value: &str, byte: usize) -> usize {
    value[..byte].encode_utf16().count()
}

fn set_selection(view: &Entity<Editor>, cx: &mut gpui::VisualTestContext, selection: Range<usize>) {
    cx.update_window_entity(view, |editor, window, cx| {
        EntityInputHandler::set_selected_text_range(editor, selection, window, cx);
    });
    draw(cx);
}

fn selection(view: &Entity<Editor>, cx: &mut gpui::VisualTestContext) -> Range<usize> {
    cx.update_window_entity(view, |editor, window, cx| {
        EntityInputHandler::selected_text_range(editor, false, window, cx)
            .expect("editor exposes its exact source selection")
            .range
    })
}

fn click_scrollbar(view: &Entity<Editor>, cx: &mut gpui::VisualTestContext) {
    let viewport = cx.update(|window, _| window.viewport_size());
    let target = point(
        viewport.width - px(6.),
        px(f32::from(viewport.height) * 0.5),
    );
    // The overlay checks its hitbox's hover state on mouse down, so establish
    // that state in the preceding frame just as a real pointer move does.
    cx.simulate_mouse_move(target, None, Modifiers::default());
    draw(cx);
    cx.simulate_click(target, Modifiers::default());
    draw(cx);
    let _ = view;
}

fn assert_track_click_preserves_source_state(mode: Mode, expected_surface: Option<RichSurface>) {
    let mut app = TestAppContext::single();
    let (view, mut cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    let original = prose(if mode == Mode::Rich { 1_600 } else { 400 });
    cx.update_window_entity(&view, |editor, window, cx| {
        editor.load(original.clone(), window, cx);
        editor.set_mode(mode, window, cx);
    });
    draw(&mut cx);
    assert_eq!(
        view.read_with(&cx.cx, |editor, _| editor.rich_surface()),
        expected_surface
    );

    let start = original.find("alpha").expect("fixture selection") - 1;
    let end = start + " alpha beta".len();
    let selected = utf16(&original, start)..utf16(&original, end);
    set_selection(&view, &mut cx, selected.clone());

    let anchor_before = cx.update_window_entity(&view, |editor, _, cx| editor.viewport_anchor(cx));
    let text_before = view.read_with(&cx.cx, |editor, app| editor.text(app));
    click_scrollbar(&view, &mut cx);
    let anchor_after = cx.update_window_entity(&view, |editor, _, cx| editor.viewport_anchor(cx));

    assert!(
        anchor_after.source_line > anchor_before.source_line,
        "the passive track must move the viewport through the owner setter"
    );
    assert_eq!(
        view.read_with(&cx.cx, |editor, app| editor.text(app)),
        text_before,
        "moving the viewport must not touch document data"
    );
    assert_eq!(
        selection(&view, &mut cx),
        selected,
        "a track click must preserve the exact caret/selection range"
    );

    cx.update_window_entity(&view, |editor, window, cx| {
        EntityInputHandler::replace_text_in_range(editor, None, "X", window, cx);
    });
    draw(&mut cx);
    let expected = format!("{}X{}", &original[..start], &original[end..]);
    assert_eq!(
        view.read_with(&cx.cx, |editor, app| editor.text(app)),
        expected,
        "typing after a track click must still replace the preserved selection"
    );
}

#[test]
fn source_scrollbar_track_is_passive_and_preserves_selection() {
    assert_track_click_preserves_source_state(Mode::Source, None);
}

#[test]
fn native_rich_scrollbar_track_is_passive_and_preserves_selection() {
    assert_track_click_preserves_source_state(Mode::Rich, Some(RichSurface::Native));
}

#[test]
fn text_outside_the_hot_zone_still_positions_the_caret() {
    let mut app = TestAppContext::single();
    let (view, mut cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    let original = prose(400);
    cx.update_window_entity(&view, |editor, window, cx| {
        editor.load(original.clone(), window, cx);
        editor.set_mode(Mode::Source, window, cx);
    });
    draw(&mut cx);

    let start = original.find("alpha").expect("fixture selection") - 1;
    let selected = utf16(&original, start)..utf16(&original, start + 5);
    set_selection(&view, &mut cx, selected);
    assert!(selection(&view, &mut cx).start < selection(&view, &mut cx).end);

    let viewport = cx.update(|window, _| window.viewport_size());
    let text_point = point(
        px(f32::from(viewport.width) * 0.5),
        px(f32::from(viewport.height) * 0.25),
    );
    cx.simulate_mouse_move(text_point, None, Modifiers::default());
    draw(&mut cx);
    cx.simulate_click(text_point, Modifiers::default());
    draw(&mut cx);

    let caret = selection(&view, &mut cx);
    assert_eq!(
        caret.start, caret.end,
        "the 12 px right-edge overlay must not consume pointer input elsewhere"
    );
    assert_eq!(
        view.read_with(&cx.cx, |editor, app| editor.text(app)),
        original,
        "positioning the caret is not a document edit"
    );
}

#[test]
fn zorite_scrollbar_uses_its_negative_scroll_handle() {
    let mut app = TestAppContext::single();
    let (view, mut cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    let original = prose(400);
    cx.update_window_entity(&view, |editor, window, cx| {
        editor.enable_zorite_comparison();
        editor.load(original.clone(), window, cx);
        editor.set_mode(Mode::Rich, window, cx);
    });
    draw(&mut cx);
    assert_eq!(
        view.read_with(&cx.cx, |editor, _| editor.rich_surface()),
        Some(RichSurface::Zorite)
    );

    let before = cx.update_window_entity(&view, |editor, _, cx| editor.viewport_anchor(cx));
    click_scrollbar(&view, &mut cx);
    let after = cx.update_window_entity(&view, |editor, _, cx| editor.viewport_anchor(cx));
    assert!(
        after.source_line > before.source_line,
        "Zorite must map the positive scrollbar offset onto its negative ScrollHandle"
    );
    assert_eq!(
        view.read_with(&cx.cx, |editor, app| editor.text(app)),
        original,
        "Zorite scrolling must preserve the exact Markdown source"
    );
}
