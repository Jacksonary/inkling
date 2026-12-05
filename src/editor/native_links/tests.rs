use std::cell::RefCell;

use gpui::{Modifiers, TestAppContext, VisualContext, VisualTestContext};

use super::super::*;

type Events = Rc<RefCell<Vec<EditorEvent>>>;

fn draw(cx: &mut VisualTestContext) {
    cx.update(|window, cx| window.draw(cx).clear(cx));
}

fn open<'a>(
    app: &'a mut TestAppContext,
    source: &str,
    width: f32,
    height: f32,
    picture: bool,
) -> (
    Entity<Editor>,
    &'a mut VisualTestContext,
    Events,
    gpui::Subscription,
) {
    struct LocalPicture(Arc<RenderImage>);
    impl MediaProvider for LocalPicture {
        fn image(&self, source: &str, _: Option<&Path>) -> Option<Arc<RenderImage>> {
            matches!(source, "https://example.test/p.png" | "asset.png").then(|| self.0.clone())
        }
    }

    app.update(super::super::bind_keys);
    let (view, cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
    cx.simulate_resize(size(px(width), px(height)));
    let events: Events = Rc::default();
    let captured = events.clone();
    let subscription = cx.update_window_entity(&view, |editor, window, cx| {
        window.activate_window();
        editor.load(source.to_owned(), window, cx);
        if picture {
            let bitmap = image::RgbaImage::from_pixel(70, 16, image::Rgba([90, 135, 200, 255]));
            editor.set_media_provider(
                LocalPicture(Arc::new(RenderImage::new(vec![image::Frame::new(bitmap)]))),
                cx,
            );
        }
        editor.force_native_rich = true;
        editor.set_mode(Mode::Rich, window, cx);
        editor.focus(window, cx);
        assert_eq!(editor.rich_surface(), Some(RichSurface::Native));
        assert_eq!(editor.selection_range(cx), 0..0);
        cx.subscribe(&cx.entity(), move |_, _, event: &EditorEvent, _| {
            if matches!(
                event,
                EditorEvent::LinkActivated { .. } | EditorEvent::ImageActivated { .. }
            ) {
                captured.borrow_mut().push(event.clone());
            }
        })
    });
    cx.run_until_parked();
    draw(cx);
    draw(cx);
    (view, cx, events, subscription)
}

fn glyphs(editor: &Editor, byte: usize, len: usize) -> Vec<Bounds<Pixels>> {
    let pos = editor.doc.pos_of_byte(byte);
    let row = editor
        .last_rows
        .iter()
        .find(|row| row.line == pos.line)
        .expect("row was laid out in the viewport");
    let bounds = editor.last_text_bounds.unwrap();
    let (left, _) = editor.content_metrics(bounds);
    let origin = point(
        px(left + row.inset - row.scroll_x(editor.scroll_x)),
        bounds.top() + px(PAD_Y + row.text_top),
    );
    row.glyph_bounds(origin, pos.col..pos.col + len).collect()
}

fn byte_point(view: &Entity<Editor>, cx: &VisualTestContext, byte: usize) -> Point<Pixels> {
    view.read_with(&cx.cx, |editor, _| {
        let pos = editor.doc.pos_of_byte(byte);
        let len = editor.doc.line(pos.line)[pos.col..]
            .chars()
            .next()
            .unwrap()
            .len_utf8();
        let rects = glyphs(editor, byte, len);
        assert_eq!(rects.len(), 1, "one visible glyph at source byte {byte}");
        rects[0].center()
    })
}

fn projected(editor: &Editor, line: usize) -> &str {
    editor
        .last_rows
        .iter()
        .find(|row| row.line == line)
        .unwrap()
        .shaped
        .text
        .as_ref()
}

fn links(events: &Events) -> Vec<(String, LinkKind, bool, usize)> {
    events
        .borrow()
        .iter()
        .filter_map(|event| match event {
            EditorEvent::LinkActivated {
                target,
                kind,
                local,
                line,
            } => Some((target.to_string(), *kind, *local, *line)),
            _ => None,
        })
        .collect()
}

#[test]
fn native_links_use_painted_labels_and_targets_without_source_edits() {
    let source = concat!(
        "Intro\r\n\r\n",
        "[[ 备忘.md#主题 | 别名👩‍💻 ]] [[主题| ]] #area/sub ",
        "https://example.test/p?q=1#frag, [常规](相邻.md)\r\n"
    );
    let mut app = TestAppContext::single();
    let (view, cx, events, _sub) = open(&mut app, source, 900., 460., false);
    let revision = view.read_with(&cx.cx, |editor, _| {
        assert_eq!(
            projected(editor, 2),
            "别名👩‍💻 主题 #area/sub https://example.test/p?q=1#frag, 常规\r"
        );
        editor.source_revision()
    });
    for label in ["别名", "主题|", "area/sub", "example.test", "常规", ","] {
        let pos = byte_point(&view, cx, source.find(label).unwrap());
        cx.simulate_click(pos, Modifiers::default());
    }
    assert_eq!(
        links(&events),
        [
            ("备忘.md#主题".into(), LinkKind::WikiLink, true, 2),
            ("主题".into(), LinkKind::WikiLink, true, 2),
            ("area/sub".into(), LinkKind::WikiLink, true, 2),
            (
                "https://example.test/p?q=1#frag".into(),
                LinkKind::Link,
                false,
                2
            ),
            ("相邻.md".into(), LinkKind::Link, true, 2),
        ]
    );
    view.read_with(&cx.cx, |editor, app| {
        assert_eq!(editor.persistable_text(app).as_bytes(), source.as_bytes());
        assert_eq!(editor.source_revision(), revision);
        assert!(!editor.can_undo());
    });
}

#[test]
fn native_links_wrapped_alias_click_shift_selection_and_raw_reveal_share_source_mapping() {
    let alias = "还可以选择文字以及继续编辑原来的维基链接别名然后回到正常显示同时保留每个字符和👩‍💻";
    let source = format!("先行\r\n\r\n> [[备忘|{alias}]] 尾部");
    let mut app = TestAppContext::single();
    let (view, cx, events, _sub) = open(&mut app, &source, 300., 500., false);
    let start = source.find(alias).unwrap();
    let (later_byte, click, shift_click) = view.read_with(&cx.cx, |editor, _| {
        assert_eq!(projected(editor, 2), format!("{alias} 尾部"));
        let first = glyphs(editor, start, "还".len())[0];
        let (at, rect) = alias
            .char_indices()
            .map(|(offset, ch)| {
                (
                    start + offset,
                    glyphs(editor, start + offset, ch.len_utf8()),
                )
            })
            .find_map(|(at, boxes)| {
                boxes
                    .into_iter()
                    .find(|rect| rect.top() > first.top())
                    .map(|rect| (at, rect))
            })
            .expect("alias must have visible glyphs on a continuation row");
        (
            at,
            rect.center(),
            point(rect.left() + px(0.25), rect.center().y),
        )
    });
    cx.simulate_click(click, Modifiers::default());
    assert_eq!(
        links(&events),
        [("备忘".into(), LinkKind::WikiLink, true, 2)]
    );
    cx.simulate_click(
        shift_click,
        Modifiers {
            shift: true,
            ..Modifiers::default()
        },
    );
    assert_eq!(links(&events).len(), 1, "Shift-click selects text");
    let expected_utf16 = utf16_len(&source[..later_byte]);
    cx.update_window_entity(&view, |editor, window, cx| {
        assert_eq!(editor.selection_range(cx), 0..later_byte);
        let selected = EntityInputHandler::selected_text_range(editor, false, window, cx).unwrap();
        assert_eq!(selected.range, 0..expected_utf16);
        assert!(!selected.reversed);
        EntityInputHandler::set_selected_text_range(
            editor,
            expected_utf16..expected_utf16,
            window,
            cx,
        );
    });
    draw(cx);
    view.read_with(&cx.cx, |editor, cx| {
        assert_eq!(projected(editor, 2), format!("[[备忘|{alias}]] 尾部"));
        assert_eq!(editor.selection_range(cx), later_byte..later_byte);
    });
    cx.update_window_entity(&view, |editor, window, cx| {
        for mode in [Mode::Source, Mode::Rich] {
            editor.set_mode(mode, window, cx);
            assert_eq!(editor.persistable_text(cx), source);
            assert_eq!(editor.selection_range(cx), later_byte..later_byte);
        }
        assert!(!editor.can_undo());
    });
}

#[test]
fn native_links_exclude_literals_and_preserve_image_and_reference_events() {
    let source = concat!(
        "Intro\n\n",
        r"A \[[备忘|字]] \#escaped \\#even.",
        "\n\n",
        "A ``code ` https://example.test/code #code [[Code|code]]`` end\n\n",
        "A <span data-x=\"> https://example.test/html #property\">属性</span>\n\n",
        "A <span data-x=\"unfinished > https://example.test/draft #draft\n\n",
        "A $https://example.test/math #formula$ end\n\n",
        "```text\n",
        "https://example.test/fence #fenced [[Fence|显示]]\n",
        "```\n\n",
        "![#not-a-tag](https://example.test/p.png)\n\n",
        "![[asset.png|120]]\n\n",
        "See [引用 #inner][r].\n\n",
        "[r]: https://example.test/ref\n",
    );
    let mut app = TestAppContext::single();
    let (view, cx, events, _sub) = open(&mut app, source, 900., 930., true);
    let revision = view.read_with(&cx.cx, |editor, _| {
        assert!(
            projected(editor, 2).contains("[[备忘|字]]"),
            "escaped Wiki must stay literal"
        );
        assert!(
            projected(editor, 4).contains("[[Code|code]]"),
            "code must stay literal"
        );
        editor.source_revision()
    });
    for sample in [
        "备忘",
        "escaped",
        "example.test/code",
        "#code ",
        "Code|",
        "example.test/html",
        "#property",
        "example.test/draft",
        "#draft",
        "example.test/math",
        "#formula",
        "example.test/fence",
        "#fenced",
        "Fence|",
    ] {
        let click = byte_point(&view, cx, source.find(sample).unwrap());
        cx.simulate_click(click, Modifiers::default());
        assert!(
            links(&events).is_empty(),
            "literal unexpectedly activated: {sample}"
        );
        draw(cx);
    }
    for source in ["https://example.test/p.png", "asset.png"] {
        let click = view.read_with(&cx.cx, |editor, _| {
            let image = editor
                .last_block_images
                .iter()
                .find(|hit| hit.source.as_ref() == source)
                .unwrap();
            image.bounds.center()
        });
        cx.simulate_click(click, Modifiers::default());
        draw(cx);
        assert!(events.borrow().iter().any(|event| matches!(
            event, EditorEvent::ImageActivated { source: actual, .. } if actual.as_ref() == source
        )), "image click at {click:?} did not activate {source}");
    }
    for sample in ["even", "引用", "inner"] {
        let click = byte_point(&view, cx, source.find(sample).unwrap());
        cx.simulate_click(click, Modifiers::default());
    }
    assert_eq!(
        links(&events)
            .into_iter()
            .map(|(target, kind, _, _)| (target, kind))
            .collect::<Vec<_>>(),
        [
            ("even".into(), LinkKind::WikiLink),
            ("https://example.test/ref".into(), LinkKind::Link),
            ("https://example.test/ref".into(), LinkKind::Link),
        ],
    );
    let events = events.borrow();
    let activated_images = events
        .iter()
        .filter_map(|event| match event {
            EditorEvent::ImageActivated {
                source,
                source_range: Some(range),
                media: Some(_),
                ..
            } => Some((source.as_ref(), range.clone())),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        events.len(),
        5,
        "each image/link click emits exactly one event"
    );
    assert_eq!(activated_images.len(), 2);
    for ((destination, range), (expected, markup)) in activated_images.into_iter().zip([
        (
            "https://example.test/p.png",
            "![#not-a-tag](https://example.test/p.png)",
        ),
        ("asset.png", "![[asset.png|120]]"),
    ]) {
        assert_eq!(destination, expected);
        assert_eq!(source[range].trim_end(), markup);
    }
    view.read_with(&cx.cx, |editor, app| {
        assert_eq!(editor.persistable_text(app), source);
        assert_eq!(editor.source_revision(), revision);
        assert!(!editor.can_undo());
    });
}

#[test]
fn native_links_reject_a_stale_frame_after_source_edits() {
    let mut app = TestAppContext::single();
    let source = "Start\n\nA https://example.test/old B";
    let (view, cx, events, _sub) = open(&mut app, source, 640., 460., false);
    let click = byte_point(&view, cx, source.find("example").unwrap());
    cx.update_window_entity(&view, |editor, window, cx| {
        let revision = editor.source_revision();
        let start = utf16_len(&source[..source.find("old").unwrap()]);
        EntityInputHandler::replace_text_in_range(
            editor,
            Some(start..start + 3),
            "new",
            window,
            cx,
        );
        assert_eq!(
            editor.last_link_controls.0, revision,
            "no new frame has painted"
        );
        assert_ne!(editor.source_revision(), revision);
        editor.on_mouse_down(
            &MouseDownEvent {
                button: MouseButton::Left,
                position: click,
                modifiers: Modifiers::default(),
                click_count: 1,
                first_mouse: false,
            },
            window,
            cx,
        );
    });
    assert!(links(&events).is_empty());
    draw(cx);
    cx.simulate_click(click, Modifiers::default());
    assert_eq!(
        links(&events),
        [("https://example.test/new".into(), LinkKind::Link, false, 2)]
    );
}

#[test]
fn native_links_keep_narrow_url_punctuation_and_adjacent_inline_media_separate() {
    let source = concat!(
        "起始\n\n",
        "A https://example.test/long/very-long/very-long/very-long/测试#frag, 尾部\n\n",
        "A [[笔记|旁边]] ![#alt](https://example.test/p.png) [引用 #not-tag][r] #area\n\n",
        "[r]: local.md",
    );
    let mut app = TestAppContext::single();
    let (view, cx, events, _sub) = open(&mut app, source, 310., 650., true);
    let url_head = byte_point(&view, cx, source.find("https://").unwrap());
    let url_tail = byte_point(&view, cx, source.find("#frag").unwrap() + 2);
    let punctuation = byte_point(&view, cx, source.find(',').unwrap());
    assert!(
        url_tail.y > url_head.y,
        "URL must wrap to a continuation row"
    );
    cx.simulate_click(url_tail, Modifiers::default());
    cx.simulate_click(punctuation, Modifiers::default());
    assert_eq!(
        links(&events),
        [(
            "https://example.test/long/very-long/very-long/very-long/测试#frag".into(),
            LinkKind::Link,
            false,
            2
        )]
    );
    draw(cx);

    let label = byte_point(&view, cx, source.find("旁边").unwrap());
    cx.simulate_click(label, Modifiers::default());
    let image = view.read_with(&cx.cx, |editor, _| {
        assert_eq!(editor.last_inline_images.len(), 1);
        editor.last_inline_images[0].bounds.center()
    });
    cx.simulate_click(image, Modifiers::default());
    draw(cx);
    for token in ["not-tag", "#area"] {
        let click = byte_point(&view, cx, source.find(token).unwrap());
        cx.simulate_click(click, Modifiers::default());
    }
    assert_eq!(
        links(&events)[1..],
        [
            ("笔记".into(), LinkKind::WikiLink, true, 4),
            ("local.md".into(), LinkKind::Link, true, 4),
            ("area".into(), LinkKind::WikiLink, true, 4),
        ]
    );
    let events = events.borrow();
    assert_eq!(events.len(), 5);
    assert!(
        matches!(&events[2], EditorEvent::ImageActivated { source: url, source_range: Some(range), media: Some(_), .. }
        if url.as_ref() == "https://example.test/p.png" && &source[range.clone()] == "![#alt](https://example.test/p.png)")
    );
    view.read_with(&cx.cx, |editor, app| {
        assert_eq!(editor.persistable_text(app), source);
        assert!(!editor.can_undo());
    });
}

#[test]
fn native_links_leave_incomplete_attributes_opaque_without_swallowing_prose() {
    let source = "A <y and #tag <span href=\"quote > https://example.test/hidden #attribute";
    let found = super::find(source, Vec::new());
    assert_eq!(found.len(), 1);
    assert_eq!(&source[found[0].label.clone()], "#tag");
    assert_eq!(found[0].target, "tag");
}

#[test]
fn native_links_keep_multiline_literals_opaque_after_editing_before_them() {
    let source = concat!(
        "Intro words\n\n",
        "| A | B |\n| --- | --- |\n| cell | text |\n\n",
        "A ``line one\n",
        "https://example.test/cross [[Memo|Code]] #tag [raw](literal.md)\n",
        "line three`` #after-code\n\n",
        "A <span data-src=\"first\n",
        "https://example.test/attr [[Memo|Attr]] #tag\n",
        "third\">body</span> #after-html",
    );
    let mut app = TestAppContext::single();
    let (view, cx, events, _sub) = open(&mut app, source, 800., 640., false);
    let assert_literals = |cx: &mut VisualTestContext, source: &str| {
        events.borrow_mut().clear();
        view.read_with(&cx.cx, |editor, _| {
            let spans = editor.blocks.link_literals(0, source.len())
                .map(|span| &source[span.clone()]).collect::<Vec<_>>();
            assert_eq!(spans, [
                "``line one\nhttps://example.test/cross [[Memo|Code]] #tag [raw](literal.md)\nline three``",
                "<span data-src=\"first\nhttps://example.test/attr [[Memo|Attr]] #tag\nthird\">",
            ]);
        });
        for (token, alias) in [
            ("example.test/cross", "[[Memo|Code]]"),
            ("raw", "[[Memo|Code]]"),
            ("example.test/attr", "[[Memo|Attr]]"),
        ] {
            let at = source.find(token).unwrap();
            view.read_with(&cx.cx, |editor, _| {
                let line = editor.doc.pos_of_byte(at).line;
                assert!(projected(editor, line).contains(alias));
            });
            cx.simulate_click(byte_point(&view, cx, at), Modifiers::default());
            assert!(links(&events).is_empty(), "opaque: {token}");
            draw(cx);
        }
        for (tag, label) in [("#after-code", "after-code"), ("#after-html", "after-html")] {
            let at = source.find(tag).unwrap();
            cx.simulate_click(byte_point(&view, cx, at), Modifiers::default());
            let line = source[..at].bytes().filter(|&byte| byte == b'\n').count();
            assert_eq!(
                links(&events).last(),
                Some(&(label.into(), LinkKind::WikiLink, true, line))
            );
        }
        assert_eq!(links(&events).len(), 2);
        view.read_with(&cx.cx, |editor, app| {
            assert_eq!(editor.persistable_text(app), source)
        });
    };
    // While the only table cell edit is in an earlier block, rebase its
    // later opaque byte ranges. Use a real cell click and IME input.
    let table_click = view.read_with(&cx.cx, |editor, _| {
        let at = editor
            .last_table_cells
            .iter()
            .find(|hit| hit.cell_range.contains(&source.find("cell").unwrap()))
            .unwrap_or_else(|| {
                panic!(
                    "table paint missing: {:?}",
                    editor
                        .last_table_cells
                        .iter()
                        .map(|hit| hit.cell_range.clone())
                        .collect::<Vec<_>>()
                )
            });
        at.bounds.center()
    });
    cx.simulate_click(table_click, Modifiers::default());
    cx.update_window_entity(&view, |editor, window, cx| {
        assert!(editor.active_table.is_some());
        let start = utf16_len(&source[..source.find("cell").unwrap()]);
        EntityInputHandler::replace_text_in_range(
            editor,
            Some(start..start + 4),
            "单元格",
            window,
            cx,
        );
        assert!(
            editor.active_table.is_some(),
            "cell edit should still rebase in place"
        );
    });
    let source = source.replacen("cell", "单元格", 1);
    draw(cx);
    assert_literals(cx, &source);

    // Exercise the same-line shift and the paragraph split/join path before
    // the opaque block. Keep the earlier paragraph eligible for local rebase.
    let mut source = source;
    for (byte, delete, insert) in [(2, 0, "新"), (8, 1, "\n"), (8, 1, " ")] {
        cx.update_window_entity(&view, |editor, window, cx| {
            let table_line = editor.doc.pos_of_byte(source.find("| A").unwrap()).line;
            let table = editor.blocks.block_at_line(table_line).unwrap().id;
            editor
                .native_blocks
                .set_table_row_heights(table, 2, 20., vec![(1, 57.)]);
            let start = utf16_len(&source[..byte]);
            let end = utf16_len(&source[..byte + delete]);
            EntityInputHandler::replace_text_in_range(editor, Some(start..end), insert, window, cx);
            assert!(
                editor.native_blocks.table_row_heights(table).is_some(),
                "prefix edit should keep the table layout, insert={insert:?}"
            );
        });
        source.replace_range(byte..byte + delete, insert);
        draw(cx);
        assert_literals(cx, &source);
    }
}

#[test]
fn native_links_nested_in_hidden_formatting_do_not_lose_source_without_a_new_frame() {
    let source = "Intro\n\nA **[[备忘|别名]]** B";
    let mut app = TestAppContext::single();
    let (view, cx, events, _sub) = open(&mut app, source, 640., 400., false);
    let after = source.find(" B").unwrap();
    let click = view.read_with(&cx.cx, |editor, _| {
        assert_eq!(projected(editor, 2), "A 别名 B");
        let space = glyphs(editor, after, 1)[0];
        point(space.left() + px(0.25), space.center().y)
    });
    cx.update_window_entity(&view, |editor, window, cx| {
        assert!(editor.last_hidden_backspace.is_none());
        editor.on_mouse_down(
            &MouseDownEvent {
                position: click,
                button: MouseButton::Left,
                click_count: 1,
                ..Default::default()
            },
            window,
            cx,
        );
        assert_eq!(editor.selection_range(cx), after..after);
        editor.backspace(&Backspace, window, cx);
        assert_eq!(editor.persistable_text(cx), source);
        assert!(!editor.can_undo());
    });
    assert!(events.borrow().is_empty());
}
