//! Native Rich's inert, source-addressed inline HTML styles.

use std::ops::Range;

use pulldown_cmark::Event;
use zorite_markdown::syntax::{StyledKind, css_color, hex_color, styled_close};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Appearance {
    pub color: Option<u32>,
    pub background: Option<u32>,
    pub mark: bool,
    pub underline: bool,
}

#[derive(Clone, Debug)]
struct Declaration {
    value: Range<usize>,
    whole: Range<usize>,
}

#[derive(Clone, Debug)]
struct Opening {
    appearance: Appearance,
    color: Option<Declaration>,
}

#[derive(Debug)]
pub(super) struct Span {
    open: Range<usize>,
    close: Range<usize>,
    style: Opening,
}

impl Span {
    pub fn body(&self) -> Range<usize> {
        self.open.end..self.close.start
    }

    pub fn whole(&self) -> Range<usize> {
        self.open.start..self.close.end
    }

    pub fn appearance(&self) -> Appearance {
        self.style.appearance
    }

    pub fn tags(&self) -> [Range<usize>; 2] {
        [self.open.clone(), self.close.clone()]
    }
}

#[derive(Default)]
pub(super) struct Pairing {
    stack: Vec<(StyledKind, Range<usize>, Option<Opening>)>,
    pub spans: Vec<Span>,
}

impl Pairing {
    /// Called only for actual Markdown InlineHtml events, never for escaped
    /// text, a code span, a link destination, or the contents of a fence.
    pub fn push(&mut self, raw: &str, range: Range<usize>) {
        if let Some(kind) = styled_close(raw) {
            if self.stack.last().is_some_and(|(open, ..)| *open == kind) {
                let (_, open, style) = self.stack.pop().unwrap();
                if let Some(style) = style {
                    self.spans.push(Span {
                        open,
                        close: range,
                        style,
                    });
                }
            } else {
                self.stack.clear();
            }
            return;
        }
        let Some(inner) = raw.strip_prefix('<').and_then(|s| s.strip_suffix('>')) else {
            return;
        };
        if inner.ends_with('/') {
            return;
        }
        let name_end = inner.find(char::is_whitespace).unwrap_or(inner.len());
        let kind = match inner[..name_end].to_ascii_lowercase().as_str() {
            "span" => StyledKind::Span,
            "mark" => StyledKind::Mark,
            "u" => StyledKind::Underline,
            _ => return,
        };
        // Keep an unsupported opener on the stack, so its matching close
        // cannot accidentally close a supported outer span.
        self.stack
            .push((kind, range, opening(raw, kind, inner[name_end..].trim())));
    }
}

fn opening(raw: &str, kind: StyledKind, attrs: &str) -> Option<Opening> {
    let mut appearance = Appearance {
        mark: kind == StyledKind::Mark,
        underline: kind == StyledKind::Underline,
        ..Appearance::default()
    };
    if attrs.is_empty() {
        return (kind != StyledKind::Span).then_some(Opening {
            appearance,
            color: None,
        });
    }
    let (key, attribute) = attrs.split_once('=')?;
    if !key.trim().eq_ignore_ascii_case("style") {
        return None;
    }
    let attribute = attribute.trim();
    let css = if attribute.starts_with(['"', '\'']) {
        let quote = attribute.chars().next()?;
        let css = attribute.strip_prefix(quote)?.strip_suffix(quote)?;
        if css.contains(quote) {
            return None;
        }
        css
    } else {
        if attribute.contains(char::is_whitespace) || attribute.contains(['"', '\'', '<', '>', '='])
        {
            return None;
        }
        attribute
    };

    let mut color = None;
    let mut foreground_seen = false;
    let mut background_seen = false;
    for field in css.split_inclusive(';') {
        let decl = field.strip_suffix(';').unwrap_or(field).trim();
        if decl.is_empty() {
            continue;
        }
        let (name, value) = decl.split_once(':')?;
        let value = value.trim();
        let rgba = css_color(value)?;
        match name.trim().to_ascii_lowercase().as_str() {
            "color" if !foreground_seen => {
                foreground_seen = true;
                // Mark and underline accepted these values in the small Rich
                // surface without applying them or making them editable.
                if kind == StyledKind::Span {
                    appearance.color = Some(rgba);
                    color = Some(Declaration {
                        value: relative(raw, value),
                        whole: relative(raw, field),
                    });
                }
            }
            "background" | "background-color" if !background_seen => {
                background_seen = true;
                if kind != StyledKind::Underline {
                    appearance.background = Some(rgba);
                }
            }
            _ => return None,
        }
    }
    (foreground_seen || background_seen).then_some(Opening { appearance, color })
}

fn relative(source: &str, slice: &str) -> Range<usize> {
    let start = slice.as_ptr() as usize - source.as_ptr() as usize;
    start..start + slice.len()
}

pub(super) struct ColorEdit {
    pub range: Range<usize>,
    pub replacement: String,
    pub selection: Range<usize>,
}

fn overlaps(a: &Range<usize>, b: &Range<usize>) -> bool {
    a.start < b.end && b.start < a.end
}

pub(super) fn color_edit(
    line: &str,
    mut selection: Range<usize>,
    color: Option<u32>,
) -> Option<ColorEdit> {
    if selection.is_empty() {
        return None;
    }
    line.get(selection.clone())?;
    let mut pairing = Pairing::default();
    let mut html = Vec::new();
    let mut literals = Vec::new();
    super::native_markup::for_each_inline_event(line, |event, range| match event {
        Event::InlineHtml(_) => {
            pairing.push(&line[range.clone()], range.clone());
            if overlaps(&range, &selection) {
                html.push(range);
            }
        }
        Event::Code(_) | Event::InlineMath(_) | Event::DisplayMath(_) | Event::Html(_) => {
            if overlaps(&range, &selection) {
                literals.push(range);
            }
        }
        Event::Start(pulldown_cmark::Tag::Link { .. } | pulldown_cmark::Tag::Image { .. })
            if overlaps(&range, &selection)
                && !(selection.start <= range.start && range.end <= selection.end) =>
        {
            literals.push(range);
        }
        _ => {}
    });
    // Display hits can include a hidden opener or closer along one edge.
    // Trim just that edge. Never create crossed tags or split raw markup.
    for span in &pairing.spans {
        let body = span.body();
        if selection.start >= body.start
            && selection.start < body.end
            && selection.end > body.end
            && selection.end <= span.close.end
        {
            selection.end = body.end;
        }
        if selection.end > body.start
            && selection.end <= body.end
            && span.open.start <= selection.start
            && selection.start < body.start
        {
            selection.start = body.start;
        }
    }
    if selection.is_empty()
        || literals.iter().any(|range| overlaps(range, &selection))
        || html.iter().any(|range| {
            overlaps(range, &selection)
                && !pairing
                    .spans
                    .iter()
                    .any(|span| span.open == *range || span.close == *range)
        })
        || pairing.spans.iter().any(|span| {
            let whole = span.whole();
            let body = span.body();
            overlaps(&selection, &whole)
                && !(selection.start <= whole.start && whole.end <= selection.end
                    || body.start <= selection.start && selection.end <= body.end)
        })
    {
        return None;
    }
    if let Some(span) = pairing.spans.iter().find(|span| {
        span.style.color.is_some() && (selection == span.body() || selection == span.whole())
    }) {
        let decl = span.style.color.as_ref()?;
        if color.is_none() && span.appearance().background.is_none() {
            let body = &line[span.body()];
            return Some(ColorEdit {
                range: span.whole(),
                replacement: body.to_owned(),
                selection: span.open.start..span.open.start + body.len(),
            });
        }
        let (relative, replacement) = match color {
            Some(rgba) if span.appearance().color == Some(rgba) => return None,
            Some(rgba) => (&decl.value, hex_color(rgba)),
            None => (&decl.whole, String::new()),
        };
        let range = span.open.start + relative.start..span.open.start + relative.end;
        let delta = replacement.len() as isize - range.len() as isize;
        let map = |byte: usize| {
            if byte >= range.end {
                byte.saturating_add_signed(delta)
            } else {
                byte
            }
        };
        return Some(ColorEdit {
            selection: map(selection.start)..map(selection.end),
            range,
            replacement,
        });
    }
    let open = format!("<span style=\"color:{}\">", hex_color(color?));
    let body = &line[selection.clone()];
    Some(ColorEdit {
        selection: selection.start + open.len()..selection.end + open.len(),
        range: selection,
        replacement: format!("{open}{body}</span>"),
    })
}

#[cfg(test)]
mod tests {
    use gpui::{
        Entity, EntityInputHandler, TestAppContext, VisualContext, VisualTestContext, px, size,
    };

    use super::*;
    use crate::editor::{Editor, Mode, RichSurface};

    fn draw(cx: &mut VisualTestContext) {
        cx.update(|window, cx| window.draw(cx).clear(cx));
    }

    fn view<'a>(
        app: &'a mut TestAppContext,
        source: &str,
    ) -> (Entity<Editor>, &'a mut VisualTestContext) {
        app.update(crate::editor::bind_keys);
        let (view, cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
        cx.simulate_resize(size(px(830.), px(580.)));
        cx.update_window_entity(&view, |editor, window, cx| {
            window.activate_window();
            editor.load(source.to_owned(), window, cx);
            editor.force_native_rich = true;
            editor.set_mode(Mode::Rich, window, cx);
            editor.focus(window, cx);
            assert_eq!(editor.rich_surface(), Some(RichSurface::Native));
        });
        cx.run_until_parked();
        draw(cx);
        (view, cx)
    }

    fn place(view: &Entity<Editor>, cx: &mut VisualTestContext, text: &str, byte: usize) {
        let utf16 = text[..byte].encode_utf16().count();
        cx.update_window_entity(view, |editor, window, cx| {
            EntityInputHandler::set_selected_text_range(editor, utf16..utf16, window, cx);
        });
    }

    #[test]
    fn native_styled_html_draws_only_allowed_markup_and_reveals_active_tags() {
        let line = concat!(
            r#"色 <span style="color:#e5484d"><u>字</u></span> <u>under</u> "#,
            r#"<mark style="background:#007700">mark</mark> "#,
            "\x60<u>code</u>\x60 ",
            r#"\<u>escaped</u> <span data-style="color:red">unsafe</span>"#,
        );
        let text = format!(
            "Intro\n\n{line}\n\n\x60\x60\x60html\n<u>fenced</u>\n\x60\x60\x60\n\n| A | B |\n|---|---|\n| <mark>table mark</mark> | c |\n"
        );
        let mut app = TestAppContext::single();
        let (editor, cx) = view(&mut app, &text);
        cx.update_window_entity(&editor, |editor, window, app| {
            let row = editor.last_rows.iter().find(|row| row.line == 2).unwrap();
            let rendered = row.shaped.text.as_ref();
            assert!(rendered.starts_with("色 字 under mark <u>code</u> <u>escaped</u>"));
            assert!(rendered.ends_with(r#"<span data-style="color:red">unsafe</span>"#));
            assert_eq!(
                editor
                    .last_rows
                    .iter()
                    .find(|row| row.line == 5)
                    .unwrap()
                    .shaped
                    .text,
                "<u>fenced</u>",
            );
            assert!(editor.last_table_cells.iter().any(|cell| {
                cell.row == 1 && cell.column == 0 && cell.shaped.text == "table mark"
            }));
            assert!(
                window
                    .painted_quads()
                    .iter()
                    .any(|quad| { quad.background.as_solid() == Some(gpui::rgb(0x007700).into()) })
            );
            let underlines = window.painted_underlines();
            assert!(
                underlines
                    .iter()
                    .any(|line| line.color == gpui::rgb(0xe5484d).into())
            );
            assert_eq!(
                underlines.len(),
                2,
                "only the allowed underline regions are painted"
            );
            assert_eq!(editor.persistable_text(app), text);
        });

        place(&editor, cx, &text, text.find('字').unwrap());
        draw(cx);
        editor.read_with(&cx.cx, |editor, app| {
            let row = editor.last_rows.iter().find(|row| row.line == 2).unwrap();
            assert!(
                row.shaped
                    .text
                    .contains(r#"<span style="color:#e5484d"><u>字</u></span>"#)
            );
            assert_eq!(editor.persistable_text(app), text);
            assert!(!editor.can_undo());
        });

        let disabled = format!("---\nrender_html: false\n---\n\nIntro\n\n{line}\n");
        let mut app = TestAppContext::single();
        let (editor, cx) = view(&mut app, &disabled);
        cx.update_window_entity(&editor, |editor, window, app| {
            let row = editor.last_rows.iter().find(|row| row.line == 6).unwrap();
            assert!(row.shaped.text.contains("<u>under</u>"));
            assert!(
                row.shaped
                    .text
                    .contains(r#"<span style="color:#e5484d"><u>字</u></span>"#)
            );
            assert!(window.painted_underlines().is_empty());
            assert!(
                !window
                    .painted_quads()
                    .iter()
                    .any(|quad| { quad.background.as_solid() == Some(gpui::rgb(0x007700).into()) })
            );
            assert_eq!(editor.persistable_text(app), disabled);
        });
    }

    #[test]
    fn color_edits_leave_background_nested_tags_and_unsupported_css_alone() {
        let text = r#"x <span style='background:#ffc000; color: #f00;'><u>字</u></span> z"#;
        let start = text.find("<u>").unwrap();
        let end = text.find("</span>").unwrap();
        let red = color_edit(text, start..end, Some(0x102030ff)).unwrap();
        assert_eq!(&text[red.range.clone()], "#f00");
        assert_eq!(red.replacement, "#102030");
        let clear = color_edit(text, start..end, None).unwrap();
        assert_eq!(&text[clear.range], " color: #f00;");
        assert!(clear.replacement.is_empty());
        let unsupported = r#"<span style="color:red;position:fixed">x</span>"#;
        assert!(color_edit(unsupported, 0..unsupported.len(), Some(0x102030ff)).is_none());
        assert!(color_edit("prefix <mark>word</mark> tail", 0..16, Some(0x102030ff)).is_none());
        assert!(color_edit("\x60code\x60", 1..5, Some(0x102030ff)).is_none());
    }

    #[test]
    fn native_mark_and_underline_ignore_legacy_colors_but_keep_safe_display() {
        let line = concat!(
            r#"<mark style="color:#f00;background:#0a7010"><u>绿标</u></mark> "#,
            r#"<mark style="color:#f00"><u>默认</u></mark> "#,
            r#"<u style="color:#f00;background:#013579">线</u> "#,
            r#"<mark style="color:not-a-color;background:#00ff00">坏色</mark> "#,
            r#"<u style="position:fixed;color:red">坏声明</u> "#,
            r#"<mark style="color:red" class="other">坏属性</mark>"#,
        );
        let text = format!("Intro\n\n{line}\n");
        let mut app = TestAppContext::single();
        let (editor, cx) = view(&mut app, &text);
        cx.update_window_entity(&editor, |editor, window, app| {
            let row = editor.last_rows.iter().find(|row| row.line == 2).unwrap();
            assert_eq!(
                row.shaped.text.as_ref(),
                concat!(
                    "绿标 默认 线 ",
                    r#"<mark style="color:not-a-color;background:#00ff00">坏色</mark> "#,
                    r#"<u style="position:fixed;color:red">坏声明</u> "#,
                    r#"<mark style="color:red" class="other">坏属性</mark>"#,
                )
            );
            let palette = crate::editor::DocumentPalette::for_window(window);
            let quads = window.painted_quads();
            for color in [gpui::rgb(0x0a7010).into(), palette.highlight_bg] {
                assert!(
                    quads
                        .iter()
                        .any(|quad| quad.background.as_solid() == Some(color))
                );
            }
            for color in [gpui::rgb(0x013579).into(), gpui::rgb(0x00ff00).into()] {
                assert!(
                    !quads
                        .iter()
                        .any(|quad| quad.background.as_solid() == Some(color))
                );
            }
            let underlines = window.painted_underlines();
            assert_eq!(underlines.len(), 3);
            assert!(
                underlines
                    .iter()
                    .all(|underline| underline.color == palette.body)
            );
            assert_eq!(editor.persistable_text(app), text);
            assert!(!editor.can_undo());
        });
        for tag in [
            r#"<mark style="color:#f00;background:#0f0">x</mark>"#,
            r#"<mark style="color:#f00">x</mark>"#,
            r#"<u style="color:#f00;background:#0f0">x</u>"#,
        ] {
            let body = tag.find(">x").unwrap() + 1;
            assert!(color_edit(tag, body..body + 1, None).is_none());
            assert!(color_edit(tag, 0..tag.len(), None).is_none());
        }
    }

    #[cfg(debug_assertions)]
    #[test]
    fn native_text_color_and_clear_are_real_menu_clicks_and_single_undo_steps() {
        use crate::editor::PAD_Y;
        use gpui::{Modifiers, MouseButton, point};

        let word = "甲👩‍💻乙";
        let text = format!("Intro\r\n\r\nbefore {word} after\r\n");
        let start = text.find(word).unwrap();
        let mut app = TestAppContext::single();
        let (editor, cx) = view(&mut app, &text);
        place(&editor, cx, &text, start + word.len());
        cx.simulate_keystrokes("shift-left shift-left shift-left");
        draw(cx);
        editor.read_with(&cx.cx, |editor, app| {
            assert_eq!(editor.selection_range(app), start..start + word.len());
            assert!(editor.selection_is_reversed());
        });

        let menu = |cx: &mut VisualTestContext, row_start: usize, byte: usize| {
            let pos = editor.read_with(&cx.cx, |editor, _| {
                let row = editor.last_rows.iter().find(|row| row.line == 2).unwrap();
                let bounds = editor.last_text_bounds.unwrap();
                let (left, _) = editor.content_metrics(bounds);
                let position = row.caret_position(byte - row_start);
                point(
                    px(left + row.inset) + position.x,
                    bounds.top() + px(PAD_Y + row.text_top + row.text_height * 0.5) + position.y,
                )
            });
            cx.simulate_mouse_down(pos, MouseButton::Right, Modifiers::default());
            cx.simulate_mouse_up(pos, MouseButton::Right, Modifiers::default());
            draw(cx);
        };
        let row_start = text.find("before").unwrap();
        menu(cx, row_start, start + "甲".len());
        let format_group = cx.debug_bounds("native-inline-format").unwrap().center();
        cx.simulate_click(format_group, Modifiers::default());
        draw(cx);
        let red = cx.debug_bounds("native-text-color-0").unwrap().center();
        cx.simulate_click(red, Modifiers::default());
        draw(cx);
        let opening = "<span style=\"color:#e5484d\">";
        let colored = text.replacen(word, &format!("{opening}{word}</span>"), 1);
        editor.read_with(&cx.cx, |editor, app| {
            assert_eq!(editor.persistable_text(app), colored);
            assert!(editor.selection_is_reversed());
        });
        cx.simulate_keystrokes("ctrl-z");
        editor.read_with(&cx.cx, |editor, app| {
            assert_eq!(editor.persistable_text(app), text);
            assert_eq!(editor.selection_range(app), start..start + word.len());
            assert!(editor.selection_is_reversed());
            assert!(!editor.can_undo());
        });
        cx.simulate_keystrokes("ctrl-shift-z");
        draw(cx);
        menu(cx, row_start, start + opening.len() + "甲".len());
        let format_group = cx.debug_bounds("native-inline-format").unwrap().center();
        cx.simulate_click(format_group, Modifiers::default());
        draw(cx);
        let clear = cx.debug_bounds("native-clear-text-color").unwrap().center();
        cx.simulate_click(clear, Modifiers::default());
        draw(cx);
        editor.read_with(&cx.cx, |editor, app| {
            assert_eq!(editor.persistable_text(app), text);
            assert_eq!(editor.selection_range(app), start..start + word.len());
        });
        cx.simulate_keystrokes("ctrl-z");
        assert_eq!(editor.read_with(&cx.cx, Editor::persistable_text), colored);
        cx.simulate_keystrokes("ctrl-shift-z");
        assert_eq!(editor.read_with(&cx.cx, Editor::persistable_text), text);
    }
}
