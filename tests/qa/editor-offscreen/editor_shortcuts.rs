use crate::editor::{Editor, Mode, RichSurface};
use gpui::{Modifiers, MouseButton, TestAppContext, VisualContext, VisualTestContext, px, size};

fn draw(cx: &mut VisualTestContext) {
    cx.update(|window, cx| window.draw(cx).clear(cx));
    cx.run_until_parked();
}

#[test]
fn production_shortcuts_leave_unsupported_formats_unbound() {
    let existing = "\n\nExisting <u>underline</u> and <mark>highlight</mark>.\n";
    let native_tail = "Native Rich fixture line.\n".repeat(1_650);
    for (mode, surface, tail) in [
        (Mode::Source, None, existing.to_owned()),
        (
            Mode::Rich,
            Some(RichSurface::Native),
            format!("{existing}{native_tail}"),
        ),
        (Mode::Rich, Some(RichSurface::Zorite), existing.to_owned()),
    ] {
        for modifier in ["cmd", "ctrl"] {
            let source = format!("selected{tail}");
            let mut app = TestAppContext::single();
            app.update(crate::app::bind_keys);
            let (view, mut cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
            cx.update_window_entity(&view, |editor, window, cx| {
                window.activate_window();
                if surface == Some(RichSurface::Zorite) {
                    editor.enable_zorite_comparison();
                }
                editor.load(source.clone(), window, cx);
                editor.set_mode(mode, window, cx);
                editor.focus(window, cx);
                assert_eq!(editor.rich_surface(), surface);
            });
            draw(&mut cx);
            cx.simulate_keystrokes("ctrl-home shift-end");
            draw(&mut cx);
            let revision = view.read_with(&cx.cx, |editor, _| editor.source_revision());
            for key in ["u", "shift-h"] {
                let shortcut = format!("{modifier}-{key}");
                cx.simulate_keystrokes(&shortcut);
                draw(&mut cx);
                view.read_with(&cx.cx, |editor, cx| {
                    assert_eq!(editor.text(cx), source, "{surface:?} {shortcut}");
                    assert_eq!(editor.source_revision(), revision, "{surface:?} {shortcut}");
                });
            }

            for (key, marker) in [("b", "**"), ("i", "*")] {
                let shortcut = format!("{modifier}-{key}");
                cx.simulate_keystrokes(&shortcut);
                draw(&mut cx);
                assert_eq!(
                    view.read_with(&cx.cx, Editor::text),
                    format!("{marker}selected{marker}{tail}"),
                    "{surface:?} {shortcut} still formats the selection",
                );
                cx.simulate_keystrokes(&shortcut);
                draw(&mut cx);
                assert_eq!(view.read_with(&cx.cx, Editor::text), source);
            }
        }
    }
}

#[test]
fn zorite_selection_menu_keeps_text_color_without_underline_or_highlight() {
    let mut app = TestAppContext::single();
    app.update(crate::app::bind_keys);
    let source = "selected text";
    let (view, mut cx) = app.add_window_view(|window, cx| {
        zorite_editor::EditorState::new(window, cx).with_text(source)
    });
    cx.simulate_resize(size(px(660.), px(420.)));
    cx.update_window_entity(&view, |editor, window, cx| {
        window.activate_window();
        editor.focus(window, cx);
    });
    draw(&mut cx);
    cx.simulate_keystrokes("cmd-a");
    draw(&mut cx);
    let point = view.read_with(&cx.cx, |editor, _| {
        editor.bounds_for_offset(3).unwrap().center()
    });
    cx.simulate_mouse_down(point, MouseButton::Right, Modifiers::default());
    cx.simulate_mouse_up(point, MouseButton::Right, Modifiers::default());
    draw(&mut cx);
    assert!(cx.debug_bounds("menu-fmt-bold").is_some());
    assert_eq!(
        (
            cx.debug_bounds("menu-fmt-underline"),
            cx.debug_bounds("menu-highlight")
        ),
        (None, None),
    );
    let swatch = cx
        .debug_bounds("menu-text-color-0")
        .expect("text color swatch")
        .center();
    cx.simulate_click(swatch, Modifiers::default());
    draw(&mut cx);
    assert_eq!(
        view.read_with(&cx.cx, |editor, _| editor.text().to_owned()),
        "<span style=\"color:#e5484d\">selected text</span>",
    );
}
