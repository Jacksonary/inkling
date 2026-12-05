//! An isolated, fixed row height experiment, not the production document view.
use std::{collections::BTreeMap, ffi::OsString, fs, io, ops::Range, path::PathBuf, time::Instant};

use gpui::{
    App, Bounds, Context, Entity, EntityInputHandler, Focusable, ScrollHandle, ScrollStrategy,
    UniformListScrollHandle, Window, WindowBounds, WindowOptions, div, prelude::*, px, rgb, size,
    uniform_list,
};
use zorite_editor::EditorState;

const ROW_H: f32 = 32.;

struct Table {
    text: String,
    rows: Vec<Range<usize>>,
    heading: String,
    edits: BTreeMap<usize, String>,
    undo: Vec<(usize, Option<String>)>,
}

fn cells(line: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    let mut escaped = false;
    let pipes = line.bytes().enumerate().filter_map(move |(pos, byte)| {
        let pipe = byte == b'|' && !escaped;
        escaped = byte == b'\\' && !escaped;
        pipe.then_some(pos)
    });
    let mut start = None;
    pipes.filter_map(move |pipe| {
        let prev = start.replace(pipe)?;
        let raw = &line[prev + 1..pipe];
        let lead = raw.len() - raw.trim_ascii_start().len();
        let from = prev + 1 + lead;
        Some(from..from + raw.trim_ascii().len())
    })
}

fn is_separator(line: &str) -> bool {
    let mut runs = cells(line).peekable();
    runs.peek().is_some()
        && runs.all(|range| {
            let cell = line[range].trim_matches(':');
            cell.len() >= 3 && cell.bytes().all(|b| b == b'-')
        })
}

impl Table {
    fn parse(text: String) -> io::Result<Self> {
        let mut ranges = Vec::new();
        let mut offset = 0;
        let mut pending: Option<Range<usize>> = None;
        for raw in text.split_inclusive('\n') {
            let line = raw.trim_end_matches(['\r', '\n']);
            let range = offset..offset + line.len();
            offset += raw.len();
            let is_row = line.starts_with('|') && line.trim_ascii_end().ends_with('|');
            if !ranges.is_empty() {
                if !is_row {
                    break;
                }
                ranges.push(range);
            } else if is_row && is_separator(line) {
                if let Some(header) = pending.take() {
                    ranges.push(header);
                }
            } else {
                pending = is_row.then_some(range);
            }
        }
        if ranges.len() < 2 {
            return Err(io::Error::other("需要一个带表头和数据行的 Markdown 表格"));
        }
        let heading = text[..ranges[0].start]
            .trim_start_matches('\u{feff}')
            .lines()
            .next()
            .unwrap_or("")
            .trim_start_matches('#')
            .trim()
            .to_owned();
        Ok(Self {
            text,
            rows: ranges,
            heading,
            edits: BTreeMap::new(),
            undo: Vec::new(),
        })
    }

    fn line(&self, row: usize) -> &str {
        self.edits
            .get(&row)
            .map(String::as_str)
            .unwrap_or_else(|| &self.text[self.rows[row].clone()])
    }

    fn cell(&self, row: usize, col: usize) -> Option<&str> {
        let line = self.line(row);
        cells(line).nth(col).map(|span| &line[span])
    }

    fn change(&mut self, row: usize, col: usize, text: &str) {
        let line = self.line(row);
        let Some(span) = cells(line).nth(col) else {
            return;
        };
        if line[span.clone()] == *text || text.contains(['\n', '\r']) || text.ends_with('\\') {
            return;
        }
        if cells(&format!("|{text}|")).count() != 1 {
            return;
        }
        let changed = format!("{}{}{}", &line[..span.start], text, &line[span.end..]);
        let previous = self.edits.insert(row, changed);
        self.undo.push((row, previous));
    }

    fn undo(&mut self) {
        if let Some((row, previous)) = self.undo.pop() {
            if let Some(previous) = previous {
                self.edits.insert(row, previous);
            } else {
                self.edits.remove(&row);
            }
        }
    }

    fn source(&self) -> String {
        let mut result = String::with_capacity(self.text.len());
        let mut offset = 0;
        for (row, patch) in &self.edits {
            let range = &self.rows[*row];
            result.push_str(&self.text[offset..range.start]);
            result.push_str(patch);
            offset = range.end;
        }
        result.push_str(&self.text[offset..]);
        result
    }
}

struct Grid {
    table: Table,
    active: Option<(usize, usize)>,
    cell_editor: Entity<EditorState>,
    source_editor: Entity<EditorState>,
    list: UniformListScrollHandle,
    raw_scroll: ScrollHandle,
    source: bool,
    loaded_source: String,
    visible_end: usize,
    output: Option<PathBuf>,
    status: String,
}

impl Grid {
    fn select(&mut self, row: usize, col: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.commit(cx);
        let Some(text) = self.table.cell(row, col).map(str::to_owned) else {
            return;
        };
        self.active = Some((row, col));
        self.cell_editor.update(cx, |editor, cx| {
            let end = text.len();
            editor.set_text(text, cx);
            editor.set_cursor(end, cx);
            editor.focus(window, cx);
        });
        cx.notify();
    }

    fn commit(&mut self, cx: &mut Context<Self>) {
        if let Some((row, col)) = self.active.take() {
            self.table
                .change(row, col, self.cell_editor.read(cx).text());
            cx.notify();
        }
    }

    fn toggle(&mut self, cx: &mut Context<Self>) {
        self.commit(cx);
        if self.source {
            let text = self.source_editor.read(cx).text();
            if text != self.loaded_source {
                match Table::parse(text.to_owned()) {
                    Ok(table) => self.table = table,
                    Err(err) => {
                        self.status = err.to_string();
                        cx.notify();
                        return;
                    }
                }
            }
        } else {
            self.loaded_source = self.table.source();
            self.source_editor.update(cx, |editor, cx| {
                editor.set_text(self.loaded_source.clone(), cx)
            });
        }
        self.source = !self.source;
        cx.notify();
    }

    fn save(&mut self, cx: &mut Context<Self>) -> io::Result<()> {
        use std::io::Write;
        self.commit(cx);
        if let Some(path) = &self.output {
            let text = if self.source {
                self.source_editor.read(cx).text().to_owned()
            } else {
                self.table.source()
            };
            fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(path)?
                .write_all(text.as_bytes())?;
            self.status = format!("已写入副本：{}", path.display());
        } else {
            self.status = "启动时传 --output 选择保存副本的位置".into();
        }
        cx.notify();
        Ok(())
    }

    fn row(&self, row: usize, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let striped = if row % 2 == 0 { 0xf1f5ef } else { 0xfaf9f6 };
        div()
            .id(row)
            .flex()
            .items_center()
            .h(px(ROW_H))
            .w_full()
            .bg(rgb(if row == 0 { 0xdfece4 } else { striped }))
            .children(cells(self.table.line(row)).enumerate().map(|(col, span)| {
                let active = self.active == Some((row, col));
                div()
                    .id(col)
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .px_2()
                    .border_r_1()
                    .border_color(rgb(0xd7e2d8))
                    .overflow_hidden()
                    .when(active, |d| d.child(self.cell_editor.clone()))
                    .when(!active, |d| {
                        d.child(
                            div()
                                .truncate()
                                .child(self.table.line(row)[span].to_owned()),
                        )
                        .cursor_pointer()
                        .on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.select(row, col, window, cx)
                            }),
                        )
                    })
            }))
    }
}

impl Render for Grid {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(0xfaf9f6))
            .text_size(px(17.))
            .text_color(rgb(0x29332f))
            .child(
                div()
                    .flex()
                    .items_center()
                    .h(px(48.))
                    .flex_none()
                    .px_4()
                    .gap_4()
                    .child("Inkling · GPUI long-table comparison")
                    .child(button(
                        "toggle",
                        if self.source {
                            "返回表格"
                        } else {
                            "切源码"
                        },
                        cx.listener(|this, _, _, cx| this.toggle(cx)),
                    ))
                    .child(button(
                        "commit",
                        "提交单元格",
                        cx.listener(|this, _, _, cx| this.commit(cx)),
                    ))
                    .child(button(
                        "undo",
                        "撤销",
                        cx.listener(|this, _, _, cx| {
                            this.active = None;
                            this.table.undo();
                            cx.notify();
                        }),
                    ))
                    .child(button(
                        "save",
                        "保存副本",
                        cx.listener(|this, _, _, cx| {
                            if let Err(err) = this.save(cx) {
                                this.status = err.to_string();
                                cx.notify();
                            }
                        }),
                    )),
            )
            .child(
                div()
                    .id("grid-content")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .max_w(px(780.))
                    .mx_auto()
                    .overflow_hidden()
                    .child(if self.source {
                        div()
                            .id("raw")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.raw_scroll)
                            .child(self.source_editor.clone())
                            .into_any_element()
                    } else {
                        div()
                            .size_full()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .flex_none()
                                    .h(px(32.))
                                    .px_2()
                                    .child(self.table.heading.clone()),
                            )
                            .child(
                                div().flex_1().min_h_0().overflow_hidden().child(
                                    uniform_list(
                                        "table",
                                        self.table.rows.len(),
                                        cx.processor(|this, range: Range<usize>, _, cx| {
                                            this.visible_end = this.visible_end.max(range.end);
                                            range.map(|row| this.row(row, cx)).collect()
                                        }),
                                    )
                                    .size_full()
                                    .track_scroll(&self.list),
                                ),
                            )
                            .into_any_element()
                    }),
            )
            .child(
                div()
                    .h(px(32.))
                    .flex_none()
                    .px_4()
                    .text_size(px(12.))
                    .child(self.status.clone()),
            )
    }
}

fn button(
    id: &'static str,
    text: &'static str,
    f: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .cursor_pointer()
        .text_size(px(14.))
        .px_2()
        .bg(rgb(0xe3ede7))
        .child(text)
        .on_click(f)
}

pub fn run(started: Instant, mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let path = args.next().map(PathBuf::from).ok_or_else(|| {
        io::Error::other("用法：--table-bench FILE [--keep-open] [--exercise] [--output PATH]")
    })?;
    let mut keep_open = false;
    let mut exercise = false;
    let mut output = None;
    while let Some(arg) = args.next() {
        if arg == "--keep-open" {
            keep_open = true;
        }
        if arg == "--exercise" {
            exercise = true;
        }
        if arg == "--output" {
            output = args.next().map(PathBuf::from);
        }
    }
    let table = Table::parse(fs::read_to_string(path)?)?;
    let preparation_ms = started.elapsed().as_secs_f64() * 1000.;
    gpui_platform::application().run(move |cx: &mut App| {
        zorite_editor::bind_keys(cx);
        let bounds = Bounds::centered(None, size(px(950.), px(680.)), cx);
        let handle = cx.open_window(WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() }, move |window, cx| {
            window.set_window_title("Inkling · GPUI long-table comparison");
            cx.new(|cx| Grid { table,
                active: None,
                cell_editor: cx.new(|cx| EditorState::new(window, cx)),
                source_editor: cx.new(|cx| EditorState::new(window, cx)),
                list: UniformListScrollHandle::new(), raw_scroll: ScrollHandle::new(),
                source: false, loaded_source: String::new(), visible_end: 0, output, status: "点单元格开始改，点提交保存此次改动".into(),
            })
        }).expect("open grid window");
        cx.on_window_closed(|cx, _| { if cx.windows().is_empty() { cx.quit(); } }).detach();
        cx.activate(true);
        cx.defer(move |cx| {
            gpui::AnyWindowHandle::from(handle).update(cx, |view, window, cx| {
                let entity = view.downcast::<Grid>().ok().expect("grid root");
                window.draw(cx).clear(cx);
                let open_ms = started.elapsed().as_secs_f64() * 1000.;
                let stats = if exercise { run_probes(&entity, window, cx) } else { String::new() };
                println!("{{\"elapsed_ms\":{open_ms:.3},\"preparation_ms\":{preparation_ms:.3}{stats}}}");
                if !keep_open { cx.quit(); }
            }).expect("run grid probe");
        });
    });
    Ok(())
}

fn run_probes(entity: &Entity<Grid>, window: &mut Window, cx: &mut App) -> String {
    let rows = entity.read(cx).table.rows.len();
    let mut edits = Vec::new();
    let mut scrolls = Vec::new();
    entity.update(cx, |this, cx| this.select(1, 1, window, cx));
    window.draw(cx).clear(cx);
    for n in 0..16 {
        let t = Instant::now();
        entity.update(cx, |this, cx| {
            this.cell_editor.update(cx, |editor, cx| {
                let len = editor.text().len();
                editor.replace_range(len..len, if n == 0 { "中文试写" } else { "字" }, cx);
            });
            this.commit(cx);
            this.select(1, 1, window, cx);
        });
        window.draw(cx).clear(cx);
        edits.push(t.elapsed().as_secs_f64() * 1000.);
    }
    let marker = "中文试写".to_owned() + &"字".repeat(15);
    let expected = {
        let table = &entity.read(cx).table;
        let field = cells(&table.text[table.rows[1].clone()])
            .nth(1)
            .expect("second cell");
        let end = table.rows[1].start + field.end;
        format!("{}{marker}{}", &table.text[..end], &table.text[end..])
    };
    let switch_started = Instant::now();
    entity.update(cx, |this, cx| this.toggle(cx));
    let source_editor = entity.read(cx).source_editor.clone();
    source_editor.update(cx, |editor, cx| editor.focus(window, cx));
    window.draw(cx).clear(cx);
    let source_switch_ms = switch_started.elapsed().as_secs_f64() * 1000.;
    let source_exact = entity.read(cx).source_editor.read(cx).text() == expected;
    let focus = source_editor.read(cx).focus_handle(cx);
    focus.dispatch_action(&zorite_editor::SelectDocEnd, window, cx);
    let source_selection = source_editor.update(cx, |editor, cx| {
        editor
            .selected_text_range(false, window, cx)
            .is_some_and(|selection| selection.range == (0..expected.encode_utf16().count()))
    });
    entity.update(cx, |this, cx| this.save(cx).expect("write probe copy"));
    let saved_exact = entity
        .read(cx)
        .output
        .as_ref()
        .is_some_and(|path| fs::read_to_string(path).is_ok_and(|text| text == expected));
    entity.update(cx, |this, cx| {
        this.toggle(cx);
        for _ in 0..16 {
            this.table.undo();
        }
        cx.notify();
    });
    window.draw(cx).clear(cx);
    let undo_exact = entity.read(cx).table.source() == entity.read(cx).table.text;
    for n in 1..=12 {
        let t = Instant::now();
        entity
            .read(cx)
            .list
            .scroll_to_item_strict((rows - 1) * n / 12, ScrollStrategy::Top);
        window.refresh();
        window.draw(cx).clear(cx);
        scrolls.push(t.elapsed().as_secs_f64() * 1000.);
    }
    let moved = entity.read(cx).visible_end >= rows.saturating_sub(1);
    format!(
        ",\"edit_ms\":{edits:?},\"scroll_ms\":{scrolls:?},\"rows\":{rows},\"source_switch_ms\":{source_switch_ms:.3},\"source_exact\":{source_exact},\"source_selection\":{source_selection},\"saved_exact\":{saved_exact},\"undo_exact\":{undo_exact},\"moved\":{moved}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cell_update_preserves_escaped_pipes_crlf_bom_and_suffix() {
        let text = "\u{feff}# 标题\r\n\r\n| Row | 中文 |\r\n| --- | :---: |\r\n| 1 | 甲\\|乙  |\r\n\r\n[ref]: /链接  \r\n";
        let mut table = Table::parse(text.to_owned()).unwrap();
        assert_eq!(table.cell(1, 1), Some("甲\\|乙"));
        table.change(1, 1, "已改\\|中文");
        assert_eq!(table.source(), text.replace("甲\\|乙", "已改\\|中文"));
        table.undo();
        assert_eq!(table.source(), text);
    }

    #[test]
    fn invalid_cell_markdown_does_not_create_an_extra_column_or_row() {
        let text = "| A | B |\n| --- | --- |\n| 1 | 2 |\n";
        let mut table = Table::parse(text.to_owned()).unwrap();
        table.change(1, 1, "新增|列");
        table.change(1, 1, "换行\n断开");
        assert_eq!(table.source(), text);
    }
}
