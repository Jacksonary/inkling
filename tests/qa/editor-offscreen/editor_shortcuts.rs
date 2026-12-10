use crate::editor::{Editor, Mode, RichSurface};
use gpui::{
    EntityInputHandler, Modifiers, ScrollDelta, ScrollEvent, ScrollSource, TestAppContext,
    TouchPhase, VisualContext, VisualTestContext, point, px,
};

fn draw(cx: &mut VisualTestContext) {
    cx.update(|window, cx| window.draw(cx).clear(cx));
    cx.run_until_parked();
}

/// Generated large Native Rich fixture. It is intentionally not a checked-in
/// 1,650-line blob: the routing regression only needs a document large enough
/// to exercise the rich preparation and viewport paths.
fn large_native_rich_fixture() -> String {
    let mut source = String::from("TARGET opening paragraph.\n\n");
    for line in 0..1_650 {
        source.push_str(&format!(
            "## Section {line}\n\nLine {line} alpha beta gamma.\n\n"
        ));
    }
    source
}

fn select_marker(view: &gpui::Entity<Editor>, cx: &mut VisualTestContext) {
    cx.update_window_entity(view, |editor, window, cx| {
        EntityInputHandler::set_selected_text_range(editor, 0..6, window, cx);
    });
    draw(cx);
}

#[test]
fn native_rich_large_document_routes_shortcuts_undo_and_scroll() {
    let modifier = if cfg!(target_os = "macos") {
        "cmd"
    } else {
        "ctrl"
    };
    let source = large_native_rich_fixture();
    let mut app = TestAppContext::single();
    app.update(crate::app::bind_keys);
    let (view, cx) = app.add_window_view(Editor::new);
    cx.update_window_entity(&view, |editor, window, cx| {
        window.activate_window();
        editor.load(source.clone(), window, cx);
        editor.set_mode(Mode::Rich, window, cx);
        editor.focus(window, cx);
        assert_eq!(editor.rich_surface(), Some(RichSurface::Native));
    });
    draw(cx);

    select_marker(&view, cx);
    let bold = format!("{modifier}-b");
    cx.simulate_keystrokes(&bold);
    draw(cx);
    assert_eq!(
        view.read_with(&cx.cx, Editor::text),
        source.replacen("TARGET", "**TARGET**", 1),
        "formatting shortcuts must route through the large Native Rich document"
    );
    assert!(
        view.read_with(&cx.cx, |editor, _| editor.can_undo()),
        "the shortcut edit must create an undo record"
    );

    cx.simulate_keystrokes("ctrl-z");
    draw(cx);
    assert_eq!(
        view.read_with(&cx.cx, Editor::text),
        source,
        "undo must restore the large document"
    );

    let anchor_before = cx.update_window_entity(&view, |editor, _, cx| editor.viewport_anchor(cx));
    let center = cx.update(|window, _| window.bounds().center());
    cx.simulate_event(ScrollEvent {
        position: center,
        delta: ScrollDelta::Pixels(point(px(0.), -px(1_000_000.))),
        modifiers: Modifiers::default(),
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::Pointer,
    });
    draw(cx);
    let anchor_after = cx.update_window_entity(&view, |editor, _, cx| editor.viewport_anchor(cx));
    assert!(
        anchor_after.source_line > anchor_before.source_line,
        "scrolling the large document must move the viewport"
    );
    assert_eq!(
        view.read_with(&cx.cx, Editor::text),
        source,
        "scrolling is not a document edit"
    );

    // Shortcut routing must still work after the viewport moved.
    select_marker(&view, cx);
    let italic = format!("{modifier}-i");
    cx.simulate_keystrokes(&italic);
    draw(cx);
    assert_eq!(
        view.read_with(&cx.cx, Editor::text),
        source.replacen("TARGET", "*TARGET*", 1),
        "formatting must keep working after scrolling"
    );
    cx.simulate_keystrokes("ctrl-z");
    draw(cx);
    assert_eq!(view.read_with(&cx.cx, Editor::text), source);
}

#[test]
fn production_shortcuts_leave_unsupported_formats_unbound() {
    let existing = "\n\nExisting <u>underline</u> and <mark>highlight</mark>.\n";
    // The unsupported-format routing must also hold on the restored large
    // Native Rich fixture, not only on a tiny hand-written string.
    let large_tail = format!("{existing}{}", large_native_rich_fixture());
    for (mode, surface, tail) in [
        (Mode::Source, None, existing.to_owned()),
        (Mode::Rich, Some(RichSurface::Native), existing.to_owned()),
        (Mode::Rich, Some(RichSurface::Native), large_tail),
    ] {
        for modifier in ["cmd", "ctrl"] {
            let source = format!("selected{tail}");
            let mut app = TestAppContext::single();
            app.update(crate::app::bind_keys);
            let (view, cx) = app.add_window_view(Editor::new);
            cx.update_window_entity(&view, |editor, window, cx| {
                window.activate_window();
                editor.load(source.clone(), window, cx);
                editor.set_mode(mode, window, cx);
                editor.focus(window, cx);
                assert_eq!(editor.rich_surface(), surface);
            });
            draw(cx);
            cx.simulate_keystrokes("ctrl-home shift-end");
            draw(cx);
            let revision = view.read_with(&cx.cx, |editor, _| editor.source_revision());
            for key in ["u", "shift-h"] {
                let shortcut = format!("{modifier}-{key}");
                cx.simulate_keystrokes(&shortcut);
                draw(cx);
                view.read_with(&cx.cx, |editor, cx| {
                    assert_eq!(editor.text(cx), source, "{surface:?} {shortcut}");
                    assert_eq!(editor.source_revision(), revision, "{surface:?} {shortcut}");
                });
            }

            for (key, marker) in [("b", "**"), ("i", "*")] {
                let shortcut = format!("{modifier}-{key}");
                cx.simulate_keystrokes(&shortcut);
                draw(cx);
                assert_eq!(
                    view.read_with(&cx.cx, Editor::text),
                    format!("{marker}selected{marker}{tail}"),
                    "{surface:?} {shortcut} still formats the selection",
                );
                cx.simulate_keystrokes(&shortcut);
                draw(cx);
                assert_eq!(view.read_with(&cx.cx, Editor::text), source);
            }
        }
    }
}
