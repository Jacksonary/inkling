//! Bound table metadata and geometry for the Native Rich column controls.

use std::ops::Range;

use super::prose;
use gpui::{Bounds, Pixels, Point, point, px, size};
pub(super) use zorite_markdown::syntax::TableStyle;
use zorite_markdown::syntax::{table_col_widths, table_marker_text, table_style_marker};

use super::blocks::{Block, BlockId, BlockIndex, BlockKind};
use crate::tables::table_line_prefix;

const MIN_WIDTH: f32 = 24.;
const MAX_WIDTH: f32 = 4096.;

#[derive(Clone, Debug, Default)]
pub(super) struct Metadata {
    pub can_resize: bool,
    pub style: TableStyle,
    pub widths: Option<Vec<f32>>,
}

impl Metadata {
    pub fn read(index: &BlockIndex, source: &str, table: &Block, enabled: bool) -> Self {
        let marker = enabled
            .then(|| marker_line(index, table))
            .flatten()
            .and_then(|line| source.get(index.line_content_range(line)))
            .and_then(Marker::read);
        Self {
            can_resize: enabled
                && !marker
                    .as_ref()
                    .is_some_and(|marker| marker.cols.is_some() && marker.widths.is_none()),
            style: marker
                .as_ref()
                .map_or(TableStyle::Grid, |marker| marker.style),
            widths: marker.and_then(|marker| marker.widths),
        }
    }

    pub fn column_widths(&self, units: &[f32], font: f32, available: f32) -> Vec<f32> {
        column_widths(units, font, available, self.widths.as_deref())
    }
}

pub(crate) fn column_widths(
    units: &[f32],
    font: f32,
    available: f32,
    committed: Option<&[f32]>,
) -> Vec<f32> {
    if let Some(widths) = committed {
        return units
            .iter()
            .enumerate()
            .map(|(index, units)| {
                widths.get(index).copied().map_or_else(
                    || natural_width(*units, font),
                    |width| width.clamp(MIN_WIDTH, MAX_WIDTH),
                )
            })
            .collect();
    }
    if units.len() < 6 && units.len() as f32 * 72. <= available {
        return prose::table_column_widths(units, font, available);
    }
    // Wide tables scroll instead of squeezing every identifier and number
    // into a few characters per line. Cap automatic width so prose can wrap.
    let mut widths: Vec<_> = units
        .iter()
        .map(|units| (natural_width(*units, font) + font * 0.5).clamp(72., 220.))
        .collect();
    let natural: f32 = widths.iter().sum();
    if natural > 0. && natural < available {
        for width in &mut widths {
            *width *= available / natural;
        }
    }
    widths
}

pub(super) fn natural_width(units: f32, font: f32) -> f32 {
    (units * prose::table_font_size(font) * 0.56 + 2. * prose::TABLE_CELL_X).clamp(48., MAX_WIDTH)
}

/// A parsed table binds only the immediately preceding comment in the same
/// container. The source parser already excludes literal comments in code.
pub(super) fn marker_line(index: &BlockIndex, table: &Block) -> Option<usize> {
    let line = table.lines.start.checked_sub(1)?;
    let marker = index.block_at_line(line)?;
    (matches!(marker.kind, BlockKind::TableStyleComment | BlockKind::Html)
        && marker.lines == (line..line + 1)
        && marker.parent == table.parent)
        .then_some(line)
}

pub(super) struct Marker<'a> {
    line: &'a str,
    style: TableStyle,
    name: &'a str,
    cols: Option<&'a str>,
    widths: Option<Vec<f32>>,
    fields: &'a str,
}

impl<'a> Marker<'a> {
    pub fn read(line: &'a str) -> Option<Self> {
        let raw = line[table_line_prefix(line).len()..].trim();
        if !crate::rendering::is_table_style_comment(raw) {
            return None;
        }
        let style = table_style_marker(raw)?;
        let fields = raw
            .strip_prefix("<!--")?
            .strip_suffix("-->")?
            .trim()
            .strip_prefix("table:")?
            .trim();
        let mut tokens = fields.split_whitespace();
        Some(Self {
            line,
            style,
            name: tokens.next()?,
            cols: tokens.find_map(|token| token.strip_prefix("cols=")),
            widths: table_col_widths(raw),
            fields,
        })
    }

    fn span(&self, token: &str) -> Range<usize> {
        let start = token.as_ptr() as usize - self.line.as_ptr() as usize;
        start..start + token.len()
    }

    fn edit(&self, change: Change<'_>) -> Option<(Range<usize>, String)> {
        match change {
            Change::Style(style) => {
                (style != self.style).then(|| (self.span(self.name), style_name(style).into()))
            }
            Change::Width { column, widths } => {
                let width = format!("{:.0}", widths.get(column)?);
                if let Some(cols) = self.cols {
                    if let Some(previous) = &self.widths {
                        if let Some(old) = cols.split(',').nth(column) {
                            if previous.get(column).copied() == Some(widths[column].round()) {
                                return None;
                            }
                            return (old != width).then(|| (self.span(old), width));
                        }
                        let at = self.span(cols).end;
                        let suffix = widths_text(&widths[previous.len()..=column]);
                        return Some((at..at, format!(",{suffix}")));
                    }
                    return None;
                }
                let end = self.span(self.fields).end;
                Some((end..end, format!(" cols={}", widths_text(widths))))
            }
        }
    }
}

pub(super) enum Change<'a> {
    Style(TableStyle),
    Width { column: usize, widths: &'a [f32] },
}

pub(super) fn patch(
    marker: Option<(Marker<'_>, usize)>,
    header: &str,
    header_start: usize,
    change: Change<'_>,
) -> Option<(Range<usize>, String)> {
    if let Some((marker, start)) = marker {
        let (range, text) = marker.edit(change)?;
        return Some((start + range.start..start + range.end, text));
    }
    let (style, widths) = match change {
        Change::Style(style) => (style, None),
        Change::Width { widths, .. } => (TableStyle::Grid, Some(widths)),
    };
    let text = table_marker_text(style, widths)?;
    let prefix = table_line_prefix(header);
    let bom = usize::from(prefix.starts_with('\u{feff}')) * '\u{feff}'.len_utf8();
    let at = header_start + bom;
    let eol = if header.ends_with('\r') { "\r\n" } else { "\n" };
    Some((at..at, format!("{}{text}{eol}", &prefix[bom..])))
}

fn style_name(style: TableStyle) -> &'static str {
    match style {
        TableStyle::Grid => "grid",
        TableStyle::Striped => "striped",
        TableStyle::Header => "header",
        TableStyle::Minimal => "minimal",
    }
}

fn widths_text(widths: &[f32]) -> String {
    widths
        .iter()
        .map(|width| format!("{width:.0}"))
        .collect::<Vec<_>>()
        .join(",")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Target {
    pub block: BlockId,
    pub header: usize,
    pub revision: u64,
}

pub(super) struct PaintedTable {
    pub target: Target,
    /// The painted grid viewport. It excludes the horizontal scrollbar strip.
    pub bounds: Bounds<Pixels>,
    /// A dedicated strip below the grid viewport, present only on overflow.
    pub scrollbar: Option<Bounds<Pixels>>,
    pub widths: Vec<f32>,
    pub scroll: f32,
    pub can_resize: bool,
}

impl PaintedTable {
    pub fn scroll_max(&self) -> f32 {
        (self.widths.iter().sum::<f32>() - f32::from(self.bounds.size.width)).max(0.)
    }

    pub fn scroll_contains(&self, position: &Point<Pixels>) -> bool {
        self.bounds.contains(position)
            || self
                .scrollbar
                .is_some_and(|bounds| bounds.contains(position))
    }

    pub fn edge(&self, column: usize) -> f32 {
        self.widths[..=column].iter().sum::<f32>()
    }

    pub fn grips(&self) -> impl Iterator<Item = (usize, Bounds<Pixels>)> + '_ {
        (0..self.widths.len()).filter_map(move |column| {
            let x = self.bounds.left() + px(self.edge(column) - self.scroll);
            let grip = Bounds::new(
                point(x - px(3.), self.bounds.top()),
                size(px(6.), self.bounds.size.height),
            )
            .intersect(&self.bounds);
            (self.can_resize && grip.size.width > px(0.) && grip.size.height > px(0.))
                .then_some((column, grip))
        })
    }
}

pub(super) struct Drag {
    pub target: Target,
    pub column: usize,
    pub widths: Vec<f32>,
    initial: f32,
    start: Pixels,
}

impl Drag {
    pub fn new(table: &PaintedTable, column: usize, start: Pixels) -> Self {
        Self {
            target: table.target,
            column,
            initial: table.widths[column],
            widths: table.widths.clone(),
            start,
        }
    }

    pub fn move_to(&mut self, position: Point<Pixels>) {
        let delta = f32::from(position.x - self.start);
        self.widths[self.column] = if delta.abs() < 1. {
            self.initial
        } else {
            (self.initial + delta).round().clamp(MIN_WIDTH, MAX_WIDTH)
        };
    }

    pub fn changed(&self) -> bool {
        self.widths[self.column].round() != self.initial.round()
    }
}

#[cfg(test)]
mod tests {
    use gpui::{
        Entity, EntityInputHandler, Modifiers, MouseButton, MouseDownEvent, ScrollDelta,
        ScrollEvent, ScrollSource, TestAppContext, TouchPhase, VisualContext, VisualTestContext,
    };

    use super::*;
    use crate::editor::{DocumentPalette, Editor, Mode, RichSurface};

    fn draw(cx: &mut VisualTestContext) {
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.update(|window, cx| window.draw(cx).clear(cx));
    }

    fn open<'a>(
        app: &'a mut TestAppContext,
        source: &str,
        viewport_width: f32,
    ) -> (Entity<Editor>, &'a mut VisualTestContext) {
        app.update(crate::editor::bind_keys);
        let (view, cx) = app.add_window_view(Editor::new);
        cx.simulate_resize(size(px(viewport_width), px(620.)));
        cx.update_window_entity(&view, |editor, window, cx| {
            window.activate_window();
            editor.load(source.to_owned(), window, cx);
            editor.set_mode(Mode::Rich, window, cx);
            editor.focus(window, cx);
            assert_eq!(editor.rich_surface(), Some(RichSurface::Native));
        });
        cx.run_until_parked();
        draw(cx);
        (view, cx)
    }

    fn source(view: &Entity<Editor>, cx: &VisualTestContext) -> String {
        view.read_with(&cx.cx, |editor, app| editor.persistable_text(app))
    }

    #[test]
    fn native_table_click_edits_an_implicit_empty_cell_without_jumping_to_the_header() {
        let text = "Before\r\n\r\nhead1|head2\r\n-|-\r\n |testj |  \r\n | |  |  \r\n";
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, text, 690.);
        let target = view.read_with(&cx.cx, |editor, _| {
            let row = editor.table_cell_bounds(2, 1, 0).unwrap();
            let column = editor.table_cell_bounds(2, 0, 1).unwrap();
            point(column.center().x, row.center().y)
        });
        cx.simulate_click(target, Modifiers::default());
        draw(cx);
        view.read_with(&cx.cx, |editor, app| {
            let active = editor.active_table.as_ref().unwrap();
            assert_eq!((active.selected_row, active.selected_column), (1, 1));
            assert_eq!(editor.persistable_text(app), text);
            assert!(!editor.can_undo());
        });
        cx.update_window_entity(&view, |editor, window, cx| {
            editor.replace_text_in_range(None, "新|", window, cx);
        });
        draw(cx);
        let edited = text.replace(" |testj |  \r\n", " |testj | 新\\| |  \r\n");
        assert_eq!(source(&view, cx), edited);
        view.read_with(&cx.cx, |editor, _| {
            let active = editor.active_table.as_ref().unwrap();
            assert_eq!((active.selected_row, active.selected_column), (1, 1));
            assert_eq!(
                editor.doc.byte_of(editor.cursor),
                edited.find("新").unwrap() + "新\\|".len()
            );
        });
        cx.simulate_keystrokes("ctrl-z");
        assert_eq!(source(&view, cx), text);
        assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));
        cx.simulate_keystrokes("ctrl-shift-z");
        assert_eq!(source(&view, cx), edited);
    }

    #[test]
    fn native_table_implicit_cell_ime_owns_delimiters_for_cancel_and_undo() {
        let text = "a|b|c\n-|-|-\n|one|\n";
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, text, 650.);
        let target = view.read_with(&cx.cx, |editor, _| {
            editor.table_cell_bounds(0, 1, 2).unwrap().center()
        });
        cx.simulate_click(target, Modifiers::default());
        cx.update_window_entity(&view, |editor, window, cx| {
            let preedit = |editor: &mut Editor,
                           input,
                           window: &mut gpui::Window,
                           cx: &mut gpui::Context<Editor>| {
                editor.replace_and_mark_text_in_range(None, input, None, window, cx);
                let marked = editor.marked.clone().expect("preedit span");
                assert_eq!(&editor.doc.text()[marked], input);
                assert_eq!(editor.persistable_text(cx), text);
            };
            preedit(editor, "s", window, cx);
            preedit(editor, "shi", window, cx);
            assert!(editor.cancel_composition(window, cx));
            assert_eq!(editor.persistable_text(cx), text);
            assert!(!editor.can_undo());
        });
        draw(cx);
        // Missing cells share an insertion boundary. An explicit click can
        // always select the intended column again without touching the source.
        cx.simulate_click(target, Modifiers::default());
        cx.update_window_entity(&view, |editor, window, cx| {
            editor.replace_and_mark_text_in_range(None, "sh", None, window, cx);
            editor.replace_and_mark_text_in_range(None, "shi", None, window, cx);
            editor.replace_text_in_range(None, "世", window, cx);
            assert_eq!(editor.persistable_text(cx), "a|b|c\n-|-|-\n|one|  | 世 |\n");
        });
        cx.simulate_keystrokes("ctrl-z");
        assert_eq!(source(&view, cx), text);
    }

    #[test]
    fn native_table_tab_wraps_rows_and_appends_an_editable_row_at_eof() {
        let text = "> a|b\r\n> -|-\r\n> |one|";
        let added = "> a|b\r\n> -|-\r\n> |one|\r\n> | | |";
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, text, 600.);
        let cell = |row, column, cx: &VisualTestContext| {
            view.read_with(&cx.cx, |editor, _| {
                editor.table_cell_bounds(0, row, column).unwrap().center()
            })
        };
        let assert_active = |row, column, cx: &VisualTestContext| {
            view.read_with(&cx.cx, |editor, _| {
                let table = editor.active_table.as_ref().unwrap();
                assert_eq!((table.selected_row, table.selected_column), (row, column));
            });
        };
        cx.simulate_click(cell(0, 1, cx), Modifiers::default());
        cx.simulate_keystrokes("tab");
        assert_active(1, 0, cx);
        cx.simulate_keystrokes("shift-tab");
        assert_active(0, 1, cx);
        assert_eq!(source(&view, cx), text);

        draw(cx);
        cx.simulate_click(cell(1, 1, cx), Modifiers::default());
        cx.simulate_keystrokes("tab");
        draw(cx);
        assert_active(2, 0, cx);
        assert_eq!(source(&view, cx), added);
        cx.simulate_keystrokes("tab");
        assert_active(2, 1, cx);
        cx.simulate_input("z");
        assert_eq!(source(&view, cx), added.replace(" | | |", " | |z |"));
        cx.simulate_keystrokes("ctrl-z");
        assert_eq!(source(&view, cx), added);
        cx.simulate_keystrokes("ctrl-z");
        assert_eq!(source(&view, cx), text);
        assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));
        cx.simulate_keystrokes("ctrl-shift-z");
        assert_eq!(source(&view, cx), added);
    }

    #[cfg(debug_assertions)]
    #[derive(Clone, Copy)]
    enum MenuScroll {
        Parent,
        Submenu,
    }

    #[cfg(debug_assertions)]
    fn menu_item_bounds(
        view: &Entity<Editor>,
        cx: &mut VisualTestContext,
        target: MenuScroll,
        selector: &'static str,
        item: usize,
    ) -> Bounds<Pixels> {
        let scroll_bounds = |editor: &Editor| match target {
            MenuScroll::Parent => editor.table_menu_scroll.bounds(),
            MenuScroll::Submenu => editor.submenu_scroll.bounds(),
        };
        if let Some(bounds) = cx.debug_bounds(selector)
            && view.read_with(&cx.cx, |editor, _| {
                scroll_bounds(editor).contains(&bounds.center())
            })
        {
            return bounds;
        }
        cx.update_window_entity(view, |editor, _, cx| {
            match target {
                MenuScroll::Parent => editor.table_menu_scroll.scroll_to_item(item),
                MenuScroll::Submenu => editor.submenu_scroll.scroll_to_item(item),
            }
            cx.notify();
        });
        draw(cx);
        let bounds = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} is not painted inside its menu panel"));
        assert!(
            view.read_with(&cx.cx, |editor, _| scroll_bounds(editor)
                .contains(&bounds.center())),
            "visible menu item {selector}"
        );
        bounds
    }

    #[cfg(debug_assertions)]
    fn select_style(
        view: &Entity<Editor>,
        cx: &mut VisualTestContext,
        header: usize,
        style_index: usize,
    ) {
        let point = view.read_with(&cx.cx, |editor, _| {
            editor.table_cell_bounds(header, 0, 0).unwrap().center()
        });
        let mods = Modifiers::default();
        cx.simulate_mouse_down(point, MouseButton::Right, mods);
        cx.simulate_mouse_up(point, MouseButton::Right, mods);
        draw(cx);
        view.read_with(&cx.cx, |editor, _| {
            assert!(editor.table_context_menu.unwrap().native_style.is_some());
        });
        let options = menu_item_bounds(
            view,
            cx,
            MenuScroll::Parent,
            "table-context-options-group",
            8,
        );
        cx.simulate_click(options.center(), mods);
        draw(cx);
        view.read_with(&cx.cx, |editor, _| {
            assert!(
                editor.table_context_menu.is_some(),
                "table options retained parent"
            );
            assert_eq!(
                editor.table_context_menu.unwrap().view,
                crate::editor::TableMenuView::Options
            );
        });
        let selector = match style_index {
            0 => "native-table-style-0",
            1 => "native-table-style-1",
            2 => "native-table-style-2",
            3 => "native-table-style-3",
            other => panic!("unexpected native table style {other}"),
        };
        let point = menu_item_bounds(view, cx, MenuScroll::Submenu, selector, 6 + style_index);
        cx.simulate_click(point.center(), mods);
        draw(cx);
    }

    fn apply_style(
        view: &Entity<Editor>,
        cx: &mut VisualTestContext,
        header: usize,
        style: TableStyle,
    ) {
        cx.update_window_entity(view, |editor, window, cx| {
            let target = editor
                .last_painted_tables
                .iter()
                .find(|table| table.target.header == header)
                .unwrap_or_else(|| panic!("header line {header} has a painted table"))
                .target;
            editor.apply_table_chrome(target, Change::Style(style), window, cx);
        });
    }

    fn grip(view: &Entity<Editor>, cx: &VisualTestContext, column: usize) -> Point<Pixels> {
        view.read_with(&cx.cx, |editor, _| {
            let (_, grip) = editor.last_painted_tables[0]
                .grips()
                .find(|(index, _)| *index == column)
                .expect("visible column divider");
            grip.center()
        })
    }

    #[test]
    fn native_table_chrome_paints_all_four_existing_styles() {
        for (name, style) in [
            ("grid", TableStyle::Grid),
            ("striped", TableStyle::Striped),
            ("header", TableStyle::Header),
            ("minimal", TableStyle::Minimal),
        ] {
            let text = format!(
                "Intro\n\n<!-- table:{name} cols=125,102 -->\n| A | B |\n|---|---|\n| first | row |\n| second | row |\n"
            );
            let mut app = TestAppContext::single();
            let (view, cx) = open(&mut app, &text, 640.);
            cx.update_window_entity(&view, |editor, window, _| {
                let table = &editor.last_painted_tables[0];
                assert_eq!(table.widths, [125., 102.]);
                assert_eq!(table.target.header, 3);
                let row0 = editor.table_cell_bounds(3, 0, 0).unwrap();
                let row2 = editor.table_cell_bounds(3, 2, 0).unwrap();
                let scale = window.scale_factor();
                let palette = DocumentPalette::for_window(window);
                let quads = window.painted_quads();
                let shaded = |bounds: Bounds<Pixels>| {
                    quads.iter().any(|quad| {
                        quad.background.as_solid() == Some(palette.table_header_bg)
                            && (quad.bounds.top().0 / scale - f32::from(bounds.top())).abs() < 1.
                            && quad.bounds.size.width.0 / scale > 220.
                    })
                };
                let rules = quads
                    .iter()
                    .filter(|quad| {
                        quad.background.as_solid() == Some(palette.quote_border)
                            && quad.bounds.top() >= (row0.top() - px(1.)).scale(scale)
                            && quad.bounds.bottom() <= (row2.bottom() + px(1.)).scale(scale)
                    })
                    .collect::<Vec<_>>();
                assert_eq!(shaded(row0), style == TableStyle::Header, "{name}");
                assert_eq!(shaded(row2), style == TableStyle::Striped, "{name}");
                assert_eq!(
                    rules
                        .iter()
                        .any(|rule| rule.bounds.size.width.0 < 2. * scale),
                    style == TableStyle::Grid,
                    "{name}"
                );
                if style != TableStyle::Grid {
                    assert_eq!(
                        rules.len(),
                        usize::from(style != TableStyle::Header),
                        "{name}"
                    );
                }
            });
            assert_eq!(source(&view, cx), text);
        }
    }

    #[test]
    fn native_table_chrome_style_edits_only_the_bound_marker_in_its_container() {
        let text = concat!(
            "Intro\r\n\r\n",
            "<!-- table:striped cols=93.5,112 note=first -->\r\n",
            "| A | B |\r\n|---|---|\r\n| a\\|b | first |\r\n\r\n",
            "> <!-- table:header cols=150,70 note=quote -->\r\n",
            "> | Q | B |\r\n> |---|---|\r\n> | x\\|y | second |\r\n\r\n",
            "<!-- keep this comment -->\r\n",
            "| C | D |\r\n|---|---|\r\n| u | v |\r\n"
        );
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, text, 700.);
        view.read_with(&cx.cx, |editor, _| {
            assert_eq!(editor.last_painted_tables.len(), 3);
            assert_eq!(editor.last_painted_tables[0].widths, [93.5, 112.]);
            assert_eq!(editor.last_painted_tables[1].widths, [150., 70.]);
        });
        // Release builds cannot resolve debug-only menu hitboxes. Apply the
        // same change the style item commits so marker rewriting and undo are
        // still exercised in every profile.
        apply_style(&view, cx, 8, TableStyle::Minimal);
        let changed = text.replacen("table:header", "table:minimal", 1);
        assert_eq!(source(&view, cx), changed);
        view.read_with(&cx.cx, |editor, _| {
            let table = editor
                .native_blocks
                .visual_for_line(&editor.blocks, 8)
                .unwrap();
            assert_eq!(table.table_metadata.style, TableStyle::Minimal);
            assert_eq!(
                table.table_metadata.widths.as_deref(),
                Some(&[150., 70.][..])
            );
        });
        cx.simulate_keystrokes("ctrl-z");
        assert_eq!(source(&view, cx), text);
        assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));
        cx.simulate_keystrokes("ctrl-shift-z");
        assert_eq!(source(&view, cx), changed);
        draw(cx);
        apply_style(&view, cx, 13, TableStyle::Striped);
        assert_eq!(
            source(&view, cx),
            changed.replacen("| C | D |", "<!-- table:striped -->\r\n| C | D |", 1)
        );
    }

    #[cfg(debug_assertions)]
    #[test]
    fn native_table_chrome_style_menu_applies_the_clicked_style() {
        let text = "Intro\n\n<!-- table:header cols=150,70 -->\n| A | B |\n|---|---|\n| x | y |\n";
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, text, 700.);
        select_style(&view, cx, 3, 3);
        assert_eq!(
            source(&view, cx),
            text.replacen("table:header", "table:minimal", 1)
        );
        view.read_with(&cx.cx, |editor, _| {
            let table = editor
                .native_blocks
                .visual_for_line(&editor.blocks, 3)
                .unwrap();
            assert_eq!(table.table_metadata.style, TableStyle::Minimal);
        });
    }

    #[test]
    fn native_table_chrome_drag_and_autofit_keep_widths_and_hits_in_sync() {
        let text = "Intro\r\n\r\n> <!-- table:header note=keep -->\r\n> | A | B |\r\n> |---|---|\r\n> | a\\|b | two |\r\n";
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, text, 640.);
        let (initial, revision) = view.read_with(&cx.cx, |editor, _| {
            (
                editor.last_painted_tables[0].widths.clone(),
                editor.source_revision(),
            )
        });
        let mods = Modifiers::default();
        let start = grip(&view, cx, 0);
        let end = start + point(px(42.), px(0.));
        cx.simulate_mouse_down(start, MouseButton::Left, mods);
        cx.simulate_mouse_move(end, Some(MouseButton::Left), mods);
        draw(cx);
        let next = (initial[0] + 42.).round();
        view.read_with(&cx.cx, |editor, app| {
            let first = editor.table_cell_bounds(3, 0, 0).unwrap();
            let second = editor.table_cell_bounds(3, 0, 1).unwrap();
            assert_eq!(first.size.width, px(next));
            assert_eq!(first.right(), second.left());
            assert_eq!(editor.source_revision(), revision);
            assert_eq!(editor.persistable_text(app), text);
            assert!(!editor.can_undo());
        });
        cx.simulate_mouse_up(end, MouseButton::Left, mods);
        draw(cx);
        let dragged = text.replacen(
            "note=keep",
            &format!("note=keep cols={next:.0},{:.0}", initial[1]),
            1,
        );
        assert_eq!(source(&view, cx), dragged);
        cx.simulate_keystrokes("ctrl-z");
        assert_eq!(source(&view, cx), text);
        assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));
        cx.simulate_keystrokes("ctrl-shift-z");
        assert_eq!(source(&view, cx), dragged);
        draw(cx);

        let point = grip(&view, cx, 0);
        cx.simulate_event(MouseDownEvent {
            button: MouseButton::Left,
            position: point,
            click_count: 2,
            ..Default::default()
        });
        cx.simulate_mouse_up(point, MouseButton::Left, mods);
        draw(cx);
        let width = view.read_with(&cx.cx, |editor, _| editor.last_painted_tables[0].widths[0]);
        assert!(width < next);
        assert_eq!(
            source(&view, cx),
            dragged.replacen(&format!("cols={next:.0},"), &format!("cols={width:.0},"), 1)
        );
        cx.simulate_keystrokes("ctrl-z");
        assert_eq!(source(&view, cx), dragged);
    }

    #[test]
    fn native_table_chrome_overflow_scrolls_and_tab_reaches_later_columns() {
        let text = format!(
            "Intro\n\n<!-- table:grid cols=125,150,140 -->\n| A | B | C |\n|---|---|---|\n{}",
            "| a\\|b | second | third |\n".repeat(36)
        );
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, &text, 324.);
        let first = view.read_with(&cx.cx, |editor, _| {
            assert_eq!(editor.last_painted_tables[0].widths, [125., 150., 140.]);
            assert!(editor.table_cell_bounds(3, 0, 2).is_none());
            assert!(editor.last_table_cells.len() < 36 * 3);
            editor.table_cell_bounds(3, 0, 0).unwrap().center()
        });
        cx.simulate_click(first, Modifiers::default());
        draw(cx);
        view.read_with(&cx.cx, |editor, _| {
            assert_eq!(
                editor.active_table.as_ref().unwrap().selected_column,
                0,
                "mouse seats the first cell"
            );
        });
        cx.simulate_keystrokes("tab");
        view.read_with(&cx.cx, |editor, _| {
            assert_eq!(
                editor.active_table.as_ref().unwrap().selected_column,
                1,
                "first Tab reaches B"
            );
        });
        draw(cx);
        assert_eq!(
            view.read_with(&cx.cx, |editor, _| editor
                .active_table
                .as_ref()
                .unwrap()
                .selected_column),
            1,
            "B remains active after horizontal relayout"
        );
        cx.simulate_keystrokes("tab");
        draw(cx);
        let last = view.read_with(&cx.cx, |editor, app| {
            let sel = editor.selection_range(app);
            assert_eq!(sel.start, text.find(" C ").unwrap() + 2);
            let table = &editor.last_painted_tables[0];
            assert!(table.scroll > 0.);
            let cell = editor.table_cell_bounds(3, 0, 2).unwrap();
            assert!(cell.right() <= table.bounds.right());
            cell.center()
        });
        cx.simulate_event(ScrollEvent {
            position: last,
            delta: ScrollDelta::Pixels(point(px(400.), px(0.))),
            modifiers: Modifiers::default(),
            touch_phase: TouchPhase::Moved,
            source: ScrollSource::Pointer,
        });
        draw(cx);
        assert_eq!(
            view.read_with(&cx.cx, |editor, _| editor.last_painted_tables[0].scroll),
            0.
        );
        let scroll_point = view.read_with(&cx.cx, |editor, _| {
            editor.last_painted_tables[0].bounds.center()
        });
        cx.simulate_event(ScrollEvent {
            position: scroll_point,
            delta: ScrollDelta::Pixels(point(px(0.), -px(400.))),
            modifiers: Modifiers {
                shift: true,
                ..Default::default()
            },
            touch_phase: TouchPhase::Moved,
            source: ScrollSource::Pointer,
        });
        draw(cx);
        view.read_with(&cx.cx, |editor, _| {
            assert!(editor.last_painted_tables[0].scroll > 0.);
            assert!(editor.table_cell_bounds(3, 0, 2).is_some());
        });
        assert_eq!(source(&view, cx), text);
    }

    #[test]
    fn native_table_scrollbar_uses_a_strip_below_the_complete_grid() {
        use crate::editor::scrollbar::TableScrollbar;

        let text = "Intro\n\n<!-- table:grid cols=125,150,140 -->\n| A | B | C |\n|---|---|---|\n| first | row | end |\n| last | row | end |\n";
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, text, 324.);
        let last_cell = view.read_with(&cx.cx, |editor, _| {
            let table = &editor.last_painted_tables[0];
            let strip = table.scrollbar.expect("overflow owns a scrollbar strip");
            let cell = editor.table_cell_bounds(3, 2, 1).unwrap();
            assert_eq!(strip.top(), table.bounds.bottom());
            assert_eq!(cell.bottom(), table.bounds.bottom());
            assert!(table.grips().all(|(_, grip)| grip.bottom() <= strip.top()));
            let thumb = TableScrollbar::thumb_at(strip, 0., table.scroll_max()).unwrap();
            (cell.center(), strip, thumb)
        });
        cx.simulate_click(last_cell.0, Modifiers::default());
        draw(cx);
        let before = view.read_with(&cx.cx, |editor, app| {
            let active = editor.active_table.as_ref().unwrap();
            assert_eq!((active.selected_row, active.selected_column), (2, 1));
            let cell = editor.table_cell_bounds(3, 2, 1).unwrap();
            let strip = editor.last_painted_tables[0].scrollbar.unwrap();
            assert!(cell.bottom() <= strip.top());
            (
                editor.selection_range(app),
                editor.source_revision(),
                editor.persistable_text(app),
            )
        });

        let mods = Modifiers::default();
        cx.simulate_mouse_move(last_cell.2, None, mods);
        cx.simulate_mouse_down(last_cell.2, MouseButton::Left, mods);
        cx.simulate_mouse_move(
            last_cell.2 + point(px(30.), px(0.)),
            Some(MouseButton::Left),
            mods,
        );
        cx.simulate_mouse_up(
            last_cell.2 + point(px(30.), px(0.)),
            MouseButton::Left,
            mods,
        );
        draw(cx);
        view.read_with(&cx.cx, |editor, app| {
            let active = editor.active_table.as_ref().unwrap();
            assert_eq!((active.selected_row, active.selected_column), (2, 1));
            assert!(editor.last_painted_tables[0].scroll > 0.);
            let cell = editor.table_cell_bounds(3, 2, 1).unwrap();
            let strip = editor.last_painted_tables[0].scrollbar.unwrap();
            assert!(cell.bottom() <= strip.top());
            assert_eq!(
                (
                    editor.selection_range(app),
                    editor.source_revision(),
                    editor.persistable_text(app),
                ),
                before
            );
        });
        cx.simulate_event(ScrollEvent {
            position: last_cell.1.center(),
            delta: ScrollDelta::Pixels(point(px(500.), px(0.))),
            modifiers: Modifiers::default(),
            touch_phase: TouchPhase::Moved,
            source: ScrollSource::Pointer,
        });
        draw(cx);
        assert_eq!(
            view.read_with(&cx.cx, |editor, _| editor.last_painted_tables[0].scroll),
            0.
        );
        assert_eq!(source(&view, cx), text);
    }

    #[test]
    fn native_table_scrollbar_stays_below_the_grid_in_a_short_tall_table_pane() {
        let text = format!(
            "Intro\n\n<!-- table:grid cols=125,150,140 -->\n| A | B | C |\n|---|---|---|\n{}",
            "| first | row | end |\n".repeat(40)
        );
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, &text, 324.);
        cx.simulate_resize(size(px(324.), px(180.)));
        draw(cx);
        draw(cx);
        let (strip, first, visible_last, max) = view.read_with(&cx.cx, |editor, _| {
            let table = &editor.last_painted_tables[0];
            let strip = table.scrollbar.expect("tall overflow keeps its scrollbar");
            assert_eq!(strip.top(), table.bounds.bottom());
            assert!(editor.table_cell_bounds(3, 1, 0).is_some());
            assert!(editor.table_cell_bounds(3, 40, 0).is_none());
            let visible_last = editor
                .last_table_cells
                .iter()
                .max_by_key(|cell| cell.row)
                .expect("visible rows are hit-tested");
            assert!(visible_last.bounds.bottom() <= strip.top());
            (
                strip,
                editor.table_cell_bounds(3, 1, 0).unwrap().center(),
                visible_last.row,
                table.scroll_max(),
            )
        });
        assert!(max > 0.);
        assert!(visible_last < 40);
        cx.simulate_click(first, Modifiers::default());
        draw(cx);
        let before = view.read_with(&cx.cx, |editor, app| {
            let active = editor.active_table.as_ref().unwrap();
            (
                active.selected_row,
                active.selected_column,
                editor.selection_range(app),
                editor.source_revision(),
            )
        });
        let track_click = point(strip.right() - px(20.), strip.center().y);
        cx.simulate_mouse_move(track_click, None, Modifiers::default());
        cx.simulate_click(track_click, Modifiers::default());
        draw(cx);
        view.read_with(&cx.cx, |editor, app| {
            let active = editor.active_table.as_ref().unwrap();
            assert_eq!(
                (
                    active.selected_row,
                    active.selected_column,
                    editor.selection_range(app),
                    editor.source_revision(),
                ),
                before
            );
            assert!(editor.last_painted_tables[0].scroll > 0.);
        });
    }

    #[test]
    fn native_table_scrollbar_appears_and_disappears_without_an_empty_band() {
        let text = "<!-- table:grid cols=160,120 -->\n| A | B |\n|---|---|\n| one | two |\n| three | four |\n";
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, text, 640.);
        let fitting_height = view.read_with(&cx.cx, |editor, _| {
            let table = &editor.last_painted_tables[0];
            assert!(table.scrollbar.is_none());
            let row_height = editor.table_cell_bounds(1, 0, 0).unwrap().size.height;
            assert!((table.bounds.size.height - row_height * 3.).abs() < px(0.01));
            table.bounds.size.height
        });
        cx.simulate_resize(size(px(320.), px(620.)));
        draw(cx);
        draw(cx);
        view.read_with(&cx.cx, |editor, _| {
            let table = &editor.last_painted_tables[0];
            let strip = table
                .scrollbar
                .expect("shrinking exposes the horizontal bar");
            assert!(table.scroll_max() > 0.);
            assert_eq!(strip.top(), table.bounds.bottom());
            assert!(editor.table_cell_bounds(1, 0, 0).unwrap().bottom() <= strip.top());
        });
        cx.simulate_resize(size(px(640.), px(620.)));
        draw(cx);
        draw(cx);
        view.read_with(&cx.cx, |editor, _| {
            let table = &editor.last_painted_tables[0];
            assert!(table.scrollbar.is_none());
            assert!((table.bounds.size.height - fitting_height).abs() < px(0.01));
        });
    }

    #[test]
    fn native_table_chrome_malformed_widths_and_disabled_html_are_not_resize_targets() {
        let table = "| A | B |\n|---|---|\n| x | y |\n";
        let invalid = format!("Intro\n\n<!-- table:header cols=85,oops note=anchor -->\n{table}");
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, &invalid, 640.);
        view.read_with(&cx.cx, |editor, _| {
            assert!(!editor.last_painted_tables[0].can_resize)
        });
        #[cfg(debug_assertions)]
        {
            select_style(&view, cx, 3, 3);
            assert_eq!(
                source(&view, cx),
                invalid.replacen("table:header", "table:minimal", 1)
            );
        }
        #[cfg(not(debug_assertions))]
        assert_eq!(source(&view, cx), invalid);

        let disabled =
            format!("---\nrender_html: false\n---\n\n<!-- table:striped cols=85,90 -->\n{table}");
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, &disabled, 640.);
        view.read_with(&cx.cx, |editor, _| {
            let table = &editor.last_painted_tables[0];
            assert_ne!(table.widths, [85., 90.]);
            assert!(!table.can_resize);
            assert!(editor.last_rows.iter().any(|row| row.line == 4));
        });
        assert_eq!(source(&view, cx), disabled);
    }

    #[test]
    fn table_chrome_new_width_marker_keeps_quote_prefix_and_crlf() {
        let (range, text) = patch(
            None,
            "> | A | B |\r",
            10,
            Change::Width {
                column: 0,
                widths: &[125., 102.],
            },
        )
        .unwrap();
        assert_eq!(range, 10..10);
        assert_eq!(text, "> <!-- table:grid cols=125,102 -->\r\n");
    }

    #[test]
    fn table_chrome_sparse_width_edit_leaves_later_columns_automatic() {
        let line = "<!-- table:striped cols=93.5 note=keep -->";
        let widths = [93.5, 142., 120., 118.];
        let (range, replacement) = patch(
            Some((Marker::read(line).unwrap(), 0)),
            "| A | B | C | D |",
            line.len() + 1,
            Change::Width {
                column: 1,
                widths: &widths,
            },
        )
        .unwrap();
        let mut text = line.to_owned();
        text.replace_range(range, &replacement);
        assert_eq!(text, "<!-- table:striped cols=93.5,142 note=keep -->");
        assert!(
            patch(
                Some((
                    Marker::read("<!-- table:striped cols=oops note=keep -->").unwrap(),
                    0
                )),
                "| A | B | C | D |",
                0,
                Change::Width {
                    column: 1,
                    widths: &widths
                },
            )
            .is_none()
        );
    }

    #[test]
    fn native_table_chrome_does_not_take_a_cell_input_method_session() {
        let text = "Intro\n\n<!-- table:header cols=90,100 -->\n| A | B |\n|---|---|\n| x | y |\n";
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, text, 600.);
        let cell = view.read_with(&cx.cx, |editor, _| {
            editor.table_cell_bounds(3, 1, 0).unwrap()
        });
        cx.simulate_click(cell.center(), Modifiers::default());
        cx.simulate_keystrokes("end");
        cx.update_window_entity(&view, |editor, window, cx| {
            EntityInputHandler::replace_and_mark_text_in_range(
                editor,
                None,
                "ni",
                Some(2..2),
                window,
                cx,
            );
        });
        draw(cx);
        view.read_with(&cx.cx, |editor, app| {
            assert!(editor.is_composing(app));
            assert!(!editor.last_painted_tables[0].can_resize);
            assert_eq!(editor.text(app), text.replace("| x |", "| xni |"));
            assert_eq!(editor.persistable_text(app), text);
        });
        cx.simulate_keystrokes("escape");
        draw(cx);
        view.read_with(&cx.cx, |editor, app| {
            assert!(!editor.is_composing(app));
            assert!(editor.last_painted_tables[0].can_resize);
            assert_eq!(editor.persistable_text(app), text);
            assert!(!editor.can_undo());
        });
    }

    #[cfg(debug_assertions)]
    fn native_table_menu_click(
        view: &Entity<Editor>,
        cx: &mut VisualTestContext,
        header: usize,
        row: usize,
        column: usize,
        selector: &'static str,
    ) {
        draw(cx);
        let point = view.read_with(&cx.cx, |editor, _| {
            editor
                .table_cell_bounds(header, row, column)
                .unwrap()
                .center()
        });
        let mods = Modifiers::default();
        cx.simulate_mouse_down(point, MouseButton::Right, mods);
        cx.simulate_mouse_up(point, MouseButton::Right, mods);
        draw(cx);
        let (group, item) = match selector {
            "table-context-insert-row-above" => (Some("table-context-row-group"), 1),
            "table-context-duplicate-row" => (Some("table-context-row-group"), 2),
            "table-context-insert-column-left" => (Some("table-context-column-group"), 1),
            "table-context-copy-markdown" => (Some("table-context-options-group"), 4),
            "table-context-delete-table" => (None, 10),
            other => panic!("unknown table menu action {other}"),
        };
        view.read_with(&cx.cx, |editor, _| {
            assert_eq!(
                editor
                    .table_context_menu
                    .unwrap()
                    .native_target
                    .unwrap()
                    .header,
                header
            );
        });
        if let Some(group) = group {
            let group_item = match group {
                "table-context-row-group" => 5,
                "table-context-column-group" => 6,
                "table-context-options-group" => 8,
                other => panic!("unexpected group {other}"),
            };
            let group_bounds = menu_item_bounds(view, cx, MenuScroll::Parent, group, group_item);
            cx.simulate_click(group_bounds.center(), mods);
            cx.run_until_parked();
            draw(cx);
            let expected = match selector {
                "table-context-insert-row-above" | "table-context-duplicate-row" => {
                    crate::editor::TableMenuView::Rows
                }
                "table-context-insert-column-left" => crate::editor::TableMenuView::Columns,
                "table-context-copy-markdown" => crate::editor::TableMenuView::Options,
                other => panic!("unexpected grouped action {other}"),
            };
            view.read_with(&cx.cx, |editor, _| {
                assert_eq!(editor.table_context_menu.unwrap().view, expected);
            });
            assert!(cx.debug_bounds("table-context-menu").is_some());
            assert!(cx.debug_bounds("table-context-submenu").is_some());
        }
        let point = menu_item_bounds(
            view,
            cx,
            if group.is_some() {
                MenuScroll::Submenu
            } else {
                MenuScroll::Parent
            },
            selector,
            item,
        )
        .center();
        view.read_with(&cx.cx, |editor, _| {
            let scroll = if group.is_some() {
                &editor.submenu_scroll
            } else {
                &editor.table_menu_scroll
            };
            assert!(
                scroll.bounds().contains(&point),
                "visible menu item {selector}"
            );
        });
        cx.simulate_click(point, mods);
        draw(cx);
        view.read_with(&cx.cx, |editor, _| {
            assert!(editor.table_context_menu.is_none())
        });
    }

    #[test]
    #[cfg(debug_assertions)]
    fn native_table_menu_edits_the_clicked_header_row_and_column() {
        let original = concat!(
            "Start\r\n\r\n",
            "<!-- table:striped cols=82,97 note=keep -->\r\n",
            "| A | B |\r\n|:---|---:|\r\n| a\\|b | 二 |\r\n",
            "\r\n<!-- table:minimal cols=75 -->\r\n",
            "| X | Y |\r\n|---|---|\r\n| x | y |\r\n\r\nTail",
        );
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, original, 580.);
        let cases = [
            (
                0,
                1,
                "table-context-insert-row-above",
                original.replacen("|:---|---:|\r\n", "|:---|---:|\r\n|  |  |\r\n", 1),
            ),
            (
                0,
                1,
                "table-context-duplicate-row",
                original.replacen("|:---|---:|\r\n", "|:---|---:|\r\n| A | B |\r\n", 1),
            ),
            (
                1,
                0,
                "table-context-duplicate-row",
                original.replacen(
                    "| a\\|b | 二 |\r\n",
                    "| a\\|b | 二 |\r\n| a\\|b | 二 |\r\n",
                    1,
                ),
            ),
            (
                1,
                1,
                "table-context-insert-column-left",
                original.replacen(
                    "| A | B |\r\n|:---|---:|\r\n| a\\|b | 二 |",
                    "| A |  | B |\r\n|:---| --- |---:|\r\n| a\\|b |  | 二 |",
                    1,
                ),
            ),
        ];
        for (row, column, selector, expected) in cases {
            native_table_menu_click(&view, cx, 3, row, column, selector);
            assert_eq!(source(&view, cx), expected);
            if selector == "table-context-insert-column-left" {
                view.read_with(&cx.cx, |editor, _| {
                    let table = editor
                        .last_painted_tables
                        .iter()
                        .find(|table| table.target.header == 3)
                        .unwrap();
                    assert_eq!(table.widths.len(), 3);
                    assert_eq!(&table.widths[..2], [82., 97.]);
                });
            }
            cx.simulate_keystrokes("ctrl-z");
            assert_eq!(source(&view, cx), original);
            assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));
            cx.simulate_keystrokes("ctrl-shift-z");
            assert_eq!(source(&view, cx), expected);
            cx.simulate_keystrokes("ctrl-z");
        }
    }

    #[test]
    #[cfg(debug_assertions)]
    fn native_table_menu_copies_and_deletes_only_the_bound_table_in_a_short_window() {
        let target = concat!(
            "> <!-- table:striped cols=83 note=keep -->\r\n",
            "> | A | B |\r\n> |---|---|\r\n> | a\\|b | 二 |",
        );
        let before = "<!-- separate comment -->\r\n\r\n";
        let after = "\r\n| X | Y |\r\n|---|---|\r\n| x | y |\r\n";
        let original = format!("{before}{target}\r\n{after}");
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, &original, 320.);
        cx.simulate_resize(size(px(320.), px(195.)));
        let revision = view.read_with(&cx.cx, |editor, _| editor.revision);
        native_table_menu_click(&view, cx, 3, 0, 0, "table-context-copy-markdown");
        assert_eq!(
            cx.read_from_clipboard().unwrap().text().as_deref(),
            Some(target)
        );
        view.read_with(&cx.cx, |editor, app| {
            assert_eq!(editor.persistable_text(app), original);
            assert_eq!(editor.revision, revision);
            assert!(!editor.can_undo());
        });

        native_table_menu_click(&view, cx, 3, 0, 0, "table-context-delete-table");
        let expected = format!("{before}{after}");
        assert_eq!(source(&view, cx), expected);
        cx.simulate_keystrokes("ctrl-z");
        assert_eq!(source(&view, cx), original);
        assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));
        cx.simulate_keystrokes("ctrl-shift-z");
        assert_eq!(source(&view, cx), expected);
    }

    #[test]
    #[cfg(debug_assertions)]
    fn native_table_menu_copy_and_delete_stop_before_an_adjacent_pipe_heading() {
        let table = "| A | B |\n|---|---|\n| one | two |";
        let original = format!("{table}\n# Keep | this heading\n");
        let remaining = "# Keep | this heading\n";
        let mut app = TestAppContext::single();
        let (view, cx) = open(&mut app, &original, 640.);
        let revision = view.read_with(&cx.cx, |editor, _| editor.revision);
        native_table_menu_click(&view, cx, 0, 0, 0, "table-context-copy-markdown");
        assert_eq!(
            cx.read_from_clipboard().unwrap().text().as_deref(),
            Some(table)
        );
        view.read_with(&cx.cx, |editor, app| {
            assert_eq!(editor.persistable_text(app), original);
            assert_eq!(editor.revision, revision);
            assert!(!editor.can_undo());
        });

        native_table_menu_click(&view, cx, 0, 0, 0, "table-context-delete-table");
        assert_eq!(source(&view, cx), remaining);
        cx.simulate_keystrokes("ctrl-z");
        assert_eq!(source(&view, cx), original);
        assert!(!view.read_with(&cx.cx, |editor, _| editor.can_undo()));
        cx.simulate_keystrokes("ctrl-shift-z");
        assert_eq!(source(&view, cx), remaining);
    }

    #[test]
    fn source_atx_heading_with_a_pipe_opens_the_format_menu_instead_of_table_actions() {
        let source = "| A | B |\n|---|---|\n| one | two |\n# Keep | this heading\n";
        let mut app = TestAppContext::single();
        app.update(crate::editor::bind_keys);
        let (view, cx) = app.add_window_view(Editor::new);
        cx.simulate_resize(size(px(640.), px(440.)));
        cx.update_window_entity(&view, |editor, window, cx| {
            window.activate_window();
            editor.load(source.to_owned(), window, cx);
            editor.set_mode(Mode::Source, window, cx);
        });
        draw(cx);
        let position = view.read_with(&cx.cx, |editor, _| {
            let row = editor.last_rows.iter().find(|row| row.line == 3).unwrap();
            let bounds = editor.last_text_bounds.unwrap();
            let (left, _) = editor.content_metrics(bounds);
            let caret = row.caret_position(3);
            point(
                px(left + row.inset) + caret.x,
                bounds.top()
                    + px(crate::editor::PAD_Y + row.text_top + row.text_height / 2.)
                    + caret.y,
            )
        });
        cx.simulate_mouse_down(position, MouseButton::Right, Default::default());
        cx.simulate_mouse_up(position, MouseButton::Right, Default::default());
        draw(cx);
        view.read_with(&cx.cx, |editor, _| {
            assert!(editor.table_context_menu.is_none());
            assert!(editor.format_context_menu.is_some());
        });
        #[cfg(debug_assertions)]
        {
            assert!(cx.debug_bounds("table-context-row-group").is_none());
            assert!(cx.debug_bounds("table-context-column-group").is_none());
        }
    }

    #[test]
    #[cfg(debug_assertions)]
    fn native_table_menu_keeps_html_opt_out_and_other_comments_literal() {
        for prefix in [
            "---\r\nrender_html: false\r\n---\r\n\r\n<!-- table:grid cols=83 -->\r\n",
            "<!-- table:future cols=83 -->\r\n",
        ] {
            let target = "| A | B |\r\n|---|---|\r\n| x | y |";
            let original = format!("{prefix}{target}");
            let mut app = TestAppContext::single();
            let (view, cx) = open(&mut app, &original, 550.);
            let header = prefix.lines().count();
            native_table_menu_click(&view, cx, header, 0, 0, "table-context-copy-markdown");
            assert_eq!(
                cx.read_from_clipboard().unwrap().text().as_deref(),
                Some(target)
            );
            native_table_menu_click(&view, cx, header, 0, 0, "table-context-delete-table");
            assert_eq!(source(&view, cx), prefix);
            cx.simulate_keystrokes("ctrl-z");
            assert_eq!(source(&view, cx), original);
        }
    }
}
