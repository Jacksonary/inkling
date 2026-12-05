//! Source ranges and chrome for Native Rich fenced code cards.

use std::ops::Range;

use gpui::{Bounds, Pixels};
use pulldown_cmark::{CodeBlockKind, Event, Tag, TagEnd};

use super::blocks::BlockId;
use crate::rendering::markdown_input::PositionedMarkdown;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Target {
    pub block: BlockId,
    pub header_line: usize,
    pub revision: u64,
}

#[derive(Clone, Copy)]
pub(super) struct Buttons {
    pub target: Target,
    pub language: Bounds<Pixels>,
    pub copy: Bounds<Pixels>,
}

pub(super) struct LanguageEdit {
    /// Byte bounds in the source passed to `read_fence`.
    pub range: Range<usize>,
    pub current: String,
    /// An attributes-only info string needs a separator after the new token.
    pub separate_attributes: bool,
}

pub(super) struct LanguageMenu {
    pub target: Target,
    pub edit: LanguageEdit,
}

pub(super) struct Fence {
    pub language: LanguageEdit,
    pub body: String,
}

pub(super) fn has_attributes(token: &str) -> bool {
    let first = token.split(',').next().unwrap_or(token);
    first.starts_with('{') || first.contains('=')
}

/// Read only the indexed block and its necessary container prefix. The
/// shared positioned input supplies the true opener offset and the literal
/// code text, including removal of quote/list syntax and partial indentation.
pub(super) fn read_fence(source: &str, header: Range<usize>, copy_body: bool) -> Option<Fence> {
    PositionedMarkdown::new(source).with_stream(|stream| {
        let mut events = stream.events();
        let opener = events.find_map(|event| {
            (header.contains(&event.span.start)
                && matches!(
                    event.event,
                    Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(_)))
                ))
            .then_some(event.span)
        })?;
        let raw = source.get(opener.start..header.end)?;
        let marker = *raw.as_bytes().first()?;
        let marker_count = raw.bytes().take_while(|&byte| byte == marker).count();
        if !matches!(marker, b'\x60' | b'~') || marker_count < 3 {
            return None;
        }
        let marker_end = opener.start + marker_count;
        let info = &raw[marker_count..];
        let token = info.split_ascii_whitespace().next().unwrap_or("");
        // Rustdoc and other consumers add comma flags to the info word.
        // Change its language prefix without interpreting those flags.
        let name = token.split(',').next().unwrap_or(token);
        let start = marker_end + info.len() - info.trim_start_matches([' ', '\t']).len();
        let separate_attributes = has_attributes(token);
        let (range, current) = if token.is_empty() {
            (marker_end..marker_end, "")
        } else if separate_attributes {
            (start..start, "")
        } else {
            (start..start + name.len(), name)
        };
        let language = LanguageEdit {
            range,
            current: current.to_owned(),
            separate_attributes,
        };

        let mut body = String::new();
        if copy_body {
            let mut body_end = opener.start;
            for event in events {
                match event.event {
                    Event::Text(content) => {
                        // A code text event can begin at the LF of CRLF and
                        // continue with the next line's text. Restore the
                        // omitted CR regardless of the event's length.
                        let raw = &source[event.span.clone()];
                        if content.starts_with('\n')
                            && raw.starts_with('\n')
                            && event.span.start > 0
                            && source.as_bytes()[event.span.start - 1] == b'\r'
                        {
                            body.push('\r');
                        }
                        if raw.contains('\r') && raw.replace("\r\n", "\n") == content.as_ref() {
                            body.push_str(raw);
                        } else {
                            body.push_str(content.as_ref());
                        }
                        body_end = event.span.end;
                    }
                    Event::End(TagEnd::CodeBlock) => break,
                    _ => {}
                }
            }
            // Match the small Rich card: drop the line ending immediately
            // before a closer, while keeping interior endings and blank rows.
            if body_end < opener.end
                && source[body_end..opener.end]
                    .trim_end()
                    .bytes()
                    .rev()
                    .take_while(|&byte| byte == marker)
                    .count()
                    >= marker_count
                && body.ends_with('\n')
            {
                body.pop();
                if body.ends_with('\r') {
                    body.pop();
                }
            }
        }
        Some(Fence { language, body })
    })
}

#[cfg(test)]
mod tests {
    use gpui::{
        Entity, Modifiers, MouseButton, TestAppContext, VisualContext, VisualTestContext, point,
        px, size,
    };

    use super::Buttons;
    use crate::editor::{CODE_MENU_LANGUAGES, Editor, Mode, PAD_Y, RichSurface};

    fn draw(cx: &mut VisualTestContext) {
        cx.update(|window, cx| window.draw(cx).clear(cx));
    }

    fn open<'a>(
        app: &'a mut TestAppContext,
        source: &str,
    ) -> (Entity<Editor>, &'a mut VisualTestContext) {
        app.update(crate::editor::bind_keys);
        let (view, cx) = app.add_window_view(|window, cx| Editor::new(window, cx));
        cx.simulate_resize(size(px(640.), px(480.)));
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

    fn buttons(view: &Entity<Editor>, cx: &VisualTestContext) -> Buttons {
        view.read_with(&cx.cx, |editor, _| {
            *editor
                .last_code_cards
                .first()
                .expect("the opener has visible code controls")
        })
    }

    fn copy_at(view: &Entity<Editor>, cx: &mut VisualTestContext) -> String {
        cx.simulate_click(buttons(view, cx).copy.center(), Modifiers::default());
        draw(cx);
        cx.read_from_clipboard()
            .and_then(|item| item.text())
            .expect("the card copied the code body into the offscreen clipboard")
    }

    fn choose(view: &Entity<Editor>, cx: &mut VisualTestContext, language: &str) {
        let index = CODE_MENU_LANGUAGES
            .iter()
            .position(|candidate| *candidate == language)
            .unwrap();
        let target = view.read_with(&cx.cx, |editor, _| {
            assert!(editor.code_language_menu.is_some());
            let handle = &editor.code_language_scroll;
            handle.bounds_for_item(index).unwrap().center() + handle.offset()
        });
        cx.simulate_click(target, Modifiers::default());
        draw(cx);
    }

    #[test]
    fn native_code_card_copy_and_language_clicks_are_source_exact() {
        let source = concat!(
            "intro 中文\r\n\r\n",
            "  \x60\x60\x60\x60rust,ignore  meta = 1 {#id}\r\n",
            "first 字\r\n\r\nsecond line\r\n",
            "  \x60\x60\x60\x60\r\n\r\n",
            "after"
        );
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, source);
        // Select actual code with a mouse drag. With the source fence
        // revealed, the buttons still fit to the right of its glyphs.
        let (a, b) = view.read_with(&cx.cx, |editor, _| {
            let row = editor.last_rows.iter().find(|row| row.line == 3).unwrap();
            let bounds = editor.last_text_bounds.unwrap();
            let (left, _) = editor.content_metrics(bounds);
            let y = bounds.top() + px(PAD_Y + row.text_top + row.text_height * 0.5);
            let origin = px(left + row.inset);
            (point(origin, y), point(origin + row.caret_position(5).x, y))
        });
        let mouse = Modifiers::default();
        cx.simulate_mouse_move(a, None, mouse);
        cx.simulate_mouse_down(a, MouseButton::Left, mouse);
        cx.simulate_mouse_move(b, MouseButton::Left, mouse);
        cx.simulate_mouse_up(b, MouseButton::Left, mouse);
        draw(cx);
        let (selection, revision) = view.read_with(&cx.cx, |editor, app| {
            let range = editor.selection_range(app);
            assert_eq!(&source[range.clone()], "first");
            let card = editor.last_code_cards[0];
            let row = editor.last_rows.iter().find(|row| row.line == 2).unwrap();
            let left = editor.content_metrics(editor.last_text_bounds.unwrap()).0;
            assert!(card.language.left() > px(left + row.inset) + row.shaped.width());
            (range, editor.source_revision())
        });
        cx.simulate_mouse_move(buttons(&view, cx).copy.center(), None, mouse);
        assert_eq!(copy_at(&view, cx), "first 字\r\n\r\nsecond line");
        view.read_with(&cx.cx, |editor, app| {
            assert_eq!(editor.persistable_text(app), source);
            assert_eq!(editor.selection_range(app), selection);
            assert_eq!(editor.source_revision(), revision);
            assert!(!editor.can_undo());
            assert!(!editor.can_redo());
        });

        cx.simulate_click(buttons(&view, cx).language.center(), mouse);
        draw(cx);
        view.read_with(&cx.cx, |editor, app| {
            assert_eq!(editor.selection_range(app), selection);
            assert_eq!(editor.source_revision(), revision);
        });
        choose(&view, cx, "python");
        let changed = source.replacen("rust,ignore", "python,ignore", 1);
        view.read_with(&cx.cx, |editor, app| {
            assert_eq!(editor.persistable_text(app), changed);
            assert_eq!(editor.source_revision(), revision + 1);
            assert_eq!(&changed[editor.selection_range(app)], "first");
            assert!(editor.code_language_menu.is_none());
        });
        cx.simulate_keystrokes("ctrl-z");
        view.read_with(&cx.cx, |editor, app| {
            assert_eq!(editor.persistable_text(app), source);
            assert_eq!(editor.selection_range(app), selection);
            assert!(!editor.can_undo());
        });
        cx.simulate_keystrokes("ctrl-shift-z");
        view.read_with(&cx.cx, |editor, app| {
            assert_eq!(editor.persistable_text(app), changed);
            assert!(!editor.can_redo());
        });
    }

    #[test]
    fn native_code_card_quote_attributes_and_fold_keep_chrome_bounded() {
        let source = concat!(
            "# Section\r\n\r\n",
            "> ~~~~  {#example key=value}\r\n",
            "> one\r\n",
            ">   two\r\n",
            "> ~~~~\r\n\r\n",
            "after"
        );
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, source);
        cx.simulate_resize(size(px(264.), px(190.)));
        draw(cx);
        assert_eq!(copy_at(&view, cx), "one\r\n  two");
        let mouse = Modifiers::default();
        let hit = buttons(&view, cx);
        let viewport = cx.update(|window, _| window.viewport_size());
        assert!(hit.language.left() >= px(0.) && hit.copy.right() <= viewport.width);
        cx.simulate_click(hit.language.center(), mouse);
        draw(cx);
        let visible_menu = view.read_with(&cx.cx, |editor, _| editor.code_language_scroll.bounds());
        assert!(visible_menu.size.height > px(0.));
        assert!(visible_menu.left() >= px(0.) && visible_menu.right() <= viewport.width);
        assert!(visible_menu.top() >= px(0.) && visible_menu.bottom() <= viewport.height);
        choose(&view, cx, "python");
        view.read_with(&cx.cx, |editor, app| {
            assert_eq!(
                editor.persistable_text(app),
                source.replacen("{#example", "python {#example", 1)
            );
        });
        cx.simulate_keystrokes("ctrl-z");
        draw(cx);
        cx.simulate_click(buttons(&view, cx).language.center(), mouse);
        draw(cx);
        cx.simulate_resize(size(px(160.), px(140.)));
        draw(cx);
        view.read_with(&cx.cx, |editor, _| {
            assert!(editor.last_code_cards.is_empty());
            assert!(editor.code_language_menu.is_none());
        });
        cx.simulate_resize(size(px(264.), px(190.)));
        draw(cx);
        cx.simulate_click(buttons(&view, cx).language.center(), mouse);
        draw(cx);
        cx.update_window_entity(&view, |editor, window, cx| {
            assert!(editor.code_language_menu.is_some());
            assert!(editor.toggle_heading_fold(0, window, cx));
        });
        draw(cx);
        view.read_with(&cx.cx, |editor, app| {
            assert!(editor.last_code_cards.is_empty());
            assert!(editor.code_language_menu.is_none());
            assert_eq!(editor.persistable_text(app), source);
        });
    }

    #[test]
    fn native_code_card_extracts_nested_list_body_with_crlf() {
        let source =
            "- list\r\n  - ~~~rust,ignore,unknown=value\r\n    one\r\n      two\r\n    ~~~\r\n";
        let start = source.find("  - ~~~").unwrap();
        let end = start + source[start..].find('\n').unwrap();
        let fence = super::read_fence(source, start..end, true).unwrap();
        assert_eq!(&source[fence.language.range], "rust");
        assert_eq!(fence.body, "one\r\n  two");
    }
}
