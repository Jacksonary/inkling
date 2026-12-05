//! Dedicated sidebar search: async content hits plus filename matches.
//!
//! The browse tree remains owned by [`super::sidebar::SidebarState`]. This
//! module renders alongside it, with a separate input, generation and scroll
//! handle so opening Search never changes the tree's selection, folds or
//! scroll offset.

use super::{
    ui_accent, ui_border, ui_ink, ui_muted, ui_panel_hover, ui_selection, ui_shell, ui_tertiary,
};
use crate::workspace::{self, Entry, Match, SearchCancel};
use gpui::{
    AnyElement, Context, FontWeight, HighlightStyle, IntoElement, MouseButton, Role, SharedString,
    StyledText, Window, canvas, div, prelude::*, px, rgb,
};
use std::{
    collections::{BTreeMap, HashSet},
    ops::Range,
    path::{Path, PathBuf},
};

const SEARCH_DEBOUNCE_MS: u64 = 180;
const SEARCH_RESULT_LIMIT: usize = 240;
const SEARCH_ROW_HEIGHT: f32 = 27.;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SearchMatch {
    pub path: PathBuf,
    pub line: usize,
    pub preview: String,
    pub highlights: Vec<Range<usize>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SearchFileGroup {
    pub path: PathBuf,
    pub relative: PathBuf,
    pub name: String,
    pub location: String,
    pub matches: Vec<SearchMatch>,
    pub filename_match: bool,
}

impl SearchFileGroup {
    fn match_count(&self) -> usize {
        self.matches.len()
    }
}

#[derive(Default)]
pub(super) struct SidebarSearchState {
    generation: u64,
    cancel: Option<SearchCancel>,
    running: bool,
    cancelling: bool,
    settled: bool,
    cancelled: bool,
    truncated: bool,
    files_searched: usize,
    groups: Vec<SearchFileGroup>,
    collapsed: HashSet<PathBuf>,
    error: Option<SharedString>,
    selected: Option<(PathBuf, usize)>,
}

impl SidebarSearchState {
    pub(super) fn generation(&self) -> u64 {
        self.generation
    }

    pub(super) fn groups(&self) -> &[SearchFileGroup] {
        &self.groups
    }

    pub(super) fn running(&self) -> bool {
        self.running
    }

    pub(super) fn cancelling(&self) -> bool {
        self.cancelling
    }

    pub(super) fn settled(&self) -> bool {
        self.settled
    }

    pub(super) fn cancelled(&self) -> bool {
        self.cancelled
    }

    pub(super) fn truncated(&self) -> bool {
        self.truncated
    }

    pub(super) fn files_searched(&self) -> usize {
        self.files_searched
    }

    pub(super) fn error(&self) -> Option<&SharedString> {
        self.error.as_ref()
    }

    pub(super) fn is_group_expanded(&self, path: &Path) -> bool {
        !self.collapsed.contains(path)
    }

    pub(super) fn toggle_group(&mut self, path: &Path) {
        if !self.collapsed.remove(path) {
            self.collapsed.insert(path.to_path_buf());
        }
        self.ensure_selection_visible();
    }

    pub(super) fn selected(&self) -> Option<&(PathBuf, usize)> {
        self.selected.as_ref()
    }

    pub(super) fn select_hit(&mut self, path: PathBuf, line: usize) {
        self.selected = Some((path, line));
    }

    fn ensure_selection_visible(&mut self) {
        if let Some((path, line)) = self.selected.as_ref()
            && !self.groups.iter().any(|group| {
                group.path == *path
                    && self.is_group_expanded(&group.path)
                    && group.matches.iter().any(|hit| hit.line == *line)
            })
        {
            self.selected = None;
        }
    }

    fn visible_hits(&self) -> Vec<(PathBuf, usize)> {
        self.groups
            .iter()
            .filter(|group| self.is_group_expanded(&group.path))
            .flat_map(|group| {
                group
                    .matches
                    .iter()
                    .map(|hit| (group.path.clone(), hit.line))
            })
            .collect()
    }

    fn selected_row_index(&self) -> Option<usize> {
        let selected = self.selected.as_ref()?;
        let mut row = 0usize;
        for group in &self.groups {
            row += 1;
            if !self.is_group_expanded(&group.path) {
                continue;
            }
            for hit in &group.matches {
                if group.path == selected.0 && hit.line == selected.1 {
                    return Some(row);
                }
                row += 1;
            }
        }
        None
    }

    pub(super) fn move_selection(&mut self, delta: isize) {
        let hits = self.visible_hits();
        if hits.is_empty() {
            self.selected = None;
            return;
        }
        let current = self
            .selected
            .as_ref()
            .and_then(|selected| hits.iter().position(|candidate| candidate == selected));
        let next = match current {
            Some(index) => (index as isize + delta).rem_euclid(hits.len() as isize) as usize,
            None if delta < 0 => hits.len() - 1,
            None => 0,
        };
        self.selected = Some(hits[next].clone());
    }

    fn begin_search(&mut self, cancel: SearchCancel) {
        self.running = true;
        self.cancelling = false;
        self.settled = false;
        self.error = None;
        self.cancel = Some(cancel);
    }

    fn finish(
        &mut self,
        groups: Vec<SearchFileGroup>,
        files_searched: usize,
        truncated: bool,
        cancelled: bool,
    ) {
        self.groups = groups;
        self.files_searched = files_searched;
        self.truncated = truncated;
        self.cancelled = cancelled;
        self.running = false;
        self.cancelling = false;
        self.settled = true;
        self.cancel = None;
        self.ensure_selection_visible();
    }

    fn fail(&mut self, error: String) {
        self.groups.clear();
        self.running = false;
        self.cancelling = false;
        self.settled = true;
        self.error = Some(error.into());
        self.cancel = None;
        self.selected = None;
    }

    pub(super) fn request_cancel(&mut self) {
        if !self.running || self.cancelling {
            return;
        }
        let Some(cancel) = &self.cancel else {
            // The input is still inside its debounce window. Invalidate it so
            // the timer cannot start a worker after the user has cancelled.
            self.generation = self.generation.wrapping_add(1);
            self.running = false;
            self.settled = true;
            self.cancelled = true;
            self.groups.clear();
            self.selected = None;
            return;
        };
        cancel.cancel();
        self.cancelling = true;
    }

    pub(super) fn invalidate(&mut self) {
        self.cancel_worker();
        self.generation = self.generation.wrapping_add(1);
        self.running = false;
        self.cancelling = false;
        self.settled = false;
        self.cancelled = false;
        self.truncated = false;
        self.files_searched = 0;
        self.groups.clear();
        self.error = None;
        self.selected = None;
    }

    pub(super) fn clear(&mut self) {
        self.invalidate();
        self.settled = true;
    }

    fn cancel_worker(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
    }
}

fn has_literal_match(text: &str, query: &str) -> bool {
    let query = query.trim();
    !query.is_empty()
        && (text.contains(query) || text.to_lowercase().contains(&query.to_lowercase()))
}

/// Returns byte ranges in `text` for case-insensitive literal occurrences of
/// `query`. Lowercase characters can expand (for example, `İ`), so the search
/// walks lowercase units while retaining the original byte boundaries.
pub(super) fn literal_highlights(text: &str, query: &str) -> Vec<Range<usize>> {
    let query = query.trim();
    if query.is_empty() {
        return Vec::new();
    }
    let query_chars = query.to_lowercase().chars().collect::<Vec<_>>();
    if query_chars.is_empty() {
        return Vec::new();
    }
    let units = text
        .char_indices()
        .flat_map(|(byte, original)| {
            original
                .to_lowercase()
                .map(move |lower| (byte, original, lower))
        })
        .collect::<Vec<_>>();
    let mut starts = Vec::new();
    for start in 0..units.len() {
        if units[start].2 != query_chars[0] {
            continue;
        }
        if query_chars.iter().enumerate().all(|(offset, expected)| {
            units
                .get(start + offset)
                .is_some_and(|unit| unit.2 == *expected)
        }) {
            starts.push(start);
        }
    }
    starts.dedup();
    let mut ranges = Vec::<Range<usize>>::new();
    for start in starts {
        let last = start + query_chars.len() - 1;
        let range = units[start].0..units[last].0 + units[last].1.len_utf8();
        if ranges
            .last()
            .is_none_or(|previous| range.start >= previous.end)
        {
            ranges.push(range);
        }
    }
    ranges
}

fn display_relative(path: &Path) -> String {
    path.components()
        .filter_map(|component| match component {
            std::path::Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn relative_for(root: &Path, path: &Path) -> PathBuf {
    path.strip_prefix(root)
        .map(Path::to_path_buf)
        .unwrap_or_else(|_| path.to_path_buf())
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn group_results(
    root: &Path,
    entries: &[Entry],
    query: &str,
    content_matches: Vec<Match>,
) -> Vec<SearchFileGroup> {
    let query = query.trim();
    if query.is_empty() {
        return Vec::new();
    }
    #[derive(Default)]
    struct Builder {
        relative: PathBuf,
        filename_match: bool,
        matches: Vec<SearchMatch>,
    }
    let mut groups = BTreeMap::<PathBuf, Builder>::new();
    for entry in entries.iter().filter(|entry| !entry.is_dir) {
        let name = file_name(&entry.path);
        if has_literal_match(&name, query) {
            groups.entry(entry.path.clone()).or_default().relative = entry.relative.clone();
            groups.get_mut(&entry.path).unwrap().filename_match = true;
        }
    }
    for found in content_matches {
        let builder = groups.entry(found.path.clone()).or_default();
        if builder.relative.as_os_str().is_empty() {
            builder.relative = relative_for(root, &found.path);
        }
        builder.matches.push(SearchMatch {
            path: found.path,
            line: found.line,
            highlights: literal_highlights(&found.preview, query),
            preview: found.preview,
        });
    }
    groups
        .into_iter()
        .filter_map(|(path, mut builder)| {
            if builder.relative.as_os_str().is_empty() {
                builder.relative = relative_for(root, &path);
            }
            if !builder.filename_match && builder.matches.is_empty() {
                return None;
            }
            builder.matches.sort_by_key(|hit| hit.line);
            let parent = builder.relative.parent().unwrap_or(Path::new(""));
            let location = if parent.as_os_str().is_empty() {
                tr!("工作区根目录", "Workspace root").to_owned()
            } else {
                display_relative(parent)
            };
            Some(SearchFileGroup {
                name: file_name(&path),
                path,
                relative: builder.relative,
                location,
                filename_match: builder.filename_match,
                matches: builder.matches,
            })
        })
        .collect()
}

fn back_glyph() -> AnyElement {
    let color = rgb(ui_tertiary());
    canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            use zorite_editor::icon::{CORNER_14, STROKE_14, paint_round_polyline};
            paint_round_polyline(
                window,
                bounds,
                &[(10.7, 7.), (3.2, 7.)],
                STROKE_14,
                0.,
                false,
                color.into(),
            );
            paint_round_polyline(
                window,
                bounds,
                &[(6.1, 4.1), (3.2, 7.), (6.1, 9.9)],
                STROKE_14,
                CORNER_14,
                false,
                color.into(),
            );
        },
    )
    .w(px(14.))
    .h(px(14.))
    .into_any_element()
}

fn disclosure_glyph(expanded: bool) -> AnyElement {
    let color = rgb(ui_tertiary());
    canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            zorite_editor::icon::paint_filled_disclosure(window, bounds, expanded, color.into());
        },
    )
    .w(px(13.))
    .h(px(13.))
    .into_any_element()
}

fn close_glyph() -> AnyElement {
    let color = rgb(ui_tertiary());
    canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            zorite_editor::icon::paint_close(window, bounds, 1.2, color.into());
        },
    )
    .w(px(14.))
    .h(px(14.))
    .into_any_element()
}

fn highlighted_text(text: impl Into<SharedString>, ranges: &[Range<usize>]) -> StyledText {
    let text = text.into();
    let palette = ui_shell();
    let style = HighlightStyle {
        color: Some(rgb(palette.search_match_text).into()),
        background_color: Some(rgb(palette.search_match_bg).into()),
        font_weight: Some(FontWeight::SEMIBOLD),
        ..HighlightStyle::default()
    };
    let highlights = ranges
        .iter()
        .filter(|range| {
            range.start < range.end
                && text.is_char_boundary(range.start)
                && text.is_char_boundary(range.end)
        })
        .map(|range| (range.clone(), style))
        .collect::<Vec<_>>();
    let styled = StyledText::new(text);
    if highlights.is_empty() {
        styled
    } else {
        styled.with_highlights(highlights)
    }
}

impl super::Inkling {
    pub(super) fn sidebar_search_query_changed(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.sidebar.search_open() {
            return;
        }
        let query = self.sidebar_search_input.read(cx).content.trim().to_owned();
        self.sidebar_search.invalidate();
        if !query.is_empty() {
            self.sidebar_search.running = true;
        }
        let generation = self.sidebar_search.generation();
        cx.notify();
        if query.is_empty() || self.search_root().is_none() {
            self.sidebar_search.running = false;
            self.sidebar_search.settled = true;
            return;
        }
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(SEARCH_DEBOUNCE_MS))
                .await;
            let _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    let current_query =
                        this.sidebar_search_input.read(cx).content.trim().to_owned();
                    if this.sidebar.search_open()
                        && this.sidebar_search.generation() == generation
                        && current_query == query
                    {
                        this.start_sidebar_search(generation, query, window, cx);
                    }
                })
                .ok();
            });
        })
        .detach();
    }

    pub(super) fn submit_sidebar_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.sidebar.search_open() {
            return;
        }
        if let Some((path, line)) = self.sidebar_search.selected().cloned()
            && self.sidebar_search.settled()
            && !self.sidebar_search.running()
        {
            self.open_path(path, Some(line), window, cx);
            return;
        }
        let query = self.sidebar_search_input.read(cx).content.trim().to_owned();
        self.sidebar_search.invalidate();
        let generation = self.sidebar_search.generation();
        if query.is_empty() || self.search_root().is_none() {
            self.sidebar_search.running = false;
            self.sidebar_search.settled = true;
            cx.notify();
            return;
        }
        self.sidebar_search.running = true;
        cx.notify();
        self.start_sidebar_search(generation, query, window, cx);
    }

    pub(super) fn move_sidebar_search_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        if !self.sidebar.search_open() || self.sidebar_search.running() {
            return;
        }
        self.sidebar_search.move_selection(delta);
        if let Some(row) = self.sidebar_search.selected_row_index() {
            self.sidebar_search_scroll.scroll_to_item(row);
        }
        cx.notify();
    }

    fn search_root(&self) -> Option<PathBuf> {
        self.folder.clone().or_else(|| {
            self.active_tab()
                .and_then(|tab| tab.path())
                .and_then(Path::parent)
                .map(Path::to_path_buf)
        })
    }

    fn start_sidebar_search(
        &mut self,
        generation: u64,
        query: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if generation != self.sidebar_search.generation() || !self.sidebar.search_open() {
            return;
        }
        let Some(root) = self.search_root() else {
            self.sidebar_search.running = false;
            self.sidebar_search.settled = true;
            cx.notify();
            return;
        };
        let entries = self.entries.clone();
        let cancel = SearchCancel::new();
        self.sidebar_search.begin_search(cancel.clone());
        cx.notify();
        let search_root = root.clone();
        let search_query = query.clone();
        let search = cx.background_spawn(async move {
            workspace::search_cancellable(&search_root, &search_query, SEARCH_RESULT_LIMIT, &cancel)
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = search.await;
            let _ = cx.update(|_window, cx| {
                this.update(cx, |this, cx| {
                    if this.sidebar_search.generation() != generation || !this.sidebar.search_open()
                    {
                        return;
                    }
                    match result {
                        Ok(outcome) => {
                            let groups = group_results(&root, &entries, &query, outcome.matches);
                            this.sidebar_search.finish(
                                groups,
                                outcome.files_searched,
                                outcome.truncated,
                                outcome.cancelled,
                            );
                        }
                        Err(error) => this.sidebar_search.fail(trf!(
                            "搜索失败：{error}",
                            "Search failed: {error}",
                            error = error
                        )),
                    }
                    cx.notify();
                })
                .ok();
            });
        })
        .detach();
    }

    pub(super) fn cancel_sidebar_search(&mut self, cx: &mut Context<Self>) {
        self.sidebar_search.request_cancel();
        cx.notify();
    }

    pub(super) fn clear_sidebar_search_query(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sidebar_search.clear();
        self.sidebar_search_input.update(cx, |input, cx| {
            input.clear(cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    /// The Back button replaces the sidebar toggle. Only the input flexes so
    /// both buttons remain usable at the minimum sidebar width.
    pub(super) fn render_sidebar_search_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let has_query = !self.sidebar_search_input.read(cx).content.trim().is_empty();
        div()
            .id("sidebar-search-header-controls")
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .gap_1()
            .child(
                div()
                    .id("sidebar-search-back")
                    .role(Role::Button)
                    .aria_label(tr!("返回文件列表", "Back to files"))
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .size(px(24.))
                    .rounded(px(6.))
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(ui_panel_hover())))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.close_sidebar_search(window, cx);
                    }))
                    .child(back_glyph()),
            )
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .child(self.sidebar_search_input.clone()),
            )
            .when(has_query, |row| {
                row.child(
                    div()
                        .id("sidebar-search-clear")
                        .role(Role::Button)
                        .aria_label(tr!("清除搜索", "Clear search"))
                        .flex()
                        .flex_none()
                        .items_center()
                        .justify_center()
                        .size(px(24.))
                        .rounded(px(6.))
                        .cursor_pointer()
                        .hover(|style| style.bg(rgb(ui_panel_hover())))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.clear_sidebar_search_query(window, cx);
                        }))
                        .child(close_glyph()),
                )
            })
            .into_any_element()
    }

    pub(super) fn render_sidebar_search(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let query = self.sidebar_search_input.read(cx).content.trim().to_owned();
        let has_root = self.search_root().is_some();
        let groups = self.sidebar_search.groups();
        let selected = self.sidebar_search.selected().cloned();
        let mut rows: Vec<AnyElement> = Vec::new();

        for group in groups {
            let path = group.path.clone();
            let expanded = self.sidebar_search.is_group_expanded(&path);
            let count = group.match_count();
            let filename_match = group.filename_match;
            let filename_highlights = if filename_match {
                literal_highlights(&group.name, &query)
            } else {
                Vec::new()
            };
            let open_path = path.clone();
            let label = if filename_match && count == 0 {
                trf!(
                    "{path}，文件名匹配，按回车打开",
                    "{path}, file name match; press Enter to open",
                    path = group.relative.display()
                )
            } else if count == 0 {
                format!("{}", group.relative.display())
            } else {
                if count == 1 {
                    trf!(
                        "{path}，1 处正文匹配，{state}",
                        "{path}, 1 text match, {state}",
                        path = group.relative.display(),
                        state = if expanded {
                            tr!("已展开", "expanded")
                        } else {
                            tr!("已折叠", "collapsed")
                        },
                    )
                } else {
                    trf!(
                        "{path}，{count} 处正文匹配，{state}",
                        "{path}, {count} text matches, {state}",
                        path = group.relative.display(),
                        count = count,
                        state = if expanded {
                            tr!("已展开", "expanded")
                        } else {
                            tr!("已折叠", "collapsed")
                        },
                    )
                }
            };
            let toggle_path = path.clone();
            let header = div()
                .id(SharedString::from(format!(
                    "sidebar-search-file-{}",
                    group.relative.display()
                )))
                .role(Role::Button)
                .aria_label(SharedString::from(label))
                .aria_expanded(expanded)
                .flex()
                .items_center()
                .gap_1()
                .min_h(px(32.))
                .px_1()
                .py_1()
                .rounded(px(6.))
                .cursor_pointer()
                .hover(|style| style.bg(rgb(ui_panel_hover())))
                .on_click(cx.listener(move |this, _, window, cx| {
                    if count == 0 {
                        this.open_tree_selection(open_path.clone(), window, cx);
                    } else {
                        this.sidebar_search.toggle_group(&toggle_path);
                        cx.notify();
                    }
                }))
                .child(
                    div()
                        .flex_none()
                        .w(px(13.))
                        .when(count > 0, |slot| slot.child(disclosure_glyph(expanded))),
                )
                .child(super::sidebar::sidebar_glyph(
                    super::sidebar::SidebarRowKind::File,
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(ui_ink()))
                                .truncate()
                                .child(highlighted_text(group.name.clone(), &filename_highlights)),
                        )
                        .child(
                            div()
                                .text_size(px(10.))
                                .text_color(rgb(ui_muted()))
                                .truncate()
                                .child(group.location.clone()),
                        ),
                )
                .child(
                    div()
                        .flex_none()
                        .min_w(px(18.))
                        .h(px(16.))
                        .px_1()
                        .rounded(px(3.))
                        .text_size(px(9.5))
                        .text_color(rgb(if count > 0 { ui_accent() } else { ui_muted() }))
                        .bg(rgb(ui_panel_hover()))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(if count > 0 {
                            count.to_string()
                        } else {
                            tr!("文件名", "File name").to_owned()
                        }),
                );
            rows.push(header.into_any_element());

            if expanded {
                for hit in &group.matches {
                    let hit_path = hit.path.clone();
                    let line = hit.line;
                    let is_selected = selected.as_ref() == Some(&(hit.path.clone(), hit.line));
                    let preview = hit.preview.clone();
                    let highlights = hit.highlights.clone();
                    rows.push(
                        div()
                            .id(SharedString::from(format!(
                                "sidebar-search-hit-{}-{line}",
                                hit.path.display()
                            )))
                            .role(Role::Button)
                            .aria_label(SharedString::from(trf!(
                                "{path} 第 {line} 行：{preview}",
                                "{path}, line {line}: {preview}",
                                path = group.relative.display(),
                                line = line,
                                preview = hit.preview,
                            )))
                            .flex()
                            .items_center()
                            .gap_2()
                            .h(px(SEARCH_ROW_HEIGHT))
                            .pl(px(28.))
                            .pr_1()
                            .rounded(px(5.))
                            .cursor_pointer()
                            .text_size(px(10.5))
                            .text_color(rgb(ui_muted()))
                            .when(is_selected, |row| row.bg(rgb(ui_selection())))
                            .hover(|style| style.bg(rgb(ui_panel_hover())))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener({
                                    let path = hit_path.clone();
                                    move |this, _, _, cx| {
                                        this.sidebar_search.select_hit(path.clone(), line);
                                        cx.notify();
                                    }
                                }),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.sidebar_search.select_hit(hit_path.clone(), line);
                                this.open_path(hit_path.clone(), Some(line), window, cx);
                            }))
                            .child(
                                div()
                                    .flex_none()
                                    .w(px(31.))
                                    .text_right()
                                    .text_color(rgb(ui_accent()))
                                    .child(line.to_string()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .child(highlighted_text(preview, &highlights)),
                            )
                            .into_any_element(),
                    );
                }
            }
        }

        let empty = !has_root && !self.sidebar_search.running();
        let no_results = !query.is_empty()
            && has_root
            && !self.sidebar_search.running()
            && self.sidebar_search.settled()
            && !self.sidebar_search.cancelled()
            && self.sidebar_search.error().is_none()
            && rows.is_empty();
        let status = if self.sidebar_search.running() {
            if self.sidebar_search.cancelling() {
                Some(tr!("正在取消搜索…", "Cancelling search…").to_owned())
            } else {
                Some(tr!("正在搜索…", "Searching…").to_owned())
            }
        } else if self.sidebar_search.cancelled() {
            Some(
                tr!(
                    "搜索已取消，以下为已找到的结果",
                    "Search cancelled; showing the results found so far"
                )
                .to_owned(),
            )
        } else if self.sidebar_search.truncated() {
            Some({
                let count = self.sidebar_search.files_searched();
                if count == 1 {
                    trf!(
                        "已达到结果数量上限，仅显示部分结果；已检查 1 个文件",
                        "Search limit reached; showing partial results after checking 1 file",
                    )
                } else {
                    trf!(
                        "已达到结果数量上限，仅显示部分结果；已检查 {count} 个文件",
                        "Search limit reached; showing partial results after checking {count} files",
                        count = count,
                    )
                }
            })
        } else {
            None
        };

        div()
            .id("sidebar-search-surface")
            .debug_selector(|| "sidebar-search-surface".to_owned())
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .px_2()
            .pt_1()
            .when_some(status, |view, status| {
                view.child(
                    div()
                        .id("sidebar-search-status")
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap_1()
                        .min_h(px(22.))
                        .text_size(px(10.5))
                        .text_color(rgb(ui_muted()))
                        .child(
                            div()
                                .id("sidebar-search-status-text")
                                .role(Role::Status)
                                .child(status),
                        )
                        .when(
                            self.sidebar_search.running() && !self.sidebar_search.cancelling(),
                            |line| {
                                line.child(
                                    div()
                                        .id("sidebar-search-cancel")
                                        .role(Role::Button)
                                        .aria_label(tr!("取消搜索", "Cancel search"))
                                        .flex_none()
                                        .ml_auto()
                                        .px_1()
                                        .py_0p5()
                                        .rounded(px(3.))
                                        .cursor_pointer()
                                        .text_color(rgb(ui_accent()))
                                        .hover(|style| style.bg(rgb(ui_panel_hover())))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.cancel_sidebar_search(cx);
                                        }))
                                        .child(tr!("取消", "Cancel")),
                                )
                            },
                        ),
                )
            })
            .when_some(self.sidebar_search.error().cloned(), |view, error| {
                view.child(
                    div()
                        .id("sidebar-search-error")
                        .role(Role::Status)
                        .mb_1()
                        .px_1()
                        .py_1()
                        .rounded(px(4.))
                        .border_1()
                        .border_color(rgb(ui_border()))
                        .text_size(px(10.5))
                        .text_color(rgb(ui_muted()))
                        .child(error),
                )
            })
            .child(
                div()
                    .id("sidebar-search-results-scroll")
                    .role(Role::List)
                    .aria_label(tr!("文件与正文搜索结果", "File and text search results"))
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.sidebar_search_scroll)
                    .children(rows)
                    .when(empty, |list| {
                        list.child(
                            div()
                                .id("sidebar-search-no-folder")
                                .role(Role::Status)
                                .flex()
                                .flex_col()
                                .items_center()
                                .gap_2()
                                .py_8()
                                .text_size(px(11.))
                                .text_color(rgb(ui_muted()))
                                .child(tr!(
                                    "打开文件夹后可搜索文件名与正文",
                                    "Open a folder to search file names and text"
                                ))
                                .child(
                                    div()
                                        .id("sidebar-search-open-folder")
                                        .role(Role::Button)
                                        .aria_label(tr!("打开文件夹", "Open Folder"))
                                        .px_2()
                                        .py_1()
                                        .rounded(px(4.))
                                        .border_1()
                                        .border_color(rgb(ui_border()))
                                        .cursor_pointer()
                                        .text_color(rgb(ui_ink()))
                                        .hover(|style| style.bg(rgb(ui_panel_hover())))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.pick_open_folder(window, cx);
                                        }))
                                        .child(tr!("打开文件夹…", "Open Folder…")),
                                ),
                        )
                    })
                    .when(no_results, |list| {
                        list.child(
                            div()
                                .id("sidebar-search-empty")
                                .role(Role::Status)
                                .py_6()
                                .text_center()
                                .text_size(px(11.))
                                .text_color(rgb(ui_muted()))
                                .child(tr!(
                                    "没有找到匹配的文件名或正文",
                                    "No matching file names or text"
                                )),
                        )
                    }),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(relative: &str) -> Entry {
        let root = Path::new("/tmp/inkling-search-test");
        Entry {
            path: root.join(relative),
            relative: PathBuf::from(relative),
            is_dir: false,
        }
    }

    #[test]
    fn highlights_are_case_insensitive_and_unicode_safe() {
        assert_eq!(
            literal_highlights("Alpha alpha", "alpha"),
            vec![0..5, 6..11]
        );
        assert_eq!(literal_highlights("轻墨 note", "墨"), vec![3..6]);
        assert!(literal_highlights("binary", "").is_empty());
    }

    #[test]
    fn groups_merge_filename_and_content_hits() {
        let root = Path::new("/tmp/inkling-search-test");
        let entries = vec![entry("notes.md"), entry("image.png"), entry("other.md")];
        let groups = group_results(
            root,
            &entries,
            "note",
            vec![Match {
                path: root.join("notes.md"),
                line: 3,
                preview: "A note about inline search".to_owned(),
            }],
        );
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].name, "notes.md");
        assert!(groups[0].filename_match);
        assert_eq!(groups[0].matches.len(), 1);
        assert_eq!(groups[0].matches[0].highlights, vec![2..6]);
    }

    #[test]
    fn filename_only_groups_include_non_text_files() {
        let root = Path::new("/tmp/inkling-search-test");
        let groups = group_results(root, &[entry("diagram.png")], "diagram", Vec::new());
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].name, "diagram.png");
        assert!(groups[0].matches.is_empty());
    }

    #[test]
    fn cancelling_during_debounce_invalidates_the_pending_timer() {
        let mut state = SidebarSearchState::default();
        state.running = true;
        let generation = state.generation();
        state.request_cancel();
        assert_ne!(state.generation(), generation);
        assert!(!state.running());
        assert!(state.cancelled());
        assert!(state.settled());
    }

    #[test]
    fn keyboard_selection_tracks_visible_content_hits() {
        let root = Path::new("/tmp/inkling-search-test");
        let groups = group_results(
            root,
            &[entry("guide.md")],
            "needle",
            vec![
                Match {
                    path: root.join("guide.md"),
                    line: 3,
                    preview: "first needle".to_owned(),
                },
                Match {
                    path: root.join("guide.md"),
                    line: 9,
                    preview: "second needle".to_owned(),
                },
            ],
        );
        let mut state = SidebarSearchState::default();
        state.finish(groups, 1, false, false);
        state.move_selection(1);
        assert_eq!(state.selected(), Some(&(root.join("guide.md"), 3)));
        state.move_selection(1);
        assert_eq!(state.selected(), Some(&(root.join("guide.md"), 9)));
        assert_eq!(state.selected_row_index(), Some(2));
    }

    #[test]
    fn groups_fold_and_unfold_without_losing_matches() {
        let root = Path::new("/tmp/inkling-search-test");
        let groups = group_results(
            root,
            &[entry("guide.md")],
            "needle",
            vec![Match {
                path: root.join("guide.md"),
                line: 7,
                preview: "needle line".to_owned(),
            }],
        );
        let mut state = SidebarSearchState::default();
        state.finish(groups, 1, false, false);
        let path = root.join("guide.md");
        assert!(state.is_group_expanded(&path));
        state.toggle_group(&path);
        assert!(!state.is_group_expanded(&path));
        state.toggle_group(&path);
        assert!(state.is_group_expanded(&path));
    }
}
