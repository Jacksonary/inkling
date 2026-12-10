//! Dedicated sidebar search: async content hits plus filename matches.
//!
//! The browse tree remains owned by [`super::sidebar::SidebarState`]. This
//! module renders alongside it, with a separate input, generation and scroll
//! handle so opening Search never changes the tree's selection, folds or
//! scroll offset.

use super::{
    ui_accent, ui_border, ui_ink, ui_muted, ui_panel_hover, ui_selection, ui_shell, ui_tertiary,
};
use crate::workspace::{
    self, Entry, Match, ReplaceFileOutcome, ReplaceFileStatus, ReplacePlan, ReplaceSkip,
    SearchCancel, SearchFilters, SearchOptions, SearchTruncation,
};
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
    pub occurrences: usize,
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
    fn occurrence_count(&self) -> usize {
        self.matches.iter().map(|hit| hit.occurrences).sum()
    }
}

/// Replace All UI state. Planning and execution are separate background phases;
/// `replace_running` covers both so Esc can cancel either one.
#[derive(Default)]
pub(super) struct SidebarReplaceState {
    open: bool,
    running: bool,
    planning: bool,
    cancelling: bool,
    cancel: Option<SearchCancel>,
    generation: u64,
    done: usize,
    total: usize,
    summary: Option<SharedString>,
    error: Option<SharedString>,
}

impl SidebarReplaceState {
    pub(super) fn open(&self) -> bool {
        self.open
    }

    pub(super) fn toggle_open(&mut self) {
        self.open = !self.open;
    }

    pub(super) fn running(&self) -> bool {
        self.running
    }

    pub(super) fn planning(&self) -> bool {
        self.planning
    }

    pub(super) fn cancelling(&self) -> bool {
        self.cancelling
    }

    pub(super) fn generation(&self) -> u64 {
        self.generation
    }

    pub(super) fn progress(&self) -> (usize, usize) {
        (self.done, self.total)
    }

    pub(super) fn summary(&self) -> Option<&SharedString> {
        self.summary.as_ref()
    }

    pub(super) fn error(&self) -> Option<&SharedString> {
        self.error.as_ref()
    }

    pub(super) fn begin_plan(&mut self, cancel: SearchCancel) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.running = true;
        self.planning = true;
        self.cancelling = false;
        self.cancel = Some(cancel);
        self.done = 0;
        self.total = 0;
        self.summary = None;
        self.error = None;
        self.generation
    }

    pub(super) fn begin_execute(&mut self, cancel: SearchCancel, total: usize) {
        self.running = true;
        self.planning = false;
        self.cancelling = false;
        self.cancel = Some(cancel);
        self.done = 0;
        self.total = total;
        self.summary = None;
        self.error = None;
    }

    fn advance(&mut self, done: usize) {
        self.done = done.min(self.total);
    }

    pub(super) fn finish(&mut self, summary: String) {
        self.running = false;
        self.planning = false;
        self.cancelling = false;
        self.cancel = None;
        self.summary = Some(summary.into());
        self.error = None;
    }

    fn fail(&mut self, error: String) {
        self.running = false;
        self.planning = false;
        self.cancelling = false;
        self.cancel = None;
        // An early failure must not sit beside the previous successful run's
        // summary; the error is the only current outcome.
        self.summary = None;
        self.error = Some(error.into());
    }

    pub(super) fn request_cancel(&mut self) {
        if !self.running || self.cancelling {
            return;
        }
        if let Some(cancel) = &self.cancel {
            cancel.cancel();
            self.cancelling = true;
        }
    }

    pub(super) fn reset(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
        *self = Self {
            open: self.open,
            generation: self.generation.wrapping_add(1),
            ..Self::default()
        };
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
    truncation: SearchTruncation,
    query_too_long: bool,
    files_searched: usize,
    skipped_oversized: usize,
    skipped_unreadable: usize,
    groups: Vec<SearchFileGroup>,
    collapsed: HashSet<PathBuf>,
    error: Option<SharedString>,
    selected: Option<(PathBuf, usize)>,
    case_sensitive: bool,
    whole_word: bool,
    filters_include: String,
    filters_exclude: String,
    replace: SidebarReplaceState,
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
        self.truncation.is_truncated()
    }

    pub(super) fn truncation(&self) -> SearchTruncation {
        self.truncation
    }

    pub(super) fn query_too_long(&self) -> bool {
        self.query_too_long
    }

    fn set_outcome_flags(&mut self, truncation: SearchTruncation, query_too_long: bool) {
        self.truncation = truncation;
        self.query_too_long = query_too_long;
    }

    pub(super) fn files_searched(&self) -> usize {
        self.files_searched
    }

    pub(super) fn skipped_oversized(&self) -> usize {
        self.skipped_oversized
    }

    pub(super) fn skipped_unreadable(&self) -> usize {
        self.skipped_unreadable
    }

    pub(super) fn error(&self) -> Option<&SharedString> {
        self.error.as_ref()
    }

    pub(super) fn case_sensitive(&self) -> bool {
        self.case_sensitive
    }

    pub(super) fn whole_word(&self) -> bool {
        self.whole_word
    }

    pub(super) fn toggle_case_sensitive(&mut self) {
        self.case_sensitive = !self.case_sensitive;
    }

    pub(super) fn toggle_whole_word(&mut self) {
        self.whole_word = !self.whole_word;
    }

    pub(super) fn set_filters(&mut self, include: String, exclude: String) {
        self.filters_include = include;
        self.filters_exclude = exclude;
    }

    pub(super) fn options(&self) -> SearchOptions {
        SearchOptions {
            case_sensitive: self.case_sensitive,
            whole_word: self.whole_word,
            include: split_filters(&self.filters_include),
            exclude: split_filters(&self.filters_exclude),
        }
    }

    pub(super) fn replace(&self) -> &SidebarReplaceState {
        &self.replace
    }

    pub(super) fn replace_mut(&mut self) -> &mut SidebarReplaceState {
        &mut self.replace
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
        self.truncation = SearchTruncation::default();
        self.query_too_long = false;
        self.skipped_oversized = 0;
        self.skipped_unreadable = 0;
        self.cancel = Some(cancel);
    }

    fn finish(
        &mut self,
        groups: Vec<SearchFileGroup>,
        files_searched: usize,
        truncation: SearchTruncation,
        skipped_oversized: usize,
        skipped_unreadable: usize,
        cancelled: bool,
    ) {
        self.groups = groups;
        self.files_searched = files_searched;
        self.truncation = truncation;
        self.skipped_oversized = skipped_oversized;
        self.skipped_unreadable = skipped_unreadable;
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
        self.truncation = SearchTruncation::default();
        self.query_too_long = false;
        self.skipped_oversized = 0;
        self.skipped_unreadable = 0;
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
        self.truncation = SearchTruncation::default();
        self.query_too_long = false;
        self.files_searched = 0;
        self.skipped_oversized = 0;
        self.skipped_unreadable = 0;
        self.groups.clear();
        self.error = None;
        self.selected = None;
    }

    /// Starts a replacement-triggered refresh without clearing the visible
    /// result list. Replacing must not make the sidebar flash empty while the
    /// same query is re-run.
    fn begin_refresh(&mut self) -> u64 {
        self.cancel_worker();
        self.generation = self.generation.wrapping_add(1);
        self.running = true;
        self.cancelling = false;
        self.settled = false;
        self.cancelled = false;
        self.truncation = SearchTruncation::default();
        self.query_too_long = false;
        self.files_searched = 0;
        self.skipped_oversized = 0;
        self.skipped_unreadable = 0;
        self.error = None;
        self.generation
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

/// UI-thread snapshot of the tab that owns a planned replacement file. Taking
/// it before and after the background write makes the dirty/revision check and
/// the write observable to the user instead of silently refreshing a tab that
/// changed underneath the batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TabReplaceSnapshot {
    /// Tab identity, not just path: a tab closed and reopened during the write
    /// is a different tab whose revision counter starts over at zero.
    id: u64,
    dirty: bool,
    revision: u64,
    saving: bool,
}

fn replace_write_requires_merge(
    before: Option<TabReplaceSnapshot>,
    after: Option<TabReplaceSnapshot>,
) -> bool {
    let (Some(before), Some(after)) = (before, after) else {
        return false;
    };
    if after.dirty || after.saving {
        return true;
    }
    if before.id != after.id {
        // A reopened tab is clean only if it was not edited while the write was
        // in flight; its revision is no longer comparable with the old tab.
        return false;
    }
    after.revision != before.revision || after.saving != before.saving
}

/// A tab-state update that failed cannot prove the tab was clean; when a tab
/// existed before the write, fail closed and report a manual merge instead of
/// silently refreshing it.
fn replace_write_check_failed(before: Option<TabReplaceSnapshot>) -> bool {
    before.is_some()
}

/// Counters and user-facing details for one Replace All execution. Conflict
/// outcomes are kept separate from successful writes so the summary never
/// claims that a tab which changed during the write was safely refreshed.
#[derive(Default)]
struct ReplaceReport {
    planned_skipped: usize,
    written: usize,
    occurrences: usize,
    skipped: usize,
    failed: usize,
    conflicts: usize,
    planned_skipped_details: Vec<String>,
    durability_warnings: Vec<String>,
    skipped_details: Vec<String>,
    failed_details: Vec<String>,
    conflict_details: Vec<String>,
}

impl ReplaceReport {
    fn with_plan_skips(skipped: &[ReplaceSkip]) -> Self {
        Self {
            planned_skipped: skipped.len(),
            planned_skipped_details: skipped
                .iter()
                .map(|skip| format!("{}: {}", skip.relative.display(), skip.reason))
                .collect(),
            ..Self::default()
        }
    }

    fn record(&mut self, outcome: &ReplaceFileOutcome) {
        match &outcome.status {
            ReplaceFileStatus::Written { durability_warning } => {
                self.written += 1;
                self.occurrences += outcome.occurrences;
                if let Some(warning) = durability_warning {
                    self.durability_warnings
                        .push(format!("{}: {warning}", outcome.relative.display()));
                }
            }
            ReplaceFileStatus::Skipped(reason) => {
                self.skipped += 1;
                self.skipped_details
                    .push(format!("{}: {reason}", outcome.relative.display()));
            }
            ReplaceFileStatus::Conflict(reason) => {
                self.conflicts += 1;
                self.conflict_details
                    .push(format!("{}: {reason}", outcome.relative.display()));
            }
            ReplaceFileStatus::Failed(reason) => {
                self.failed += 1;
                self.failed_details
                    .push(format!("{}: {reason}", outcome.relative.display()));
            }
        }
    }

    fn processed(&self) -> usize {
        self.written + self.skipped + self.failed + self.conflicts
    }

    fn summary(
        &self,
        cancelled: bool,
        unexecuted: usize,
        query: &str,
        replacement: &str,
    ) -> String {
        let written = self.written;
        let occurrences = self.occurrences;
        let planned_skipped = self.planned_skipped;
        let skipped = self.skipped;
        let failed = self.failed;
        let conflicts = self.conflicts;
        let mut summary = replace_identity_line(query, replacement);
        summary.push('\n');
        summary.push_str(&if cancelled {
            trf!(
                "替换已取消：已写入 {written} 个文件、{occurrences} 处；规划跳过 {planned_skipped} 个；执行跳过 {skipped} 个；失败 {failed} 个；需人工合并 {conflicts} 个；剩余未执行 {unexecuted} 个。已写入的修改不可撤销。",
                "Replacement cancelled: wrote {written} files ({occurrences} matches); planning skipped {planned_skipped}; execution skipped {skipped}; failed {failed}; needs manual merge {conflicts}; remaining unexecuted {unexecuted}. Completed writes cannot be undone.",
                written = written,
                occurrences = occurrences,
                planned_skipped = planned_skipped,
                skipped = skipped,
                failed = failed,
                conflicts = conflicts,
                unexecuted = unexecuted,
            )
        } else {
            trf!(
                "替换完成：写入 {written} 个文件、{occurrences} 处；规划跳过 {planned_skipped} 个；执行跳过 {skipped} 个；失败 {failed} 个；需人工合并 {conflicts} 个。",
                "Replacement complete: wrote {written} files ({occurrences} matches); planning skipped {planned_skipped}; execution skipped {skipped}; failed {failed}; needs manual merge {conflicts}.",
                written = written,
                occurrences = occurrences,
                planned_skipped = planned_skipped,
                skipped = skipped,
                failed = failed,
                conflicts = conflicts,
            )
        });
        for detail in self
            .planned_skipped_details
            .iter()
            .chain(self.skipped_details.iter())
            .chain(self.failed_details.iter())
            .chain(self.conflict_details.iter())
        {
            summary.push('\n');
            summary.push_str(detail);
        }
        for warning in &self.durability_warnings {
            summary.push('\n');
            summary.push_str(&trf!(
                "持久化警告（已写入）：{warning}",
                "Durability warning (already written): {warning}",
                warning = warning
            ));
        }
        summary
    }
}

fn split_filters(input: &str) -> Vec<String> {
    workspace::parse_search_patterns(input)
}

/// Keep the summary readable when the user searches for a long literal. The
/// prefix always names the text that was actually planned and written.
fn summary_preview(text: &str) -> String {
    const LIMIT: usize = 80;
    let mut chars = text.chars();
    let preview: String = chars.by_ref().take(LIMIT).collect();
    if chars.next().is_some() {
        format!("{preview}…")
    } else {
        preview
    }
}

/// The exact find/replace identity used by the confirmation dialog and the
/// final report. An empty replacement is shown explicitly because a batch
/// delete otherwise looks like no replacement at all.
fn replace_identity_line(query: &str, replacement: &str) -> String {
    let query = summary_preview(query);
    let replacement = if replacement.is_empty() {
        tr!("（空，删除匹配内容）", "(empty: delete matches)").to_owned()
    } else {
        summary_preview(replacement)
    };
    trf!(
        "查找“{query}”→ 替换为“{replacement}”。",
        "Find \"{query}\" -> replace with \"{replacement}\".",
        query = query,
        replacement = replacement,
    )
}

/// Make the actual Replace All root explicit. A file-parent fallback is a
/// narrower scope than the user may expect, so say so before any write.
fn replace_scope_line(root: &Path, fallback: bool) -> String {
    if fallback {
        trf!(
            "作用范围：当前文件的父目录 {root}（未打开工作区）",
            "Scope: the active file's folder {root} (no workspace is open)",
            root = root.display(),
        )
    } else {
        trf!(
            "作用范围：工作区 {root}",
            "Scope: workspace {root}",
            root = root.display(),
        )
    }
}

/// A file-parent fallback at a filesystem root would rewrite the whole volume;
/// reject that instead of silently using it.
fn replace_scope_acceptable(root: &Path, fallback: bool) -> bool {
    !fallback || root.parent().is_some()
}

/// Status line shown after the search settles. Skipped files are reported even
/// when the traversal itself completed, so a last-entry oversized file cannot
/// look like a complete result set. Each truncation reason is named separately
/// instead of every incomplete result set claiming the result-count ceiling.
fn search_status_message(state: &SidebarSearchState) -> Option<String> {
    if state.running() {
        return Some(if state.cancelling() {
            tr!("正在取消搜索…", "Cancelling search…").to_owned()
        } else {
            tr!("正在搜索…", "Searching…").to_owned()
        });
    }
    if state.cancelled() {
        return Some(
            tr!(
                "搜索已取消，以下为已找到的结果",
                "Search cancelled; showing the results found so far"
            )
            .to_owned(),
        );
    }
    if state.query_too_long() {
        return Some(
            tr!(
                "查询内容过长，已停止搜索；请缩短查询后重试",
                "The query is too long; shorten it and search again"
            )
            .to_owned(),
        );
    }
    let truncation = state.truncation();
    let mut reasons = Vec::new();
    if truncation.result_limit {
        reasons.push(
            tr!(
                "已达到结果数量上限，仅显示部分结果",
                "The result limit was reached; showing partial results"
            )
            .to_owned(),
        );
    }
    if truncation.time_budget {
        reasons.push(
            tr!(
                "已达到时间上限，仅显示部分结果",
                "The time limit was reached; showing partial results"
            )
            .to_owned(),
        );
    }
    if truncation.byte_budget {
        reasons.push(
            tr!(
                "已达到 256 MiB 搜索数据上限，仅搜索了部分文件",
                "The 256 MiB search budget was reached; only some files were searched"
            )
            .to_owned(),
        );
    }
    if truncation.file_limit {
        reasons.push(
            tr!(
                "已达到文件数量上限，仅搜索了部分文件",
                "The file-count limit was reached; only some files were searched"
            )
            .to_owned(),
        );
    }
    if truncation.scan_incomplete {
        reasons.push(
            tr!(
                "部分文件夹暂时无法读取，搜索结果可能不完整",
                "Some folders could not be read; the results may be incomplete"
            )
            .to_owned(),
        );
    }
    if truncation.scan_limit {
        reasons.push(
            tr!(
                "已达到扫描数量或深度上限，仅检查了部分文件",
                "The scan entry or depth limit was reached; only some files were checked"
            )
            .to_owned(),
        );
    }
    let skipped_oversized = state.skipped_oversized();
    let skipped_unreadable = state.skipped_unreadable();
    let skipped_message = (skipped_oversized > 0 || skipped_unreadable > 0).then(|| {
        trf!(
            "部分文件未搜索：{oversized} 个过大、{unreadable} 个无法读取",
            "Some files were not searched: {oversized} oversized, {unreadable} unreadable",
            oversized = skipped_oversized,
            unreadable = skipped_unreadable,
        )
    });
    if reasons.is_empty() {
        return skipped_message;
    }
    let count = state.files_searched();
    let checked = if count == 1 {
        tr!("已检查 1 个文件", "checked 1 file").to_owned()
    } else {
        trf!(
            "已检查 {count} 个文件",
            "checked {count} files",
            count = count
        )
    };
    let mut message = String::new();
    if let Some(skipped) = skipped_message {
        message.push_str(&skipped);
        message.push('；');
    }
    message.push_str(&reasons.join("；"));
    message.push('；');
    message.push_str(&checked);
    Some(message)
}

/// The "no matches" empty state is only accurate when every searchable file
/// was actually searched. Skipped files or any truncation reason mean the list
/// is incomplete and the status line explains why.
fn should_show_no_results(
    state: &SidebarSearchState,
    has_root: bool,
    has_query: bool,
    rows_empty: bool,
) -> bool {
    has_query
        && has_root
        && rows_empty
        && !state.running()
        && state.settled()
        && !state.cancelled()
        && !state.query_too_long()
        && state.error().is_none()
        && !state.truncated()
        && state.skipped_oversized() == 0
        && state.skipped_unreadable() == 0
}

fn has_literal_match(text: &str, query: &str, options: &SearchOptions) -> bool {
    !query.trim().is_empty()
        && !workspace::find_literal_ranges(text, query, options.find_options()).is_empty()
}

/// Returns byte ranges in `text` for literal occurrences of `query` using the
/// same case and whole-word rules as content search. Ranges index `text` and
/// are display-only. The query is matched verbatim; only an all-whitespace
/// query is treated as empty.
pub(super) fn literal_highlights(
    text: &str,
    query: &str,
    options: &SearchOptions,
) -> Vec<Range<usize>> {
    if query.trim().is_empty() {
        return Vec::new();
    }
    workspace::find_literal_ranges(text, query, options.find_options())
}

#[cfg(test)]
fn default_options() -> SearchOptions {
    SearchOptions::default()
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
    options: &SearchOptions,
    filters: Option<&SearchFilters>,
    content_matches: Vec<Match>,
) -> Vec<SearchFileGroup> {
    if query.trim().is_empty() {
        return Vec::new();
    }
    #[derive(Default)]
    struct Builder {
        relative: PathBuf,
        filename_match: bool,
        matches: Vec<SearchMatch>,
    }
    let mut groups = BTreeMap::<PathBuf, Builder>::new();
    for entry in entries
        .iter()
        .filter(|entry| !entry.is_dir)
        .filter(|entry| filters.is_none_or(|filters| filters.matches_relative(&entry.relative)))
    {
        let name = file_name(&entry.path);
        if has_literal_match(&name, query, options) {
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
            // Highlights are mapped from the original match ranges while the
            // preview is built. Re-matching the folded/truncated preview would
            // lose long-line and whitespace-spanning hits.
            highlights: found.preview_ranges,
            preview: found.preview,
            occurrences: found.occurrences,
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
            use crate::editor::icon::{CORNER_14, STROKE_14, paint_round_polyline};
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
            crate::editor::icon::paint_filled_disclosure(window, bounds, expanded, color.into());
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
            crate::editor::icon::paint_close(window, bounds, 1.2, color.into());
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

/// Display text for one content hit. When the line has occurrences but none of
/// them map into the normalized preview (a whitespace-only hit or a hit past
/// the truncation point), append an explicit count so the row never looks like
/// a false positive with no highlight.
fn preview_display_text(preview: &str, highlights: &[Range<usize>], occurrences: usize) -> String {
    if !highlights.is_empty() || occurrences == 0 {
        return preview.to_owned();
    }
    let hint = if occurrences == 1 {
        tr!("行内有 1 处命中", "1 match on this line").to_owned()
    } else {
        trf!(
            "行内有 {count} 处命中",
            "{count} matches on this line",
            count = occurrences
        )
    };
    if preview.is_empty() {
        hint
    } else {
        format!("{preview} · {hint}")
    }
}

/// Resolves the refresh target for the sidebar after Replace All. This is
/// intentionally based on the live input, not on the plan that started the
/// batch: the plan may describe a query the user has since edited.
fn replacement_refresh_target(
    input_query: &str,
    options: SearchOptions,
) -> Option<(String, SearchOptions)> {
    (!input_query.trim().is_empty()).then(|| (input_query.to_owned(), options))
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
        if self.sidebar_search.replace().running() {
            // The plan captured the old query/options. Cancel it rather than
            // writing results the user can no longer see or verify.
            self.sidebar_search.replace_mut().request_cancel();
        }
        let query = self.sidebar_search_input.read(cx).content.clone();
        self.sidebar_search.invalidate();
        if !query.trim().is_empty() {
            self.sidebar_search.running = true;
        }
        let generation = self.sidebar_search.generation();
        cx.notify();
        if query.trim().is_empty() || self.search_root().is_none() {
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
                    let current_query = this.sidebar_search_input.read(cx).content.clone();
                    if this.sidebar.search_open()
                        && this.sidebar_search.generation() == generation
                        && current_query == query
                    {
                        let options = this.sidebar_search.options();
                        this.start_sidebar_search(generation, query, options, window, cx);
                    }
                })
                .ok();
            });
        })
        .detach();
    }

    /// Include/exclude edits are debounced exactly like query edits so typing a
    /// glob does not launch a search per keystroke.
    pub(super) fn sidebar_search_filters_changed(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let include = self.sidebar_include_input.read(cx).content.clone();
        let exclude = self.sidebar_exclude_input.read(cx).content.clone();
        self.sidebar_search.set_filters(include, exclude);
        self.sidebar_search_query_changed(window, cx);
    }

    /// Replacement text is part of the plan identity. Editing it while the
    /// plan is still being prepared cancels the stale plan instead of letting
    /// the confirmation apply the old replacement. Editing it once execution
    /// has started also cancels: the remaining files must not keep writing the
    /// old text while the field displays the new one.
    pub(super) fn sidebar_replace_text_changed(&mut self, cx: &mut Context<Self>) {
        if self.sidebar_search.replace().running() {
            self.sidebar_search.replace_mut().request_cancel();
        }
        cx.notify();
    }

    pub(super) fn toggle_sidebar_case_sensitive(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sidebar_search.toggle_case_sensitive();
        self.sidebar_search_query_changed(window, cx);
    }

    pub(super) fn toggle_sidebar_whole_word(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sidebar_search.toggle_whole_word();
        self.sidebar_search_query_changed(window, cx);
    }

    pub(super) fn toggle_sidebar_replace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_search.replace_mut().toggle_open();
        if self.sidebar_search.replace().open() {
            let input = self.sidebar_replace_input.clone();
            input.update(cx, |input, cx| input.focus(window, cx));
        }
        cx.notify();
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
        // Enter from include/exclude must not search a stale query preedit.
        self.sidebar_search_input
            .update(cx, |input, cx| input.cancel_composition(window, cx));
        let query = self.sidebar_search_input.read(cx).content.clone();
        self.sidebar_search.invalidate();
        let generation = self.sidebar_search.generation();
        if query.trim().is_empty() || self.search_root().is_none() {
            self.sidebar_search.running = false;
            self.sidebar_search.settled = true;
            cx.notify();
            return;
        }
        self.sidebar_search.running = true;
        cx.notify();
        let options = self.sidebar_search.options();
        self.start_sidebar_search(generation, query, options, window, cx);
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

    /// Replace All must name the exact directory it will rewrite. Without an
    /// open workspace it falls back to the active file's parent, so the caller
    /// returns `true` to surface that narrower scope in the confirmation.
    fn replace_root(&self) -> Option<(PathBuf, bool)> {
        if let Some(folder) = &self.folder {
            return Some((folder.clone(), false));
        }
        self.active_tab()
            .and_then(|tab| tab.path())
            .and_then(Path::parent)
            .map(|parent| (parent.to_path_buf(), true))
    }

    fn start_sidebar_search(
        &mut self,
        generation: u64,
        query: String,
        options: SearchOptions,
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
        let cancel = SearchCancel::new();
        self.sidebar_search.begin_search(cancel.clone());
        cx.notify();
        let search_root = root.clone();
        let search_query = query.clone();
        let search_options = options.clone();
        let search = cx.background_spawn(async move {
            workspace::search_cancellable_with_options(
                &search_root,
                &search_query,
                SEARCH_RESULT_LIMIT,
                &search_options,
                &cancel,
            )
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = search.await;
            let filters = SearchFilters::new(&options).ok();
            let _ = cx.update(|_window, cx| {
                this.update(cx, |this, cx| {
                    if this.sidebar_search.generation() != generation || !this.sidebar.search_open()
                    {
                        return;
                    }
                    match result {
                        Ok(outcome) => {
                            // Group against the current entry list, not the
                            // snapshot captured when the search started: a
                            // watcher rescan may have completed while the
                            // worker ran.
                            let mut groups = group_results(
                                &root,
                                &this.entries,
                                &query,
                                &options,
                                filters.as_ref(),
                                outcome.matches,
                            );
                            // A file deleted or renamed externally after the
                            // worker scanned it must not stay clickable. The
                            // result page is bounded, so these stats are small.
                            groups.retain(|group| group.path.is_file());
                            this.sidebar_search.finish(
                                groups,
                                outcome.files_searched,
                                outcome.truncation,
                                outcome.skipped_oversized,
                                outcome.skipped_unreadable,
                                outcome.cancelled,
                            );
                            this.sidebar_search
                                .set_outcome_flags(outcome.truncation, outcome.query_too_long);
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

    pub(super) fn cancel_sidebar_replace(&mut self, cx: &mut Context<Self>) {
        self.sidebar_search.replace_mut().request_cancel();
        cx.notify();
    }

    /// Esc during planning/execution cancels the replacement; otherwise Esc
    /// closes Search as before.
    pub(super) fn escape_sidebar_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sidebar_search.replace().running() {
            self.cancel_sidebar_replace(cx);
        } else {
            self.close_sidebar_search(window, cx);
        }
    }

    fn tab_replace_skip_reason(&self, path: &Path) -> Option<&'static str> {
        for tab in &self.tabs {
            if !tab
                .path()
                .is_some_and(|tab_path| super::paths_match(tab_path, path))
            {
                continue;
            }
            if self
                .table_host
                .as_ref()
                .is_some_and(|host| host.tab_id == tab.id)
            {
                return Some(tr!(
                    "表格面板打开时不会替换或刷新该文件",
                    "The file is not replaced or refreshed while its table panel is open"
                ));
            }
            if tab.saving {
                return Some(tr!("文件正在保存", "The file is still saving"));
            }
            if tab.dirty {
                return Some(tr!(
                    "有未保存的编辑，未自动保存",
                    "Has unsaved edits; it was not saved automatically"
                ));
            }
            if tab.external_changed {
                return Some(tr!(
                    "打开的标签检测到外部修改",
                    "The open tab detected an external change"
                ));
            }
        }
        None
    }

    fn tab_replace_snapshot(&self, path: &Path) -> Option<TabReplaceSnapshot> {
        self.tabs
            .iter()
            .find(|tab| {
                tab.path()
                    .is_some_and(|tab_path| super::paths_match(tab_path, path))
            })
            .map(|tab| TabReplaceSnapshot {
                id: tab.id,
                dirty: tab.dirty,
                revision: tab.revision,
                saving: tab.saving,
            })
    }

    pub(super) fn start_sidebar_replace_all(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.sidebar.search_open() || self.sidebar_search.replace().running() {
            return;
        }
        // Button/mouse entry points must not read an unselected IME preedit as
        // the query or replacement text. Cancel quietly: a Changed event queued
        // by the cancel would fire after begin_plan and cancel the fresh plan.
        let had_query_composition = self.sidebar_search_input.read(cx).is_composing();
        let had_replace_composition = self.sidebar_replace_input.read(cx).is_composing();
        // Read the blur marker before cancelling: cancel clears it.
        let replace_blurred = self.sidebar_replace_input.read(cx).blurred_composition;
        if had_query_composition || had_replace_composition {
            let query_before = self.sidebar_search_input.read(cx).content.clone();
            let rolled_back_query = self
                .sidebar_search_input
                .update(cx, |input, cx| input.cancel_composition_quiet(window, cx));
            let rolled_back_replace = self
                .sidebar_replace_input
                .update(cx, |input, cx| input.cancel_composition_quiet(window, cx));
            // Only refresh results when the query itself actually changed;
            // cancelling the replacement field must not trigger a rescan.
            if rolled_back_query && self.sidebar_search_input.read(cx).content != query_before {
                self.sidebar_search_query_changed(window, cx);
            }
            // A deliberately empty replacement is a valid batch delete. Only
            // reject when a replacement composition rolled back to nothing.
            if had_replace_composition
                && rolled_back_replace
                && self.sidebar_replace_input.read(cx).content.is_empty()
            {
                let message = if replace_blurred {
                    // Focus left the field with the preedit live (e.g. a
                    // button took focus on mouse-down).
                    tr!("请先完成输入法输入", "Finish the IME composition first")
                } else {
                    tr!("请先输入要替换的内容", "Enter the replacement text first")
                };
                self.sidebar_search.replace_mut().fail(message.to_owned());
                cx.notify();
                return;
            }
        }
        if self.sidebar_include_input.read(cx).is_composing()
            || self.sidebar_exclude_input.read(cx).is_composing()
        {
            self.sidebar_include_input
                .update(cx, |input, cx| input.cancel_composition_quiet(window, cx));
            self.sidebar_exclude_input
                .update(cx, |input, cx| input.cancel_composition_quiet(window, cx));
            // Re-sync the filters from the rolled-back inputs so a retry does
            // not plan with a filter glob the user cannot see.
            let include = self.sidebar_include_input.read(cx).content.clone();
            let exclude = self.sidebar_exclude_input.read(cx).content.clone();
            self.sidebar_search.set_filters(include, exclude);
            self.sidebar_search_query_changed(window, cx);
            self.sidebar_search.replace_mut().fail(
                tr!(
                    "请先完成过滤条件的输入法输入",
                    "Finish the IME composition in the filter fields first"
                )
                .to_owned(),
            );
            cx.notify();
            return;
        }
        let query = self.sidebar_search_input.read(cx).content.clone();
        if query.trim().is_empty() {
            self.sidebar_search
                .replace_mut()
                .fail(tr!("先输入要查找的内容", "Enter something to find first").to_owned());
            cx.notify();
            return;
        }
        let Some((root, replace_scope_fallback)) = self.replace_root() else {
            self.sidebar_search.replace_mut().fail(
                tr!(
                    "无法确定替换的工作区；请先打开文件夹或文件后再试",
                    "Could not determine the replacement workspace. Open a folder or file first."
                )
                .to_owned(),
            );
            cx.notify();
            return;
        };
        if !replace_scope_acceptable(&root, replace_scope_fallback) {
            self.sidebar_search.replace_mut().fail(
                tr!(
                    "当前文件位于文件系统根目录，不能作为替换的工作区；请先打开一个文件夹",
                    "The active file is at the filesystem root, which cannot be the replacement workspace. Open a folder first."
                )
                .to_owned(),
            );
            cx.notify();
            return;
        }
        // The prompt must describe the directory actually scanned and written,
        // so reject a root we cannot canonicalize before any file is touched.
        let root = match root.canonicalize() {
            Ok(root) => root,
            Err(error) => {
                self.sidebar_search.replace_mut().fail(trf!(
                    "无法确定替换的工作区：{error}",
                    "Could not resolve the replacement workspace: {error}",
                    error = error
                ));
                cx.notify();
                return;
            }
        };
        let replacement = self.sidebar_replace_input.read(cx).content.clone();
        let options = self.sidebar_search.options();
        let cancel = SearchCancel::new();
        let generation = self.sidebar_search.replace_mut().begin_plan(cancel.clone());
        cx.notify();
        let plan_root = root.clone();
        let plan_query = query.clone();
        let plan_replacement = replacement.clone();
        let plan_options = options.clone();
        let plan = cx.background_spawn(async move {
            workspace::plan_replace(
                &plan_root,
                &plan_query,
                &plan_replacement,
                &plan_options,
                &cancel,
            )
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = plan.await;
            let _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    let replace = this.sidebar_search.replace();
                    if replace.generation() != generation || !replace.running() {
                        return;
                    }
                    let cancelling = replace.cancelling();
                    match result {
                        Ok(plan) => this.finish_sidebar_replace_plan(
                            plan,
                            generation,
                            replace_scope_fallback,
                            window,
                            cx,
                        ),
                        Err(_error) if cancelling => {
                            this.sidebar_search.replace_mut().finish(
                                tr!(
                                    "替换已取消，没有写入任何文件",
                                    "Replacement cancelled; no files were written"
                                )
                                .to_owned(),
                            );
                            cx.notify();
                            this.try_finish_quit(window, cx);
                        }
                        Err(error) => {
                            this.sidebar_search.replace_mut().fail(trf!(
                                "无法准备替换：{error}",
                                "Could not prepare the replacement: {error}",
                                error = error
                            ));
                            cx.notify();
                            this.try_finish_quit(window, cx);
                        }
                    }
                })
                .ok();
            });
        })
        .detach();
    }

    fn sidebar_replace_identity_matches(&self, plan: &ReplacePlan, cx: &gpui::App) -> bool {
        self.sidebar_search_input.read(cx).content.as_str() == plan.query
            && self.sidebar_replace_input.read(cx).content == plan.replacement
            && self.sidebar_search.options().normalized() == plan.options
    }

    pub(super) fn finish_sidebar_replace_plan(
        &mut self,
        mut plan: ReplacePlan,
        generation: u64,
        replace_scope_fallback: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let replace = self.sidebar_search.replace();
        if replace.generation() != generation
            || !replace.running()
            || replace.cancelling()
            || !self.sidebar_replace_identity_matches(&plan, cx)
        {
            if replace.generation() == generation {
                self.sidebar_search.replace_mut().finish(
                    tr!(
                        "替换已取消，没有写入任何文件",
                        "Replacement cancelled; no files were written"
                    )
                    .to_owned(),
                );
            }
            cx.notify();
            self.try_finish_quit(window, cx);
            return;
        }
        if plan.cancelled {
            self.sidebar_search.replace_mut().finish(
                tr!(
                    "替换已取消，没有写入任何文件",
                    "Replacement cancelled; no files were written"
                )
                .to_owned(),
            );
            cx.notify();
            self.try_finish_quit(window, cx);
            return;
        }
        if plan.truncated {
            let message = if plan.timed_out {
                tr!(
                    "已达到时间上限，替换计划不完整；为避免不完整替换，没有写入任何文件。请缩小查询或过滤条件后重试。",
                    "The time limit was reached, so the replacement plan is incomplete. No files were written; narrow the query or filters and try again."
                )
            } else {
                tr!(
                    "搜索不完整（已达到结果数量、时间、文件数或 256 MiB 字节上限），为避免不完整替换，没有写入任何文件。请缩小查询或过滤条件后重试。",
                    "The search was incomplete (result, time, file-count or 256 MiB byte budget reached), so no files were written. Narrow the query or filters and try again."
                )
            };
            self.sidebar_search.replace_mut().fail(message.to_owned());
            cx.notify();
            self.try_finish_quit(window, cx);
            return;
        }
        // Open dirty/saving/external-changed tabs are excluded before the
        // confirmation so the counts describe exactly what can be written.
        let mut allowed = Vec::new();
        let mut occurrences = 0usize;
        for file in std::mem::take(&mut plan.files) {
            if let Some(reason) = self.tab_replace_skip_reason(&file.path) {
                plan.skipped.push(workspace::ReplaceSkip {
                    path: file.path,
                    relative: file.relative,
                    reason: reason.to_owned(),
                });
            } else {
                occurrences = occurrences.saturating_add(file.occurrences);
                allowed.push(file);
            }
        }
        plan.files = allowed;
        plan.occurrences = occurrences;
        if plan.files.is_empty() {
            let mut message = trf!(
                "没有可替换的内容；规划跳过 {skipped} 个文件",
                "Nothing can be replaced; {skipped} files were skipped while planning",
                skipped = plan.skipped.len()
            )
            .to_owned();
            for skip in plan.skipped.iter().take(8) {
                message.push('\n');
                message.push_str(&format!("{}: {}", skip.relative.display(), skip.reason));
            }
            if plan.skipped.len() > 8 {
                message.push_str(&trf!(
                    "\n…另有 {more} 个",
                    "\n…and {more} more",
                    more = plan.skipped.len() - 8
                ));
            }
            self.sidebar_search.replace_mut().finish(message);
            cx.notify();
            self.try_finish_quit(window, cx);
            return;
        }
        let file_count = plan.files.len();
        let match_count = plan.occurrences;
        let skipped = plan.skipped.len();
        let title = tr!("替换全部？", "Replace All?");
        let mut detail = format!(
            "{}\n\n{}\n\n{}",
            replace_scope_line(&plan.root, replace_scope_fallback),
            replace_identity_line(&plan.query, &plan.replacement),
            trf!(
                "将修改 {files} 个文件中的 {matches} 处匹配，跳过 {skipped} 个文件（未保存、正在保存、外部修改、表格面板打开、只读、链接、超过 32 MiB、混合换行或无法读取）。\n\n此操作不可撤销，也不会加入撤销历史。",
                "This will change {matches} matches in {files} files and skip {skipped} files (unsaved, saving, externally changed, open table panel, read-only, linked, over 32 MiB, mixed line endings or unreadable).\n\nThis cannot be undone and is not added to undo history.",
                files = file_count,
                matches = match_count,
                skipped = skipped,
            )
        );
        if !plan.skipped.is_empty() {
            detail.push_str(tr!("\n\n跳过的文件：", "\n\nSkipped files:"));
            for skip in plan.skipped.iter().take(8) {
                detail.push_str(&format!("\n{}: {}", skip.relative.display(), skip.reason));
            }
            if plan.skipped.len() > 8 {
                detail.push_str(&trf!(
                    "\n…另有 {more} 个",
                    "\n…and {more} more",
                    more = plan.skipped.len() - 8
                ));
            }
        }
        self.prompting = true;
        let prompt = window.prompt(
            gpui::PromptLevel::Warning,
            title,
            Some(&detail),
            &[
                gpui::PromptButton::ok(tr!("替换全部", "Replace All")),
                gpui::PromptButton::cancel(tr!("取消", "Cancel")),
            ],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let answer = prompt.await;
            let _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    this.prompting = false;
                    if answer != Ok(0)
                        || !this.sidebar.search_open()
                        || !this.sidebar_search.replace().running()
                        || this.sidebar_search.replace().generation() != generation
                        || this.sidebar_search.replace().cancelling()
                        || !this.sidebar_replace_identity_matches(&plan, cx)
                    {
                        if this.sidebar_search.replace().generation() == generation {
                            this.sidebar_search.replace_mut().finish(
                                tr!(
                                    "已取消替换，没有写入任何文件",
                                    "Replacement cancelled; no files were written"
                                )
                                .to_owned(),
                            );
                        }
                        cx.notify();
                        this.try_finish_quit(window, cx);
                        return;
                    }
                    this.start_sidebar_replace_execute(plan, generation, window, cx);
                })
                .ok();
            });
        })
        .detach();
    }

    pub(super) fn start_sidebar_replace_execute(
        &mut self,
        plan: ReplacePlan,
        generation: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let replace = self.sidebar_search.replace();
        if replace.generation() != generation
            || !replace.running()
            || replace.cancelling()
            || !plan.is_complete()
            || !self.sidebar_replace_identity_matches(&plan, cx)
        {
            if replace.generation() == generation {
                self.sidebar_search.replace_mut().finish(
                    tr!(
                        "替换已取消，没有写入任何文件",
                        "Replacement cancelled; no files were written"
                    )
                    .to_owned(),
                );
            }
            cx.notify();
            self.try_finish_quit(window, cx);
            return;
        }
        let total = plan.files.len();
        let planned_skips = plan.skipped.clone();
        let cancel = SearchCancel::new();
        self.sidebar_search
            .replace_mut()
            .begin_execute(cancel.clone(), total);
        // Keep every path written by this batch suppressible regardless of the
        // recent-map cap or TTL; the watcher/poller may observe it much later.
        self.recent_self_writes.begin_batch();
        cx.notify();
        let plan = std::sync::Arc::new(plan);
        cx.spawn_in(window, async move |this, cx| {
            let mut report = ReplaceReport::with_plan_skips(&planned_skips);
            let mut outcomes = Vec::new();
            let files = plan.files.clone();
            for (index, file) in files.into_iter().enumerate() {
                if cancel.is_cancelled() {
                    break;
                }
                // Re-check the owning tab immediately before each write. A tab
                // can become dirty/saving/external or open a table panel after
                // confirmation, and must not be overwritten by this batch. The
                // snapshot is compared again after the background write.
                let checked = cx
                    .update(|_window, cx| {
                        this.update(cx, |this, _cx| {
                            (
                                this.tab_replace_skip_reason(&file.path).map(str::to_owned),
                                this.tab_replace_snapshot(&file.path),
                            )
                        })
                        .ok()
                    })
                    .ok()
                    .flatten();
                let mut before_write = None;
                let mut outcome = match checked {
                    Some((Some(reason), _)) => Some(ReplaceFileOutcome {
                        path: file.path.clone(),
                        relative: file.relative.clone(),
                        occurrences: file.occurrences,
                        status: ReplaceFileStatus::Skipped(reason),
                        document: None,
                        text: None,
                    }),
                    Some((None, snapshot)) => {
                        before_write = snapshot;
                        None
                    }
                    None => {
                        // The UI thread could not confirm the tab state. Treat
                        // that as "not safe to write" rather than as "no tab".
                        Some(ReplaceFileOutcome {
                            path: file.path.clone(),
                            relative: file.relative.clone(),
                            occurrences: file.occurrences,
                            status: ReplaceFileStatus::Skipped(tr!(
                                "无法确认标签状态，未写入",
                                "The tab state could not be confirmed; it was not written"
                            )
                            .to_owned()),
                            document: None,
                            text: None,
                        })
                    }
                };
                if outcome.is_none() {
                    let file_for_worker = file.clone();
                    let plan_for_worker = plan.clone();
                    let cancel_for_worker = cancel.clone();
                    outcome = Some(
                        cx.background_spawn(async move {
                            workspace::apply_replace_file(
                                &plan_for_worker,
                                &file_for_worker,
                                &cancel_for_worker,
                            )
                        })
                        .await,
                    );
                }
                let mut outcome = outcome.expect("the checked or written outcome is present");
                if outcome.status.is_written() {
                    // Record the exact metadata this batch installed so the
                    // debounced watcher does not report our own write as an
                    // external modification and rescan/reload the tab.
                    let path_for_watch = file.path.clone();
                    let _ = cx
                        .update(|_window, cx| {
                            this.update(cx, |this, _cx| {
                                this.recent_self_writes.note_write(&path_for_watch)
                            })
                            .ok()
                        })
                        .ok();
                    let after_check = cx
                        .update(|_window, cx| {
                            this.update(cx, |this, _cx| this.tab_replace_snapshot(&file.path))
                                .ok()
                                .flatten()
                        })
                        .ok();
                    let unconfirmed = after_check.is_none()
                        && replace_write_check_failed(before_write);
                    let after_write = after_check.flatten();
                    if unconfirmed || replace_write_requires_merge(before_write, after_write) {
                        // The bytes are already durable. Keep the warning even
                        // though the tab now needs a manual merge.
                        let durability_warning = match &outcome.status {
                            ReplaceFileStatus::Written { durability_warning } => {
                                durability_warning.clone()
                            }
                            _ => None,
                        };
                        outcome.status = ReplaceFileStatus::Conflict(tr!(
                            "文件已写入磁盘，但写入期间标签被编辑或无法复核，需人工合并",
                            "The file was written to disk, but its tab was edited or could not be rechecked during the write; manual merge required"
                        )
                        .to_owned());
                        outcome.document = None;
                        outcome.text = None;
                        if let Some(warning) = durability_warning {
                            report
                                .durability_warnings
                                .push(format!("{}: {warning}", outcome.relative.display()));
                        }
                    }
                }
                report.record(&outcome);
                outcomes.push(outcome);
                let done = index + 1;
                let _ = cx.update(|_window, cx| {
                    this.update(cx, |this, cx| {
                        if this.sidebar_search.replace().generation() == generation {
                            this.sidebar_search.replace_mut().advance(done);
                            cx.notify();
                        }
                    })
                    .ok();
                });
            }
            let cancelled = cancel.is_cancelled();
            let processed = report.processed();
            let unexecuted = total.saturating_sub(processed);
            let _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    // Always close the batch token, including generation
                    // mismatches, so later saves are not recorded as batch
                    // writes.
                    this.recent_self_writes.end_batch();
                    this.refresh_tabs_after_replace(&outcomes, window, cx);
                    if this.sidebar_search.replace().generation() != generation {
                        return;
                    }
                    this.sidebar_search
                        .replace_mut()
                        .advance(report.processed());
                    let summary =
                        report.summary(cancelled, unexecuted, &plan.query, &plan.replacement);
                    this.sidebar_search.replace_mut().finish(summary);
                    // The user may have edited the query (or options/filters)
                    // while the batch ran. Restart from the live input, never
                    // from the plan's captured query, so the sidebar and the
                    // input box cannot disagree.
                    let current_query = this.sidebar_search_input.read(cx).content.clone();
                    let current_options = this.sidebar_search.options();
                    if let Some((query, options)) =
                        replacement_refresh_target(&current_query, current_options)
                    {
                        this.restart_sidebar_search_after_replace(query, options, window, cx);
                    } else {
                        this.sidebar_search.invalidate();
                        this.sidebar_search.settled = true;
                    }
                    cx.notify();
                    // A quit requested while the batch was running waits for
                    // this published summary instead of exiting silently. The
                    // window cannot be reopened once the process exits, so keep
                    // the report in the persistent log as well.
                    if this.quit_requested
                        && let Some(summary) = this.sidebar_search.replace().summary()
                    {
                        crate::diagnostics::log_info(&format!(
                            "Replace All interrupted by quit: {summary}"
                        ));
                    }
                    this.try_finish_quit(window, cx);
                })
                .ok();
            });
        })
        .detach();
    }

    /// A watcher rescan can delete or rename files while the result list is
    /// settled. Re-run the live query against the new entry list so stale rows
    /// are no longer clickable; an in-flight search or Replace All already owns
    /// the state and will refresh/terminate on its own.
    pub(super) fn refresh_sidebar_search_after_workspace_change(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.sidebar.search_open()
            || self.sidebar_search.running()
            || self.sidebar_search.replace().running()
        {
            return;
        }
        let query = self.sidebar_search_input.read(cx).content.clone();
        if query.trim().is_empty() {
            self.sidebar_search.invalidate();
            self.sidebar_search.settled = true;
            cx.notify();
            return;
        }
        let options = self.sidebar_search.options();
        self.restart_sidebar_search_after_replace(query, options, window, cx);
    }

    fn restart_sidebar_search_after_replace(
        &mut self,
        query: String,
        options: SearchOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.sidebar.search_open() || self.search_root().is_none() {
            return;
        }
        if query.trim().is_empty() {
            self.sidebar_search.invalidate();
            self.sidebar_search.settled = true;
            return;
        }
        let generation = self.sidebar_search.begin_refresh();
        self.start_sidebar_search(generation, query, options, window, cx);
    }

    /// Refresh only clean open tabs whose file was written. Dirty, saving,
    /// externally changed and table-panel tabs were excluded from the plan and
    /// are left alone.
    pub(super) fn refresh_tabs_after_replace(
        &mut self,
        outcomes: &[ReplaceFileOutcome],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for outcome in outcomes {
            if !outcome.status.is_written() {
                continue;
            }
            let (Some(document), Some(text)) = (&outcome.document, &outcome.text) else {
                continue;
            };
            let Some(index) = self.tabs.iter().position(|tab| {
                tab.path()
                    .is_some_and(|tab_path| super::paths_match(tab_path, &outcome.path))
            }) else {
                continue;
            };
            if self
                .table_host
                .as_ref()
                .is_some_and(|host| host.tab_id == self.tabs[index].id)
            {
                continue;
            }
            if self.tabs[index].dirty
                || self.tabs[index].saving
                || self.tabs[index].external_changed
            {
                continue;
            }
            let text = text.clone();
            let mode = self.tabs[index].mode(cx);
            let editor = self.tabs[index].editor.clone();
            let viewport = editor.update(cx, |editor, cx| editor.viewport_anchor(cx));
            editor.update(cx, |editor, cx| {
                editor.set_document_path(Some(outcome.path.clone()), window, cx);
                editor.load_for_mode(text, mode, window, cx);
                editor.restore_viewport_anchor(viewport, cx);
            });
            self.tabs[index].document = Some(document.clone());
            self.tabs[index].external_reload_generation =
                self.tabs[index].external_reload_generation.wrapping_add(1);
            self.tabs[index].external_prompt_disk_revision = None;
            self.tabs[index].external_changed = false;
            self.tabs[index].write_blocked = false;
            self.tabs[index].dirty = false;
            self.tabs[index].committed_disk_revision = self.tabs[index].revision;
            self.tabs[index].session_hash = None;
            self.tabs[index].semantics.invalidate();
            self.tabs[index].outline_revision = None;
            self.tabs[index].outline_pending = None;
            self.tabs[index].outline.clear();
            self.request_open_semantics(index, window, cx);
        }
        self.update_title(window);
    }

    pub(super) fn clear_sidebar_search_query(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Clearing the query would reset the replace state and lose the only
        // report of files already written. Cancel first, keep the view, and let
        // the completion summary appear; the user can clear again afterwards.
        if self.sidebar_search.replace().running() {
            self.cancel_sidebar_replace(cx);
            return;
        }
        self.sidebar_search.clear();
        self.sidebar_search
            .set_filters(String::new(), String::new());
        self.sidebar_search.replace_mut().reset();
        self.sidebar_search_input.update(cx, |input, cx| {
            input.clear(cx);
            input.focus(window, cx);
        });
        self.sidebar_include_input
            .update(cx, |input, cx| input.clear(cx));
        self.sidebar_exclude_input
            .update(cx, |input, cx| input.clear(cx));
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

    fn render_sidebar_search_form(&self, cx: &mut Context<Self>) -> AnyElement {
        let replace = self.sidebar_search.replace();
        let replace_open = replace.open();
        let replace_running = replace.running();
        let has_query = !self.sidebar_search_input.read(cx).content.trim().is_empty();
        let enabled = has_query && !replace_running;
        let field = |id: &'static str, input: gpui::Entity<crate::app::SearchInput>| {
            div()
                .id(id)
                .debug_selector(move || id.to_owned())
                .flex()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .child(input)
        };
        div()
            .id("sidebar-search-form")
            .flex()
            .flex_col()
            .gap_1()
            .flex_none()
            .pb_1()
            .child(
                div()
                    .id("sidebar-search-include-row")
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .flex_none()
                            .w(px(30.))
                            .text_size(px(9.5))
                            .text_color(rgb(ui_muted()))
                            .child(tr!("包含", "Include")),
                    )
                    .child(field(
                        "sidebar-search-include-field",
                        self.sidebar_include_input.clone(),
                    )),
            )
            .child(
                div()
                    .id("sidebar-search-exclude-row")
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .flex_none()
                            .w(px(30.))
                            .text_size(px(9.5))
                            .text_color(rgb(ui_muted()))
                            .child(tr!("排除", "Exclude")),
                    )
                    .child(field(
                        "sidebar-search-exclude-field",
                        self.sidebar_exclude_input.clone(),
                    )),
            )
            .child(
                div()
                    .id("sidebar-search-options-row")
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        super::find_toggle(
                            "sidebar-search-case-toggle",
                            "Aa",
                            tr!("区分大小写", "Match case").into(),
                            self.sidebar_search.case_sensitive(),
                            cx.listener(|this, _, window, cx| {
                                this.toggle_sidebar_case_sensitive(window, cx)
                            }),
                        )
                        .flex_none(),
                    )
                    .child(
                        super::find_toggle(
                            "sidebar-search-word-toggle",
                            "ab|",
                            tr!("全字匹配", "Match whole word").into(),
                            self.sidebar_search.whole_word(),
                            cx.listener(|this, _, window, cx| {
                                this.toggle_sidebar_whole_word(window, cx)
                            }),
                        )
                        .flex_none(),
                    )
                    .child(
                        div()
                            .id("sidebar-search-replace-toggle")
                            .debug_selector(|| "sidebar-search-replace-toggle".to_owned())
                            .role(Role::Button)
                            .aria_label(tr!("显示替换", "Show replace"))
                            .aria_expanded(replace_open)
                            .aria_toggled(if replace_open {
                                gpui::Toggled::True
                            } else {
                                gpui::Toggled::False
                            })
                            .px_1()
                            .py_0p5()
                            .rounded(px(3.))
                            .border_1()
                            .border_color(rgb(if replace_open {
                                ui_accent()
                            } else {
                                ui_border()
                            }))
                            .bg(rgb(if replace_open {
                                ui_selection()
                            } else {
                                ui_panel_hover()
                            }))
                            .text_size(px(10.5))
                            .text_color(rgb(if replace_open { ui_ink() } else { ui_muted() }))
                            .cursor_pointer()
                            .focusable()
                            .tab_stop(true)
                            .hover(|style| style.bg(rgb(ui_panel_hover())))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_sidebar_replace(window, cx)
                            }))
                            .child(tr!("替换", "Replace")),
                    )
                    .child(div().flex_1()),
            )
            .when(replace_open, |form| {
                form.child(
                    div()
                        .id("sidebar-search-replace-row")
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(field(
                            "sidebar-search-replace-field",
                            self.sidebar_replace_input.clone(),
                        )),
                )
            })
            .when(replace_open, |form| {
                form.child(
                    div()
                        .id("sidebar-search-actions-row")
                        .flex()
                        .items_center()
                        .child(div().flex_1())
                        .child(
                            div()
                                .id("sidebar-search-replace-all")
                                .debug_selector(|| "sidebar-search-replace-all".to_owned())
                                .role(Role::Button)
                                .aria_label(tr!("全部替换", "Replace All"))
                                .flex_none()
                                .px_2()
                                .py_0p5()
                                .rounded(px(3.))
                                .border_1()
                                .border_color(rgb(if enabled { ui_accent() } else { ui_border() }))
                                .bg(rgb(ui_panel_hover()))
                                .text_size(px(10.5))
                                .text_color(rgb(if enabled { ui_accent() } else { ui_muted() }))
                                .cursor_pointer()
                                .focusable()
                                .tab_stop(true)
                                .when(enabled, |button| {
                                    button.hover(|style| style.bg(rgb(ui_selection())))
                                })
                                .on_click(cx.listener(|this, _, window, cx| {
                                    if !this.sidebar_search.replace().running()
                                        && !this
                                            .sidebar_search_input
                                            .read(cx)
                                            .content
                                            .trim()
                                            .is_empty()
                                    {
                                        this.start_sidebar_replace_all(window, cx);
                                    }
                                }))
                                .child(tr!("全部替换", "Replace All")),
                        ),
                )
            })
            .into_any_element()
    }

    pub(super) fn render_sidebar_search(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let query = self.sidebar_search_input.read(cx).content.clone();
        let has_root = self.search_root().is_some();
        let groups = self.sidebar_search.groups();
        let selected = self.sidebar_search.selected().cloned();
        let mut rows: Vec<AnyElement> = Vec::new();

        for group in groups {
            let path = group.path.clone();
            let expanded = self.sidebar_search.is_group_expanded(&path);
            let count = group.occurrence_count();
            let options = self.sidebar_search.options();
            let filename_match = group.filename_match;
            let filename_highlights = if filename_match {
                literal_highlights(&group.name, &query, &options)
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
                    let preview =
                        preview_display_text(&hit.preview, &hit.highlights, hit.occurrences);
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
                                preview = preview,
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
        let no_results = should_show_no_results(
            &self.sidebar_search,
            has_root,
            !query.trim().is_empty(),
            rows.is_empty(),
        );
        let replace = self.sidebar_search.replace();
        let status = if replace.running() {
            if replace.cancelling() {
                Some(tr!("正在取消替换…", "Cancelling replacement…").to_owned())
            } else if replace.planning() {
                Some(tr!("正在准备替换…", "Preparing replacement…").to_owned())
            } else {
                let (done, total) = replace.progress();
                Some(trf!(
                    "正在替换… {done}/{total}",
                    "Replacing… {done}/{total}",
                    done = done,
                    total = total,
                ))
            }
        } else {
            search_status_message(&self.sidebar_search)
        };
        let replace_summary = replace.summary().cloned();
        let replace_error = replace.error().cloned();

        div()
            .id("sidebar-search-surface")
            .debug_selector(|| "sidebar-search-surface".to_owned())
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .px_2()
            .pt_1()
            .child(self.render_sidebar_search_form(cx))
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
                            (self.sidebar_search.running() && !self.sidebar_search.cancelling())
                                || (replace.running() && !replace.cancelling()),
                            |line| {
                                line.child(
                                    div()
                                        .id("sidebar-search-cancel")
                                        .role(Role::Button)
                                        .aria_label(if replace.running() {
                                            tr!("取消替换", "Cancel replacement")
                                        } else {
                                            tr!("取消搜索", "Cancel search")
                                        })
                                        .flex_none()
                                        .ml_auto()
                                        .px_1()
                                        .py_0p5()
                                        .rounded(px(3.))
                                        .cursor_pointer()
                                        .text_color(rgb(ui_accent()))
                                        .hover(|style| style.bg(rgb(ui_panel_hover())))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if this.sidebar_search.replace().running() {
                                                this.cancel_sidebar_replace(cx);
                                            } else {
                                                this.cancel_sidebar_search(cx);
                                            }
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
            .when_some(replace_error, |view, error| {
                view.child(
                    div()
                        .id("sidebar-search-replace-error")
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
            .when_some(replace_summary, |view, summary| {
                view.child(
                    div()
                        .id("sidebar-search-replace-summary")
                        .role(Role::Status)
                        .mb_1()
                        .px_1()
                        .py_1()
                        .rounded(px(4.))
                        .border_1()
                        .border_color(rgb(ui_border()))
                        .text_size(px(10.))
                        .text_color(rgb(ui_muted()))
                        .child(summary),
                )
            })
            .child(
                div()
                    .id("sidebar-search-results-scroll")
                    .role(Role::List)
                    .aria_label(tr!("文件与正文搜索结果", "File and text search results"))
                    .focusable()
                    .tab_stop(true)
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
    fn workspace_literal_ranges_match_the_editor_find_engine() {
        let samples = [
            "Alpha alpha ALPHA",
            "cat Category CAT _cat cat2",
            "中文 中 文 cafe\u{301}",
            "İstanbul istanbul ß SS",
            "line one\r\nline two",
            "xaaab",
            "aaab",
            "oooze",
            "eeel",
        ];
        for text in samples {
            for query in [
                "alpha", "cat", "中", "cafe", "istanbul", "line", "\u{307}", "aab", "ooze", "eel",
            ] {
                for (case_sensitive, whole_word) in
                    [(true, false), (false, false), (true, true), (false, true)]
                {
                    let options = SearchOptions {
                        case_sensitive,
                        whole_word,
                        ..SearchOptions::default()
                    };
                    let editor_options = crate::editor::FindOptions {
                        case_sensitive,
                        whole_word,
                    };
                    assert_eq!(
                        workspace::find_literal_ranges(text, query, options.find_options()),
                        crate::editor::find_ranges_with_options(text, query, editor_options),
                        "{text:?} {query:?} case={case_sensitive} word={whole_word}"
                    );
                }
            }
        }
    }

    #[test]
    fn highlights_are_case_insensitive_and_unicode_safe() {
        let options = default_options();
        assert_eq!(
            literal_highlights("Alpha alpha", "alpha", &options),
            vec![0..5, 6..11]
        );
        assert_eq!(literal_highlights("轻墨 note", "墨", &options), vec![3..6]);
        assert!(literal_highlights("binary", "", &options).is_empty());
    }

    #[test]
    fn content_hit_without_mappable_preview_shows_an_occurrence_hint() {
        let shown = preview_display_text("prefix", &[], 2);
        assert!(shown.starts_with("prefix"));
        assert!(shown.contains('2'));
        assert!(shown.contains("命中") || shown.contains("matches"));
        // A mapped highlight needs no hint; an empty preview keeps only the
        // hint so the row is never blank.
        assert_eq!(
            preview_display_text("prefix", std::slice::from_ref(&(0..3)), 2),
            "prefix"
        );
        assert!(!preview_display_text("", &[], 1).is_empty());
    }

    #[test]
    fn replacement_refresh_uses_the_live_query_not_the_plan_query() {
        let options = SearchOptions::default();
        assert_eq!(
            replacement_refresh_target("new term", options.clone())
                .unwrap()
                .0,
            "new term"
        );
        assert!(replacement_refresh_target(" \t ", options).is_none());
    }

    #[test]
    fn groups_merge_filename_and_content_hits() {
        let root = Path::new("/tmp/inkling-search-test");
        let entries = vec![entry("notes.md"), entry("image.png"), entry("other.md")];
        let options = default_options();
        let groups = group_results(
            root,
            &entries,
            "note",
            &options,
            None,
            vec![Match {
                path: root.join("notes.md"),
                line: 3,
                preview: "A note about inline search".to_owned(),
                occurrences: 1,
                ranges: std::iter::once(2..6).collect(),
                preview_ranges: std::iter::once(2..6).collect(),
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
        let groups = group_results(
            root,
            &[entry("diagram.png")],
            "diagram",
            &default_options(),
            None,
            Vec::new(),
        );
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].name, "diagram.png");
        assert!(groups[0].matches.is_empty());
    }

    #[test]
    fn filename_and_content_filters_hide_excluded_entries() {
        let root = Path::new("/tmp/inkling-search-test");
        let options = SearchOptions {
            exclude: vec!["image.*".to_owned()],
            ..SearchOptions::default()
        };
        let filters = SearchFilters::new(&options).unwrap();
        let entries = vec![entry("notes.md"), entry("image.png")];
        let groups = group_results(root, &entries, "note", &options, Some(&filters), Vec::new());
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].name, "notes.md");

        let include_only = SearchOptions {
            include: vec!["*.png".to_owned()],
            ..SearchOptions::default()
        };
        let filters = SearchFilters::new(&include_only).unwrap();
        let groups = group_results(
            root,
            &entries,
            "note",
            &include_only,
            Some(&filters),
            Vec::new(),
        );
        assert!(groups.is_empty());
    }

    #[test]
    fn replace_progress_tracks_each_file_and_finishes_cleanly() {
        let mut state = SidebarReplaceState::default();
        let cancel = SearchCancel::new();
        state.begin_execute(cancel, 3);
        assert_eq!(state.progress(), (0, 3));
        state.advance(1);
        assert_eq!(state.progress(), (1, 3));
        state.advance(9);
        assert_eq!(state.progress(), (3, 3));
        state.finish("done".to_owned());
        assert!(!state.running());
        assert!(state.summary().is_some());
        assert!(state.error().is_none());
    }

    #[test]
    fn replace_cancel_during_planning_marks_cancelling_before_any_write() {
        let mut state = SidebarReplaceState::default();
        let cancel = SearchCancel::new();
        state.begin_plan(cancel.clone());
        assert!(state.running());
        assert!(state.planning());
        state.request_cancel();
        assert!(cancel.is_cancelled());
        assert!(state.cancelling());
        state.finish("cancelled".to_owned());
        assert!(!state.running());
        assert!(!state.planning());
        assert!(!state.cancelling());
    }

    #[test]
    fn cancelling_during_debounce_invalidates_the_pending_timer() {
        let mut state = SidebarSearchState {
            running: true,
            ..Default::default()
        };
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
            &default_options(),
            None,
            vec![
                Match {
                    path: root.join("guide.md"),
                    line: 3,
                    preview: "first needle".to_owned(),
                    occurrences: 1,
                    ranges: std::iter::once(6..12).collect(),
                    preview_ranges: std::iter::once(6..12).collect(),
                },
                Match {
                    path: root.join("guide.md"),
                    line: 9,
                    preview: "second needle".to_owned(),
                    occurrences: 1,
                    ranges: std::iter::once(7..13).collect(),
                    preview_ranges: std::iter::once(7..13).collect(),
                },
            ],
        );
        let mut state = SidebarSearchState::default();
        state.finish(groups, 1, SearchTruncation::default(), 0, 0, false);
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
            &default_options(),
            None,
            vec![Match {
                path: root.join("guide.md"),
                line: 7,
                preview: "needle line".to_owned(),
                occurrences: 1,
                ranges: std::iter::once(0..6).collect(),
                preview_ranges: std::iter::once(0..6).collect(),
            }],
        );
        let mut state = SidebarSearchState::default();
        state.finish(groups, 1, SearchTruncation::default(), 0, 0, false);
        let path = root.join("guide.md");
        assert!(state.is_group_expanded(&path));
        state.toggle_group(&path);
        assert!(!state.is_group_expanded(&path));
        state.toggle_group(&path);
        assert!(state.is_group_expanded(&path));
    }

    #[test]
    fn search_status_names_each_truncation_reason_separately() {
        let mut state = SidebarSearchState::default();
        state.finish(Vec::new(), 3, SearchTruncation::default(), 1, 0, false);
        let message = search_status_message(&state).unwrap();
        assert!(message.contains("部分文件未搜索"));
        assert!(message.contains("1 个过大"));
        assert!(message.contains("0 个无法读取"));
        assert!(!message.contains("结果数量上限"));

        let mut state = SidebarSearchState::default();
        state.finish(
            Vec::new(),
            3,
            SearchTruncation {
                result_limit: true,
                ..SearchTruncation::default()
            },
            0,
            2,
            false,
        );
        let message = search_status_message(&state).unwrap();
        assert!(message.contains("部分文件未搜索"));
        assert!(message.contains("2 个无法读取"));
        assert!(message.contains("结果数量上限"));

        let cases = [
            (
                SearchTruncation {
                    result_limit: true,
                    ..SearchTruncation::default()
                },
                "结果数量上限",
            ),
            (
                SearchTruncation {
                    time_budget: true,
                    ..SearchTruncation::default()
                },
                "时间上限",
            ),
            (
                SearchTruncation {
                    byte_budget: true,
                    ..SearchTruncation::default()
                },
                "256 MiB",
            ),
            (
                SearchTruncation {
                    file_limit: true,
                    ..SearchTruncation::default()
                },
                "文件数量上限",
            ),
            (
                SearchTruncation {
                    scan_incomplete: true,
                    ..SearchTruncation::default()
                },
                "暂时无法读取",
            ),
            (
                SearchTruncation {
                    scan_limit: true,
                    ..SearchTruncation::default()
                },
                "扫描数量或深度上限",
            ),
        ];
        for (truncation, expected) in cases {
            let mut state = SidebarSearchState::default();
            state.finish(Vec::new(), 2, truncation, 0, 0, false);
            let message = search_status_message(&state).unwrap();
            assert!(message.contains(expected), "{message}");
            if expected != "结果数量上限" {
                assert!(!message.contains("结果数量上限"), "{message}");
            }
        }
    }

    #[test]
    fn no_results_state_requires_a_complete_search() {
        let mut state = SidebarSearchState::default();
        state.finish(Vec::new(), 1, SearchTruncation::default(), 0, 0, false);
        assert!(should_show_no_results(&state, true, true, true));
        assert!(!should_show_no_results(&state, false, true, true));
        assert!(!should_show_no_results(&state, true, false, true));
        assert!(!should_show_no_results(&state, true, true, false));

        state.finish(
            Vec::new(),
            1,
            SearchTruncation {
                result_limit: true,
                ..SearchTruncation::default()
            },
            0,
            0,
            false,
        );
        assert!(
            !should_show_no_results(&state, true, true, true),
            "a truncated result set is not a proven no-match state"
        );

        state.finish(Vec::new(), 1, SearchTruncation::default(), 0, 1, false);
        assert!(
            !should_show_no_results(&state, true, true, true),
            "skipped files mean a missing match could not be ruled out"
        );
    }

    #[test]
    fn replace_write_merge_detection_covers_dirty_revision_and_saving() {
        let stable = TabReplaceSnapshot {
            id: 1,
            dirty: false,
            revision: 3,
            saving: false,
        };
        assert!(!replace_write_requires_merge(Some(stable), Some(stable)));
        assert!(replace_write_requires_merge(
            Some(stable),
            Some(TabReplaceSnapshot {
                dirty: true,
                ..stable
            })
        ));
        assert!(replace_write_requires_merge(
            Some(stable),
            Some(TabReplaceSnapshot {
                revision: 4,
                ..stable
            })
        ));
        assert!(replace_write_requires_merge(
            Some(stable),
            Some(TabReplaceSnapshot {
                saving: true,
                ..stable
            })
        ));
        assert!(!replace_write_requires_merge(Some(stable), None));
    }

    #[test]
    fn reopening_the_same_file_during_a_write_is_not_a_false_conflict() {
        let before = TabReplaceSnapshot {
            id: 1,
            dirty: false,
            revision: 7,
            saving: false,
        };
        let reopened = TabReplaceSnapshot {
            id: 2,
            dirty: false,
            revision: 0,
            saving: false,
        };
        assert!(
            !replace_write_requires_merge(Some(before), Some(reopened)),
            "a clean reopened tab has a different id and a reset revision"
        );
        assert!(replace_write_requires_merge(
            Some(before),
            Some(TabReplaceSnapshot {
                dirty: true,
                ..reopened
            })
        ));
        assert!(replace_write_check_failed(Some(before)));
        assert!(!replace_write_check_failed(None));
    }

    fn replace_outcome(status: ReplaceFileStatus, occurrences: usize) -> ReplaceFileOutcome {
        ReplaceFileOutcome {
            path: PathBuf::from("/tmp/report.md"),
            relative: PathBuf::from("report.md"),
            occurrences,
            status,
            document: None,
            text: None,
        }
    }

    #[test]
    fn replace_report_counts_a_tab_changed_during_write_as_manual_merge() {
        let mut report = ReplaceReport::default();
        report.record(&replace_outcome(
            ReplaceFileStatus::Written {
                durability_warning: None,
            },
            2,
        ));
        report.record(&replace_outcome(
            ReplaceFileStatus::Conflict("写入期间该文件在标签中被编辑，需人工合并".to_owned()),
            3,
        ));
        assert_eq!(report.processed(), 2);
        let summary = report.summary(false, 0, "needle", "hay");
        assert!(summary.contains("写入 1 个文件、2 处"));
        assert!(summary.contains("需人工合并 1 个"));
        assert!(summary.contains("report.md"));
        assert!(summary.contains("需人工合并"));
        assert!(summary.contains("查找“needle”"), "{summary}");
        assert!(summary.contains("替换为“hay”"), "{summary}");
    }

    #[test]
    fn replace_summary_keeps_planning_skips_and_remaining_files() {
        let skipped = [ReplaceSkip {
            path: PathBuf::from("/tmp/readonly.md"),
            relative: PathBuf::from("readonly.md"),
            reason: "文件为只读".to_owned(),
        }];
        let mut report = ReplaceReport::with_plan_skips(&skipped);
        report.record(&replace_outcome(
            ReplaceFileStatus::Written {
                durability_warning: None,
            },
            1,
        ));
        let summary = report.summary(true, 3, "needle", "hay");
        assert!(summary.contains("规划跳过 1 个"), "{summary}");
        assert!(summary.contains("剩余未执行 3 个"), "{summary}");
        assert!(summary.contains("readonly.md"), "{summary}");
        assert!(summary.contains("文件为只读"), "{summary}");
    }

    #[test]
    fn replace_early_failure_clears_the_previous_summary() {
        let mut replace = SidebarReplaceState::default();
        replace.finish("old summary".to_owned());
        assert!(replace.summary().is_some());
        replace.fail("new error".to_owned());
        assert!(
            replace.summary().is_none(),
            "a failed attempt must not sit beside the last successful summary"
        );
        assert!(replace.error().is_some());
    }

    #[test]
    fn replace_text_change_during_execution_cancels_the_batch() {
        let mut replace = SidebarReplaceState::default();
        let cancel = SearchCancel::new();
        replace.begin_execute(cancel.clone(), 3);
        assert!(replace.running());
        assert!(!replace.planning());
        replace.request_cancel();
        assert!(
            cancel.is_cancelled(),
            "editing the replacement after execution starts must cancel the remaining files"
        );
        assert!(replace.cancelling());
    }

    #[test]
    fn too_long_query_is_never_reported_as_no_results() {
        let mut state = SidebarSearchState::default();
        state.finish(Vec::new(), 0, SearchTruncation::default(), 0, 0, false);
        state.set_outcome_flags(SearchTruncation::default(), true);
        assert!(
            !should_show_no_results(&state, true, true, true),
            "the dedicated too-long message is the only outcome"
        );
    }

    #[test]
    fn replace_identity_line_names_the_query_and_replacement() {
        let line = replace_identity_line("needle", "hay");
        assert!(line.contains("needle"), "{line}");
        assert!(line.contains("hay"), "{line}");
        let delete = replace_identity_line("obsolete", "");
        assert!(delete.contains("obsolete"), "{delete}");
        assert!(
            delete.contains("空") || delete.contains("empty"),
            "an empty replacement must be explicit: {delete}"
        );
    }

    #[test]
    fn conflict_summary_keeps_a_durability_warning() {
        let mut report = ReplaceReport::default();
        report.record(&replace_outcome(
            ReplaceFileStatus::Conflict("需人工合并".to_owned()),
            1,
        ));
        report
            .durability_warnings
            .push("report.md: parent sync failed".to_owned());
        let summary = report.summary(false, 0, "needle", "hay");
        assert!(summary.contains("需人工合并"), "{summary}");
        assert!(
            summary.contains("parent sync failed"),
            "a committed write must keep its durability warning even when reclassified as a conflict: {summary}"
        );
    }

    #[test]
    fn replace_scope_line_names_a_file_parent_fallback() {
        let workspace = replace_scope_line(Path::new("/notes"), false);
        assert!(workspace.contains("/notes"));
        assert!(workspace.contains("工作区"));
        let fallback = replace_scope_line(Path::new("/notes/current"), true);
        assert!(fallback.contains("/notes/current"));
        assert!(fallback.contains("父目录"));
        assert!(replace_scope_acceptable(Path::new("/notes/current"), true));
        assert!(!replace_scope_acceptable(Path::new("/"), true));
        assert!(
            replace_scope_acceptable(Path::new("/"), false),
            "an explicitly opened root workspace is still the user's choice"
        );
    }
}
