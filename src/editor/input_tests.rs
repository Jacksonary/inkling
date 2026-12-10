use super::*;
use gpui::{
    Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, TestAppContext, VisualContext,
    VisualTestContext,
};

fn draw(cx: &mut VisualTestContext) {
    cx.update(|window, cx| window.draw(cx).clear(cx));
}

fn open<'a>(
    app: &'a mut TestAppContext,
    mode: Mode,
    source: &str,
) -> (Entity<Editor>, &'a mut VisualTestContext) {
    assert!(
        source.len() < 1024,
        "use the same small document in either mode"
    );
    app.update(super::bind_keys);
    let (view, cx) = app.add_window_view(Editor::new);
    cx.simulate_resize(size(px(640.), px(440.)));
    cx.update_window_entity(&view, |editor, window, cx| {
        window.activate_window();
        editor.load(source.to_owned(), window, cx);
        editor.set_mode(mode, window, cx);
        editor.focus(window, cx);
        assert_eq!(
            editor.rich_surface(),
            (mode == Mode::Rich).then_some(RichSurface::Native)
        );
    });
    // TestPlatform queues window activation. Drain it before testing focus
    // and before a caret edit starts the visible phase of its blink timer.
    cx.run_until_parked();
    draw(cx);
    (view, cx)
}

fn place_caret(view: &Entity<Editor>, cx: &mut VisualTestContext, source: &str, byte: usize) {
    let offset = utf16_len(&source[..byte]);
    cx.update_window_entity(view, |editor, window, cx| {
        EntityInputHandler::set_selected_text_range(editor, offset..offset, window, cx);
    });
}

fn persistable(view: &Entity<Editor>, cx: &VisualTestContext) -> String {
    view.read_with(&cx.cx, |editor, app| editor.persistable_text(app))
}

fn painted_insertion_caret(
    view: &Entity<Editor>,
    cx: &mut VisualTestContext,
    stage: &str,
) -> Bounds<Pixels> {
    draw(cx);
    cx.update_window_entity(view, |editor, window, _| {
        assert!(
            window.is_window_active() && editor.focus_handle.is_focused(window),
            "{stage}: the caret must be painted in the focused visible phase"
        );
        assert!(
            editor.caret_blink_visible(),
            "{stage}: caret blink is visible"
        );
        let scale = window.scale_factor();
        let color = DocumentPalette::for_window(window).caret;
        let quad = window
            .painted_quads()
            .into_iter()
            .find(|quad| {
                quad.background.as_solid() == Some(color)
                    && (quad.bounds.size.width.0 / scale - 2.).abs() <= 1.
            })
            .unwrap_or_else(|| panic!("{stage}: no insertion caret was painted"));
        Bounds::new(
            point(
                px(quad.bounds.left().0 / scale),
                px(quad.bounds.top().0 / scale),
            ),
            size(
                px(quad.bounds.size.width.0 / scale),
                px(quad.bounds.size.height.0 / scale),
            ),
        )
    })
}

#[test]
fn native_inline_code_switches_from_preview_to_source_on_click() {
    let source = "Before `alpha` and `beta` after.";
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    let alpha = source.find("alpha").unwrap() + 2;
    let point = view.read_with(&cx.cx, |editor, _| {
        let bounds = editor.last_text_bounds.unwrap();
        let (left, _) = editor.content_metrics(bounds);
        let row = &editor.last_rows[0];
        let position = row.caret_position(alpha);
        point(
            px(left + row.inset) + position.x,
            bounds.top() + px(PAD_Y + row.text_top + row.text_height / 2.) + position.y,
        )
    });
    let assert_paint = |cx: &mut VisualTestContext, expected: &str, backgrounds: usize| {
        cx.update_window_entity(&view, |editor, window, _| {
            assert_eq!(editor.last_rows[0].shaped.text.as_ref(), expected);
            let code_background = DocumentPalette::for_window(window).code_inline_bg;
            assert_eq!(
                window
                    .painted_quads()
                    .iter()
                    .filter(|quad| quad.background.as_solid() == Some(code_background))
                    .count(),
                backgrounds,
            );
        });
    };
    assert_paint(cx, "Before alpha and beta after.", 2);
    cx.simulate_mouse_move(point, None, Modifiers::default());
    draw(cx);
    assert_paint(cx, "Before alpha and beta after.", 2);
    cx.simulate_click(point, Modifiers::default());
    draw(cx);
    assert_selection(&view, cx, source, alpha..alpha, false);
    assert_paint(cx, "Before `alpha` and beta after.", 1);
    cx.update(|window, cx| window.blur(cx));
    draw(cx);
    assert_paint(cx, "Before alpha and beta after.", 2);
    cx.update_window_entity(&view, |editor, window, cx| editor.focus(window, cx));
    draw(cx);
    assert_paint(cx, "Before `alpha` and beta after.", 1);
    cx.simulate_keystrokes("end");
    draw(cx);
    assert_paint(cx, "Before alpha and beta after.", 2);
    assert_eq!(persistable(&view, cx), source);
}

#[test]
fn native_rich_shapes_chinese_scripts_and_keeps_the_click_on_the_source_character() {
    let source = "约16<sup>世纪</sup>末期，H<sub>中文</sub>O，H<sub>2</sub>O。";
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    let century = source.find('纪').unwrap();
    let click = view.read_with(&cx.cx, |editor, _| {
        let row = &editor.last_rows[0];
        assert_eq!(row.shaped.text.as_ref(), "约16世纪末期，H中文O，H₂O。");
        let inline = row.inline_math.as_ref().expect("shaped scripts");
        let scripts: Vec<_> = inline.scripts().collect();
        assert_eq!(scripts.len(), 2);
        for ((slot, script), (text, rise)) in scripts.iter().zip([("世纪", 0.38), ("中文", -0.2)])
        {
            assert_eq!(script.text.text.as_ref(), text);
            let normal_width = row.shaped.x_for_index(slot.display.end)
                - row.shaped.x_for_index(slot.display.start);
            assert!(script.text.width() < normal_width);
            let base_baseline = (row.shaped.ascent - row.shaped.descent) / 2.;
            let script_baseline =
                script.top_offset + (script.text.ascent - script.text.descent) / 2.;
            assert!(
                f32::from(script_baseline - base_baseline + row.shaped.font_size * rise).abs()
                    < 0.01
            );
        }
        let bounds = editor.last_text_bounds.unwrap();
        let (left, _) = editor.content_metrics(bounds);
        let position = row.caret_position(century);
        point(
            px(left + row.inset) + position.x,
            bounds.top() + px(PAD_Y + row.text_top + row.text_height / 2.) + position.y,
        )
    });
    cx.simulate_click(click, Modifiers::default());
    draw(cx);
    assert_selection(&view, cx, source, century..century, false);
    view.read_with(&cx.cx, |editor, _| {
        let row = &editor.last_rows[0];
        assert_eq!(
            row.shaped.text.as_ref(),
            "约16<sup>世纪</sup>末期，H中文O，H₂O。"
        );
        assert_eq!(row.inline_math.as_ref().unwrap().scripts().count(), 1);
    });
    assert_eq!(persistable(&view, cx), source);
}

#[test]
fn native_table_scripts_enter_the_clicked_character_after_wrapping() {
    let source = "| Heading |\n| --- |\n| One two three four five six seven eight nine ten eleven twelve 中文<sup>世纪</sup>后 |";
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    cx.simulate_resize(size(px(310.), px(440.)));
    draw(cx);
    let century = source.find('纪').unwrap();
    let click = view.read_with(&cx.cx, |editor, _| {
        let cell = editor
            .last_table_cells
            .iter()
            .find(|cell| cell.row == 1)
            .unwrap();
        let inline = cell.inline_math.as_ref().unwrap();
        let (slot, script) = inline.scripts().next().unwrap();
        assert_eq!(script.text.text.as_ref(), "世纪");
        let wrap = cell.wrap.as_ref().expect("wrapped cell");
        let row = wrap.row_for_index(slot.display.start);
        assert!(row > 0);
        point(
            cell.text_origin.x + slot.left - wrap.start(row).x
                + script.text.x_for_index('世'.len_utf8()),
            cell.text_origin.y + px((row as f32 + 0.5) * cell.text_line_height),
        )
    });
    cx.simulate_click(click, Modifiers::default());
    draw(cx);
    assert_selection(&view, cx, source, century..century, false);
    assert_eq!(persistable(&view, cx), source);
}

#[test]
fn native_nested_markup_reveals_source_for_keyboard_selection_and_ime() {
    let raw = "**lead `alpha` <u>下划线</u> H<sub>2</sub>O**";
    let source = format!("Before {raw}, and ==other==.");
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, &source);
    let assert_paint =
        |cx: &mut VisualTestContext, expected: &str, code: usize, underlines: usize| {
            cx.update_window_entity(&view, |editor, window, _| {
                assert_eq!(editor.last_rows[0].shaped.text.as_ref(), expected);
                let palette = DocumentPalette::for_window(window);
                let quads = window.painted_quads();
                let count = |color| {
                    quads
                        .iter()
                        .filter(|quad| quad.background.as_solid() == Some(color))
                        .count()
                };
                assert_eq!(count(palette.code_inline_bg), code);
                assert_eq!(
                    count(palette.highlight_bg),
                    1,
                    "the sibling remains rendered"
                );
                assert_eq!(window.painted_underlines().len(), underlines);
            });
        };
    let passive = "Before lead alpha 下划线 H₂O, and other.";
    assert_paint(cx, passive, 1, 1);
    let raw_display = format!("Before {raw}, and other.");
    let before = source.find("lead").unwrap() - 1;
    place_caret(&view, cx, &source, before);
    draw(cx);
    cx.simulate_keystrokes("right shift-right");
    draw(cx);
    assert_selection(&view, cx, &source, before + 1..before + 2, false);
    assert_paint(cx, &raw_display, 0, 0);
    cx.simulate_keystrokes("right shift-left");
    draw(cx);
    assert_selection(&view, cx, &source, before + 1..before + 2, true);
    assert_paint(cx, &raw_display, 0, 0);
    let start = source.find("lead").unwrap();
    place_caret(&view, cx, &source, start);
    cx.update_window_entity(&view, |editor, window, cx| {
        EntityInputHandler::replace_and_mark_text_in_range(
            editor,
            None,
            "练",
            Some(1..1),
            window,
            cx,
        );
    });
    draw(cx);
    assert_paint(cx, &raw_display.replacen("lead", "练lead", 1), 0, 1);
    assert_eq!(persistable(&view, cx), source);
    cx.simulate_keystrokes("escape end");
    draw(cx);
    assert_paint(cx, passive, 1, 1);
    assert_eq!(persistable(&view, cx), source);
    assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));
}

#[test]
fn native_heading_source_markers_use_body_text_and_keep_the_fold_control() {
    let source = "# **First** ###\n\nBody\n\nSecond *title*\n--------------\n\nEnd";
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    let go = |cx: &mut VisualTestContext, offset| {
        place_caret(&view, cx, source, offset);
        draw(cx);
    };
    let row = |cx: &VisualTestContext, line: usize, value: &str, heading: bool| {
        view.read_with(&cx.cx, |editor, _| {
            let row = editor
                .last_rows
                .iter()
                .find(|row| row.line == line)
                .unwrap();
            assert_eq!(row.shaped.text.as_ref(), value);
            if heading {
                assert!(row.shaped.font_size > px(editor.typography.size));
                assert!(row.fold_control.is_some());
            } else {
                assert_eq!(row.shaped.font_size, px(editor.typography.size));
            }
        });
    };
    go(cx, source.find("Body").unwrap());
    row(cx, 0, "First", true);
    row(cx, 4, "Second title", true);
    go(cx, source.find(" ###").unwrap() + 2);
    row(cx, 0, "# **First** ###", false);
    assert!(view.read_with(&cx.cx, |editor, _| {
        editor.last_rows[0].fold_control.is_some()
    }));
    go(cx, source.find("-----").unwrap() + 1);
    row(cx, 0, "First", true);
    row(cx, 4, "Second *title*", false);
    row(cx, 5, "--------------", false);
    assert_eq!(persistable(&view, cx), source);
}

#[test]
fn native_heading_body_click_reveals_the_complete_source_on_wrapped_rows() {
    for (title, passive, needle) in [
        ("# **分析** ###", "分析", "析"),
        ("> ## **分析** ##", "分析", "析"),
        ("- # **分析**", "- 分析", "析"),
        (
            "**很长的中文标题用于验证折行分析和夹在中间的 אבגד 文字**\n---",
            "很长的中文标题用于验证折行分析和夹在中间的 אבגד 文字",
            "析",
        ),
    ] {
        let source = format!("{title}\n\n正文段落");
        let picked = source.find(needle).unwrap();
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, Mode::Rich, &source);
        cx.simulate_resize(size(px(300.), px(440.)));
        place_caret(&view, cx, &source, source.len());
        draw(cx);
        let click = view.read_with(&cx.cx, |editor, _| {
            let row = &editor.last_rows[0];
            assert_eq!(row.shaped.text.as_ref(), passive);
            if title.contains('\n') {
                assert!(row.bidi_caret.is_some());
                assert!(row.wrap.is_some());
                let marker = row.fold_marker.unwrap();
                let bounds = editor.last_text_bounds.unwrap();
                assert_eq!(marker.bounds.size, size(px(16.), px(16.)));
                assert!(
                    f32::from(
                        marker.bounds.center().y
                            - (bounds.top() + px(PAD_Y + row.text_top + row.text_height / 2.))
                    )
                    .abs()
                        < 0.01
                );
                assert!(!marker.folded);
            }
            let bounds = editor.last_text_bounds.unwrap();
            let position = row.caret_position(picked);
            let (left, _) = editor.content_metrics(bounds);
            point(
                px(left + row.inset) + position.x - px(0.5),
                bounds.top() + px(PAD_Y + row.text_top + row.text_height / 2.) + position.y,
            )
        });
        cx.simulate_click(click, Modifiers::default());
        draw(cx);
        assert_selection(&view, cx, &source, picked..picked, false);
        view.read_with(&cx.cx, |editor, _| {
            let row = &editor.last_rows[0];
            assert_eq!(row.shaped.text.as_ref(), title.lines().next().unwrap());
            assert_eq!(row.shaped.font_size, px(editor.typography.size));
            if title.contains('\n') {
                assert_eq!(
                    editor
                        .last_rows
                        .iter()
                        .find(|row| row.line == 1)
                        .unwrap()
                        .shaped
                        .text
                        .as_ref(),
                    "---"
                );
            }
        });
        place_caret(&view, cx, &source, source.len());
        draw(cx);
        assert_eq!(
            view.read_with(&cx.cx, |editor, _| editor.last_rows[0].shaped.text.clone())
                .as_ref(),
            passive
        );
        assert_eq!(persistable(&view, cx), source);
    }
}

#[test]
fn native_backspace_after_a_visible_nested_closer_deletes_the_source_byte() {
    let mut app = TestAppContext::single();
    let source = "Before **bold `code` tail** end";
    let (view, cx) = open(&mut app, Mode::Rich, source);
    // Deliberately send Backspace before refreshing the previous frame.
    let after_code = source.find("` tail").unwrap() + 1;
    place_caret(&view, cx, source, after_code);
    cx.simulate_keystrokes("backspace");
    assert_eq!(persistable(&view, cx), "Before **bold `code tail** end");
    cx.simulate_keystrokes("ctrl-z");
    assert_eq!(persistable(&view, cx), source);
}

#[test]
fn native_table_keeps_other_cells_projected_while_editing_one() {
    let source = "Intro\n\n| A | B |\n|---|---|\n| `first` | `second` |";
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    let assert_cells = |cx: &mut VisualTestContext, expected: [&str; 2], backgrounds: usize| {
        cx.update_window_entity(&view, |editor, window, _| {
            for (column, value) in expected.into_iter().enumerate() {
                let cell = editor
                    .last_table_cells
                    .iter()
                    .find(|cell| cell.row == 1 && cell.column == column)
                    .unwrap();
                assert_eq!(cell.shaped.text.as_ref(), value);
            }
            let background = DocumentPalette::for_window(window).code_inline_bg;
            assert_eq!(
                window
                    .painted_quads()
                    .iter()
                    .filter(|quad| quad.background.as_solid() == Some(background))
                    .count(),
                backgrounds,
            );
        });
    };
    assert_cells(cx, ["first", "second"], 2);
    let cell = view.read_with(&cx.cx, |editor, _| {
        editor
            .last_table_cells
            .iter()
            .find(|cell| cell.row == 1 && cell.column == 0)
            .unwrap()
            .bounds
            .center()
    });
    cx.simulate_click(cell, Modifiers::default());
    draw(cx);
    assert_cells(cx, ["`first`", "second"], 1);
    assert_eq!(persistable(&view, cx), source);
}

#[test]
fn native_escape_undo_then_reentering_a_table_cell_uses_fresh_geometry() {
    let source = "Intro\n\n| A | B |\n|---|---|\n| one | two |";
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    let cell_center = |cx: &mut VisualTestContext| {
        view.read_with(&cx.cx, |editor, _| {
            editor
                .last_table_cells
                .iter()
                .find(|cell| cell.row == 1 && cell.column == 0)
                .expect("body cell is painted")
                .bounds
                .center()
        })
    };

    let place_cell_start = |cx: &mut VisualTestContext| {
        let start = view.read_with(&cx.cx, |editor, _| {
            editor
                .active_table_cell_range()
                .expect("cell is active")
                .start
        });
        cx.update_window_entity(&view, |editor, window, cx| {
            let pos = editor.doc.pos_of_byte(start);
            editor.anchor = pos;
            editor.cursor = pos;
            editor.desired_col = None;
            editor.desired_visual_x = None;
            window.notify_text_selection_changed(&editor.focus_handle);
            cx.notify();
        });
        draw(cx);
    };

    // The fast path rebases the cached geometry in place under the pre-edit
    // key while the cell is edited.
    let cell = cell_center(cx);
    cx.simulate_click(cell, Modifiers::default());
    draw(cx);
    place_cell_start(cx);
    cx.simulate_input("Z");
    draw(cx);
    assert_eq!(
        persistable(&view, cx),
        source.replacen("| one |", "| Zone |", 1)
    );

    // Escape finishes the table without rebuilding the block index, leaving
    // the dirty geometry cached.
    cx.simulate_keystrokes("escape");
    draw(cx);
    assert!(view.read_with(&cx.cx, |editor, _| editor.active_table.is_none()));

    // Undo restores the original source, whose key names the dirty entry.
    cx.update_window_entity(&view, |editor, window, cx| {
        assert!(editor.undo_command(window, cx));
    });
    draw(cx);
    assert_eq!(persistable(&view, cx), source);

    // Re-entering the cell must project the fresh original geometry rather
    // than the rewritten fast-path ranges: typing still lands at the cell
    // start and keeps the Markdown delimiters intact.
    let cell = cell_center(cx);
    cx.simulate_click(cell, Modifiers::default());
    draw(cx);
    place_cell_start(cx);
    let cell_text = view.read_with(&cx.cx, |editor, _| {
        editor
            .last_table_cells
            .iter()
            .find(|cell| cell.row == 1 && cell.column == 0)
            .expect("body cell is painted")
            .shaped
            .text
            .to_string()
    });
    assert_eq!(cell_text, "one");
    cx.simulate_input("Y");
    draw(cx);
    assert_eq!(
        persistable(&view, cx),
        source.replacen("| one |", "| Yone |", 1)
    );
}

fn assert_fresh_block_index(editor: &Editor, expected: &str) {
    let parsed = blocks::BlockIndex::new(expected);
    assert_eq!(editor.doc.text(), expected, "exact source bytes");
    assert_eq!(editor.blocks.blocks(), parsed.blocks(), "blocks");
    assert_eq!(
        editor.blocks.line_starts(),
        parsed.line_starts(),
        "line starts"
    );
    assert_eq!(
        editor.blocks.source_len(),
        parsed.source_len(),
        "source length"
    );
    assert_eq!(
        editor.blocks.line_count(),
        parsed.line_count(),
        "line count"
    );
    for line in 0..parsed.line_count() {
        assert_eq!(
            editor.blocks.line_owner(line),
            parsed.line_owner(line),
            "line owner {line}"
        );
    }
    assert_eq!(
        editor.blocks.document_images(),
        parsed.document_images(),
        "document images"
    );
    assert_eq!(
        editor
            .blocks
            .document_markup(0, expected.len())
            .collect::<Vec<_>>(),
        parsed
            .document_markup(0, expected.len())
            .collect::<Vec<_>>(),
        "document markup"
    );
    assert_eq!(
        editor
            .blocks
            .inline_markup(0, expected.len())
            .collect::<Vec<_>>(),
        parsed.inline_markup(0, expected.len()).collect::<Vec<_>>(),
        "inline markup"
    );
}

fn assert_selection(
    view: &Entity<Editor>,
    cx: &mut VisualTestContext,
    source: &str,
    bytes: Range<usize>,
    reversed: bool,
) {
    let expected_utf16 = utf16_len(&source[..bytes.start])..utf16_len(&source[..bytes.end]);
    cx.update_window_entity(view, |editor, window, cx| {
        assert_eq!(editor.selection_range(cx), bytes);
        let selection = EntityInputHandler::selected_text_range(editor, false, window, cx)
            .expect("focused editor selection");
        assert_eq!(selection.range, expected_utf16);
        assert_eq!(selection.reversed, reversed);
        let mut actual_range = None;
        let selected = EntityInputHandler::text_for_range(
            editor,
            selection.range,
            &mut actual_range,
            window,
            cx,
        );
        assert_eq!(selected.as_deref(), Some(&source[bytes]));
        assert_eq!(actual_range, Some(expected_utf16));
    });
}

#[test]
fn commonmark_blank_text_rejects_unicode_trim_whitespace() {
    // This is the negative control for the helper itself: replacing it with
    // `text.trim().is_empty()` makes every escaped-content assertion fail.
    for content in ["\u{00a0}", "\u{3000}", "\u{000c}"] {
        assert!(
            !is_commonmark_blank_text(content, true),
            "{content:?} is paragraph content"
        );
        assert!(
            !is_commonmark_blank_text(content, false),
            "{content:?} is paragraph content"
        );
    }
    for blank in ["", " ", "\t", " \t "] {
        assert!(is_commonmark_blank_text(blank, true), "{blank:?}");
        assert!(is_commonmark_blank_text(blank, false), "{blank:?}");
    }
    assert!(is_commonmark_blank_text("\r", true), "CRLF keeps one CR");
    assert!(
        !is_commonmark_blank_text("\r", false),
        "a CR on a final unterminated line is content"
    );
    assert!(block_marker_changed("\r", "\u{00a0}\r", true));
    assert!(
        !block_marker_changed("\r", "\u{00a0}\r", false),
        "a final CR is content, so surrounding text remains nonblank"
    );
    for content in ["\u{00a0}", "\u{3000}", "\u{000c}"] {
        assert!(
            block_marker_changed("", content, true),
            "{content:?} must invalidate a blank row"
        );
        assert!(
            block_marker_changed("", content, false),
            "{content:?} must invalidate a final blank row"
        );
    }
}

#[test]
fn native_plain_paragraph_multichar_non_ascii_boundaries_are_exact() {
    let mut tail = String::from(
        "Tail [ref] and **strong**.\n\n![image](pic.png)\n\n[ref]: note.md\n\nA ~~crossline\nstrike~~ follows.\n\n",
    );
    for index in 0..35 {
        tail.push_str(&format!("Tail {index}.\n\n"));
    }
    let cases = [
        (
            "NBSP LF",
            "alpha\n\nbeta\n",
            "\n\u{00a0}",
            "alpha\n\u{00a0}\n\nbeta\n",
        ),
        (
            "ideographic space LF",
            "alpha\n\nbeta\n",
            "\n\u{3000}",
            "alpha\n\u{3000}\n\nbeta\n",
        ),
        (
            "form feed LF",
            "alpha\n\nbeta\n",
            "\n\u{000c}",
            "alpha\n\u{000c}\n\nbeta\n",
        ),
        (
            "NBSP CRLF",
            "alpha\r\n\r\nbeta\r\n",
            "\r\n\u{00a0}",
            "alpha\r\n\u{00a0}\r\n\r\nbeta\r\n",
        ),
        (
            "mixed EOL",
            "alpha\r\n\r\nbeta\r\n",
            "\n\u{3000}",
            "alpha\n\u{3000}\r\n\r\nbeta\r\n",
        ),
    ];

    for (name, source, inserted, expected_body) in cases {
        let source = format!("{source}{tail}");
        let expected = format!("{expected_body}{tail}");
        let parsed = blocks::BlockIndex::new(&expected);
        assert!(
            !parsed.document_images().is_empty(),
            "{name}: image comparison must be non-vacuous"
        );
        assert!(
            parsed.document_markup(0, expected.len()).next().is_some(),
            "{name}: document markup comparison must be non-vacuous"
        );
        assert!(
            parsed.inline_markup(0, expected.len()).next().is_some(),
            "{name}: inline markup comparison must be non-vacuous"
        );
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, Mode::Rich, &source);
        let mut at = source.find('\n').unwrap();
        if source.as_bytes().get(at.wrapping_sub(1)) == Some(&b'\r') {
            at -= 1;
        }
        cx.update_window_entity(&view, |editor, window, cx| {
            editor.scroll_y = 25.;
            let pos = editor.doc.pos_of_byte(at);
            editor.anchor = pos;
            editor.cursor = pos;
            editor.replace_user_text(pos, pos, inserted, false, EditKind::Other);
            assert_fresh_block_index(editor, &expected);
            assert!(
                !editor.blocks_dirty,
                "{name}: a rebuilt index must be current"
            );
            assert_eq!(
                editor.selection_range(cx),
                at + inserted.len()..at + inserted.len(),
                "{name}: caret"
            );
            assert_eq!(editor.scroll_y, 25., "{name}: viewport");
            assert!(editor.undo_command(window, cx), "{name}: undo");
            assert_fresh_block_index(editor, &source);
            assert_eq!(editor.selection_range(cx), at..at, "{name}: undo caret");
            assert!(editor.redo_command(window, cx), "{name}: redo");
            assert_fresh_block_index(editor, &expected);
            assert_eq!(
                editor.selection_range(cx),
                at + inserted.len()..at + inserted.len(),
                "{name}: redo caret"
            );
        });
        assert_selection(
            &view,
            cx,
            &expected,
            at + inserted.len()..at + inserted.len(),
            false,
        );
    }
}

#[test]
fn native_plain_paragraph_selection_and_ascii_blank_fast_path_are_exact() {
    let source = "alpha\n\nbeta\n";
    let inserted = "\n\u{00a0}";
    let expected = "a\n\u{00a0}a\n\nbeta\n";
    let selected = 1..4;
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    cx.update_window_entity(&view, |editor, window, cx| {
        let start = editor.doc.pos_of_byte(selected.start);
        let end = editor.doc.pos_of_byte(selected.end);
        editor.anchor = start;
        editor.cursor = end;
        editor.replace_user_text(start, end, inserted, false, EditKind::Other);
        assert_fresh_block_index(editor, expected);
        let caret = selected.start + inserted.len();
        assert_eq!(editor.selection_range(cx), caret..caret);
        assert!(editor.undo_command(window, cx));
        assert_fresh_block_index(editor, source);
        assert_eq!(editor.selection_range(cx), selected);
        assert!(editor.redo_command(window, cx));
        assert_fresh_block_index(editor, expected);

        editor.load("alpha\n\nbeta\n".into(), window, cx);
        editor.set_mode(Mode::Rich, window, cx);
        let at = editor.doc.pos_of_byte(5);
        editor.anchor = at;
        editor.cursor = at;
        editor.replace_user_text(at, at, "\n ", false, EditKind::Other);
        let expected = "alpha\n \n\nbeta\n";
        assert_fresh_block_index(editor, expected);
        assert!(
            editor.block_index_edit.is_none(),
            "the CommonMark blank must retain the local paragraph rebase"
        );
    });
}

#[test]
fn native_same_line_blank_edit_rebuilds_for_unicode_content() {
    let cases = [("NBSP", "\u{00a0}"), ("ideographic space", "\u{3000}")];
    for (name, inserted) in cases {
        let source = "alpha\n \t\r\nbeta\r\n";
        let expected = source.replacen(" \t\r", &format!("{inserted} \t\r"), 1);
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, Mode::Rich, source);
        cx.update_window_entity(&view, |editor, window, cx| {
            let at = editor.doc.line_byte_start(1);
            let pos = editor.doc.pos_of_byte(at);
            editor.anchor = pos;
            editor.cursor = pos;
            editor.scroll_y = 25.;
            editor.replace_user_text(pos, pos, inserted, false, EditKind::Other);
            assert_fresh_block_index(editor, &expected);
            assert!(!editor.blocks_dirty, "{name}: rebuilt index is current");
            assert_eq!(
                editor.selection_range(cx),
                at + inserted.len()..at + inserted.len(),
                "{name}: selection"
            );
            assert_eq!(editor.scroll_y, 25., "{name}: viewport");
            assert!(editor.undo_command(window, cx), "{name}: undo");
            assert_fresh_block_index(editor, source);
            assert_eq!(editor.selection_range(cx), at..at, "{name}: undo selection");
            assert!(editor.redo_command(window, cx), "{name}: redo");
            assert_fresh_block_index(editor, &expected);
            assert_eq!(
                editor.selection_range(cx),
                at + inserted.len()..at + inserted.len(),
                "{name}: redo selection"
            );
        });
    }
}

#[test]
fn native_ime_non_ascii_line_break_commits_exact_index() {
    let source = "alpha\n\nbeta\n";
    let expected = "alpha\n\u{00a0}\n\nbeta\n";
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    cx.update_window_entity(&view, |editor, window, cx| {
        let at = 5;
        let pos = editor.doc.pos_of_byte(at);
        editor.anchor = pos;
        editor.cursor = pos;
        editor.scroll_y = 0.;
        EntityInputHandler::replace_and_mark_text_in_range(
            editor,
            None,
            "\n\u{00a0}",
            Some(3..3),
            window,
            cx,
        );
        assert_eq!(editor.doc.text(), expected);
        EntityInputHandler::unmark_text(editor, window, cx);
        assert_fresh_block_index(editor, expected);
        assert!(!editor.blocks_dirty, "committed IME index is current");
        assert_eq!(editor.selection_range(cx), at + 3..at + 3);
        assert_eq!(editor.scroll_y, 0.);
        assert!(editor.undo_command(window, cx));
        assert_fresh_block_index(editor, source);
        assert_eq!(editor.selection_range(cx), at..at);
        assert!(editor.redo_command(window, cx));
        assert_fresh_block_index(editor, expected);
        assert_eq!(editor.selection_range(cx), at + 3..at + 3);
    });
}

#[test]
fn grapheme_keys_drag_and_history_keep_exact_source() {
    let clusters = [
        "甲",
        "👩‍💻",
        "e\u{301}",
        "🇨🇳",
        "👍🏽",
        "乙",
        "\n",
        "丙",
        "\r\n",
        "末",
    ];
    let source = clusters.concat();
    let first_line_end = source.find('\n').unwrap();
    for mode in [Mode::Source, Mode::Rich] {
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, mode, &source);
        let (start, end, revision) = view.read_with(&cx.cx, |editor, _| {
            let bounds = editor.last_text_bounds.unwrap();
            let (left, _) = editor.content_metrics(bounds);
            let row = &editor.last_rows[0];
            let y = bounds.top() + px(PAD_Y + row.text_top + row.text_height / 2.);
            (
                point(px(left - 1.), y),
                point(bounds.right() - px(48.), y),
                editor.source_revision(),
            )
        });
        cx.simulate_click(start, Modifiers::default());
        assert_selection(&view, cx, &source, 0..0, false);

        // A reverse drag across the clusters uses pointer hit testing. It
        // must not insert, normalize, or record anything in history.
        cx.simulate_mouse_move(end, None, Modifiers::default());
        cx.simulate_mouse_down(end, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(start, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_up(start, MouseButton::Left, Modifiers::default());
        assert_selection(&view, cx, &source, 0..first_line_end, true);
        view.read_with(&cx.cx, |editor, cx| {
            assert_eq!(editor.text(cx), source);
            assert_eq!(editor.source_revision(), revision);
            assert!(!editor.can_undo());
        });

        cx.simulate_keystrokes("ctrl-home");
        let mut start = 0;
        for cluster in clusters {
            let end = start + cluster.len();
            cx.simulate_keystrokes("right");
            assert_selection(&view, cx, &source, end..end, false);
            cx.simulate_keystrokes("left");
            assert_selection(&view, cx, &source, start..start, false);
            cx.simulate_keystrokes("shift-right");
            assert_selection(&view, cx, &source, start..end, false);
            cx.simulate_keystrokes("right");
            assert_selection(&view, cx, &source, end..end, false);
            start = end;
        }
        for cluster in clusters.into_iter().rev() {
            let end = start;
            start -= cluster.len();
            cx.simulate_keystrokes("shift-left");
            assert_selection(&view, cx, &source, start..end, true);
            cx.simulate_keystrokes("left");
            assert_selection(&view, cx, &source, start..start, false);
        }
        view.read_with(&cx.cx, |editor, cx| {
            assert_eq!(editor.persistable_text(cx), source);
            assert_eq!(editor.source_revision(), revision);
            assert!(!editor.can_undo());
        });

        for cluster in ["甲", "👩‍💻", "e\u{301}", "🇨🇳", "👍🏽", "\r\n"] {
            let start = source.find(cluster).unwrap();
            let end = start + cluster.len();
            let mut deleted = source.clone();
            deleted.replace_range(start..end, "");
            for (key, caret) in [("backspace", end), ("delete", start)] {
                place_caret(&view, cx, &source, caret);
                cx.simulate_keystrokes(key);
                assert_eq!(
                    persistable(&view, cx),
                    deleted,
                    "{mode:?} {key} {cluster:?}"
                );
                assert_selection(&view, cx, &deleted, start..start, false);
                cx.simulate_keystrokes("ctrl-z");
                assert_eq!(persistable(&view, cx), source);
                assert_selection(&view, cx, &source, caret..caret, false);
                assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));
                cx.simulate_keystrokes("ctrl-shift-z");
                assert_eq!(persistable(&view, cx), deleted);
                cx.simulate_keystrokes("ctrl-z");
                assert_eq!(persistable(&view, cx), source);
            }
        }
    }
}

#[test]
fn grapheme_ime_keeps_preedit_and_history_exact() {
    let source = "\u{feff}前👩‍💻e\u{301}\r\n后";
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    let start = source.find('👩').unwrap();
    let end = start + "👩‍💻".len();
    let mark = |cx: &mut VisualTestContext, preedit: &str| {
        cx.update_window_entity(&view, |editor, window, cx| {
            let end = utf16_len(preedit);
            EntityInputHandler::replace_and_mark_text_in_range(
                editor,
                None,
                preedit,
                Some(end..end),
                window,
                cx,
            );
        });
        draw(cx);
    };
    place_caret(&view, cx, source, end);
    cx.simulate_keystrokes("shift-left");
    assert_selection(&view, cx, source, start..end, true);
    mark(cx, "n");
    mark(cx, "ni");
    assert_eq!(
        view.read_with(&cx.cx, |editor, app| editor.text(app)),
        source.replacen("👩‍💻", "ni", 1)
    );
    assert_eq!(persistable(&view, cx), source);
    cx.simulate_keystrokes("escape");
    assert_eq!(
        view.read_with(&cx.cx, |editor, app| editor.text(app)),
        source
    );
    assert_selection(&view, cx, source, start..end, true);
    assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));

    mark(cx, "ni");
    let marked_start = utf16_len(&source[..start]);
    cx.update_window_entity(&view, |editor, window, cx| {
        let marked =
            EntityInputHandler::marked_text_range(editor, window, cx).expect("IME marked text");
        assert_eq!(marked, marked_start..marked_start + 2);
        EntityInputHandler::replace_text_in_range(editor, Some(marked), "你", window, cx);
    });
    let committed = source.replacen("👩‍💻", "你", 1);
    assert_eq!(persistable(&view, cx), committed);
    cx.simulate_keystrokes("ctrl-z");
    assert_eq!(persistable(&view, cx), source);
    assert_selection(&view, cx, source, start..end, true);
    assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));
    cx.simulate_keystrokes("ctrl-shift-z");
    assert_eq!(persistable(&view, cx), committed);

    // A UTF-16 caller may seat a caret between a base and its combining
    // mark. Preserve that offset until the user begins a keyboard edit.
    let accent = committed.find('e').unwrap();
    place_caret(&view, cx, &committed, accent + 1);
    assert_selection(&view, cx, &committed, accent + 1..accent + 1, false);
    cx.simulate_keystrokes("shift-left");
    assert_selection(
        &view,
        cx,
        &committed,
        accent..accent + "e\u{301}".len(),
        true,
    );
    place_caret(&view, cx, &committed, accent + 1);
    cx.simulate_keystrokes("delete");
    assert_eq!(persistable(&view, cx), "\u{feff}前你\r\n后");
    cx.simulate_keystrokes("ctrl-z");
    assert_eq!(persistable(&view, cx), committed);
    assert_selection(&view, cx, &committed, accent + 1..accent + 1, false);

    // An IME replacement range is exact, even when it selects just the mark.
    let mark_start = utf16_len(&committed[..accent + 1]);
    cx.update_window_entity(&view, |editor, window, cx| {
        EntityInputHandler::replace_text_in_range(
            editor,
            Some(mark_start..mark_start + 1),
            "\u{300}",
            window,
            cx,
        );
    });
    assert_eq!(persistable(&view, cx), "\u{feff}前你e\u{300}\r\n后");
    cx.simulate_keystrokes("ctrl-z");
    assert_eq!(persistable(&view, cx), committed);
}

#[test]
fn grapheme_keys_keep_small_table_cell_boundaries() {
    let source = "| A | B |\n| --- | --- |\n|👩‍💻e\u{301}|🇨🇳👍🏽|\n\n余";
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    let start = source.find('👩').unwrap();
    let zwj_end = start + "👩‍💻".len();
    let first = view
        .read_with(&cx.cx, |editor, _| editor.table_cell_bounds(0, 1, 0))
        .expect("small Native table has a painted first body cell");
    cx.simulate_click(first.center(), Modifiers::default());
    cx.simulate_keystrokes("home shift-left backspace");
    assert_selection(&view, cx, source, start..start, false);
    assert_eq!(persistable(&view, cx), source);
    assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));

    cx.simulate_keystrokes("right");
    assert_selection(&view, cx, source, zwj_end..zwj_end, false);
    cx.simulate_keystrokes("shift-right");
    assert_selection(
        &view,
        cx,
        source,
        zwj_end..zwj_end + "e\u{301}".len(),
        false,
    );
    cx.simulate_keystrokes("right shift-right delete");
    assert_eq!(persistable(&view, cx), source);
    assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));

    // A plain arrow still advances across the separator as cell navigation.
    cx.simulate_keystrokes("right");
    let second_end = source.find("|\n\n余").unwrap();
    assert_selection(&view, cx, source, second_end..second_end, false);
    cx.simulate_keystrokes("backspace");
    assert_eq!(persistable(&view, cx), source.replacen("👍🏽", "", 1));
    cx.simulate_keystrokes("ctrl-z");
    assert_eq!(persistable(&view, cx), source);
    assert_selection(&view, cx, source, second_end..second_end, false);
    cx.simulate_keystrokes("ctrl-shift-z");
    assert_eq!(persistable(&view, cx), source.replacen("👍🏽", "", 1));
}

#[test]
fn native_backspace_deletes_the_visible_grapheme_at_a_hidden_closer() {
    for (line, display, expected) in [
        ("A **中文** B", "A 中文 B", "A **中** B"),
        ("A **中** B", "A 中 B", "A  B"),
        ("A ==中文== B", "A 中文 B", "A ==中== B"),
        ("A ==中== B", "A 中 B", "A  B"),
        ("A <u>中文</u> B", "A 中文 B", "A <u>中</u> B"),
        ("A <mark>中</mark> B", "A 中 B", "A  B"),
        (
            r#"A <span style="color:#e5484d">中文</span> B"#,
            "A 中文 B",
            r#"A <span style="color:#e5484d">中</span> B"#,
        ),
        ("A **中文**", "A 中文", "A **中**"),
        ("A **前👩‍💻** B", "A 前👩‍💻 B", "A **前** B"),
        ("A **中\\*** B", "A 中* B", "A **中** B"),
        ("A \x60中文\x60 B", "A 中文 B", "A \x60中\x60 B"),
        ("A \x60中\x60 B", "A 中 B", "A  B"),
    ] {
        let prefix = "Intro\n\n";
        let original = format!("{prefix}{line}\n\nTail");
        let after = prefix.len() + line.find(" B").unwrap_or(line.len());
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, Mode::Rich, &original);
        place_caret(&view, cx, &original, after);
        draw(cx);
        view.read_with(&cx.cx, |editor, _| {
            let row = editor.last_rows.iter().find(|row| row.line == 2).unwrap();
            assert_eq!(row.shaped.text, display);
        });
        cx.simulate_keystrokes("backspace");
        let edited = format!("{prefix}{expected}\n\nTail");
        assert_eq!(persistable(&view, cx), edited, "{line:?}");
        let caret = prefix.len() + expected.find(" B").unwrap_or(expected.len());
        assert_selection(&view, cx, &edited, caret..caret, false);
        cx.simulate_keystrokes("ctrl-z");
        assert_eq!(persistable(&view, cx), original);
        assert_selection(&view, cx, &original, after..after, false);
        assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));
    }
}

#[test]
fn native_backspace_inside_explicit_closer_does_not_use_a_stale_hidden_pair() {
    let original = "Intro\n\nA **中文** B\n";
    let after = original.find(" B").unwrap();
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, original);
    place_caret(&view, cx, original, after);
    draw(cx);
    view.read_with(&cx.cx, |editor, _| {
        assert!(editor.last_hidden_backspace.is_some());
    });
    // Move inside the raw closer and dispatch without refreshing the paint.
    place_caret(&view, cx, original, after - 1);
    cx.update_window_entity(&view, |editor, window, cx| {
        editor.backspace(&crate::editor::Backspace, window, cx);
    });
    assert_eq!(persistable(&view, cx), "Intro\n\nA **中文* B\n");
}

#[test]
fn native_backspace_after_click_at_a_hidden_closer_needs_no_new_frame() {
    let prefix = "Intro\n\n";
    let text = "Intro\n\nA **中文** B\n";
    let after = text.find(" B").unwrap();
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, text);
    let click = view.read_with(&cx.cx, |editor, _| {
        assert!(
            editor.last_hidden_backspace.is_none(),
            "the prior caret was elsewhere"
        );
        let row = editor.last_rows.iter().find(|row| row.line == 2).unwrap();
        assert_eq!(row.shaped.text, "A 中文 B");
        let bounds = editor.last_text_bounds.unwrap();
        let (left, _) = editor.content_metrics(bounds);
        let offset = row.caret_position(after - prefix.len());
        point(
            px(left + row.inset) + offset.x,
            bounds.top() + px(PAD_Y + row.text_top + row.text_height / 2.) + offset.y,
        )
    });
    // Call the real pointer handlers in the same update as Backspace. The
    // simulator's run-until-parked would otherwise paint between the events.
    cx.update_window_entity(&view, |editor, window, cx| {
        editor.on_mouse_down(
            &gpui::MouseDownEvent {
                button: MouseButton::Left,
                position: click,
                click_count: 1,
                ..Default::default()
            },
            window,
            cx,
        );
        editor.on_mouse_up(
            &gpui::MouseUpEvent {
                button: MouseButton::Left,
                position: click,
                click_count: 1,
                ..Default::default()
            },
            window,
            cx,
        );
        assert_eq!(editor.selection_range(cx), after..after);
        assert!(
            editor.last_hidden_backspace.is_none(),
            "no paint after the pointer event"
        );
        editor.backspace(&crate::editor::Backspace, window, cx);
    });
    assert_eq!(persistable(&view, cx), "Intro\n\nA **中** B\n");
}

#[test]
fn native_backspace_twice_in_one_update_reproves_the_hidden_closer() {
    let text = "Intro\n\nA **中文字** B\n";
    let after = text.find(" B").unwrap();
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, text);
    place_caret(&view, cx, text, after);
    draw(cx);
    cx.update_window_entity(&view, |editor, window, cx| {
        let revision = editor.source_revision();
        editor.backspace(&crate::editor::Backspace, window, cx);
        assert_eq!(editor.persistable_text(cx), "Intro\n\nA **中文** B\n");
        assert_eq!(editor.source_revision(), revision + 1);
        editor.backspace(&crate::editor::Backspace, window, cx);
        assert_eq!(editor.persistable_text(cx), "Intro\n\nA **中** B\n");
    });
    cx.simulate_keystrokes("ctrl-z");
    assert_eq!(persistable(&view, cx), "Intro\n\nA **中文** B\n");
    cx.simulate_keystrokes("ctrl-z");
    assert_eq!(persistable(&view, cx), text);
}

#[test]
fn native_backspace_html_and_highlight_reprove_without_draw_and_keep_explicit_markup() {
    for (line, after_twice, explicit) in [
        ("A ==中文字== B", "A ==中== B", "A ==中文字= B"),
        ("A <u>中文字</u> B", "A <u>中</u> B", "A <u>中文字</> B"),
        (
            "A <mark>中文字</mark> B",
            "A <mark>中</mark> B",
            "A <mark>中文字</mar> B",
        ),
    ] {
        let before = format!("Intro\n\n{line}\n");
        let at = before.find(" B").unwrap();
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, Mode::Rich, &before);
        place_caret(&view, cx, &before, at);
        cx.update_window_entity(&view, |editor, window, cx| {
            editor.backspace(&crate::editor::Backspace, window, cx);
            editor.backspace(&crate::editor::Backspace, window, cx);
        });
        assert_eq!(persistable(&view, cx), format!("Intro\n\n{after_twice}\n"));
        cx.simulate_keystrokes("ctrl-z ctrl-z");
        assert_eq!(persistable(&view, cx), before);
        place_caret(&view, cx, &before, at - 1);
        cx.update_window_entity(&view, |editor, window, cx| {
            editor.backspace(&crate::editor::Backspace, window, cx);
        });
        assert_eq!(persistable(&view, cx), format!("Intro\n\n{explicit}\n"));
    }
}

#[test]
fn native_backspace_without_draw_does_not_guess_through_html_in_the_body() {
    let text = "Intro\n\nA <u>中<strong>文</strong></u> B\n";
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, text);
    place_caret(&view, cx, text, text.find(" B").unwrap());
    cx.update_window_entity(&view, |editor, window, cx| {
        editor.backspace(&crate::editor::Backspace, window, cx);
    });
    assert_eq!(persistable(&view, cx), text);
    assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));
}

#[test]
fn shift_tab_outdent_counts_only_ascii_spaces_before_unicode() {
    for mode in [Mode::Source, Mode::Rich] {
        for text in ["中文", "👩‍💻emoji", " 中文", "  👩‍💻emoji"] {
            let mut app = TestAppContext::single();
            let (view, cx) = open(&mut app, mode, text);
            let revision = view.read_with(&cx.cx, |editor, _| editor.source_revision());
            cx.simulate_keystrokes("shift-tab");
            assert_eq!(persistable(&view, cx), text.trim_start_matches(' '));
            view.read_with(&cx.cx, |editor, _| {
                assert_eq!(
                    editor.source_revision(),
                    revision + u64::from(text.starts_with(' '))
                );
            });
            if text.starts_with(' ') {
                cx.simulate_keystrokes("ctrl-z");
                assert_eq!(persistable(&view, cx), text);
            }
            assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));
        }
    }
}

#[test]
fn shift_tab_outdent_binding_still_navigates_native_table_cells() {
    let text = "Intro\n\n| 名 | 值 |\n|---|---|\n| 中 | 字 |\n";
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, text);
    let right = view.read_with(&cx.cx, |editor, _| {
        editor.table_cell_bounds(2, 0, 1).unwrap().center()
    });
    cx.simulate_click(right, Modifiers::default());
    draw(cx);
    cx.simulate_keystrokes("shift-tab");
    view.read_with(&cx.cx, |editor, app| {
        assert_eq!(editor.active_table.as_ref().unwrap().selected_column, 0);
        let byte = text.find('名').unwrap() + "名".len();
        assert_eq!(editor.selection_range(app), byte..byte);
        assert_eq!(editor.persistable_text(app), text);
        assert!(!editor.can_undo());
    });
}

#[test]
fn native_indent_applies_to_every_selected_line_and_keeps_direction() {
    for mode in [Mode::Source, Mode::Rich] {
        // Forward selection that also covers a blank line.
        let source = "one\n\ntwo\nfour";
        let indented = "  one\n  \n  two\n  four";
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, mode, source);
        cx.update_window_entity(&view, |editor, window, cx| {
            let start = editor.doc.pos_of_byte(0);
            let end = editor.doc.pos_of_byte(source.len());
            editor.set_selection(start, end, window, cx);
            editor.indent(&Indent, window, cx);
        });
        assert_eq!(persistable(&view, cx), indented, "{mode:?}");
        assert_selection(&view, cx, indented, 2..indented.len(), false);
        cx.simulate_keystrokes("ctrl-z");
        assert_eq!(persistable(&view, cx), source, "{mode:?}");

        // Reversed selection across two lines keeps its direction.
        let source = "one\ntwo\nthree";
        let indented = "  one\n  two\nthree";
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, mode, source);
        cx.update_window_entity(&view, |editor, window, cx| {
            let start = editor.doc.pos_of_byte(0);
            let end = editor
                .doc
                .pos_of_byte(source.find("two").unwrap() + "two".len());
            editor.set_selection(end, start, window, cx);
            editor.indent(&Indent, window, cx);
        });
        assert_eq!(persistable(&view, cx), indented, "{mode:?}");
        assert_selection(&view, cx, indented, 2..11, true);
        cx.simulate_keystrokes("ctrl-z");
        assert_eq!(persistable(&view, cx), source, "{mode:?}");

        // CRLF lines keep both ending bytes on every selected line.
        let source = "one\r\ntwo\r\nthree";
        let indented = "  one\r\n  two\r\nthree";
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, mode, source);
        cx.update_window_entity(&view, |editor, window, cx| {
            let start = editor.doc.pos_of_byte(0);
            let end = editor
                .doc
                .pos_of_byte(source.find("two").unwrap() + "two".len());
            editor.set_selection(start, end, window, cx);
            editor.indent(&Indent, window, cx);
        });
        assert_eq!(persistable(&view, cx), indented, "{mode:?}");
        assert_selection(&view, cx, indented, 2..12, false);
        cx.simulate_keystrokes("ctrl-z");
        assert_eq!(persistable(&view, cx), source, "{mode:?}");
    }
}

#[test]
fn native_outdent_applies_to_every_selected_line_with_short_indent() {
    for mode in [Mode::Source, Mode::Rich] {
        // Line 0 has only one space, the blank line none, the last line a tab.
        let source = " one\n\n   two\n\tthree";
        let outdented = "one\n\n two\nthree";
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, mode, source);
        cx.update_window_entity(&view, |editor, window, cx| {
            let start = editor.doc.pos_of_byte(0);
            let end = editor.doc.pos_of_byte(source.len());
            editor.set_selection(start, end, window, cx);
            editor.outdent(&Outdent, window, cx);
        });
        assert_eq!(persistable(&view, cx), outdented, "{mode:?}");
        assert_selection(&view, cx, outdented, 0..outdented.len(), false);
        cx.simulate_keystrokes("ctrl-z");
        assert_eq!(persistable(&view, cx), source, "{mode:?}");

        // CRLF lines lose their indentation without keeping a stray CR.
        let source = "  one\r\n\ttwo\r\nthree";
        let outdented = "one\r\ntwo\r\nthree";
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, mode, source);
        cx.update_window_entity(&view, |editor, window, cx| {
            let start = editor.doc.pos_of_byte(0);
            let end = editor.doc.pos_of_byte(source.len());
            editor.set_selection(start, end, window, cx);
            editor.outdent(&Outdent, window, cx);
        });
        assert_eq!(persistable(&view, cx), outdented, "{mode:?}");
        assert_selection(&view, cx, outdented, 0..outdented.len(), false);
        cx.simulate_keystrokes("ctrl-z");
        assert_eq!(persistable(&view, cx), source, "{mode:?}");
    }
}

#[test]
fn native_inline_format_is_limited_to_one_paragraph_or_heading_block() {
    // A fenced code block is never rewritten by an inline format command.
    let source = "Intro\n\n```rust\ncode here\n```\n\nOutro\n";
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    let start = source.find("code here").unwrap();
    cx.update_window_entity(&view, |editor, window, cx| {
        let a = editor.doc.pos_of_byte(start);
        let b = editor.doc.pos_of_byte(start + "code here".len());
        editor.set_selection(a, b, window, cx);
        editor.toggle_inline_format(InlineFormat::Bold, window, cx);
    });
    assert_eq!(persistable(&view, cx), source);
    assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));

    // A selection crossing the blank line into a second block is a no-op.
    let source = "first\n\nsecond\n";
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    cx.update_window_entity(&view, |editor, window, cx| {
        let a = editor.doc.pos_of_byte(0);
        let b = editor
            .doc
            .pos_of_byte(source.find("second").unwrap() + "second".len());
        editor.set_selection(a, b, window, cx);
        editor.toggle_inline_format(InlineFormat::Italic, window, cx);
    });
    assert_eq!(persistable(&view, cx), source);
    assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));

    // The ordinary single-block selection still wraps exactly as before.
    let source = "hello world";
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    let start = source.find("world").unwrap();
    cx.update_window_entity(&view, |editor, window, cx| {
        let a = editor.doc.pos_of_byte(start);
        let b = editor.doc.pos_of_byte(start + "world".len());
        editor.set_selection(a, b, window, cx);
        editor.toggle_inline_format(InlineFormat::Bold, window, cx);
    });
    assert_eq!(persistable(&view, cx), "hello **world**");
}

#[test]
fn native_inline_format_clamps_structure_prefixes_to_prose() {
    for (source, whole_line, caret_at_zero) in [
        ("# Title", "# **Title**", "# ****Title"),
        ("## Title ##", "## **Title** ##", "## ****Title ##"),
        ("# 图 {#top}", "# **图** {#top}", "# ****图 {#top}"),
        ("# 图 {.class}", "# **图** {.class}", "# ****图 {.class}"),
        (
            "# 图 {#top .key=value}",
            "# **图** {#top .key=value}",
            "# ****图 {#top .key=value}",
        ),
        ("# H1 # {#id}", "# **H1** # {#id}", "# ****H1 # {#id}"),
        (
            "> # Title {#id}",
            "> # **Title** {#id}",
            "> # ****Title {#id}",
        ),
        (
            "- # Title {#id}",
            "- # **Title** {#id}",
            "- # ****Title {#id}",
        ),
        (
            "Title {#id}\n===",
            "**Title** {#id}\n===",
            "****Title {#id}\n===",
        ),
        (
            "Title {.class}\n---",
            "**Title** {.class}\n---",
            "****Title {.class}\n---",
        ),
        (
            "Title {#id .key=value}\n===",
            "**Title** {#id .key=value}\n===",
            "****Title {#id .key=value}\n===",
        ),
        ("> quote", "> **quote**", "> ****quote"),
        ("> - item", "> - **item**", "> - ****item"),
        ("- > quoted", "- > **quoted**", "- > ****quoted"),
        ("- tight", "- **tight**", "- ****tight"),
        (
            "- loose\n\n- next\n",
            "- **loose**\n\n- next\n",
            "- ****loose\n\n- next\n",
        ),
        ("- [ ] task", "- [ ] **task**", "- [ ] ****task"),
        ("text  ", "**text**  ", "****text  "),
        ("  text", "  **text**", "  ****text"),
        (">  text", ">  **text**", ">  ****text"),
    ] {
        for mode in [Mode::Source, Mode::Rich] {
            let mut app = TestAppContext::single();
            let (view, cx) = open(&mut app, mode, source);
            let line_end = source.find('\n').unwrap_or(source.len());
            cx.update_window_entity(&view, |editor, window, cx| {
                let start = editor.doc.pos_of_byte(0);
                let end = editor.doc.pos_of_byte(line_end);
                editor.set_selection(start, end, window, cx);
                editor.toggle_inline_format(InlineFormat::Bold, window, cx);
            });
            assert_eq!(persistable(&view, cx), whole_line, "{mode:?} {source:?}");

            let mut app = TestAppContext::single();
            let (view, cx) = open(&mut app, mode, source);
            cx.update_window_entity(&view, |editor, window, cx| {
                let start = editor.doc.pos_of_byte(0);
                editor.set_selection(start, start, window, cx);
                editor.toggle_inline_format(InlineFormat::Bold, window, cx);
            });
            assert_eq!(
                persistable(&view, cx),
                caret_at_zero,
                "{mode:?} {source:?} at column zero"
            );
        }
    }
}

#[test]
fn native_inline_format_refuses_non_prose_blocks_and_modes() {
    // HTML, table cells and indented code are never rewritten.
    for (source, needle) in [
        ("Intro\n\n<div>\nraw html\n</div>\n", "raw html"),
        ("Intro\n\n| 名 | 值 |\n|---|---|\n| 中 | 字 |\n", "中"),
        ("Intro\n\n    indented code\n\nOutro\n", "indented code"),
    ] {
        let start = source.find(needle).unwrap();
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, Mode::Rich, source);
        cx.update_window_entity(&view, |editor, window, cx| {
            let a = editor.doc.pos_of_byte(start);
            let b = editor.doc.pos_of_byte(start + needle.len());
            editor.set_selection(a, b, window, cx);
            editor.toggle_inline_format(InlineFormat::Bold, window, cx);
        });
        assert_eq!(persistable(&view, cx), source, "{needle}");
        assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));
    }

    // The setext underline is structural, not prose.
    let source = "Title\n=====\n\nNext\n";
    let start = source.find("=====").unwrap();
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    cx.update_window_entity(&view, |editor, window, cx| {
        let a = editor.doc.pos_of_byte(start);
        let b = editor.doc.pos_of_byte(start + "=====".len());
        editor.set_selection(a, b, window, cx);
        editor.toggle_inline_format(InlineFormat::Bold, window, cx);
    });
    assert_eq!(persistable(&view, cx), source);
    assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));

    // A caret after a closing ATX hash run has no prose to format.
    let source = "## Title ##";
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    cx.update_window_entity(&view, |editor, window, cx| {
        let end = editor.doc.pos_of_byte(source.len());
        editor.set_selection(end, end, window, cx);
        editor.toggle_inline_format(InlineFormat::Bold, window, cx);
    });
    assert_eq!(persistable(&view, cx), source);
    assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));

    // An empty ATX heading has no prose body to format.
    for source in ["#", "# "] {
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, Mode::Rich, source);
        cx.update_window_entity(&view, |editor, window, cx| {
            let start = editor.doc.pos_of_byte(0);
            editor.set_selection(start, start, window, cx);
            editor.toggle_inline_format(InlineFormat::Bold, window, cx);
        });
        assert_eq!(persistable(&view, cx), source);
        assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));
    }

    // Reading mode never interprets Markdown for inline formatting.
    let source = "# Title";
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Reading, source);
    cx.update_window_entity(&view, |editor, window, cx| {
        let a = editor.doc.pos_of_byte(2);
        let b = editor.doc.pos_of_byte(source.len());
        editor.set_selection(a, b, window, cx);
        editor.toggle_inline_format(InlineFormat::Bold, window, cx);
    });
    assert_eq!(persistable(&view, cx), source);
    assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));

    // Plain-text documents never expose Markdown inline formatting.
    let source = "# Title";
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Source, source);
    cx.update_window_entity(&view, |editor, window, cx| {
        editor.apply_document_kind(crate::document::DocumentKind::PlainText, window, cx);
        let a = editor.doc.pos_of_byte(2);
        let b = editor.doc.pos_of_byte(source.len());
        editor.set_selection(a, b, window, cx);
        editor.toggle_inline_format(InlineFormat::Bold, window, cx);
    });
    assert_eq!(persistable(&view, cx), source);
    assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));
}

#[test]
fn native_inline_format_ignores_footnote_definitions_and_continuations() {
    let source = "Intro\n\n[^1]: Note\n    continued\n\n> quoted body\n\nBody\n";
    let definition_start = source.find("[^1]").unwrap();
    let definition_end = definition_start + source[definition_start..].find('\n').unwrap();
    let note = source.find("Note").unwrap();
    let continuation = source.find("continued").unwrap();
    let intro = source.find("Intro").unwrap();
    let quoted = source.find("quoted").unwrap();
    for mode in [Mode::Source, Mode::Rich] {
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, mode, source);
        cx.update_window_entity(&view, |editor, window, cx| {
            for (start, end) in [
                (definition_start, definition_end),
                (note, note + "Note".len()),
                (continuation, continuation + "continued".len()),
            ] {
                let a = editor.doc.pos_of_byte(start);
                let b = editor.doc.pos_of_byte(end);
                editor.set_selection(a, b, window, cx);
                editor.toggle_inline_format(InlineFormat::Bold, window, cx);
                assert_eq!(editor.doc.text(), source, "{mode:?} {start}..{end}");
                assert!(!editor.can_undo(), "{mode:?} {start}..{end}");
            }
            // Ordinary paragraphs and blockquotes in the same document still
            // format normally; the ancestry check is scoped to Footnote.
            let a = editor.doc.pos_of_byte(intro);
            let b = editor.doc.pos_of_byte(intro + "Intro".len());
            editor.set_selection(a, b, window, cx);
            editor.toggle_inline_format(InlineFormat::Bold, window, cx);
            assert_eq!(
                editor.persistable_text(cx),
                source.replacen("Intro", "**Intro**", 1),
                "{mode:?}"
            );
        });

        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, mode, source);
        cx.update_window_entity(&view, |editor, window, cx| {
            let a = editor.doc.pos_of_byte(quoted);
            let b = editor.doc.pos_of_byte(quoted + "quoted".len());
            editor.set_selection(a, b, window, cx);
            editor.toggle_inline_format(InlineFormat::Bold, window, cx);
            assert_eq!(
                editor.persistable_text(cx),
                source.replacen("quoted", "**quoted**", 1),
                "{mode:?}"
            );
        });
    }
}

#[test]
fn native_inline_format_reclamps_a_caret_in_trailing_whitespace() {
    for mode in [Mode::Source, Mode::Rich] {
        let source = "text  ";
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, mode, source);
        cx.simulate_keystrokes("end");
        cx.update_window_entity(&view, |editor, window, cx| {
            let end = editor.doc.pos_of_byte(source.len());
            assert_eq!(editor.selection_range(cx), source.len()..source.len());
            assert_eq!(editor.cursor, end);
            editor.toggle_inline_format(InlineFormat::Bold, window, cx);
        });
        assert_eq!(persistable(&view, cx), "text****  ", "{mode:?}");
    }
}

#[test]
fn native_setext_heading_attributes_stay_out_of_format_and_display() {
    for source in [
        "Title {#id}\n===\n\nBody\n",
        "Title {.class}\n---\n\nBody\n",
        "Title {#id .key=value}\n===\n\nBody\n",
    ] {
        // Formatting only wraps the prose and leaves the attribute at the end.
        let line_end = source.find('\n').unwrap();
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, Mode::Rich, source);
        cx.update_window_entity(&view, |editor, window, cx| {
            let a = editor.doc.pos_of_byte(0);
            let b = editor.doc.pos_of_byte(line_end);
            editor.set_selection(a, b, window, cx);
            editor.toggle_inline_format(InlineFormat::Bold, window, cx);
        });
        assert_eq!(
            persistable(&view, cx),
            source.replacen("Title", "**Title**", 1),
            "{source:?}"
        );

        // The attribute is hidden in the rendered heading body when the caret
        // is elsewhere, matching the ATX heading behavior.
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, Mode::Rich, source);
        let body = source.find("Body").unwrap();
        place_caret(&view, cx, source, body);
        draw(cx);
        view.read_with(&cx.cx, |editor, _| {
            let row = editor
                .last_rows
                .iter()
                .find(|row| row.line == 0)
                .expect("setext heading row");
            assert_eq!(row.shaped.text.as_ref(), "Title", "{source:?}");
        });
    }
}

#[test]
fn native_inline_format_excludes_crlf_and_first_line_bom() {
    // A CRLF line ending is outside the formatted range.
    let source = "# Title\r\nBody\r\n";
    let line_end = source.find("Body").unwrap();
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    cx.update_window_entity(&view, |editor, window, cx| {
        let a = editor.doc.pos_of_byte(0);
        let b = editor.doc.pos_of_byte(line_end);
        editor.set_selection(a, b, window, cx);
        editor.toggle_inline_format(InlineFormat::Bold, window, cx);
    });
    assert_eq!(persistable(&view, cx), "# **Title**\r\nBody\r\n");

    // A first-line BOM stays before the heading marker and outside markers.
    let source = "\u{feff}# Title";
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    cx.update_window_entity(&view, |editor, window, cx| {
        let a = editor.doc.pos_of_byte(0);
        let b = editor.doc.pos_of_byte(source.len());
        editor.set_selection(a, b, window, cx);
        editor.toggle_inline_format(InlineFormat::Bold, window, cx);
    });
    assert_eq!(persistable(&view, cx), "\u{feff}# **Title**");

    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    cx.update_window_entity(&view, |editor, window, cx| {
        let start = editor.doc.pos_of_byte(0);
        editor.set_selection(start, start, window, cx);
        editor.toggle_inline_format(InlineFormat::Bold, window, cx);
    });
    assert_eq!(persistable(&view, cx), "\u{feff}# ****Title");
}

#[test]
fn native_indent_and_outdent_keep_a_first_line_bom() {
    let source = "\u{feff}text";
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Source, source);
    cx.update_window_entity(&view, |editor, window, cx| {
        let start = editor.doc.pos_of_byte(0);
        editor.set_selection(start, start, window, cx);
        editor.indent(&Indent, window, cx);
    });
    assert_eq!(persistable(&view, cx), "\u{feff}  text");

    let source = "\u{feff}  text";
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Source, source);
    cx.update_window_entity(&view, |editor, window, cx| {
        let start = editor.doc.pos_of_byte(0);
        editor.set_selection(start, start, window, cx);
        editor.outdent(&Outdent, window, cx);
    });
    assert_eq!(persistable(&view, cx), "\u{feff}text");
}

#[test]
fn native_structural_commands_leave_an_active_ime_composition_alone() {
    let source = "Body text\n";
    let caret = source.find("Body").unwrap();
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    place_caret(&view, cx, source, caret);
    cx.update_window_entity(&view, |editor, window, cx| {
        EntityInputHandler::replace_and_mark_text_in_range(
            editor,
            None,
            "pin",
            Some(1..1),
            window,
            cx,
        );
        assert!(editor.composition.is_some());
        let with_preedit = editor.doc.text();
        let revision = editor.revision;

        editor.toggle_inline_format(InlineFormat::Bold, window, cx);
        editor.indent(&Indent, window, cx);
        editor.outdent(&Outdent, window, cx);
        editor.insert_table(1, 2, window, cx);
        editor.insert_image("alt", "pic.png", window, cx);
        // Linked insertion reaches the editor through replace_bytes.
        editor.replace_bytes(0..0, "link", window, cx);

        editor.format_context_menu = Some(FormatContextMenu {
            position: point(px(0.), px(0.)),
            revision: editor.revision,
            selection: (editor.anchor, editor.cursor),
            view: FormatMenuView::Main,
        });
        editor.apply_turn_into(super::turn_into::Kind::Heading(1), window, cx);

        assert!(editor.composition.is_some(), "preedit stays live");
        assert_eq!(editor.doc.text(), with_preedit, "document did not change");
        assert_eq!(editor.revision, revision);
        assert_eq!(editor.persistable_text(cx), source);
    });
}

#[cfg(target_os = "macos")]
fn bidi_test_app() -> TestAppContext {
    TestAppContext::build_with_text_system(
        gpui::TestDispatcher::new(0),
        None,
        Arc::new(gpui_apple::AppleTextSystem::new()),
    )
}

#[cfg(target_os = "macos")]
#[test]
fn native_bidi_visual_arrow_acceptance() {
    // The middle of this Hebrew run has unambiguous visual neighbours.
    // Stay within the run to avoid caret affinity at a direction change.
    let source = "אבגד abc 中文";
    let mut app = bidi_test_app();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    let index = "אב".len();
    let mut actual = Vec::new();
    for key in ["left", "right", "shift-left", "shift-right"] {
        place_caret(&view, cx, source, index);
        cx.simulate_keystrokes(key);
        actual.push(cx.update_window_entity(&view, |editor, window, cx| {
            let selection =
                EntityInputHandler::selected_text_range(editor, false, window, cx).unwrap();
            (selection.range, selection.reversed)
        }));
    }
    assert_eq!(persistable(&view, cx), source);
    assert_eq!(
        actual,
        [(3..3, false), (1..1, false), (2..3, false), (1..2, true)],
        "visual Left/Right and Shift+Left/Right in a Hebrew run; UTF-16 offsets and reversal"
    );
}

#[test]
fn native_rich_body_caret_height_survives_paragraph_and_blank_rows() {
    let source = concat!(
        "Native Rich 中文与 ASCII 混排，保持普通正文的字号与行距。\n",
        "\n",
        "\n",
        "https://example.com/research/inkling/caret-height?alpha=one&beta=two&gamma=three&delta=four\n",
        "\n",
        "## 二级标题 Heading\n",
    );
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    cx.simulate_resize(size(px(640.), px(620.)));
    draw(cx);

    let paragraph_end = source.find('\n').unwrap();
    let caret_height = |cx: &mut VisualTestContext, line: usize| {
        draw(cx);
        cx.update_window_entity(&view, |editor, window, _| {
            assert!(
                window.is_window_active() && editor.focus_handle.is_focused(window),
                "the caret must be painted in the focused visible phase"
            );
            assert!(editor.caret_blink_visible());
            let row = editor
                .last_rows
                .iter()
                .find(|row| row.line == line)
                .unwrap_or_else(|| panic!("missing painted row {line}"));
            let bounds = editor.last_text_bounds.unwrap();
            let (text_left, _) = editor.content_metrics(bounds);
            let local = row.caret_position(editor.cursor.col);
            let left = px(text_left + row.inset - row.scroll_x(editor.scroll_x)) + local.x;
            let top = bounds.top() + px(PAD_Y + row.text_top) + local.y;
            let scale = window.scale_factor();
            let color = DocumentPalette::for_window(window).caret;
            let painted = window
                .painted_quads()
                .into_iter()
                .find(|quad| {
                    quad.background.as_solid() == Some(color)
                        && (quad.bounds.left().0 / scale - f32::from(left)).abs() <= 1.
                        && (quad.bounds.top().0 / scale - f32::from(top)).abs() <= 1.
                        && (quad.bounds.size.width.0 / scale - 2.).abs() <= 1.
                })
                .unwrap_or_else(|| panic!("no insertion caret painted on line {line}"))
                .bounds;
            assert!(
                (painted.left().0 / scale - f32::from(left)).abs() <= 1.
                    && (painted.top().0 / scale - f32::from(top)).abs() <= 1.,
                "the caret quad and input coordinates must share one origin"
            );
            painted.size.height.0 / scale
        })
    };

    place_caret(&view, cx, source, paragraph_end);
    let prose = caret_height(cx, 0);

    cx.simulate_keystrokes("enter");
    assert_selection(
        &view,
        cx,
        &format!("{}\n{}", &source[..paragraph_end], &source[paragraph_end..]),
        paragraph_end + 1..paragraph_end + 1,
        false,
    );
    let first_blank = caret_height(cx, 1);

    cx.simulate_keystrokes("enter");
    let edited = format!(
        "{}\n\n{}",
        &source[..paragraph_end],
        &source[paragraph_end..]
    );
    assert_selection(
        &view,
        cx,
        &edited,
        paragraph_end + 2..paragraph_end + 2,
        false,
    );
    let second_blank = caret_height(cx, 2);

    let spacing = cx.update_window_entity(&view, |editor, _, _| {
        (
            editor.native_height_of_line(1),
            editor.native_height_of_line(2),
            editor.native_height_of_line(7),
        )
    });
    assert!(
        (spacing.0 - editor_body_size(&view, cx) * prose::PARAGRAPH_GAP_EM).abs() < 0.01,
        "the first blank keeps its paragraph gap: {spacing:?}"
    );
    assert!(
        (spacing.1 - editor_body_size(&view, cx) * prose::BODY_LINE_RATIO).abs() < 0.01,
        "the second blank keeps body spacing: {spacing:?}"
    );
    for (stage, height) in [
        ("ordinary prose", prose),
        ("first empty row", first_blank),
        ("second empty row", second_blank),
    ] {
        assert!(
            (height - prose).abs() <= 1.,
            "{stage} caret changed height: prose={prose}, {stage}={height}"
        );
    }
    let first_blank_ime = cx.update_window_entity(&view, |editor, window, cx| {
        let element = editor.last_text_bounds.unwrap();
        let offset = edited[..paragraph_end].encode_utf16().count() + 1;
        editor
            .bounds_for_range(offset..offset, element, window, cx)
            .unwrap()
            .size
            .height
    });
    assert!(
        (f32::from(first_blank_ime) - editor_body_size(&view, cx) * prose::BODY_LINE_RATIO).abs()
            < 0.01,
        "the input-method/accessibility caret must use the painted body height"
    );

    assert!(
        spacing.2 > editor_body_size(&view, cx) * prose::BODY_LINE_RATIO + 4.,
        "the H2 row keeps its genuinely taller heading geometry: {spacing:?}"
    );
    cx.update_window_entity(&view, |editor, _, _| {
        let link = editor
            .last_rows
            .iter()
            .find(|row| row.line == 5)
            .expect("wrapped-link row is visible");
        assert!(
            link.wrap.as_ref().is_some_and(|wrap| wrap.len() > 1),
            "the synthetic bare HTTPS link must wrap"
        );
        let heading = editor
            .last_rows
            .iter()
            .find(|row| row.line == 7)
            .expect("wrapped-link fixture keeps the H2 visible");
        assert!(
            f32::from(heading.shaped.font_size) > editor.typography.size + 1.,
            "the off-caret H2 is shaped with the heading font"
        );
        assert!(
            (f32::from(heading.shaped.font_size) * prose::HEADING_LINE_RATIO - heading.text_height)
                .abs()
                < 0.01,
            "the H2 caret geometry remains tied to its real text size"
        );
    });
    assert_eq!(persistable(&view, cx), edited);
}

#[test]
fn native_blank_before_table_fits_the_painted_caret_above_the_table() {
    let source = concat!(
        "普通正文与 ASCII prose 保持原来的段落间距。\n",
        "\n",
        "| 名称 | 数值 |\n",
        "| --- | ---: |\n",
        "| 甲 | 1 |\n",
        "| 乙 | 2 |\n",
    );
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    cx.simulate_resize(size(px(640.), px(620.)));
    draw(cx);

    let blank = source.find('\n').unwrap() + 1;
    let click = view.read_with(&cx.cx, |editor, _| {
        let bounds = editor.last_text_bounds.unwrap();
        let (text_left, _) = editor.content_metrics(bounds);
        let row = editor
            .last_rows
            .iter()
            .find(|row| row.line == 1)
            .expect("the blank before the table is painted");
        point(
            px(text_left + row.inset),
            bounds.top() + px(PAD_Y + row.text_top + row.height * 0.5),
        )
    });
    cx.simulate_click(click, Modifiers::default());
    assert_selection(&view, cx, source, blank..blank, false);

    let caret = painted_insertion_caret(&view, cx, "prose to table blank");
    let table = view.read_with(&cx.cx, |editor, _| {
        editor
            .last_painted_tables
            .first()
            .expect("the table is painted below the blank")
            .bounds
    });
    let (blank_row, prose_bottom, blank_height, body_height) =
        view.read_with(&cx.cx, |editor, _| {
            let bounds = editor.last_text_bounds.unwrap();
            let blank = editor
                .last_rows
                .iter()
                .find(|row| row.line == 1)
                .expect("blank row");
            let prose = editor
                .last_rows
                .iter()
                .find(|row| row.line == 0)
                .expect("prose row");
            (
                bounds.top() + px(PAD_Y + blank.text_top),
                bounds.top() + px(PAD_Y + prose.text_top + prose.text_height),
                blank.height,
                f32::from(blank.shaped.font_size) * super::prose::BODY_LINE_RATIO,
            )
        });
    let close = |a: Pixels, b: Pixels| (f32::from(a) - f32::from(b)).abs() <= 0.51;
    assert!(
        close(caret.top(), blank_row),
        "the fitted caret keeps its insertion origin: caret={caret:?}, row={blank_row:?}"
    );
    assert!(
        f32::from(caret.top()) >= f32::from(prose_bottom) - 0.51,
        "the caret must not paint back into the preceding prose: caret={caret:?}, prose_bottom={prose_bottom:?}"
    );
    assert!(
        f32::from(caret.bottom()) <= f32::from(table.top()) + 0.51,
        "the caret overlaps the painted table header: caret={caret:?}, table={table:?}"
    );
    assert!(
        f32::from(caret.size.height) <= body_height + 0.51,
        "the fitted caret should not exceed the body caret: {caret:?}"
    );
    assert!(
        (f32::from(caret.size.height) - blank_height).abs() <= 0.51,
        "a solitary short paragraph gap uses its real envelope: caret={caret:?}, gap={blank_height}"
    );

    let ime_height = cx.update_window_entity(&view, |editor, window, cx| {
        let element = editor.last_text_bounds.unwrap();
        let offset = utf16_len(&source[..blank]);
        editor
            .bounds_for_range(offset..offset, element, window, cx)
            .unwrap()
            .size
            .height
    });
    assert!(
        close(ime_height, caret.size.height),
        "IME/accessibility bounds must follow the fitted painted caret: ime={ime_height:?}, caret={caret:?}"
    );
    assert_eq!(persistable(&view, cx), source);

    // Entering the table keeps the independent table-cell caret metric.
    let cell = view.read_with(&cx.cx, |editor, _| {
        editor
            .table_cell_bounds(2, 1, 0)
            .expect("the table body cell is painted")
            .center()
    });
    cx.simulate_click(cell, Modifiers::default());
    let table_caret = painted_insertion_caret(&view, cx, "table cell");
    assert!(
        (f32::from(table_caret.size.height) - 18.).abs() <= 0.51,
        "table-cell insertion keeps its 18 px caret: {table_caret:?}"
    );
    assert_eq!(persistable(&view, cx), source);
}

#[test]
fn native_blank_after_heading_fits_between_heading_and_paragraph() {
    let source = concat!(
        "## 说明 Heading\n",
        "\n",
        "下方段落正文不得被上方空白行的光标覆盖。\n",
    );
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    cx.simulate_resize(size(px(640.), px(620.)));
    draw(cx);

    let blank = source.find('\n').unwrap() + 1;
    place_caret(&view, cx, source, blank);
    assert_selection(&view, cx, source, blank..blank, false);
    let caret = painted_insertion_caret(&view, cx, "heading to paragraph blank");
    let (heading_bottom, paragraph_top, header_height, body_height) =
        view.read_with(&cx.cx, |editor, _| {
            let bounds = editor.last_text_bounds.unwrap();
            let heading = editor
                .last_rows
                .iter()
                .find(|row| row.line == 0)
                .expect("heading row");
            let paragraph = editor
                .last_rows
                .iter()
                .find(|row| row.line == 2)
                .expect("paragraph row");
            (
                bounds.top() + px(PAD_Y + heading.text_top + heading.text_height),
                bounds.top() + px(PAD_Y + paragraph.text_top),
                heading.text_height,
                f32::from(paragraph.shaped.font_size) * super::prose::BODY_LINE_RATIO,
            )
        });
    assert!(
        header_height > body_height,
        "the heading keeps its genuinely taller text height"
    );
    assert!(
        f32::from(caret.top()) >= f32::from(heading_bottom) - 0.51,
        "the caret must not paint into the heading: caret={caret:?}, heading_bottom={heading_bottom:?}"
    );
    assert!(
        f32::from(caret.bottom()) <= f32::from(paragraph_top) + 0.51,
        "the caret overlaps the lower paragraph: caret={caret:?}, paragraph_top={paragraph_top:?}"
    );
    assert!(
        f32::from(caret.size.height) < body_height - 4.,
        "the heading-specific gap is shorter than a body caret: caret={caret:?}, body={body_height}"
    );
    let gap_height = paragraph_top - heading_bottom;
    assert!(
        (f32::from(caret.size.height) - f32::from(gap_height)).abs() <= 0.51,
        "the heading gap uses its complete real envelope: caret={caret:?}, gap={gap_height:?}"
    );

    let ime_height = cx.update_window_entity(&view, |editor, window, cx| {
        let element = editor.last_text_bounds.unwrap();
        let offset = utf16_len(&source[..blank]);
        editor
            .bounds_for_range(offset..offset, element, window, cx)
            .unwrap()
            .size
            .height
    });
    assert!(
        (f32::from(ime_height) - f32::from(caret.size.height)).abs() <= 0.51,
        "IME/accessibility bounds must follow the fitted painted caret: ime={ime_height:?}, caret={caret:?}"
    );
    assert_eq!(persistable(&view, cx), source);

    // A second blank row supplies enough real whitespace for the ordinary
    // body caret without changing the heading or paragraph margins.
    cx.simulate_keystrokes("enter");
    let edited = format!("{}\n{}", &source[..blank], &source[blank..]);
    assert_selection(&view, cx, &edited, blank + 1..blank + 1, false);
    let body_caret = painted_insertion_caret(&view, cx, "two blanks after heading");
    let paragraph_top = view.read_with(&cx.cx, |editor, _| {
        let bounds = editor.last_text_bounds.unwrap();
        let paragraph = editor
            .last_rows
            .iter()
            .find(|row| row.line == 3)
            .expect("the paragraph follows the second blank");
        bounds.top() + px(PAD_Y + paragraph.text_top)
    });
    assert!(
        (f32::from(body_caret.size.height) - body_height).abs() <= 1.,
        "successive blank rows restore the full body caret: {body_caret:?}, body={body_height}"
    );
    assert!(
        f32::from(body_caret.bottom()) <= f32::from(paragraph_top) + 0.51,
        "the restored body caret stays above the paragraph: caret={body_caret:?}, paragraph_top={paragraph_top:?}"
    );
    assert_eq!(persistable(&view, cx), edited);
}

#[test]
fn source_mode_blank_rows_keep_the_source_line_caret() {
    let source = "Before\n\nAfter";
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Source, source);
    let blank = source.find('\n').unwrap() + 1;
    place_caret(&view, cx, source, blank);
    assert_selection(&view, cx, source, blank..blank, false);
    let caret = painted_insertion_caret(&view, cx, "source blank");
    let row_height = view.read_with(&cx.cx, |editor, _| editor.row_height);
    assert!(
        (f32::from(caret.size.height) - row_height).abs() <= 1.,
        "Source mode keeps the uniform source-line caret: caret={caret:?}, row={row_height}"
    );
    assert_eq!(persistable(&view, cx), source);
}

fn editor_body_size(view: &Entity<Editor>, cx: &VisualTestContext) -> f32 {
    view.read_with(&cx.cx, |editor, _| editor.typography.size)
}

#[cfg(target_os = "macos")]
#[test]
fn native_bidi_wrapped_caret_paint_click_and_shift_use_the_same_geometry() {
    let source = format!("{}abc אבגד xyz and the end", "prefix words ".repeat(12));
    let mut app = bidi_test_app();
    let (view, cx) = open(&mut app, Mode::Rich, &source);
    cx.simulate_resize(size(px(400.), px(620.)));
    cx.run_until_parked();
    draw(cx);
    let start = source.find("אבגד").unwrap();
    let mid = start + "אב".len();
    let left = start + "אבג".len();
    let revision = view.read_with(&cx.cx, |editor, _| editor.source_revision());

    let painted_caret = |cx: &mut VisualTestContext, stage: &str| {
        draw(cx);
        cx.update_window_entity(&view, |editor, window, _| {
            assert!(window.is_window_active(), "{stage}: test window is active");
            assert!(
                editor.focus_handle.is_focused(window),
                "{stage}: Native editor has focus"
            );
            assert!(
                editor.caret_blink_visible(),
                "{stage}: blink is in its visible phase"
            );
            let row = &editor.last_rows[0];
            let bounds = editor.last_text_bounds.unwrap();
            let (text_left, _) = editor.content_metrics(bounds);
            let local = row.caret_position(editor.cursor.col);
            let x = px(text_left + row.inset - row.scroll_x(editor.scroll_x)) + local.x;
            let y = bounds.top() + px(PAD_Y + row.text_top) + local.y;
            let scale = window.scale_factor();
            let color = DocumentPalette::for_window(window).caret;
            let quads = window.painted_quads();
            let bounds = quads
                .into_iter()
                .find(|quad| {
                    quad.background.as_solid() == Some(color)
                        && (quad.bounds.left().0 / scale - f32::from(x)).abs() <= 1.
                        && (quad.bounds.top().0 / scale - f32::from(y)).abs() <= 1.
                })
                .unwrap_or_else(|| {
                    panic!("{stage}: no caret quad at {x:?}, {y:?} inside {bounds:?}")
                })
                .bounds;
            point(px(bounds.left().0 / scale), px(bounds.center().y.0 / scale))
        })
    };
    place_caret(&view, cx, &source, mid);
    let before = painted_caret(cx, "initial");
    view.read_with(&cx.cx, |editor, _| {
        let row = &editor.last_rows[0];
        assert!(row.shaped.text.contains("xyz"));
        assert!(
            row.caret_position(mid).y > px(0.),
            "caret must be on a continuation row"
        );
    });
    cx.simulate_keystrokes("left");
    assert_selection(&view, cx, &source, left..left, false);
    let after = painted_caret(cx, "after left");
    assert!(after.x < before.x);
    assert_eq!(after.y, before.y);

    // Click the pixel used to paint the old caret, then select visually
    // leftward. The selection grows forward in UTF-8 and UTF-16.
    cx.simulate_click(before, Modifiers::default());
    assert_selection(&view, cx, &source, mid..mid, false);
    assert_eq!(painted_caret(cx, "after click"), before);
    cx.simulate_keystrokes("shift-left");
    assert_selection(&view, cx, &source, mid..left, false);
    cx.simulate_keystrokes("left");
    assert_selection(&view, cx, &source, left..left, false);
    assert_eq!(painted_caret(cx, "after collapsing the selection"), after);
    view.read_with(&cx.cx, |editor, cx| {
        assert_eq!(editor.persistable_text(cx), source);
        assert_eq!(editor.source_revision(), revision);
        assert!(!editor.can_undo());
    });
}

#[cfg(target_os = "macos")]
#[test]
fn native_bidi_does_not_skip_explicit_markup_using_a_stale_projection() {
    let source = "prefix **אבגד** tail";
    let mut app = bidi_test_app();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    view.read_with(&cx.cx, |editor, _| {
        let row = &editor.last_rows[0];
        assert!(row.bidi_caret.is_some());
        assert_eq!(row.shaped.text, "prefix אבגד tail");
    });

    // Put an exact source caret inside the closing pair, without painting.
    // The previous frame still maps both marker bytes to one display stop.
    let closing = source.rfind("**").unwrap();
    place_caret(&view, cx, source, closing + 1);
    cx.simulate_keystrokes("shift-left");
    assert_selection(&view, cx, source, closing..closing + 1, true);
    draw(cx);
    view.read_with(&cx.cx, |editor, _| {
        assert_eq!(editor.last_rows[0].shaped.text, source);
        assert!(!editor.can_undo());
    });
    cx.simulate_keystrokes("backspace");
    assert_eq!(persistable(&view, cx), "prefix **אבגד* tail");
    cx.simulate_keystrokes("ctrl-z");
    assert_eq!(persistable(&view, cx), source);
    assert_selection(&view, cx, source, closing..closing + 1, true);
}

#[test]
fn n8_duplicate_final_line_keeps_each_line_separate() {
    for (mode, key) in [(Mode::Source, "cmd-d"), (Mode::Rich, "ctrl-d")] {
        for (source, expected) in [
            ("末行👩‍💻", "末行👩‍💻\n末行👩‍💻"),
            ("first\r\n末行👩‍💻", "first\r\n末行👩‍💻\r\n末行👩‍💻"),
            ("first\n末行👩‍💻\n", "first\n末行👩‍💻\n末行👩‍💻\n"),
        ] {
            let mut app = TestAppContext::single();
            let (view, cx) = open(&mut app, mode, source);
            let byte = source.rfind("末行").unwrap() + "末".len();
            place_caret(&view, cx, source, byte);
            cx.simulate_keystrokes(key);
            assert_eq!(persistable(&view, cx), expected, "{mode:?} {key}");
            cx.simulate_keystrokes("ctrl-z");
            assert_eq!(persistable(&view, cx), source);
            assert_selection(&view, cx, source, byte..byte, false);
            assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));
            cx.simulate_keystrokes("ctrl-shift-z");
            assert_eq!(persistable(&view, cx), expected);
        }
    }
}

#[cfg(debug_assertions)]
fn n8_prose_menu(view: &Entity<Editor>, cx: &mut VisualTestContext, byte: usize) {
    draw(cx);
    let point = view.read_with(&cx.cx, |editor, _| {
        let target = editor.doc.pos_of_byte(byte);
        let row = editor
            .last_rows
            .iter()
            .find(|row| row.line == target.line)
            .unwrap();
        let bounds = editor.last_text_bounds.unwrap();
        let left = editor.content_metrics(bounds).0;
        let caret = row.caret_position(target.col);
        point(
            px(left + row.inset - row.scroll_x(editor.scroll_x)) + caret.x,
            bounds.top() + px(PAD_Y + row.text_top + row.text_height * 0.5) + caret.y,
        )
    });
    cx.simulate_mouse_down(point, MouseButton::Right, Modifiers::default());
    cx.simulate_mouse_up(point, MouseButton::Right, Modifiers::default());
    draw(cx);
}

#[cfg(debug_assertions)]
fn n8_menu_click(cx: &mut VisualTestContext, selector: &'static str) {
    let bounds = cx.debug_bounds(selector).expect(selector);
    cx.simulate_click(bounds.center(), Modifiers::default());
    draw(cx);
}

#[test]
fn n8_native_copy_selection_preserves_source_and_projected_list_numbers() {
    let source = concat!(
        "Start\r\n\r\n",
        "3) 甲\r\n9) 乙\r\n9) 丙\r\n\r\n",
        "> 引用\r\n> 第二\r\n\r\n",
        "- [x] 任务\r\n- [ ] 下项\r\n\r\n",
        "```text\r\n9) code\r\n> literal\r\n```\r\n\r\n",
        "End",
    );
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    view.read_with(&cx.cx, |editor, _| {
        for (line, visible) in [(2, "3. 甲\r"), (3, "4. 乙\r"), (4, "5. 丙\r")] {
            let row = editor
                .last_rows
                .iter()
                .find(|row| row.line == line)
                .unwrap();
            assert_eq!(row.shaped.text.as_ref(), visible);
        }
    });

    let byte = |s| source.find(s).unwrap();
    let list = byte("乙")..byte("丙") + '丙'.len_utf8();
    let revision = view.read_with(&cx.cx, |editor, _| editor.revision);
    for range in [
        list,
        byte(") 乙")..byte("丙") + '丙'.len_utf8(),
        byte("引用")..byte("第二") + "第二".len(),
        byte("任务")..byte("下项") + "下项".len(),
        byte("code\r")..byte("literal") + "literal".len(),
        0..source.len(),
    ] {
        cx.update_window_entity(&view, |editor, window, cx| {
            let start = editor.doc.pos_of_byte(range.start);
            let end = editor.doc.pos_of_byte(range.end);
            editor.set_selection(end, start, window, cx);
        });
        assert_selection(&view, cx, source, range, true);
        view.read_with(&cx.cx, |editor, app| {
            assert_eq!(editor.persistable_text(app), source);
            assert_eq!(editor.revision, revision);
            assert!(!editor.can_undo());
        });
    }
}

#[test]
#[cfg(debug_assertions)]
fn n8_native_menu_copy_recovers_parsed_prefixes_and_projected_list_numbers() {
    let source = concat!(
        "Start\r\n\r\n",
        "3) 甲\r\n9) 乙\r\n9) 丙\r\n\r\n",
        "> 引用\r\n> 第二\r\n\r\n",
        "- [x] 任务\r\n- [ ] 下项\r\n\r\n",
        "```text\r\n9) code\r\n> literal\r\n```\r\n\r\n",
        "End",
    );
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    view.read_with(&cx.cx, |editor, _| {
        for (line, visible) in [(2, "3. 甲\r"), (3, "4. 乙\r"), (4, "5. 丙\r")] {
            let row = editor
                .last_rows
                .iter()
                .find(|row| row.line == line)
                .unwrap();
            assert_eq!(row.shaped.text.as_ref(), visible);
        }
    });

    let byte = |s| source.find(s).unwrap();
    let list = byte("乙")..byte("丙") + '丙'.len_utf8();
    let revision = view.read_with(&cx.cx, |editor, _| editor.revision);
    for (range, click, expected) in [
        (list.clone(), list.start, "4) 乙\r\n5) 丙"),
        (byte(") 乙")..list.end, byte("乙"), ") 乙\r\n5) 丙"),
        (
            byte("引用")..byte("第二") + "第二".len(),
            byte("引用"),
            "> 引用\r\n> 第二",
        ),
        (
            byte("任务")..byte("下项") + "下项".len(),
            byte("任务"),
            "- [x] 任务\r\n- [ ] 下项",
        ),
        (
            byte("code\r")..byte("literal") + "literal".len(),
            byte("literal"),
            "code\r\n> literal",
        ),
        (0..source.len(), byte("乙"), source),
    ] {
        cx.update_window_entity(&view, |editor, window, cx| {
            let start = editor.doc.pos_of_byte(range.start);
            let end = editor.doc.pos_of_byte(range.end);
            editor.set_selection(end, start, window, cx);
        });
        n8_prose_menu(&view, cx, click);
        assert_selection(&view, cx, source, range, true);
        n8_menu_click(cx, "native-menu-copy");
        assert_eq!(
            cx.read_from_clipboard().unwrap().text().as_deref(),
            Some(expected)
        );
        view.read_with(&cx.cx, |editor, app| {
            assert_eq!(editor.persistable_text(app), source);
            assert_eq!(editor.revision, revision);
            assert!(!editor.can_undo());
        });
    }
}

#[test]
#[cfg(debug_assertions)]
fn n8_native_menu_cut_uses_exact_selection_and_paste_routes_text_and_images() {
    let source = "Start\r\n\r\n3. First\r\n9. 甲👩‍💻\r\n9. 丙\r\n\r\nEnd";
    let start = source.find('甲').unwrap();
    let end = source.find('丙').unwrap() + '丙'.len_utf8();
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    let images = Rc::new(std::cell::RefCell::new(Vec::new()));
    let captures = images.clone();
    let _sub = cx.update_window_entity(&view, |editor, window, cx| {
        let a = editor.doc.pos_of_byte(start);
        let b = editor.doc.pos_of_byte(end);
        editor.set_selection(b, a, window, cx);
        cx.subscribe(&cx.entity(), move |_, _, event: &EditorEvent, _| {
            if let EditorEvent::PasteImages(items) = event {
                captures.borrow_mut().extend(items.iter().cloned());
            }
        })
    });
    n8_prose_menu(&view, cx, end);
    assert_selection(&view, cx, source, start..end, true);
    n8_menu_click(cx, "native-menu-cut");
    assert_eq!(
        cx.read_from_clipboard().unwrap().text().as_deref(),
        Some(&source[start..end])
    );
    let mut cut = source.to_owned();
    cut.replace_range(start..end, "");
    assert_eq!(persistable(&view, cx), cut);
    cx.simulate_keystrokes("ctrl-z");
    assert_eq!(persistable(&view, cx), source);
    assert_selection(&view, cx, source, start..end, true);
    assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));
    cx.simulate_keystrokes("ctrl-shift-z");
    assert_eq!(persistable(&view, cx), cut);
    cx.simulate_keystrokes("ctrl-z");

    let at = source.find("End").unwrap() + 1;
    n8_prose_menu(&view, cx, at);
    assert_selection(&view, cx, source, at..at, false);
    assert!(cx.debug_bounds("native-menu-cut").is_none());
    assert!(cx.debug_bounds("native-menu-copy").is_none());
    cx.write_to_clipboard(ClipboardItem::new_string("中".to_owned()));
    n8_menu_click(cx, "native-menu-paste");
    let mut pasted = source.to_owned();
    pasted.insert(at, '中');
    assert_eq!(persistable(&view, cx), pasted);
    assert!(images.borrow().is_empty());
    let revision = view.read_with(&cx.cx, |editor, _| editor.revision);

    cx.write_to_clipboard(ClipboardItem::new_image(&gpui::Image {
        format: gpui::ImageFormat::Png,
        bytes: vec![1, 2, 3],
        id: 1,
    }));
    n8_prose_menu(&view, cx, at);
    n8_menu_click(cx, "native-menu-paste");
    assert_eq!(
        *images.borrow(),
        [PastedImageSource::Bytes {
            bytes: vec![1, 2, 3],
            extension: "png".to_owned()
        }]
    );
    view.read_with(&cx.cx, |editor, app| {
        assert_eq!(editor.persistable_text(app), pasted);
        assert_eq!(editor.revision, revision);
    });
}

#[cfg(debug_assertions)]
fn n8_turn_selector(option: &str) -> &'static str {
    match option {
        "text" => "native-turn-kind-0",
        "h1" => "native-turn-kind-1",
        "h2" => "native-turn-kind-2",
        "h3" => "native-turn-kind-3",
        "h4" => "native-turn-kind-4",
        "h5" => "native-turn-kind-5",
        "h6" => "native-turn-kind-6",
        "bullet" => "native-turn-kind-7",
        "numbered" => "native-turn-kind-8",
        "task" => "native-turn-kind-9",
        "quote" => "native-turn-kind-10",
        "callout" => "native-turn-kind-11",
        "code" => "native-turn-kind-12",
        "math" => "native-turn-kind-13",
        _ => panic!("unknown Turn into option {option}"),
    }
}

#[cfg(debug_assertions)]
fn n8_turn_menu(
    view: &Entity<Editor>,
    cx: &mut VisualTestContext,
    source: &str,
    hit: &str,
    option: &str,
) {
    let byte = source.find(hit).unwrap();
    n8_prose_menu(view, cx, byte);
    n8_menu_click(cx, "native-turn-into");
    n8_menu_click(cx, n8_turn_selector(option));
}

#[test]
#[cfg(debug_assertions)]
fn n8_native_prose_menu_groups_formatting_and_keeps_primary_actions_flat() {
    let source = "hello world";
    let word = source.find("world").unwrap();
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);

    n8_prose_menu(&view, cx, word + 2);
    assert!(cx.debug_bounds("native-menu-paste").is_some());
    assert!(cx.debug_bounds("native-menu-cut").is_none());
    assert!(cx.debug_bounds("native-menu-copy").is_none());
    assert!(cx.debug_bounds("native-inline-format").is_none());
    assert!(cx.debug_bounds("native-insert-image").is_some());
    assert!(cx.debug_bounds("native-paste-image").is_none());

    cx.simulate_keystrokes("escape");
    cx.update_window_entity(&view, |editor, window, cx| {
        let start = editor.doc.pos_of_byte(word);
        let end = editor.doc.pos_of_byte(source.len());
        editor.set_selection(end, start, window, cx);
    });
    n8_prose_menu(&view, cx, word + 2);
    assert!(cx.debug_bounds("native-menu-cut").is_some());
    assert!(cx.debug_bounds("native-menu-copy").is_some());
    assert!(cx.debug_bounds("native-menu-paste").is_some());
    assert!(cx.debug_bounds("native-turn-into").is_some());
    assert!(cx.debug_bounds("native-inline-format").is_some());
    assert!(cx.debug_bounds("native-insert-image").is_some());
    assert!(cx.debug_bounds("native-format-bold").is_none());

    n8_menu_click(cx, "native-inline-format");
    for selector in [
        "native-format-bold",
        "native-format-italic",
        "native-format-strike",
        "native-format-code",
        "native-format-link",
    ] {
        assert!(cx.debug_bounds(selector).is_some(), "{selector}");
    }
    n8_menu_click(cx, "native-format-bold");
    assert_eq!(persistable(&view, cx), "hello **world**");
}

#[test]
#[cfg(debug_assertions)]
fn n8_native_prose_menu_insert_image_is_a_direct_event_action() {
    let source = "hello";
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    let requested = Rc::new(std::cell::RefCell::new(0));
    let captured = requested.clone();
    let _sub = cx.update_window_entity(&view, |_editor, _window, cx| {
        cx.subscribe(&cx.entity(), move |_, _, event: &EditorEvent, _| {
            if matches!(event, EditorEvent::RequestInsertImage) {
                *captured.borrow_mut() += 1;
            }
        })
    });
    n8_prose_menu(&view, cx, 2);
    n8_menu_click(cx, "native-insert-image");
    assert_eq!(*requested.borrow(), 1);
    assert_eq!(persistable(&view, cx), source);
}

#[test]
#[cfg(debug_assertions)]
fn n8_turn_into_each_menu_option_uses_one_exact_undo_step() {
    let body = "正文 👩‍💻";
    let source = format!("邻行\r\n\r\n{body}\r\n\r\n保留");
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, &source);
    for (choice, rendered) in [
        ("text", body.to_owned()),
        ("h1", format!("# {body}")),
        ("h2", format!("## {body}")),
        ("h3", format!("### {body}")),
        ("h4", format!("#### {body}")),
        ("h5", format!("##### {body}")),
        ("h6", format!("###### {body}")),
        ("bullet", format!("- {body}")),
        ("numbered", format!("1. {body}")),
        ("task", format!("- [ ] {body}")),
        ("quote", format!("> {body}")),
        ("callout", format!("> [!NOTE]\r\n> {body}")),
        (
            "code",
            format!("{ticks}\r\n{body}\r\n{ticks}", ticks = "\x60\x60\x60"),
        ),
        ("math", format!("$$\r\n{body}\r\n$$")),
    ] {
        let expected = source.replace(body, &rendered);
        n8_turn_menu(&view, cx, &source, body, choice);
        assert_eq!(persistable(&view, cx), expected, "choice {choice}");
        if choice == "text" {
            assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));
            continue;
        }
        cx.simulate_keystrokes("ctrl-z");
        assert_eq!(persistable(&view, cx), source);
        assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));
        cx.simulate_keystrokes("ctrl-shift-z");
        assert_eq!(persistable(&view, cx), expected);
        cx.simulate_keystrokes("ctrl-z");
    }
}

#[test]
#[cfg(debug_assertions)]
fn n8_turn_into_text_removes_existing_block_dressing() {
    for (original, hit, text) in [
        ("- [x] 完成", "完成", "完成"),
        ("## Title ###", "Title", "Title ###"),
        ("Title\r\n=====", "Title", "Title"),
        (
            "> one\r\n> > two\r\n> - item",
            "two",
            "one\r\ntwo\r\n- item",
        ),
        ("> [!NOTE]\r\n> Body", "Body", "Body"),
        ("> [!NOTE]- Title\r\n> Body", "Title", "Title\r\nBody"),
        (
            "~~~rust\r\n# literal\r\n\r\n~~~",
            "literal",
            "# literal\r\n",
        ),
        (
            "- 外层\r\n  - 内层\r\n  - 邻项",
            "内层",
            "- 外层\r\n  内层\r\n  - 邻项",
        ),
        (
            "> ~~~rust\r\n> > literal\r\n> ~~~",
            "literal",
            "> > literal",
        ),
        ("$$\r\nx+1\r\n$$", "$$", "x+1"),
    ] {
        let source = format!("Before\r\n\r\n{original}\r\n\r\nAfter");
        let expected = format!("Before\r\n\r\n{text}\r\n\r\nAfter");
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, Mode::Rich, &source);
        if original.starts_with("$$") {
            place_caret(&view, cx, &source, source.find("x+1").unwrap());
        }
        n8_turn_menu(&view, cx, &source, hit, "text");
        assert_eq!(persistable(&view, cx), expected, "original={original:?}");
        cx.simulate_keystrokes("ctrl-z");
        assert_eq!(persistable(&view, cx), source);
    }
}

#[test]
#[cfg(debug_assertions)]
fn n8_turn_into_nested_quote_heading_preserves_outer_bytes_and_siblings() {
    let source = "上\r\n\r\n> > ### 标题 \\*原样\\*\r\n> > 邻行\n> 外层\r\n\r\n下";
    let expected = source.replace("> > ### 标题", "> > ## 标题");
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);

    n8_turn_menu(&view, cx, source, "标题", "h2");
    assert_eq!(persistable(&view, cx), expected);
    assert!(expected.contains("标题 \\*原样\\*"));
    assert!(expected.contains("> > 邻行\n> 外层\r\n"));
    cx.simulate_keystrokes("ctrl-z");
    assert_eq!(persistable(&view, cx), source);
    assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));
}

#[test]
#[cfg(debug_assertions)]
fn n8_turn_into_nested_list_heading_preserves_outer_item_and_siblings() {
    let source = "前\r\n\r\n- #### 标题 \\# 原样\r\n  - 子项\r\n- 邻项\r\n\r\n后";
    let expected = source.replace("- #### 标题", "- ## 标题");
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);

    n8_turn_menu(&view, cx, source, "标题", "h2");
    assert_eq!(persistable(&view, cx), expected);
    assert!(expected.contains("标题 \\# 原样\r\n  - 子项\r\n- 邻项"));
    cx.simulate_keystrokes("ctrl-z");
    assert_eq!(persistable(&view, cx), source);
}

#[test]
#[cfg(debug_assertions)]
fn n8_turn_into_quoted_list_item_keeps_the_quote_prefix() {
    let source = "前\r\n\r\n> - 项目\r\n> - 邻项\r\n\r\n后";
    let expected = source.replace("> - 项目", "> ## 项目");
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);

    n8_turn_menu(&view, cx, source, "项目", "h2");
    assert_eq!(persistable(&view, cx), expected);
    assert!(expected.contains("> ## 项目\r\n> - 邻项\r\n"));
    cx.simulate_keystrokes("ctrl-z");
    assert_eq!(persistable(&view, cx), source);
}

#[test]
#[cfg(debug_assertions)]
fn n8_turn_into_targets_selection_start_and_restores_its_direction_on_undo() {
    let source = "Before\r\n\r\nfirst\r\n第二行\r\n\r\nAfter";
    let first = source.find("first").unwrap();
    let last = source.find('行').unwrap() + '行'.len_utf8();
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    cx.update_window_entity(&view, |editor, window, cx| {
        let anchor = editor.doc.pos_of_byte(last);
        let cursor = editor.doc.pos_of_byte(first);
        editor.set_selection(anchor, cursor, window, cx);
    });
    n8_turn_menu(&view, cx, source, "第二", "h2");
    let expected = source
        .replace("first", "## first")
        .replace("第二行", "## 第二行");
    assert_eq!(persistable(&view, cx), expected);
    cx.simulate_keystrokes("ctrl-z");
    assert_eq!(persistable(&view, cx), source);
    assert_selection(&view, cx, source, first..last, true);
    assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));
}

#[test]
#[cfg(debug_assertions)]
fn n8_turn_into_keeps_nested_fence_text_and_mixed_line_endings() {
    for (body, needle, replacement, choice) in [
        (
            "- \x60\x60\x60rust\r\n  # literal\n  code\r\n  \x60\x60\x60",
            "# literal",
            "- # literal\n  code",
            "text",
        ),
        (
            "> 一\r\n> 二\n> 三",
            "二",
            "1. 一\r\n2. 二\n3. 三",
            "numbered",
        ),
        ("$$中文$$", "$$", "中文", "text"),
    ] {
        let source = format!("Before\r\n\r\n{body}\r\n\r\nAfter");
        let expected = format!("Before\r\n\r\n{replacement}\r\n\r\nAfter");
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, Mode::Rich, &source);
        if body.starts_with("$$") {
            place_caret(&view, cx, &source, source.find("中文").unwrap());
        }
        // Use the body position, including when the outer list is selected.
        let byte = source.find(needle).unwrap();
        n8_prose_menu(&view, cx, byte);
        n8_menu_click(cx, "native-turn-into");
        n8_menu_click(cx, n8_turn_selector(choice));
        assert_eq!(persistable(&view, cx), expected);
        cx.simulate_keystrokes("ctrl-z");
        assert_eq!(persistable(&view, cx), source);
    }
}

#[test]
#[cfg(debug_assertions)]
fn n8_turn_into_applies_to_each_line_of_a_multi_line_selection() {
    let source = "first\nsecond\n\nthird\n";
    let expected = "## first\n## second\n\nthird\n";
    let end = source.find("second").unwrap() + "second".len();
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    cx.update_window_entity(&view, |editor, window, cx| {
        let start = editor.doc.pos_of_byte(0);
        let end = editor.doc.pos_of_byte(end);
        editor.set_selection(start, end, window, cx);
    });
    n8_prose_menu(&view, cx, 0);
    assert!(cx.debug_bounds("native-turn-into").is_some());
    n8_menu_click(cx, "native-turn-into");
    n8_menu_click(cx, n8_turn_selector("h2"));
    assert_eq!(persistable(&view, cx), expected);
    cx.simulate_keystrokes("ctrl-z");
    assert_eq!(persistable(&view, cx), source);
    assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));
}

#[test]
#[cfg(debug_assertions)]
fn n8_turn_into_numbers_each_line_of_a_multi_line_selection() {
    let source = "alpha\nbeta\ngamma\n";
    let expected = "1. alpha\n2. beta\ngamma\n";
    let end = source.find("beta").unwrap() + "beta".len();
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    cx.update_window_entity(&view, |editor, window, cx| {
        let start = editor.doc.pos_of_byte(0);
        let end = editor.doc.pos_of_byte(end);
        editor.set_selection(start, end, window, cx);
    });
    n8_prose_menu(&view, cx, 0);
    n8_menu_click(cx, "native-turn-into");
    n8_menu_click(cx, n8_turn_selector("numbered"));
    assert_eq!(persistable(&view, cx), expected);
    cx.simulate_keystrokes("ctrl-z");
    assert_eq!(persistable(&view, cx), source);
}

#[test]
#[cfg(debug_assertions)]
fn n8_turn_into_refuses_unsafe_multi_line_targets() {
    // A code block cannot be converted line by line without rewriting its
    // fence, so the multi-line command is unavailable instead of corrupting it.
    let source = "Intro\n\n```rust\ncode one\ncode two\n```\n\nOutro\n";
    let start = source.find("code one").unwrap();
    let end = source.find("code two").unwrap() + "code two".len();
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    cx.update_window_entity(&view, |editor, window, cx| {
        let start = editor.doc.pos_of_byte(start);
        let end = editor.doc.pos_of_byte(end);
        editor.set_selection(start, end, window, cx);
    });
    n8_prose_menu(&view, cx, start);
    assert!(
        cx.debug_bounds("native-turn-into").is_none(),
        "unsafe multi-line target must not offer Turn into"
    );
    assert_eq!(persistable(&view, cx), source);
    assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));

    // A callout needs its title line, so per-line conversion is also unsafe.
    let source = "Intro\n\n> [!NOTE]\n> one\n> two\n\nOutro\n";
    let start = source.find("one").unwrap();
    let end = source.find("two").unwrap() + "two".len();
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    cx.update_window_entity(&view, |editor, window, cx| {
        let start = editor.doc.pos_of_byte(start);
        let end = editor.doc.pos_of_byte(end);
        editor.set_selection(start, end, window, cx);
    });
    n8_prose_menu(&view, cx, start);
    assert!(
        cx.debug_bounds("native-turn-into").is_none(),
        "a multi-line callout target must not offer Turn into"
    );
    assert_eq!(persistable(&view, cx), source);
}

#[test]
#[cfg(debug_assertions)]
fn n8_turn_into_multi_line_filters_wrapper_kinds_and_setext() {
    let source = "first\nsecond\n\nthird\n";
    let end = source.find("second").unwrap() + "second".len();
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    cx.update_window_entity(&view, |editor, window, cx| {
        let start = editor.doc.pos_of_byte(0);
        let end = editor.doc.pos_of_byte(end);
        editor.set_selection(start, end, window, cx);
    });
    n8_prose_menu(&view, cx, 0);
    n8_menu_click(cx, "native-turn-into");
    for option in ["callout", "code", "math"] {
        assert!(
            cx.debug_bounds(n8_turn_selector(option)).is_none(),
            "{option} cannot wrap a multi-line selection"
        );
    }
    for option in ["text", "h2", "quote"] {
        assert!(
            cx.debug_bounds(n8_turn_selector(option)).is_some(),
            "{option} must stay available for a multi-line selection"
        );
    }
    let flyout = cx
        .debug_bounds("native-turn-into-menu")
        .expect("multi-line turn-into flyout");
    assert_eq!(
        flyout.size.height,
        px(format_submenu_height(FormatMenuView::TurnInto, false, 11)),
        "the flyout height must match the eleven filtered rows"
    );

    // A setext heading owns an underline row, so a multi-line selection that
    // touches it cannot be converted row by row.
    let source = "Title\n=====\n\nNext\n";
    let end = source.find("Next").unwrap();
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    cx.update_window_entity(&view, |editor, window, cx| {
        let start = editor.doc.pos_of_byte(0);
        let end = editor.doc.pos_of_byte(end);
        editor.set_selection(start, end, window, cx);
    });
    n8_prose_menu(&view, cx, 0);
    assert!(
        cx.debug_bounds("native-turn-into").is_none(),
        "a multi-line setext selection must not offer Turn into"
    );
    assert_eq!(persistable(&view, cx), source);
}

#[test]
#[cfg(debug_assertions)]
fn n8_turn_into_math_is_reachable_in_a_short_window() {
    let source = "Intro\n\nx^2";
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    cx.simulate_resize(size(px(320.), px(180.)));
    n8_prose_menu(&view, cx, source.find("x^2").unwrap());
    n8_menu_click(cx, "native-turn-into");
    let top = cx.debug_bounds(n8_turn_selector("text")).unwrap();
    let bottom = cx.debug_bounds(n8_turn_selector("math")).unwrap();
    assert!(bottom.bottom() > px(180.));
    cx.simulate_event(ScrollEvent {
        position: top.center(),
        delta: gpui::ScrollDelta::Pixels(point(px(0.), -px(240.))),
        modifiers: Modifiers::default(),
        touch_phase: gpui::TouchPhase::Moved,
        source: gpui::ScrollSource::Pointer,
    });
    draw(cx);
    let bottom = cx.debug_bounds(n8_turn_selector("math")).unwrap();
    assert!(bottom.bottom() <= px(180.));
    n8_menu_click(cx, n8_turn_selector("math"));
    assert_eq!(persistable(&view, cx), "Intro\n\n$$\nx^2\n$$");
}

const CALLOUT_SOURCE: &str = "Intro\n\n> [!NOTE]+ Title\n> 中文👩‍💻\n> More\n\nTail\n";

fn callout_grip(view: &Entity<Editor>, cx: &VisualTestContext, header: usize) -> callout::Hit {
    view.read_with(&cx.cx, |editor, _| {
        *editor
            .last_callout_controls
            .iter()
            .find(|hit| hit.header == header)
            .unwrap()
    })
}

#[test]
fn native_callout_chevron_matches_legacy_selection_source_and_viewport() {
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, CALLOUT_SOURCE);
    cx.simulate_resize(size(px(320.), px(218.)));
    draw(cx);
    let before = callout_grip(&view, cx, 2);
    view.read_with(&cx.cx, |editor, _| {
        assert_eq!(
            editor
                .last_rows
                .iter()
                .find(|row| row.line == 2)
                .unwrap()
                .shaped
                .text,
            format!(
                "{} Title",
                native_markup::alert_label(pulldown_cmark::BlockQuoteKind::Note)
            )
        );
        assert!(editor.folds.row_of(3).is_some());
    });

    let folded = CALLOUT_SOURCE.replace("]+", "]-");
    cx.simulate_click(before.bounds.center(), Modifiers::default());
    draw(cx);
    let after = callout_grip(&view, cx, 2);
    assert_eq!(before.bounds.top(), after.bounds.top());
    assert_selection(&view, cx, &folded, 0..0, false);
    assert_eq!(persistable(&view, cx), folded);
    view.read_with(&cx.cx, |editor, _| {
        assert!(editor.folds.row_of(3).is_none());
        assert!(editor.folds.row_of(4).is_none());
    });
    eprintln!(
        "Native chevron top {:?} -> {:?}, selection 0..0",
        before.bounds.top(),
        after.bounds.top()
    );
    cx.simulate_keystrokes("ctrl-z");
    draw(cx);
    assert_eq!(persistable(&view, cx), CALLOUT_SOURCE);
    assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));
    cx.simulate_keystrokes("ctrl-shift-z");
    draw(cx);
    assert_eq!(persistable(&view, cx), folded);

    let revision = view.read_with(&cx.cx, |editor, _| editor.revision);
    let sign = folded.find("]-").unwrap() + 1;
    place_caret(&view, cx, &folded, sign);
    draw(cx);
    view.read_with(&cx.cx, |editor, _| {
        assert!(
            editor
                .last_rows
                .iter()
                .find(|row| row.line == 2)
                .unwrap()
                .shaped
                .text
                .contains("[!NOTE]-")
        );
        assert!(editor.folds.row_of(3).is_some());
        assert_eq!(editor.revision, revision);
    });
    cx.simulate_keystrokes("delete");
    draw(cx);
    assert_eq!(persistable(&view, cx), folded.replacen("]-", "]", 1));
    assert!(view.read_with(&cx.cx, |editor, _| {
        editor.blocks.foldable_callout(2).is_none()
    }));
    cx.simulate_keystrokes("ctrl-z");
    draw(cx);
    assert_eq!(persistable(&view, cx), folded);
    let revision = view.read_with(&cx.cx, |editor, _| editor.revision);
    let body = folded.find("中文").unwrap();
    place_caret(&view, cx, &folded, body);
    draw(cx);
    view.read_with(&cx.cx, |editor, _| {
        assert!(editor.folds.row_of(3).is_some());
        assert_eq!(editor.revision, revision);
    });
    assert_eq!(persistable(&view, cx), folded);
    place_caret(&view, cx, &folded, 0);
    draw(cx);
    assert!(view.read_with(&cx.cx, |editor, _| editor.folds.row_of(3).is_none()));
    cx.update_window_entity(&view, |editor, window, cx| {
        editor.set_selection(Pos::new(0, 5), Pos::default(), window, cx);
    });
    draw(cx);
    cx.simulate_click(
        callout_grip(&view, cx, 2).bounds.center(),
        Modifiers::default(),
    );
    draw(cx);
    assert_eq!(persistable(&view, cx), CALLOUT_SOURCE);
    assert_selection(&view, cx, CALLOUT_SOURCE, 0..5, true);
}

#[test]
fn native_callout_ranges_respect_container_boundaries_and_literal_fences() {
    let source = concat!(
        "Intro\r\n\r\n",
        "> > [!NOTE]-\r\n> > 内层\r\n> 外层\r\n\r\n",
        "- > [!TIP]- 列表\r\n  > 正文\r\n- 邻项\r\n\r\n",
        "> [!NOTE]- First\r\n> Hidden\r\n> [!TIP]+ Next\r\n> Visible\r\n> [!NOTE]\r\n> Plain\r\n\r\n",
        "> ~~~\r\n> [!NOTE]- literal\r\n> ~~~\r\n\r\n",
        "> [!NOTE] - Title\r\n> not foldable\r\n\r\n",
        "> [!WARNING]\r\n> Ordinary GFM\r\n",
    );
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    cx.simulate_resize(size(px(590.), px(840.)));
    draw(cx);
    view.read_with(&cx.cx, |editor, _| {
        assert_eq!(
            editor
                .blocks
                .callouts()
                .iter()
                .map(|callout| (callout.header, callout.end, callout.folded))
                .collect::<Vec<_>>(),
            [(2, 4, true), (6, 8, true), (10, 12, true), (12, 14, false)],
        );
        for row in [3, 7, 11] {
            assert!(editor.folds.row_of(row).is_none(), "hidden line {row}");
        }
        for row in [2, 4, 6, 8, 10, 12, 13, 14, 17, 18, 21, 24, 25] {
            assert!(editor.folds.row_of(row).is_some(), "visible line {row}");
        }
        let list_callout = editor.last_rows.iter().find(|row| row.line == 6).unwrap();
        assert!(!list_callout.shaped.text.contains('>'));
        assert!(list_callout.shaped.text.contains("列表"));
        let gfm = editor.last_rows.iter().find(|row| row.line == 24).unwrap();
        assert!(gfm.shaped.text.contains(native_markup::alert_label(
            pulldown_cmark::BlockQuoteKind::Warning
        )));
    });
    cx.simulate_click(
        callout_grip(&view, cx, 2).bounds.center(),
        Modifiers::default(),
    );
    draw(cx);
    let expected = source.replacen("[!NOTE]-\r\n", "[!NOTE]+\r\n", 1);
    assert_eq!(persistable(&view, cx), expected);
    cx.simulate_keystrokes("ctrl-z");
    draw(cx);
    assert_eq!(persistable(&view, cx), source);
    assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));
}

#[test]
fn revealed_callout_can_be_folded_again() {
    let source = "> [!NOTE]- Title\n> Hidden body\n\nTail\n";
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    cx.update_window_entity(&view, |editor, window, cx| {
        editor.set_caret(Pos::new(3, 0), false, window, cx);
    });
    draw(cx);
    let grip = callout_grip(&view, cx, 0);
    cx.update_window_entity(&view, |editor, _window, _cx| {
        assert!(editor.folds.row_of(1).is_none());
        assert!(editor.folds.unfold_line(&editor.doc, 1));
        assert!(editor.folds.revealed_callouts.contains(&0));
    });
    draw(cx);
    cx.simulate_click(grip.bounds.center(), Modifiers::default());
    draw(cx);
    cx.update_window_entity(&view, |editor, _window, _cx| {
        assert!(!editor.folds.revealed_callouts.contains(&0));
    });
    // The source marker flipped to expanded; a second click folds it again.
    cx.simulate_click(
        callout_grip(&view, cx, 0).bounds.center(),
        Modifiers::default(),
    );
    draw(cx);
    cx.update_window_entity(&view, |editor, _window, _cx| {
        assert!(editor.folds.row_of(1).is_none(), "the callout folds again");
    });
}

#[test]
fn callout_reveal_is_reclaimed_when_caret_leaves() {
    let source = "> [!NOTE]- Title\n> Hidden body\n\nTail\n";
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    cx.update_window_entity(&view, |editor, window, cx| {
        editor.set_caret(Pos::new(3, 0), false, window, cx);
    });
    draw(cx);
    cx.update_window_entity(&view, |editor, _window, _cx| {
        assert!(editor.folds.row_of(1).is_none());
        assert!(editor.folds.unfold_line(&editor.doc, 1));
        assert!(editor.folds.revealed_callouts.contains(&0));
    });
    cx.update_window_entity(&view, |editor, window, cx| {
        editor.set_caret(Pos::new(3, 0), false, window, cx);
    });
    draw(cx);
    cx.update_window_entity(&view, |editor, _window, _cx| {
        assert!(editor.folds.revealed_callouts.is_empty());
        assert!(editor.folds.row_of(1).is_none());
    });
}

#[test]
fn native_callout_rejects_old_hit_and_rebases_after_prose_edits() {
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, CALLOUT_SOURCE);
    let hit = callout_grip(&view, cx, 2);
    cx.update_window_entity(&view, |editor, window, cx| {
        editor.replace_bytes(0..0, "新", window, cx);
        let revision = editor.revision;
        editor.on_mouse_down(
            &MouseDownEvent {
                button: MouseButton::Left,
                position: hit.bounds.center(),
                click_count: 1,
                ..Default::default()
            },
            window,
            cx,
        );
        assert_eq!(editor.revision, revision);
        assert_eq!(editor.persistable_text(cx), format!("新{CALLOUT_SOURCE}"));
    });
    // Split a plain paragraph before the quote. The new grip must track the
    // shifted source row while keeping its line-relative sign.
    cx.update_window_entity(&view, |editor, window, cx| {
        editor.replace_bytes("新In".len().."新In".len(), "\n", window, cx)
    });
    draw(cx);
    let shifted = "新In\ntro\n\n> [!NOTE]+ Title\n> 中文👩‍💻\n> More\n\nTail\n";
    assert_eq!(persistable(&view, cx), shifted);
    cx.simulate_click(
        callout_grip(&view, cx, 3).bounds.center(),
        Modifiers::default(),
    );
    draw(cx);
    assert_eq!(persistable(&view, cx), shifted.replace("]+", "]-"));
    cx.simulate_keystrokes("ctrl-z");
    assert_eq!(persistable(&view, cx), shifted);
}

#[test]
fn native_scroll_restore_uses_wrapped_rows_after_layout() {
    let mut app = TestAppContext::single();
    let (view, cx) = app.add_window_view(Editor::new);
    let paragraph = "这是一段足够长的 Markdown 段落，用来在窄窗口里产生多行 soft wrap，并让每一行的实际高度明显大于固定行高。".repeat(4);
    let mut text = String::from("# 标题\n\n");
    for index in 0..40 {
        text.push_str(&format!("段落 {index}：{paragraph}\n\n"));
    }
    cx.update_window_entity(&view, |editor, window, cx| {
        window.activate_window();
        editor.load(text.clone(), window, cx);
    });
    cx.run_until_parked();
    draw(cx);

    let expected = ViewportAnchor {
        source_line: 20,
        intra_row: 0.35,
    };
    let check_anchor = |editor: &mut Editor, cx: &App| {
        let anchor = editor.viewport_anchor(cx);
        assert_eq!(anchor.source_line, expected.source_line, "{anchor:?}");
        assert!(
            (anchor.intra_row - expected.intra_row).abs() < 0.001,
            "{anchor:?}"
        );
    };
    cx.update_window_entity(&view, |editor, window, cx| {
        editor.restore_viewport_anchor(expected, cx);
        check_anchor(editor, cx);
        editor.set_mode(Mode::Rich, window, cx);
        assert_eq!(editor.rich_surface(), Some(RichSurface::Native));
        check_anchor(editor, cx);
        assert_eq!(editor.selection_range(cx), 0..0);
    });

    draw(cx);
    cx.update(|window, cx| {
        window.simulate_next_frame(cx);
        window.draw(cx).clear(cx);
    });
    cx.update_window_entity(&view, |editor, _, cx| {
        check_anchor(editor, cx);
        let row = editor
            .last_rows
            .iter()
            .find(|row| row.line == expected.source_line)
            .unwrap();
        assert!(row.wrap.as_ref().is_some_and(|wrap| wrap.len() > 1));
        assert!((row.top + expected.intra_row * row.height).abs() < 0.01);
        assert_eq!(editor.selection_range(cx), 0..0);
        assert_eq!(editor.persistable_text(cx), text);
    });

    cx.update_window_entity(&view, |editor, window, cx| {
        EntityInputHandler::replace_text_in_range(editor, None, "字", window, cx);
    });
    draw(cx);
    cx.update_window_entity(&view, |editor, _, cx| {
        assert_eq!(editor.viewport_anchor(cx).source_line, 0);
        assert_eq!(editor.selection_range(cx), "字".len().."字".len());
        assert_eq!(editor.persistable_text(cx), format!("字{text}"));
    });
}

fn fold_control_center(
    view: &Entity<Editor>,
    cx: &VisualTestContext,
    line: usize,
) -> Point<Pixels> {
    view.read_with(&cx.cx, |editor, _| {
        editor
            .last_rows
            .iter()
            .find(|row| row.line == line)
            .and_then(|row| row.fold_control)
            .expect("painted fold control")
            .center()
    })
}

fn press_fold_control(cx: &mut VisualTestContext, position: Point<Pixels>, click_count: usize) {
    cx.simulate_event(MouseDownEvent {
        button: MouseButton::Left,
        position,
        click_count,
        ..Default::default()
    });
    cx.simulate_event(MouseUpEvent {
        button: MouseButton::Left,
        position,
        click_count,
        ..Default::default()
    });
    draw(cx);
}

#[test]
fn native_fold_triangle_ignores_click_count_and_preserves_an_unrelated_caret() {
    let source = "# First\n\nBody one.\n\n# Second\n\nSecond body.\n";
    let caret = source.find("Second body").unwrap();
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    place_caret(&view, cx, source, caret);
    draw(cx);
    let fold = fold_control_center(&view, cx, 0);
    cx.update_window_entity(&view, |editor, _, _| {
        // Reproduce a click while the caret's visible blink phase is off.
        editor.caret_blink_active = false;
        editor.caret_blink_visible = false;
        editor.caret_blink_task = None;
    });

    for (click_count, folded) in [(1, true), (2, false), (3, true)] {
        press_fold_control(cx, fold, click_count);
        cx.update_window_entity(&view, |editor, window, cx| {
            assert_eq!(editor.heading_folded(0), folded, "click {click_count}");
            assert_eq!(editor.selection_range(cx), caret..caret);
            assert_eq!(
                editor
                    .last_rows
                    .iter()
                    .find(|row| row.line == 0)
                    .map(|row| row.shaped.text.as_ref()),
                Some("First")
            );
            assert!(editor.focus_handle.is_focused(window));
            assert!(!editor.can_undo());
            assert!(
                !editor.caret_blink_active,
                "the pointer did not restart blink"
            );
            assert!(!editor.caret_blink_visible);
        });
        assert_eq!(persistable(&view, cx), source);
    }

    // A fast sequence can arrive before another frame refreshes `last_rows`.
    cx.update_window_entity(&view, |editor, window, cx| {
        let folded_before = editor.heading_folded(0);
        for click_count in [1, 2, 3] {
            editor.on_mouse_down(
                &MouseDownEvent {
                    button: MouseButton::Left,
                    position: fold,
                    click_count,
                    ..Default::default()
                },
                window,
                cx,
            );
        }
        assert_eq!(editor.heading_folded(0), !folded_before);
        assert_eq!(editor.selection_range(cx), caret..caret);
        assert!(!editor.can_undo());
    });
    assert_eq!(persistable(&view, cx), source);
}

#[test]
fn native_fold_triangle_keeps_a_hidden_caret_until_keyboard_editing() {
    let source = "# Head\n\nFirst body.\n\nSecond body.\n";
    let caret = source.find("Second body").unwrap();
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    place_caret(&view, cx, source, caret);
    draw(cx);
    let fold = fold_control_center(&view, cx, 0);

    press_fold_control(cx, fold, 1);
    cx.update_window_entity(&view, |editor, window, cx| {
        assert!(editor.heading_folded(0));
        assert_eq!(editor.selection_range(cx), caret..caret);
        assert_eq!(editor.cursor, editor.doc.pos_of_byte(caret));
        assert!(
            editor
                .last_rows
                .iter()
                .all(|row| row.line != editor.cursor.line),
            "the hidden caret row is not painted"
        );
        assert!(editor.focus_handle.is_focused(window));
        assert!(!editor.can_undo());
        assert!(!editor.caret_blink_active);
    });
    assert_eq!(persistable(&view, cx), source);

    press_fold_control(cx, fold, 2);
    cx.update_window_entity(&view, |editor, _, cx| {
        assert!(!editor.heading_folded(0));
        assert_eq!(editor.selection_range(cx), caret..caret);
        assert_eq!(editor.cursor, editor.doc.pos_of_byte(caret));
        assert!(
            editor
                .last_rows
                .iter()
                .any(|row| row.line == editor.cursor.line),
            "expanding restores the same visible caret row"
        );
        assert!(editor.caret_blink_active);
    });
    assert_eq!(persistable(&view, cx), source);

    press_fold_control(cx, fold, 3);
    assert!(view.read_with(&cx.cx, |editor, _| editor.heading_folded(0)));
    cx.simulate_input("X");
    draw(cx);
    assert_eq!(
        persistable(&view, cx),
        source.replacen("Second body.", "XSecond body.", 1)
    );
    view.read_with(&cx.cx, |editor, _| {
        assert!(!editor.heading_folded(0), "the edit reveals the target");
        assert!(
            editor.can_undo(),
            "the edit is one ordinary undoable change"
        );
    });
}

#[test]
fn native_disclosure_triangle_is_view_only_for_fast_repeated_clicks() {
    let source = "<details>\n<summary>More</summary>\n\nHidden body.\n\n</details>\n\nAfter.\n";
    let caret = source.find("Hidden body").unwrap();
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    place_caret(&view, cx, source, caret);
    draw(cx);
    let originally_open = view.read_with(&cx.cx, |editor, _| {
        let details = editor.folds.disclosures.first().expect("disclosure");
        assert_eq!(details.summary, 1);
        details.open
    });
    let fold = fold_control_center(&view, cx, 1);

    press_fold_control(cx, fold, 1);
    cx.update_window_entity(&view, |editor, _, cx| {
        assert_eq!(editor.folds.disclosures[0].open, !originally_open);
        assert_eq!(editor.selection_range(cx), caret..caret);
        assert_eq!(editor.cursor, editor.doc.pos_of_byte(caret));
        assert!(!editor.can_undo());
    });
    press_fold_control(cx, fold, 2);
    cx.update_window_entity(&view, |editor, _, cx| {
        assert_eq!(editor.folds.disclosures[0].open, originally_open);
        assert_eq!(editor.selection_range(cx), caret..caret);
        assert_eq!(editor.cursor, editor.doc.pos_of_byte(caret));
        assert!(!editor.can_undo());
    });
    assert_eq!(persistable(&view, cx), source);
}

#[test]
fn native_fold_triangle_leaves_an_active_ime_composition_alone() {
    let source = "# Head\n\nBody text.\n";
    let caret = source.find("Body").unwrap();
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    place_caret(&view, cx, source, caret);
    draw(cx);
    let fold = fold_control_center(&view, cx, 0);
    cx.update_window_entity(&view, |editor, window, cx| {
        EntityInputHandler::replace_and_mark_text_in_range(
            editor,
            None,
            "pin",
            Some(1..1),
            window,
            cx,
        );
        assert!(editor.composition.is_some());
        let revision = editor.revision;
        editor.on_mouse_down(
            &MouseDownEvent {
                button: MouseButton::Left,
                position: fold,
                click_count: 1,
                ..Default::default()
            },
            window,
            cx,
        );
        assert!(!editor.heading_folded(0), "composition blocks view folding");
        assert!(editor.composition.is_some(), "preedit remains live");
        assert_eq!(editor.revision, revision);
        assert_eq!(editor.persistable_text(cx), source);
        EntityInputHandler::replace_text_in_range(editor, None, "你", window, cx);
    });
    assert_eq!(
        persistable(&view, cx),
        source.replacen("Body", "你Body", 1),
        "the preedit commits at its intended source position"
    );
}

#[test]
fn explicit_source_fold_parks_a_hidden_caret_at_the_heading_end() {
    let source = "# Head\n\nBody text.\n\n# Next\n\nTail.\n";
    let caret = source.find("Body").unwrap() + 2;
    let heading_end = source.find('\n').unwrap();
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Source, source);
    place_caret(&view, cx, source, caret);
    cx.update_window_entity(&view, |editor, window, cx| {
        assert!(editor.toggle_heading_fold(0, window, cx));
        assert!(editor.heading_folded(0));
        assert_eq!(
            editor.selection_range(cx),
            heading_end..heading_end,
            "explicit Source fold keeps the old heading-end seating"
        );
        assert_eq!(editor.cursor, Pos::new(0, heading_end));
        assert!(!editor.in_trailing_paragraph);
        assert!(
            editor.folds.span_containing(editor.cursor.line).is_none(),
            "the seated caret is on a visible source line"
        );
        assert!(!editor.can_undo());
    });
    assert_eq!(persistable(&view, cx), source);
}

#[test]
fn native_fold_triangle_preserves_a_visible_active_table_cell() {
    let source = "# Fold\n\nHidden body.\n\n# Table\n\n| A | B |\n|---|---|\n| one | two |";
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    let cell = view.read_with(&cx.cx, |editor, _| {
        editor
            .last_table_cells
            .iter()
            .find(|cell| cell.row == 1 && cell.column == 0)
            .unwrap()
            .bounds
            .center()
    });
    cx.simulate_click(cell, Modifiers::default());
    draw(cx);
    let cell_start = view.read_with(&cx.cx, |editor, _| {
        assert!(editor.active_table.is_some());
        editor.active_table_cell_range().unwrap().start
    });
    cx.update_window_entity(&view, |editor, window, cx| {
        let start = editor.doc.pos_of_byte(cell_start);
        editor.anchor = start;
        editor.cursor = start;
        editor.desired_col = None;
        editor.desired_visual_x = None;
        window.notify_text_selection_changed(&editor.focus_handle);
        cx.notify();
    });
    draw(cx);
    let fold = fold_control_center(&view, cx, 0);
    press_fold_control(cx, fold, 1);
    cx.update_window_entity(&view, |editor, window, cx| {
        assert!(editor.heading_folded(0));
        assert!(
            editor.active_table.is_some(),
            "an unrelated triangle must not finish the active table"
        );
        assert_eq!(editor.selection_range(cx), cell_start..cell_start);
        assert!(editor.focus_handle.is_focused(window));
    });
    cx.simulate_input("X");
    draw(cx);
    assert_eq!(
        persistable(&view, cx),
        source.replacen("| one |", "| Xone |", 1),
        "typing still edits the active cell instead of the pipe row"
    );
}

#[test]
fn native_fold_triangle_preserves_a_virtual_trailing_caret() {
    let source = "# First\n\nBody one.\n\n# Second";
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    cx.update_window_entity(&view, |editor, window, cx| {
        editor.place_trailing_paragraph_caret(window, cx);
        assert!(editor.in_trailing_paragraph);
    });
    draw(cx);
    let fold = fold_control_center(&view, cx, 0);
    press_fold_control(cx, fold, 1);
    cx.update_window_entity(&view, |editor, _, cx| {
        assert!(editor.heading_folded(0));
        assert!(
            editor.in_trailing_paragraph,
            "an unrelated triangle must keep the virtual EOF caret"
        );
        assert_eq!(editor.selection_range(cx), source.len()..source.len());
    });
    cx.simulate_input("X");
    assert_eq!(persistable(&view, cx), format!("{source}\n\nX"));
}

#[test]
fn native_hidden_active_table_typing_reveals_and_edits_the_cell() {
    let source = "# Table\n\n| A | B |\n|---|---|\n| one | two |\n\nAfter.";
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    let cell = view.read_with(&cx.cx, |editor, _| {
        editor
            .last_table_cells
            .iter()
            .find(|cell| cell.row == 1 && cell.column == 0)
            .unwrap()
            .bounds
            .center()
    });
    cx.simulate_click(cell, Modifiers::default());
    draw(cx);
    let cell_start = view.read_with(&cx.cx, |editor, _| {
        assert!(editor.active_table.is_some());
        editor.active_table_cell_range().unwrap().start
    });
    cx.update_window_entity(&view, |editor, window, cx| {
        let start = editor.doc.pos_of_byte(cell_start);
        editor.anchor = start;
        editor.cursor = start;
        editor.desired_col = None;
        editor.desired_visual_x = None;
        window.notify_text_selection_changed(&editor.focus_handle);
        cx.notify();
    });
    draw(cx);
    let fold = fold_control_center(&view, cx, 0);
    press_fold_control(cx, fold, 1);
    cx.update_window_entity(&view, |editor, _, _| {
        assert!(editor.heading_folded(0));
        assert!(editor.active_table.is_some());
        assert!(
            editor
                .last_rows
                .iter()
                .all(|row| row.line != editor.cursor.line),
            "the active table cell is logically hidden"
        );
    });
    cx.simulate_input("X");
    draw(cx);
    cx.update_window_entity(&view, |editor, _, _| {
        assert!(
            !editor.heading_folded(0),
            "typing expands the section before the edit"
        );
        assert!(editor.active_table.is_some());
        assert_eq!(
            editor.active_table_cell_range().map(|cell| cell.start),
            Some(cell_start)
        );
    });
    assert_eq!(
        persistable(&view, cx),
        source.replacen("| one |", "| Xone |", 1)
    );
}

#[test]
fn hidden_transaction_target_reveal_leaves_other_folds_closed() {
    let source = "# First\n\nAlpha.\n\n# Second\n\nBeta.\n\n# Third\n\nGamma.\n";
    let caret = source.find("Alpha").unwrap();
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    place_caret(&view, cx, source, caret);
    draw(cx);
    press_fold_control(cx, fold_control_center(&view, cx, 0), 1);
    draw(cx);
    press_fold_control(cx, fold_control_center(&view, cx, 8), 1);
    cx.update_window_entity(&view, |editor, _, cx| {
        assert_eq!(editor.folded_heading_lines(), [0, 8]);
        assert_eq!(editor.selection_range(cx), caret..caret);
        assert!(editor.selection_hidden_by_fold());
    });
    cx.update_window_entity(&view, |editor, window, cx| {
        editor.replace_bytes(caret..caret, "X", window, cx);
    });
    cx.update_window_entity(&view, |editor, window, cx| {
        assert!(!editor.heading_folded(0), "the edit target became visible");
        assert!(
            editor.heading_folded(8),
            "an unrelated folded section stays closed"
        );
        assert_eq!(editor.folds.folded_heads.len(), 1);
        assert!(editor.focus_handle.is_focused(window));
        assert_eq!(
            editor.persistable_text(cx),
            source.replacen("Alpha", "XAlpha", 1)
        );
    });
}

const SHIFT_FOLD_SOURCE: &str = "# First\n\nAlpha.\n\n# Second\n\nBeta.\n\n# Third\n\nGamma.\n";

#[test]
fn structural_newline_above_keeps_and_shifts_heading_folds() {
    let source = SHIFT_FOLD_SOURCE;
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    cx.update_window_entity(&view, |editor, window, cx| {
        assert!(editor.toggle_heading_fold(0, window, cx));
        assert!(editor.toggle_heading_fold(8, window, cx));
        assert_eq!(editor.folded_heading_lines(), [0, 8]);
        assert!(editor.folds.row_of(10).is_none());

        editor.replace_bytes(0..0, "\n", window, cx);
        assert_eq!(editor.folded_heading_lines(), [1, 9]);
        assert!(!editor.heading_folded(0));
        assert!(editor.heading_folded(1));
        assert!(editor.heading_folded(9));
        assert!(
            editor.folds.row_of(3).is_none(),
            "shifted body stays folded"
        );
        assert!(
            editor.folds.row_of(5).is_some(),
            "next heading stays visible"
        );
        assert!(editor.folds.row_of(10).is_none());

        assert!(editor.undo_command(window, cx));
        assert_eq!(editor.folded_heading_lines(), [0, 8]);
        assert!(editor.folds.row_of(2).is_none());
        assert!(editor.folds.row_of(10).is_none());

        assert!(editor.redo_command(window, cx));
        assert_eq!(editor.folded_heading_lines(), [1, 9]);
        assert!(editor.folds.row_of(10).is_none());
    });
}

#[test]
fn structural_edit_below_and_above_shifts_only_later_fold_lines() {
    let source = SHIFT_FOLD_SOURCE;
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    cx.update_window_entity(&view, |editor, window, cx| {
        assert!(editor.toggle_heading_fold(4, window, cx));
        assert!(editor.toggle_heading_fold(8, window, cx));
        assert_eq!(editor.folded_heading_lines(), [4, 8]);

        let insert_at = source.find("Alpha.").unwrap() + "Alpha.".len();
        editor.replace_bytes(insert_at..insert_at, "\n", window, cx);
        assert_eq!(editor.folded_heading_lines(), [5, 9]);
        assert!(
            editor.folds.row_of(2).is_some(),
            "the edit target stays visible"
        );
        assert!(
            editor.folds.row_of(7).is_none(),
            "shifted body stays folded"
        );
        assert!(editor.folds.row_of(11).is_none());

        let blank = editor.doc.line_byte_start(4);
        editor.replace_bytes(blank..blank + 1, "", window, cx);
        assert_eq!(editor.folded_heading_lines(), [4, 8]);
        assert!(editor.folds.row_of(6).is_none());
        assert!(editor.folds.row_of(10).is_none());
    });
}

#[test]
fn editing_a_folded_body_keeps_the_heading_fold() {
    let source = SHIFT_FOLD_SOURCE;
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    cx.update_window_entity(&view, |editor, window, cx| {
        assert!(editor.toggle_heading_fold(0, window, cx));
        // Bypass the interactive hidden-target reveal and splice inside the
        // collapsed body directly.
        editor.replace_document_text(Pos::new(2, 0), Pos::new(2, 0), "X", false);
        assert_eq!(editor.folded_heading_lines(), [0]);
        assert!(editor.heading_folded(0));
        assert!(editor.folds.row_of(2).is_none());
        assert_eq!(
            editor.persistable_text(cx),
            source.replacen("Alpha.", "XAlpha.", 1)
        );
    });
}

#[test]
fn editing_a_folded_heading_line_keeps_text_edits_and_drops_level_changes() {
    let source = SHIFT_FOLD_SOURCE;
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    cx.update_window_entity(&view, |editor, window, cx| {
        assert!(editor.toggle_heading_fold(0, window, cx));
        assert!(editor.toggle_heading_fold(8, window, cx));

        let title = source.find("First").unwrap();
        editor.replace_bytes(title..title, "New ", window, cx);
        assert_eq!(editor.folded_heading_lines(), [0, 8]);
        assert!(editor.heading_folded(0));
        assert!(
            editor.folds.row_of(2).is_none(),
            "a same-line title edit keeps the fold"
        );
        assert!(
            editor.folds.row_of(10).is_none(),
            "the other fold stays closed"
        );

        assert!(editor.toggle_heading_fold(0, window, cx));
        assert!(editor.toggle_heading_fold(4, window, cx));
        let marker = editor.doc.line_byte_start(4);
        editor.replace_bytes(marker..marker, "#", window, cx);
        assert_eq!(editor.folded_heading_lines(), [8]);
        assert!(!editor.heading_folded(4), "a level change drops its fold");
        assert!(editor.folds.row_of(5).is_some());
        assert!(editor.folds.row_of(10).is_none());
    });
}

#[test]
fn deleting_a_folded_parent_heading_keeps_the_nested_fold() {
    let source = "# A\nbody\n## B\nb\n### C\nc\n## D\nd\n# E\ne";
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Rich, source);
    cx.update_window_entity(&view, |editor, window, cx| {
        assert!(editor.toggle_heading_fold(0, window, cx));
        assert!(editor.toggle_heading_fold(2, window, cx));
        assert_eq!(editor.folded_heading_lines(), [0, 2]);

        editor.replace_bytes(0..4, "", window, cx);
        assert_eq!(editor.folded_heading_lines(), [1]);
        assert!(!editor.heading_folded(0));
        assert!(editor.heading_folded(1), "the nested heading moved up");
        assert!(
            editor.folds.row_of(2).is_none(),
            "the nested body stays folded"
        );
        assert!(
            editor.folds.row_of(5).is_some(),
            "the sibling boundary opens"
        );
    });
}

#[test]
fn structural_edit_without_folds_stays_lazy_in_source() {
    let source = "# First\n\nAlpha.\n";
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Source, source);
    cx.update_window_entity(&view, |editor, window, cx| {
        assert!(editor.folded_heading_lines().is_empty());
        editor.replace_bytes(0..0, "\n", window, cx);
        assert!(editor.folded_heading_lines().is_empty());
        assert!(editor.folds.spans.is_empty());
        assert!(editor.blocks_dirty, "fold-free Source edits must stay lazy");
    });
}

#[test]
fn source_structural_history_keeps_unaffected_folds() {
    let source = SHIFT_FOLD_SOURCE;
    let mut app = TestAppContext::single();
    let (view, cx) = open(&mut app, Mode::Source, source);
    cx.update_window_entity(&view, |editor, window, cx| {
        assert!(editor.toggle_heading_fold(0, window, cx));
        assert!(editor.toggle_heading_fold(8, window, cx));
        assert!(!editor.blocks_dirty, "folding indexes the source once");

        editor.replace_bytes(0..0, "\n", window, cx);
        assert_eq!(editor.folded_heading_lines(), [1, 9]);
        assert!(editor.heading_folded(1));
        assert!(editor.heading_folded(9));
        assert!(editor.folds.row_of(3).is_none());

        assert!(editor.undo_command(window, cx));
        assert_eq!(editor.folded_heading_lines(), [0, 8]);
        assert!(editor.heading_folded(0));
        assert!(editor.heading_folded(8));
        assert!(editor.folds.row_of(2).is_none());
        assert_eq!(editor.persistable_text(cx), source);

        assert!(editor.redo_command(window, cx));
        assert_eq!(editor.folded_heading_lines(), [1, 9]);
        assert!(editor.folds.row_of(10).is_none());
    });
}
