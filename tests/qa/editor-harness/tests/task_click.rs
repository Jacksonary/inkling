use gpui::{Modifiers, TestAppContext, VisualContext};
use inkling_qa_editor::editor::{Editor, Mode, RichSurface};

fn draw(cx: &mut gpui::VisualTestContext) {
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
}

fn prose(target: usize) -> String {
    let paragraph = "一段较长的中文 Markdown，含 **粗体**、`code` 与 English words。".repeat(4);
    let mut text = String::with_capacity(target);
    while text.len() < target {
        text.push_str("## 小节\n\n");
        text.push_str(&paragraph);
        text.push_str("\n\n");
    }
    text
}

#[test]
fn native_task_checkbox_click_is_precise_and_one_undo_unit() {
    let mut app = TestAppContext::single();
    let (view, mut cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    let original = format!(
        "- [ ] one\n- [x] two\n\n```md\n- [ ] fenced\n```\n\n{}",
        prose(34 << 10)
    );
    cx.update_window_entity(&view, |ed, window, cx| {
        ed.load(original.clone(), window, cx);
        ed.set_mode(Mode::Rich, window, cx);
    });
    draw(&mut cx);
    assert_eq!(
        view.read_with(&cx.cx, |ed, _| ed.rich_surface()),
        Some(RichSurface::Native)
    );

    let unchecked = view
        .read_with(&cx.cx, |ed, _| ed.task_checkbox_bounds(0))
        .expect("painted unchecked task");
    assert!(
        view.read_with(&cx.cx, |ed, _| ed.task_checkbox_bounds(1))
            .is_some()
    );
    assert!(
        view.read_with(&cx.cx, |ed, _| ed.task_checkbox_bounds(4))
            .is_none(),
        "fenced task-looking line has no checkbox"
    );
    assert!(unchecked.size.width > gpui::px(8.) && unchecked.size.height > gpui::px(8.));

    cx.simulate_click(unchecked.center(), Modifiers::default());
    draw(&mut cx);
    let changed = view.read_with(&cx.cx, |ed, app| ed.text(app));
    assert_eq!(changed, original.replacen("- [ ] one", "- [x] one", 1));
    assert!(view.read_with(&cx.cx, |ed, _| ed.can_undo()));

    let undone = cx.update_window_entity(&view, |ed, window, cx| ed.undo_command(window, cx));
    assert!(undone);
    draw(&mut cx);
    assert_eq!(view.read_with(&cx.cx, |ed, app| ed.text(app)), original);

    let checked = view
        .read_with(&cx.cx, |ed, _| ed.task_checkbox_bounds(1))
        .expect("checked task after redraw");
    cx.simulate_click(checked.center(), Modifiers::default());
    draw(&mut cx);
    assert_eq!(
        view.read_with(&cx.cx, |ed, app| ed.text(app)),
        original.replacen("- [x] two", "- [ ] two", 1)
    );

    // A point just outside the painted rectangle must fall through to the text
    // editor rather than toggling the task.
    let before = view.read_with(&cx.cx, |ed, app| ed.text(app));
    let outside = gpui::point(unchecked.origin.x - gpui::px(2.), unchecked.center().y);
    cx.simulate_click(outside, Modifiers::default());
    draw(&mut cx);
    assert_eq!(view.read_with(&cx.cx, |ed, app| ed.text(app)), before);
}
