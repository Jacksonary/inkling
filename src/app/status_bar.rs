//! Bottom status bar: caret position, selection size, document counts and
//! the on-disk text format.
//!
//! Counts are taken from the exact editor source. Words are runs separated by
//! Unicode whitespace; CJK text is not word-segmented, so "你好，世界" counts as
//! one word while its characters are listed separately. Character counts are
//! Unicode scalar values. Caret columns count extended grapheme clusters.
//!
//! Small documents are recounted synchronously on change. Documents and
//! selections above [`LIVE_COUNT_LIMIT`] keep the last result and recount once
//! interaction pauses; the source is copied in bounded chunks and scanned on a
//! background executor, so neither a keystroke nor a drag scans or allocates
//! the whole document on the UI thread at once.

use super::{
    A11yLiveRegion, AnnouncementGate, AnnouncementKind, ui_border, ui_muted, ui_panel, ui_tertiary,
};
use crate::editor::Editor;
use gpui::{
    App, AsyncApp, Context, Div, Entity, EntityId, IntoElement, Render, Role, SharedString,
    Stateful, Subscription, WeakEntity, Window, div, prelude::*, px, rgb,
};
use std::{
    cell::Cell,
    ops::Range,
    time::{Duration, Instant},
};

/// Documents/selections larger than this many source bytes defer the scan.
pub(super) const LIVE_COUNT_LIMIT: usize = 256 * 1024;
const COUNT_DEBOUNCE: Duration = Duration::from_millis(180);
const SELECTION_DEBOUNCE: Duration = Duration::from_millis(120);
/// Quiet interval before the polite status announcement is published. A
/// changed publishable value restarts the window, so a burst of edits is
/// spoken once after the user settles. Caret and selection movement never
/// restarts it, so a ready summary still announces while the user arrows
/// around.
const STATUS_ANNOUNCE_DEBOUNCE: Duration = Duration::from_millis(200);
/// Upper bound on one UI-thread source copy while feeding a background scan.
const COPY_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Encoding {
    Utf8,
    Utf8Bom,
}

impl Encoding {
    fn label(self) -> &'static str {
        match self {
            Self::Utf8 => "UTF-8",
            Self::Utf8Bom => "UTF-8 BOM",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LineEnding {
    Lf,
    Crlf,
    Mixed,
}

impl LineEnding {
    fn label(self) -> &'static str {
        match self {
            Self::Lf => "LF",
            Self::Crlf => "CRLF",
            Self::Mixed => tr!("混合", "Mixed"),
        }
    }
}

/// The active document as far as the status bar is concerned. `tab_id` pins a
/// delayed scan to the tab that started it, so switching tabs (or a recycled
/// editor entity id) cannot apply another tab's count or selection result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Source {
    pub(super) tab_id: u64,
    pub(super) editor: Entity<Editor>,
    pub(super) encoding: Encoding,
    pub(super) line_ending: LineEnding,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Counts {
    pub(super) words: usize,
    pub(super) chars: usize,
}

/// Selection character count as displayed. `Counting` means a large selection
/// is waiting for its deferred pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum SelectionSize {
    #[default]
    None,
    Counting,
    Chars(usize),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Snapshot {
    pub(super) document_open: bool,
    pub(super) line: usize,
    pub(super) column: usize,
    pub(super) selection: SelectionSize,
    /// `None` while a large document's deferred count has not finished.
    pub(super) counts: Option<Counts>,
    pub(super) encoding: Option<Encoding>,
    pub(super) line_ending: Option<LineEnding>,
}

/// One addressable value in the status bar's accessibility tree.
///
/// Render builds each value into an element through
/// [`status_value_element`] -> [`apply_status_value_attrs`], and the offline
/// tests call that same production path and project the resulting element's
/// AccessKit properties. The accessible label/value therefore cannot drift
/// from the text a sighted user sees. The status bar previously exposed only a
/// static parent label; these values make the caret, selection, counts and
/// text format reachable as individual `Label` nodes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct StatusValue {
    /// Stable element and accessibility id, also used as the debug selector.
    id: &'static str,
    /// Spoken category name (caret, selection, word count, ...).
    name: &'static str,
    /// The actual value, identical to the visible text.
    text: String,
}

impl StatusValue {
    fn new(id: &'static str, name: &'static str, text: impl Into<String>) -> Self {
        Self {
            id,
            name,
            text: text.into(),
        }
    }

    /// Spoken label combines the category with the live value, so assistive
    /// technology announces actual numbers even when it ignores `value` on a
    /// static label node.
    fn accessibility_label(&self) -> String {
        format!("{}: {}", self.name, self.text)
    }

    /// Accessible attributes for this value. Render consumes exactly this
    /// struct through [`apply_status_value_attrs`], so the offline assertions
    /// inspect the production element instead of a parallel test-only copy.
    fn attrs(&self) -> StatusValueAttrs {
        StatusValueAttrs {
            id: self.id,
            role: Role::Label,
            label: self.accessibility_label(),
            value: self.text.clone(),
        }
    }
}

/// Accessible attributes shared verbatim by the production element and the
/// offline assertions. [`apply_status_value_attrs`] is the only production
/// function that applies them; tests call it on a real [`Div`] and read the
/// projected AccessKit node, so changing the render without changing the
/// struct (or the reverse) fails the status-bar tests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct StatusValueAttrs {
    pub(super) id: &'static str,
    pub(super) role: Role,
    pub(super) label: String,
    pub(super) value: String,
}

/// All values exposed by the status bar in document order. `None` means the
/// value is not rendered (no document, or no selection).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct StatusValues {
    pub(super) cursor: Option<StatusValue>,
    pub(super) selection: Option<StatusValue>,
    pub(super) words: Option<StatusValue>,
    pub(super) chars: Option<StatusValue>,
    pub(super) encoding: Option<StatusValue>,
    pub(super) line_ending: Option<StatusValue>,
}

impl StatusValues {
    #[cfg(test)]
    fn all(&self) -> impl Iterator<Item = &StatusValue> {
        [
            &self.cursor,
            &self.selection,
            &self.words,
            &self.chars,
            &self.encoding,
            &self.line_ending,
        ]
        .into_iter()
        .flatten()
    }

    /// Text for the polite live region. Only low-frequency values enter an
    /// atomic announcement; caret and selection change on every keystroke or
    /// mouse move and remain available as individual `Label` nodes instead.
    pub(super) fn announcement(&self) -> String {
        let separator = match crate::i18n::lang() {
            crate::i18n::Lang::ZhHans => "，",
            crate::i18n::Lang::En => ", ",
        };
        [&self.words, &self.chars, &self.encoding, &self.line_ending]
            .into_iter()
            .flatten()
            .map(StatusValue::accessibility_label)
            .collect::<Vec<_>>()
            .join(separator)
    }
}

/// Accessible state of the status bar's root node.
///
/// The root used to carry only a static "document status" label, which CI
/// cannot verify against the real AccessKit tree (hosted runners have no
/// adapter). Render applies this state through [`apply_status_root_attrs`],
/// and the offline test calls that same production function on a real [`Div`]
/// and reads its projected AccessKit node. The `Status` role and the
/// debounced, low-frequency summary of actual values are therefore asserted
/// without a platform adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct StatusAccessibilityState {
    pub(super) role: Role,
    /// Low-frequency summary (counts, encoding, line endings) or the localized
    /// "no document" text. Caret and selection never enter this label.
    pub(super) label: String,
    /// Static category description. It deliberately does not repeat `label`,
    /// so screen readers do not read the live values twice. With no document
    /// it keeps only the category text instead of repeating "No document".
    pub(super) description: String,
}

/// Visible/accessible summary of the status bar. For a deferred count this is
/// the placeholder text the user sees; it is not published to the live region.
fn status_root_label(snapshot: &Snapshot) -> String {
    if !snapshot.document_open {
        return tr!("无文档", "No document").to_owned();
    }
    status_values(snapshot).announcement()
}

/// Message the polite live region may publish.
///
/// A deferred count renders `…` for words and characters. Announcing that
/// placeholder would read no useful value and, because the string stays the
/// same across keystrokes, the old timer would fire while the user is still
/// typing. `None` tells the announcer to cancel any pending message and wait
/// for real counts instead.
fn status_live_message(snapshot: &Snapshot) -> Option<String> {
    if !snapshot.document_open {
        return Some(tr!("无文档", "No document").to_owned());
    }
    snapshot
        .counts
        .map(|_| status_values(snapshot).announcement())
}

fn status_bar_accessibility_state(snapshot: &Snapshot) -> StatusAccessibilityState {
    let description = if snapshot.document_open {
        tr!(
            "文档状态：光标位置、选区、字数、编码和换行",
            "Document status: caret, selection, word count, encoding and line endings"
        )
        .to_owned()
    } else {
        // Keep only the category; repeating the "No document" label here would
        // make screen readers announce the same phrase twice.
        tr!("文档状态", "Document status").to_owned()
    };
    StatusAccessibilityState {
        role: Role::Status,
        label: status_root_label(snapshot),
        description,
    }
}

fn status_values(snapshot: &Snapshot) -> StatusValues {
    if !snapshot.document_open {
        return StatusValues::default();
    }
    let selection = match snapshot.selection {
        SelectionSize::None => None,
        SelectionSize::Counting => Some(StatusValue::new(
            "status-bar-selection",
            tr!("选区", "Selection"),
            tr!("已选 …", "Selected …"),
        )),
        SelectionSize::Chars(count) => Some(StatusValue::new(
            "status-bar-selection",
            tr!("选区", "Selection"),
            trf!("已选 {count} 字符", "{count} selected", count = count),
        )),
    };
    let words = StatusValue::new(
        "status-bar-word-count",
        tr!("字数", "Word count"),
        match snapshot.counts {
            Some(counts) => trf!("{count} 字", "{count} words", count = counts.words),
            None => "…".to_owned(),
        },
    );
    let chars = StatusValue::new(
        "status-bar-char-count",
        tr!("字符数", "Character count"),
        match snapshot.counts {
            Some(counts) => trf!("{count} 字符", "{count} chars", count = counts.chars),
            None => "…".to_owned(),
        },
    );
    StatusValues {
        cursor: Some(StatusValue::new(
            "status-bar-cursor",
            tr!("光标位置", "Caret position"),
            trf!(
                "行 {line}:{column}",
                "Ln {line}:{column}",
                line = snapshot.line,
                column = snapshot.column
            ),
        )),
        selection,
        words: Some(words),
        chars: Some(chars),
        encoding: Some(StatusValue::new(
            "status-bar-encoding",
            tr!("编码", "Encoding"),
            snapshot.encoding.map_or("", Encoding::label),
        )),
        line_ending: Some(StatusValue::new(
            "status-bar-line-ending",
            tr!("换行", "Line endings"),
            snapshot.line_ending.map_or("", LineEnding::label),
        )),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Signature {
    revision: u64,
    cursor: (usize, usize),
    selection: (usize, usize),
}

/// Whether the announcement quiet window should restart. Only a source
/// revision change is content activity; caret and selection movement keeps a
/// ready message's pending timer untouched.
fn announcement_activity(previous: Option<Signature>, next: Option<Signature>) -> bool {
    previous.map(|signature| signature.revision) != next.map(|signature| signature.revision)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CursorCache {
    revision: u64,
    cursor: (usize, usize),
    display: (usize, usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SelectionCache {
    revision: u64,
    range: (usize, usize),
    size: SelectionSize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StatusLiveUpdate {
    /// The message is already published, pending, or empty.
    Idle,
    /// Publish the newest message after the given quiet interval.
    Wait(Duration),
}

/// Debounces the status bar's polite live region.
///
/// It reuses [`AnnouncementGate`] to deduplicate identical messages. Only a
/// document revision change (content activity) restarts the quiet window for
/// an unchanged message: editing a large document renders a `…` placeholder
/// whose text does not change across keystrokes, so string equality alone
/// would let an old timer fire mid-typing. Caret and selection movement is not
/// content activity and leaves a ready message's timer untouched, so arrowing
/// around cannot postpone a settled announcement. The status bar never feeds
/// that placeholder into this announcer.
#[derive(Default)]
struct StatusLiveAnnouncer {
    gate: AnnouncementGate,
    published: SharedString,
    pending: Option<SharedString>,
}

impl StatusLiveAnnouncer {
    /// `content_changed` is true when the document revision changed since the
    /// last observation. It restarts the quiet window for the same message;
    /// caret and selection movement passes false and keeps the existing timer.
    fn update(
        &mut self,
        message: &SharedString,
        content_changed: bool,
        now: Instant,
    ) -> StatusLiveUpdate {
        if self.published.as_ref() == message.as_ref() {
            self.pending = None;
            return StatusLiveUpdate::Idle;
        }
        if self.pending.as_ref() == Some(message) {
            return if content_changed {
                StatusLiveUpdate::Wait(STATUS_ANNOUNCE_DEBOUNCE)
            } else {
                StatusLiveUpdate::Idle
            };
        }
        if self
            .gate
            .plan(AnnouncementKind::Location, message, now)
            .is_none()
        {
            // The value returned to the last announced state; drop the pending
            // announcement instead of speaking the same thing again.
            self.pending = None;
            return StatusLiveUpdate::Idle;
        }
        self.pending = Some(message.clone());
        StatusLiveUpdate::Wait(STATUS_ANNOUNCE_DEBOUNCE)
    }

    fn take_pending(&mut self, now: Instant) -> Option<SharedString> {
        let message = self.pending.take()?;
        if self.published.as_ref() == message.as_ref() {
            return None;
        }
        self.gate
            .commit(AnnouncementKind::Location, message.clone(), now);
        self.published = message.clone();
        Some(message)
    }

    /// Forget a pending placeholder or stale summary. The published message
    /// stays committed so the next real value is not rate-limited away.
    fn cancel_pending(&mut self) {
        self.pending = None;
    }
}

pub(super) struct StatusBar {
    source: Option<Source>,
    _subscription: Option<Subscription>,
    counts: Option<(u64, Counts)>,
    pending_revision: Option<u64>,
    count_generation: u64,
    _count_task: Option<gpui::Task<()>>,
    selection: Option<SelectionCache>,
    selection_generation: u64,
    _selection_task: Option<gpui::Task<()>>,
    cursor_cache: Cell<Option<CursorCache>>,
    last_signature: Option<Signature>,
    live_announcement: StatusLiveAnnouncer,
    live_message: SharedString,
    live_generation: u64,
    _live_task: Option<gpui::Task<()>>,
    #[cfg(test)]
    cursor_scans: Cell<usize>,
    #[cfg(test)]
    selection_scans: Cell<usize>,
}

impl Default for StatusBar {
    fn default() -> Self {
        Self {
            source: None,
            _subscription: None,
            counts: None,
            pending_revision: None,
            count_generation: 0,
            _count_task: None,
            selection: None,
            selection_generation: 0,
            _selection_task: None,
            cursor_cache: Cell::new(None),
            last_signature: None,
            live_announcement: StatusLiveAnnouncer::default(),
            live_message: SharedString::default(),
            live_generation: 0,
            _live_task: None,
            #[cfg(test)]
            cursor_scans: Cell::new(0),
            #[cfg(test)]
            selection_scans: Cell::new(0),
        }
    }
}

impl StatusBar {
    /// Install the active document. Replacing the editor drops the previous
    /// observer, caches and pending scans; unchanged sources are a cheap no-op.
    pub(super) fn set_source(&mut self, source: Option<Source>, cx: &mut Context<Self>) {
        if self.source == source {
            return;
        }
        let previous_editor = self.source.as_ref().map(|source| source.editor.clone());
        let next_editor = source.as_ref().map(|source| source.editor.clone());
        self.source = source;
        self.counts = None;
        self.pending_revision = None;
        self.count_generation = self.count_generation.wrapping_add(1);
        self._count_task = None;
        self.selection = None;
        self.selection_generation = self.selection_generation.wrapping_add(1);
        self._selection_task = None;
        self.cursor_cache.set(None);
        self.last_signature = None;
        self.live_announcement = StatusLiveAnnouncer::default();
        self.live_message = SharedString::default();
        self.live_generation = self.live_generation.wrapping_add(1);
        self._live_task = None;
        if previous_editor != next_editor {
            self._subscription = self.source.as_ref().map(|source| {
                let editor = source.editor.clone();
                cx.observe(&editor, |this, _, cx| this.observe_editor(cx))
            });
        }
        self.ensure_counts(cx);
        self.ensure_selection(cx);
    }

    /// Current values for rendering and diagnostics. Counts may be absent
    /// while a large document's or selection's deferred pass is running.
    pub(super) fn snapshot(&self, cx: &App) -> Snapshot {
        let Some(source) = self.source.as_ref() else {
            return Snapshot::default();
        };
        let editor = source.editor.read(cx);
        let (line, column) = self.cursor_line_column(cx);
        let counts = self
            .counts
            .as_ref()
            .filter(|(revision, _)| *revision == editor.source_revision())
            .map(|(_, counts)| *counts);
        Snapshot {
            document_open: true,
            line,
            column,
            selection: self.selection_size(cx),
            counts,
            encoding: Some(source.encoding),
            line_ending: Some(source.line_ending),
        }
    }

    /// The full status-bar element tree for the current state. Render calls
    /// this, so the window cannot pass a snapshot other than
    /// `self.snapshot(cx)`. The required offline tests project the same
    /// builders the returned tree mounts.
    fn status_bar_element(&self, cx: &App) -> StatusBarElements {
        status_bar_root_element(&self.snapshot(cx), self.live_message.clone())
    }

    fn signature(&self, cx: &App) -> Option<Signature> {
        let source = self.source.as_ref()?;
        let editor = source.editor.read(cx);
        let selection = editor.selection_range(cx);
        Some(Signature {
            revision: editor.source_revision(),
            cursor: editor.cursor_source_position(),
            selection: (selection.start, selection.end),
        })
    }

    /// Cached 1-based grapheme position. The raw byte position is cheap, so a
    /// caret blink or unrelated repaint reuses the last grapheme count.
    fn cursor_line_column(&self, cx: &App) -> (usize, usize) {
        let Some(source) = self.source.as_ref() else {
            return (0, 0);
        };
        let editor = source.editor.read(cx);
        let revision = editor.source_revision();
        let cursor = editor.cursor_source_position();
        if let Some(cached) = self.cursor_cache.get()
            && cached.revision == revision
            && cached.cursor == cursor
        {
            return cached.display;
        }
        let display = editor.cursor_line_column();
        #[cfg(test)]
        self.cursor_scans.set(self.cursor_scans.get() + 1);
        self.cursor_cache.set(Some(CursorCache {
            revision,
            cursor,
            display,
        }));
        display
    }

    fn selection_size(&self, cx: &App) -> SelectionSize {
        let Some(source) = self.source.as_ref() else {
            return SelectionSize::None;
        };
        let editor = source.editor.read(cx);
        let range = editor.selection_range(cx);
        if range.start == range.end {
            return SelectionSize::None;
        }
        self.selection
            .filter(|cached| {
                cached.revision == editor.source_revision()
                    && cached.range == (range.start, range.end)
            })
            .map_or(SelectionSize::Counting, |cached| cached.size)
    }

    fn observe_editor(&mut self, cx: &mut Context<Self>) {
        let signature = self.signature(cx);
        let changed = signature != self.last_signature;
        let content_changed = announcement_activity(self.last_signature, signature);
        if changed {
            self.last_signature = signature;
        }
        // Both scans are keyed by revision/range, so a caret blink or scroll
        // does not trigger any projection work.
        self.ensure_counts(cx);
        self.ensure_selection(cx);
        if changed {
            // Only content changes restart the announcement quiet window;
            // caret and selection movement leaves a ready summary's timer
            // alone.
            self.sync_live_from_snapshot(content_changed, cx);
            cx.notify();
        }
    }

    fn ensure_selection(&mut self, cx: &mut Context<Self>) {
        let Some(source) = self.source.as_ref() else {
            return;
        };
        let editor = source.editor.clone();
        let tab_id = source.tab_id;
        let revision = editor.read(cx).source_revision();
        let range = editor.read(cx).selection_range(cx);
        let key = (range.start, range.end);
        if range.start == range.end {
            if self
                .selection
                .is_some_and(|cached| cached.revision == revision && cached.range == key)
            {
                return;
            }
            self.selection_generation = self.selection_generation.wrapping_add(1);
            self._selection_task = None;
            self.selection = Some(SelectionCache {
                revision,
                range: key,
                size: SelectionSize::None,
            });
            return;
        }
        if self
            .selection
            .is_some_and(|cached| cached.revision == revision && cached.range == key)
        {
            return;
        }
        if !should_defer(range.end - range.start) {
            let chars = editor.read(cx).selection_char_count();
            #[cfg(test)]
            self.selection_scans.set(self.selection_scans.get() + 1);
            self.selection_generation = self.selection_generation.wrapping_add(1);
            self._selection_task = None;
            self.selection = Some(SelectionCache {
                revision,
                range: key,
                size: SelectionSize::Chars(chars),
            });
            return;
        }
        // Large selections count only after a pause. Replacing the task drops
        // any older drag result before it can reach the cache.
        self.selection = Some(SelectionCache {
            revision,
            range: key,
            size: SelectionSize::Counting,
        });
        self.selection_generation = self.selection_generation.wrapping_add(1);
        let generation = self.selection_generation;
        let editor_id = editor.entity_id();
        let executor = cx.background_executor().clone();
        self._selection_task = Some(cx.spawn(async move |mut this, cx| {
            executor.timer(SELECTION_DEBOUNCE).await;
            let Some(text) = copy_source_range(
                &mut this,
                cx,
                tab_id,
                editor_id,
                revision,
                range.start..range.end,
            )
            .await
            else {
                return;
            };
            let chars = executor.spawn(async move { text.chars().count() }).await;
            _ = this.update(cx, |this, cx| {
                if this.selection_generation != generation {
                    return;
                }
                let Some(cached) = this.selection.as_mut() else {
                    return;
                };
                if cached.revision != revision || cached.range != key {
                    return;
                }
                cached.size = SelectionSize::Chars(chars);
                this._selection_task = None;
                #[cfg(test)]
                this.selection_scans.set(this.selection_scans.get() + 1);
                cx.notify();
            });
        }));
    }

    fn ensure_counts(&mut self, cx: &mut Context<Self>) {
        let Some(source) = self.source.as_ref() else {
            return;
        };
        let editor = source.editor.clone();
        let tab_id = source.tab_id;
        let revision = editor.read(cx).source_revision();
        if self
            .counts
            .as_ref()
            .is_some_and(|(cached, _)| *cached == revision)
        {
            return;
        }
        let bytes = editor.read(cx).source_len();
        if !should_defer(bytes) {
            let text = editor.read(cx).text(cx);
            self.counts = Some((revision, count_text(&text)));
            self.pending_revision = None;
            self.count_generation = self.count_generation.wrapping_add(1);
            self._count_task = None;
            return;
        }
        if self.pending_revision == Some(revision) {
            return;
        }
        self.pending_revision = Some(revision);
        self.count_generation = self.count_generation.wrapping_add(1);
        let generation = self.count_generation;
        let editor_id = editor.entity_id();
        let executor = cx.background_executor().clone();
        self._count_task = Some(cx.spawn(async move |mut this, cx| {
            executor.timer(COUNT_DEBOUNCE).await;
            let Some(text) =
                copy_source_range(&mut this, cx, tab_id, editor_id, revision, 0..bytes).await
            else {
                return;
            };
            let counts = executor.spawn(async move { count_text(&text) }).await;
            _ = this.update(cx, |this, cx| {
                if this.count_generation != generation || this.pending_revision != Some(revision) {
                    return;
                }
                this.pending_revision = None;
                this.counts = Some((revision, counts));
                this._count_task = None;
                // Counts complete without a signature change; publish the real
                // summary now instead of waiting for an unrelated repaint.
                this.sync_live_from_snapshot(false, cx);
                cx.notify();
            });
        }));
    }

    /// Publish a changed low-frequency status message through the polite live
    /// region, but only after the quiet interval. The visible values and the
    /// root accessible label update immediately; only the announcement waits.
    ///
    /// A deferred count (`counts == None`) is not publishable: its visible
    /// summary is a `…` placeholder. Cancel any older timer so a burst of
    /// keystrokes cannot announce either the placeholder or a stale summary.
    fn sync_live_announcement(
        &mut self,
        snapshot: &Snapshot,
        activity: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(message) = status_live_message(snapshot) else {
            self.live_announcement.cancel_pending();
            self.live_generation = self.live_generation.wrapping_add(1);
            self._live_task = None;
            return;
        };
        let message: SharedString = message.into();
        match self
            .live_announcement
            .update(&message, activity, Instant::now())
        {
            StatusLiveUpdate::Idle => {}
            StatusLiveUpdate::Wait(delay) => {
                self.live_generation = self.live_generation.wrapping_add(1);
                let generation = self.live_generation;
                self._live_task = None;
                let executor = cx.background_executor().clone();
                self._live_task = Some(cx.spawn(async move |this, cx| {
                    executor.timer(delay).await;
                    let _ = this.update(cx, |this, cx| {
                        if this.live_generation != generation {
                            return;
                        }
                        this._live_task = None;
                        let Some(message) = this.live_announcement.take_pending(Instant::now())
                        else {
                            return;
                        };
                        this.live_message = message;
                        cx.notify();
                    });
                }));
            }
        }
    }

    fn sync_live_from_snapshot(&mut self, activity: bool, cx: &mut Context<Self>) {
        let snapshot = self.snapshot(cx);
        self.sync_live_announcement(&snapshot, activity, cx);
    }

    #[cfg(test)]
    pub(super) fn cursor_scan_count(&self) -> usize {
        self.cursor_scans.get()
    }

    #[cfg(test)]
    pub(super) fn selection_scan_count(&self) -> usize {
        self.selection_scans.get()
    }
}

impl Render for StatusBar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_counts(cx);
        self.ensure_selection(cx);
        let signature = self.signature(cx);
        let content_changed = announcement_activity(self.last_signature, signature);
        self.last_signature = signature;
        let snapshot = self.snapshot(cx);
        // A repaint normally follows observe_editor, which already applied the
        // activity reset. Comparing signatures here covers renders that were
        // queued before the observation ran; only content changes restart the
        // quiet window, so a caret blink or arrow key does not postpone
        // announcements.
        self.sync_live_announcement(&snapshot, content_changed, cx);
        self.status_bar_element(cx).root
    }
}

/// The status-bar tree Render mounts. `root` is the element returned from
/// `Render`; `values` and `live_message` are the exact inputs the root's
/// builders consume, so the required offline test projects the production
/// nodes instead of a test-only mirror.
struct StatusBarElements {
    root: Stateful<Div>,
    #[cfg(test)]
    values: StatusValues,
    #[cfg(test)]
    live: A11yLiveRegion,
}

/// The single live-region element builder. The root mounts its output and the
/// required test projects the same constructor.
fn status_bar_live_region(message: SharedString) -> A11yLiveRegion {
    A11yLiveRegion::new("status-bar-live", message)
}

/// Render the deployed status-value nodes. Render and the required offline
/// tests both call this builder, so the test projects the exact elements the
/// window assembles instead of a test-only mirror.
struct StatusValueElements {
    cursor: Option<Stateful<Div>>,
    selection: Option<Stateful<Div>>,
    words: Option<Stateful<Div>>,
    chars: Option<Stateful<Div>>,
    encoding: Option<Stateful<Div>>,
    line_ending: Option<Stateful<Div>>,
}

fn status_value_elements(values: &StatusValues) -> StatusValueElements {
    StatusValueElements {
        cursor: values.cursor.clone().map(status_value_element),
        selection: values.selection.clone().map(status_value_element),
        words: values.words.clone().map(status_value_element),
        chars: values.chars.clone().map(status_value_element),
        encoding: values.encoding.clone().map(status_value_element),
        line_ending: values.line_ending.clone().map(status_value_element),
    }
}

/// Build the whole status bar. Render returns `root`; the required offline
/// test projects this same tree, so the root's role/label/description, its six
/// value children and the live-region child all come from the exact elements
/// the window assembles.
fn status_bar_root_element(snapshot: &Snapshot, live_message: SharedString) -> StatusBarElements {
    let values = status_values(snapshot);
    let a11y = status_bar_accessibility_state(snapshot);
    let elements = status_value_elements(&values);
    let left = div()
        .debug_selector(|| "status-bar-left".to_owned())
        .flex()
        .items_center()
        .gap_2()
        .min_w_0()
        .overflow_hidden()
        .when_some(elements.cursor, |row, value| row.child(value))
        .when_some(elements.selection, |row, value| row.child(value))
        .when(!snapshot.document_open, |row| {
            row.child(tr!("无文档", "No document"))
        });
    let right = div()
        .debug_selector(|| "status-bar-right".to_owned())
        .flex()
        .items_center()
        .gap_2()
        .min_w_0()
        .overflow_hidden()
        .when(snapshot.document_open, |row| {
            row.child(elements.words.expect("open document exposes a word count"))
                .child(dim_separator())
                .child(elements.chars.expect("open document exposes a char count"))
                .child(dim_separator())
                .child(
                    elements
                        .encoding
                        .expect("open document exposes an encoding"),
                )
                .child(dim_separator())
                .child(
                    elements
                        .line_ending
                        .expect("open document exposes line endings"),
                )
        });
    let live = status_bar_live_region(live_message.clone());
    let root = apply_status_root_attrs(div(), &a11y)
        .debug_selector(|| "status-bar".to_owned())
        .flex()
        .flex_none()
        .items_center()
        .justify_between()
        .gap_4()
        .h(px(24.))
        .min_w_0()
        .overflow_hidden()
        .px_3()
        .border_t_1()
        .border_color(rgb(ui_border()))
        .bg(rgb(ui_panel()))
        .text_size(px(10.5))
        .text_color(rgb(ui_muted()))
        .child(left)
        .child(right)
        .child(
            div()
                .debug_selector(|| "status-bar-live".to_owned())
                .absolute()
                .top_0()
                .left_0()
                .child(live.clone()),
        );
    StatusBarElements {
        root,
        #[cfg(test)]
        values,
        #[cfg(test)]
        live,
    }
}

/// The single production entry point for a status value's accessible
/// attributes. Render calls it through [`status_value_element`], and the
/// required offline tests call it on a real [`Div`] and project the resulting
/// AccessKit node, so removing an attribute here fails a test.
fn apply_status_value_attrs(element: Div, attrs: &StatusValueAttrs) -> Stateful<Div> {
    element
        .id(attrs.id)
        .role(attrs.role)
        .accessibility_id(attrs.id)
        .aria_label(attrs.label.clone())
        .aria_value(attrs.value.clone())
}

/// The single production entry point for the status bar root's accessible
/// attributes. Render applies it to the root element below; the required
/// offline test applies it to a real [`Div`] and reads the projected node.
fn apply_status_root_attrs(element: Div, state: &StatusAccessibilityState) -> Stateful<Div> {
    element
        .id("status-bar")
        .role(state.role)
        .aria_label(state.label.clone())
        .aria_description(state.description.clone())
}

/// Render one addressable status value. The element consumes the same
/// [`StatusValueAttrs`] the offline assertions inspect, so the production
/// semantics cannot drift into a test-only mirror.
fn status_value_element(value: StatusValue) -> Stateful<Div> {
    let attrs = value.attrs();
    let id = attrs.id;
    apply_status_value_attrs(div(), &attrs)
        .debug_selector(move || id.to_owned())
        .min_w_0()
        .truncate()
        .child(value.text)
}

/// Copy a source range in bounded slices, yielding between copies. The scan
/// itself still runs on the background executor; this only avoids one large
/// UI-thread allocation when the debounce expires. Every chunk rechecks the
/// originating tab and editor identity, so a delayed scan cannot apply after a
/// tab switch even if the old editor entity id is later reused.
async fn copy_source_range(
    this: &mut WeakEntity<StatusBar>,
    cx: &mut AsyncApp,
    tab_id: u64,
    editor_id: EntityId,
    revision: u64,
    range: Range<usize>,
) -> Option<String> {
    let mut text = String::new();
    let mut offset = range.start;
    while offset < range.end {
        let chunk_end = (offset + COPY_CHUNK_BYTES).min(range.end);
        let chunk = this.update(cx, |this, cx| {
            let source = this.source.as_ref()?;
            if source.tab_id != tab_id || source.editor.entity_id() != editor_id {
                return None;
            }
            let editor = source.editor.read(cx);
            (editor.source_revision() == revision)
                .then(|| editor.source_text_range(offset..chunk_end))
        });
        let Ok(Some(chunk)) = chunk else {
            return None;
        };
        if chunk.is_empty() {
            return None;
        }
        offset += chunk.len();
        text.push_str(&chunk);
        cx.background_executor()
            .timer(Duration::from_millis(0))
            .await;
    }
    Some(text)
}

fn dim_separator() -> impl IntoElement {
    div().text_color(rgb(ui_tertiary())).child("·")
}

fn should_defer(bytes: usize) -> bool {
    bytes > LIVE_COUNT_LIMIT
}

fn count_text(text: &str) -> Counts {
    Counts {
        words: text.split_whitespace().count(),
        chars: text.chars().count(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor::Mode;
    use gpui::{Focusable, TestAppContext, VisualTestContext};

    /// Project the a11y attributes the production element would publish.
    /// GPUI exposes this through the public `Element` trait, so the required
    /// tests inspect the real rendered element instead of the model alone.
    fn projected_node(element: &impl gpui::Element) -> gpui::accesskit::Node {
        let role = element
            .a11y_role()
            .expect("status element exposes an accessibility role");
        let mut node = gpui::accesskit::Node::new(role);
        element.write_a11y_info(&mut node);
        node
    }

    #[test]
    fn counts_use_unicode_whitespace_without_segmenting_cjk() {
        let text = "Hello 世界\n你好，世界\tend";
        let counts = count_text(text);
        assert_eq!(counts.words, 4);
        assert_eq!(counts.chars, text.chars().count());
        assert_eq!(count_text("").words, 0);
        assert_eq!(count_text("   \n\t").words, 0);
    }

    #[test]
    fn only_large_sources_defer_the_count_scan() {
        assert!(!should_defer(LIVE_COUNT_LIMIT));
        assert!(should_defer(LIVE_COUNT_LIMIT + 1));
    }

    #[test]
    fn line_ending_labels_distinguish_mixed_from_crlf() {
        assert_eq!(LineEnding::Lf.label(), "LF");
        assert_eq!(LineEnding::Crlf.label(), "CRLF");
        assert_eq!(LineEnding::Mixed.label(), tr!("混合", "Mixed"));
    }

    fn open_snapshot() -> Snapshot {
        Snapshot {
            document_open: true,
            line: 12,
            column: 7,
            selection: SelectionSize::Chars(5),
            counts: Some(Counts {
                words: 9,
                chars: 42,
            }),
            encoding: Some(Encoding::Utf8),
            line_ending: Some(LineEnding::Crlf),
        }
    }

    /// Build a live-region message through the production formatter so the
    /// announcer tests do not pin localized copy.
    fn live_message_for(words: usize, chars: usize, line_ending: LineEnding) -> SharedString {
        let snapshot = Snapshot {
            document_open: true,
            line: 1,
            column: 1,
            selection: SelectionSize::None,
            counts: Some(Counts { words, chars }),
            encoding: Some(Encoding::Utf8),
            line_ending: Some(line_ending),
        };
        status_values(&snapshot).announcement().into()
    }

    #[test]
    fn status_values_expose_live_numbers_to_assistive_technology() {
        let values = status_values(&open_snapshot());
        let elements = status_value_elements(&values);

        // The required gate projects the deployed elements built by the same
        // `status_value_elements` builder Render consumes, then reads AccessKit
        // exactly as the renderer does. Deleting `.aria_label`, `.aria_value`
        // or `.accessibility_id` from the production path makes these
        // assertions fail.
        let cursor_value = values.cursor.as_ref().expect("caret value");
        let cursor_attrs = cursor_value.attrs();
        let cursor_node = projected_node(elements.cursor.as_ref().expect("caret value"));
        assert_eq!(cursor_node.role(), Role::Label);
        let cursor_label = cursor_node.label().expect("caret label");
        assert!(
            cursor_label.contains("12:7"),
            "caret label must carry the actual position: {cursor_label:?}"
        );
        // The visible text is "行 12:7" under ZhHans and "Ln 12:7" under En.
        // Assert the number against the document state, then require the
        // projected node to publish the production value verbatim, so this
        // stays language-neutral.
        assert!(
            cursor_attrs.value.contains("12:7"),
            "caret value must carry the actual position: {:?}",
            cursor_attrs.value
        );
        assert_eq!(cursor_node.value(), Some(cursor_attrs.value.as_str()));
        assert_eq!(cursor_node.author_id(), Some(cursor_attrs.id));

        for (value, element, expected) in [
            (values.selection.as_ref(), elements.selection.as_ref(), "5"),
            (values.words.as_ref(), elements.words.as_ref(), "9"),
            (values.chars.as_ref(), elements.chars.as_ref(), "42"),
            (
                values.encoding.as_ref(),
                elements.encoding.as_ref(),
                "UTF-8",
            ),
            (
                values.line_ending.as_ref(),
                elements.line_ending.as_ref(),
                "CRLF",
            ),
        ] {
            let value = value.expect("open document exposes every status value");
            let element = element.expect("open document exposes every deployed element");
            let attrs = value.attrs();
            let node = projected_node(element);
            assert_eq!(node.role(), Role::Label);
            assert_eq!(node.author_id(), Some(attrs.id));
            let label = node.label().expect("value label");
            let spoken_value = node.value().expect("value text");
            assert!(
                label.contains(expected),
                "label {label:?} must contain {expected:?}"
            );
            assert!(
                spoken_value.contains(expected),
                "value {spoken_value:?} must contain {expected:?}"
            );
        }

        // A closed document renders no value nodes at all.
        let closed_elements = status_value_elements(&status_values(&Snapshot::default()));
        assert!(closed_elements.cursor.is_none());
        assert!(closed_elements.selection.is_none());
        assert!(closed_elements.words.is_none());
        assert!(closed_elements.chars.is_none());
        assert!(closed_elements.encoding.is_none());
        assert!(closed_elements.line_ending.is_none());

        let announcement = values.announcement();
        for expected in ["9", "42", "UTF-8", "CRLF"] {
            assert!(
                announcement.contains(expected),
                "live announcement must include the low-frequency value {expected:?}: {announcement}"
            );
        }
        for excluded in ["光标位置", "Caret position", "选区", "Selection"] {
            assert!(
                !announcement.contains(excluded),
                "caret/selection must stay out of the atomic live message: {announcement}"
            );
        }
    }

    /// The formatter is language-sensitive, so a test that pinned "行 12:7"
    /// passed under ZhHans and false-failed under En. Exercise both active
    /// languages and compare the projected accessibility values against the
    /// production formatter instead of localized literals.
    #[test]
    fn status_values_are_localized_without_losing_numbers() {
        use crate::i18n::{Lang, with_lang};

        let snapshot = open_snapshot();
        let mut caret_texts = Vec::new();

        for lang in [Lang::ZhHans, Lang::En] {
            with_lang(lang, || {
                let values = status_values(&snapshot);
                let elements = status_value_elements(&values);

                // Every projected node publishes exactly the production value.
                for (value, element, expected) in [
                    (values.cursor.as_ref(), elements.cursor.as_ref(), "12:7"),
                    (values.selection.as_ref(), elements.selection.as_ref(), "5"),
                    (values.words.as_ref(), elements.words.as_ref(), "9"),
                    (values.chars.as_ref(), elements.chars.as_ref(), "42"),
                    (
                        values.encoding.as_ref(),
                        elements.encoding.as_ref(),
                        "UTF-8",
                    ),
                    (
                        values.line_ending.as_ref(),
                        elements.line_ending.as_ref(),
                        "CRLF",
                    ),
                ] {
                    let value = value.expect("open document exposes every status value");
                    let attrs = value.attrs();
                    let node =
                        projected_node(element.expect("open document exposes every element"));
                    assert!(
                        attrs.value.contains(expected),
                        "{lang:?}: value {:?} must carry {expected:?}",
                        attrs.value
                    );
                    assert_eq!(node.value(), Some(attrs.value.as_str()), "{lang:?}");
                }

                caret_texts.push(values.cursor.as_ref().expect("caret value").attrs().value);

                let state = status_bar_accessibility_state(&snapshot);
                for expected in ["9", "42", "UTF-8", "CRLF"] {
                    assert!(
                        state.label.contains(expected),
                        "{lang:?}: root label must carry {expected:?}: {}",
                        state.label
                    );
                }
                assert_eq!(
                    state.description,
                    tr!(
                        "文档状态：光标位置、选区、字数、编码和换行",
                        "Document status: caret, selection, word count, encoding and line endings"
                    ),
                    "{lang:?}"
                );

                let closed = status_bar_accessibility_state(&Snapshot::default());
                assert_eq!(closed.label, tr!("无文档", "No document"), "{lang:?}");
                assert_eq!(
                    closed.description,
                    tr!("文档状态", "Document status"),
                    "{lang:?}"
                );
            });
        }

        // The two languages must not collapse onto the same caret text.
        assert_ne!(
            caret_texts[0], caret_texts[1],
            "caret text must follow the active language"
        );
    }

    /// Locate the production slice before the `#[cfg(test)] mod tests` module.
    ///
    /// The boundary is matched by token (`mod tests` preceded by
    /// `#[cfg(test)]`), not by an exact whitespace/brace literal, so rustfmt
    /// changes cannot make the required gate fail with a misleading parse
    /// error. A missing test module panics explicitly instead of silently
    /// scanning the whole file, which would let test literals satisfy the
    /// production assertions.
    fn production_source(source: &str) -> &str {
        let mut offset = 0usize;
        for line in source.split_inclusive('\n') {
            let trimmed = line.trim();
            let same_line_cfg =
                trimmed.starts_with("#[cfg(test)]") && trimmed.contains("mod tests");
            let declares_tests = same_line_cfg || trimmed.starts_with("mod tests");
            if declares_tests {
                let preceding_has_cfg = source[..offset]
                    .lines()
                    .rev()
                    .find(|line| !line.trim().is_empty())
                    .map(|line| line.trim().starts_with("#[cfg(test)]"))
                    .unwrap_or(false);
                if same_line_cfg || preceding_has_cfg {
                    return &source[..offset];
                }
            }
            offset += line.len();
        }
        panic!(
            "status_bar.rs must keep a `#[cfg(test)] mod tests` module after the production code; \
             the production slice could not be located"
        );
    }

    /// Strip Rust line/block comments and string/char/raw-string contents so
    /// needles buried in them cannot satisfy a production assertion. Mirrors
    /// the `strip_rust_noise` helper the app tests use.
    fn strip_rust_noise(source: &str) -> String {
        let mut out = String::with_capacity(source.len());
        let chars: Vec<char> = source.chars().collect();
        let mut index = 0usize;
        while index < chars.len() {
            let character = chars[index];
            // Raw strings: r"..." / r#"..."# (and br...).
            if character == 'r' || character == 'b' {
                let mut probe = index;
                if chars[probe] == 'b' {
                    probe += 1;
                }
                if probe < chars.len() && chars[probe] == 'r' {
                    probe += 1;
                    let mut hashes = 0usize;
                    while probe < chars.len() && chars[probe] == '#' {
                        hashes += 1;
                        probe += 1;
                    }
                    if probe < chars.len() && chars[probe] == '"' {
                        probe += 1;
                        while probe < chars.len() {
                            if chars[probe] == '"'
                                && chars[probe + 1..]
                                    .iter()
                                    .take(hashes)
                                    .filter(|c| **c == '#')
                                    .count()
                                    == hashes
                            {
                                probe += 1 + hashes;
                                break;
                            }
                            probe += 1;
                        }
                        index = probe;
                        out.push(' ');
                        continue;
                    }
                }
            }
            // Char literal: 'x' or '\n'. A lifetime ('a) has no closing quote.
            if character == '\'' {
                let mut probe = index + 1;
                let mut closed = false;
                if probe < chars.len() {
                    if chars[probe] == '\\' && probe + 2 < chars.len() {
                        probe += 3;
                        closed = probe <= chars.len() && chars.get(probe - 1) == Some(&'\'');
                    } else if probe + 1 < chars.len() && chars[probe + 1] == '\'' {
                        probe += 2;
                        closed = true;
                    }
                }
                if closed {
                    index = probe;
                    out.push(' ');
                    continue;
                }
            }
            if character == '/' && chars.get(index + 1) == Some(&'/') {
                while index < chars.len() && chars[index] != '\n' {
                    index += 1;
                }
                continue;
            }
            if character == '/' && chars.get(index + 1) == Some(&'*') {
                // Rust block comments nest; track depth so an inner `/* */`
                // cannot terminate the outer comment early.
                index += 2;
                let mut depth = 1usize;
                while index < chars.len() && depth > 0 {
                    if chars[index] == '/' && chars.get(index + 1) == Some(&'*') {
                        depth += 1;
                        index += 2;
                    } else if chars[index] == '*' && chars.get(index + 1) == Some(&'/') {
                        depth -= 1;
                        index += 2;
                    } else {
                        index += 1;
                    }
                }
                out.push(' ');
                continue;
            }
            if character == '"' {
                index += 1;
                while index < chars.len() {
                    if chars[index] == '\\' {
                        index += 2;
                        continue;
                    }
                    if chars[index] == '"' {
                        index += 1;
                        break;
                    }
                    index += 1;
                }
                out.push(' ');
                continue;
            }
            out.push(character);
            index += 1;
        }
        out
    }

    /// Extract the denoised body of `fn <function>` from `source`.
    fn function_body(source: &str, function: &str) -> Option<String> {
        let noise_free = strip_rust_noise(source);
        let start = noise_free.find(&format!("fn {function}("))?;
        let open = noise_free[start..].find('{')?;
        let mut depth = 0usize;
        for (offset, byte) in noise_free[start + open..].bytes().enumerate() {
            match byte {
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(noise_free[start..start + open + offset].to_owned());
                    }
                }
                _ => {}
            }
        }
        None
    }

    /// Whitespace-insensitive view so rustfmt-only changes cannot break a
    /// production wiring assertion.
    fn code_without_whitespace(source: &str) -> String {
        source
            .chars()
            .filter(|character| !character.is_whitespace())
            .collect()
    }

    #[test]
    fn status_bar_root_role_and_summary_are_shared_with_the_render() {
        let snapshot = open_snapshot();
        let values = status_values(&snapshot);
        let state = status_bar_accessibility_state(&snapshot);

        // Build the actual root with the same builder `Render` returns and
        // read back its AccessKit projection. The live message comes from the
        // production formatter, so the test follows the active language.
        let live_message: SharedString = values.announcement().into();
        let built = status_bar_root_element(&snapshot, live_message.clone());
        let node = projected_node(&built.root);
        assert_eq!(node.role(), Role::Status);
        assert_eq!(node.label(), Some(state.label.as_str()));
        assert_eq!(node.description(), Some(state.description.as_str()));

        // R10-TA-1/AX2: the same builder exposes all six value children and
        // the live-region message. Deleting a value from `status_values` or a
        // live-region constructor input fails here before any tree walk.
        let value_elements = status_value_elements(&built.values);
        let mounted_values = [
            ("cursor", value_elements.cursor.as_ref()),
            ("selection", value_elements.selection.as_ref()),
            ("words", value_elements.words.as_ref()),
            ("chars", value_elements.chars.as_ref()),
            ("encoding", value_elements.encoding.as_ref()),
            ("line_ending", value_elements.line_ending.as_ref()),
        ];
        for (name, element) in mounted_values {
            let element = element.unwrap_or_else(|| panic!("open document exposes {name}"));
            let node = projected_node(element);
            assert_eq!(node.role(), Role::Label, "{name} must stay a Label");
        }
        let live = built.live.clone();
        assert_eq!(built.live.message, live_message);
        // The live region must actually be mounted by the root builder.
        // gpui exposes no public child accessor, so inspect the production
        // source with comments and string/raw-string literals stripped, and
        // scope the needles to the `status_bar_root_element` body. A literal
        // in another production function or in the test module cannot satisfy
        // this, and rustfmt-only changes cannot break it. In debug builds the
        // rendered-tree check above additionally observes the mounted
        // `status-bar-live` selector directly.
        let source = include_str!("status_bar.rs");
        let production = production_source(source);
        assert!(
            !production.contains("fn status_bar_root_role_and_summary_are_shared_with_the_render"),
            "the production slice must not include the test module"
        );
        let root_body = function_body(production, "status_bar_root_element")
            .expect("status_bar.rs must define status_bar_root_element");
        let root_code = code_without_whitespace(&root_body);
        assert!(
            root_code.contains("letlive=status_bar_live_region("),
            "status_bar_root_element must build the live region through status_bar_live_region"
        );
        assert!(
            root_code.contains(".child(live.clone())"),
            "status_bar_root_element must mount the live-region element as a root child"
        );
        // Comments, plain strings, raw strings and char literals must not
        // satisfy the mount needles.
        for noise in [
            "fn status_bar_root_element() {\n // .child(live.clone())\n}",
            "fn status_bar_root_element() {\n /* .child(live.clone()) */\n}",
            "fn status_bar_root_element() {\n let _ = \".child(live.clone())\";\n}",
            "fn status_bar_root_element() {\n let _ = r#\".child(live.clone())\"#;\n}",
            "fn status_bar_root_element() {\n let _ = b\".child(live.clone())\";\n}",
        ] {
            let fixture_body = function_body(noise, "status_bar_root_element")
                .unwrap_or_else(|| panic!("fixture defines status_bar_root_element: {noise:?}"));
            assert!(
                !code_without_whitespace(&fixture_body).contains(".child(live.clone())"),
                "comments and string literals must not satisfy the live mount assertion: {noise:?}"
            );
        }
        // A test-only literal cannot self-satisfy the gate: the production
        // slice ends before the test module even when the fixture uses a raw
        // string.
        let fixture = concat!(
            "fn status_bar_root_element() {\n",
            "    // live mount removed\n",
            "}\n",
            "#[cfg(test)]\nmod tests {\n",
            "    fn status_bar_root_role_and_summary_are_shared_with_the_render() {\n",
            "        let _ = r#\".child(live.clone())\"#;\n",
            "    }\n",
            "}\n",
        );
        let fixture_production = production_source(fixture);
        assert!(
            !strip_rust_noise(fixture_production).contains(".child(live.clone())"),
            "a test literal must not satisfy the production mount assertion"
        );
        let live_node = projected_node(&live);
        assert_eq!(live_node.role(), Role::Status);
        assert_eq!(live_node.live(), Some(gpui::accesskit::Live::Polite));
        assert!(live_node.is_live_atomic());
        assert_eq!(live_node.label(), Some(live_message.as_str()));
        assert_eq!(live_node.value(), Some(live_message.as_str()));

        for value in built.values.all() {
            let attrs = value.attrs();
            assert_eq!(
                attrs.label,
                format!("{}: {}", value.name, value.text),
                "strict name: value prefix is part of the spoken label"
            );
            let element = apply_status_value_attrs(div(), &attrs);
            let node = projected_node(&element);
            assert_eq!(node.label(), Some(attrs.label.as_str()));
            assert_eq!(node.value(), Some(attrs.value.as_str()));
        }

        for expected in ["9", "42", "UTF-8", "CRLF"] {
            assert!(
                state.label.contains(expected),
                "root label must contain the low-frequency value {expected:?}: {}",
                state.label
            );
        }
        assert!(
            !state.label.contains("12:7"),
            "caret position must not churn the atomic live label: {}",
            state.label
        );
        assert!(
            !state.label.contains("光标位置")
                && !state.label.contains("Caret position")
                && !state.label.contains("选区")
                && !state.label.contains("Selection"),
            "caret/selection stay out of the live label: {}",
            state.label
        );

        // R7-AX5: the description is static category text, not a second copy
        // of the dynamic summary.
        assert!(
            state.description.contains("文档状态") || state.description.contains("Document status"),
            "the root description names the status categories: {}",
            state.description
        );
        for duplicated in ["12:7", "9", "42", "UTF-8", "CRLF"] {
            assert!(
                !state.description.contains(duplicated),
                "root description must not repeat the dynamic value {duplicated:?}: {}",
                state.description
            );
        }

        // The root label is built from the same per-value attrs the child
        // nodes publish, so the low-frequency projection cannot drift.
        for value in values.all() {
            let attrs = value.attrs();
            if attrs.id == "status-bar-cursor" || attrs.id == "status-bar-selection" {
                assert!(
                    !state.label.contains(&attrs.label),
                    "high-frequency {attrs:?} must not enter the live label"
                );
            } else {
                assert!(
                    state.label.contains(&attrs.label),
                    "root label must include child label {:?}: {}",
                    attrs.label,
                    state.label
                );
                assert!(
                    state.label.contains(&attrs.value),
                    "root label must include child value {:?}: {}",
                    attrs.value,
                    state.label
                );
            }
        }

        // R7-AX4/R8-AX3: the visible "no document" text is exposed once as the
        // label; the description keeps only the category, not a duplicate.
        let closed = status_bar_accessibility_state(&Snapshot::default());
        let closed_node = projected_node(
            &status_bar_root_element(&Snapshot::default(), SharedString::default()).root,
        );
        assert_eq!(closed_node.role(), Role::Status);
        assert_eq!(closed_node.label(), Some(tr!("无文档", "No document")));
        assert_eq!(
            closed_node.description(),
            Some(tr!("文档状态", "Document status"))
        );
        assert_ne!(
            closed_node.description(),
            closed_node.label(),
            "the no-document description must not repeat the label"
        );
        assert!(
            !closed.description.contains(tr!("无文档", "No document")),
            "description must not read 'No document' twice: {}",
            closed.description
        );

        // R10-TA-1/AX2/AX3: render the production StatusBar and require every
        // value row plus the live-region wrapper to be laid out. Removing any
        // `.child(...)` wiring (or a debug selector) makes one of these
        // lookups fail, unlike an attribute-only projection.
        #[cfg(debug_assertions)]
        {
            let mut test_app = TestAppContext::single();
            let (editor, editor_cx) = test_app.add_window_view(Editor::new);
            editor_cx.update_window_entity(&editor, |editor, window, cx| {
                window.activate_window();
                editor.load("word\n".into(), window, cx);
                editor.restore_session_selection(0, 4, window, cx);
            });
            let (status, status_cx) = test_app.add_window_view(|_window, _cx| StatusBar::default());
            status_cx.update_window_entity(&status, |bar, _window, cx| {
                bar.set_source(
                    Some(Source {
                        tab_id: 1,
                        editor: editor.clone(),
                        encoding: Encoding::Utf8,
                        line_ending: LineEnding::Lf,
                    }),
                    cx,
                );
            });
            for _ in 0..3 {
                status_cx.update(|window, cx| {
                    window.activate_window();
                    window.draw(cx).clear(cx);
                });
                status_cx.run_until_parked();
            }
            for selector in [
                "status-bar-cursor",
                "status-bar-selection",
                "status-bar-word-count",
                "status-bar-char-count",
                "status-bar-encoding",
                "status-bar-line-ending",
                "status-bar-live",
            ] {
                assert!(
                    status_cx.debug_bounds(selector).is_some(),
                    "the rendered status bar must mount {selector}"
                );
            }
        }

        // Meta-test: Render must return this builder through the method that
        // derives the snapshot from `self`, so a window cannot pass a different
        // Snapshot. An inline second tree in `render` would leave the
        // projections above green, so pin the production call sites too.
        // Scan only the production slice, and strip comments plus
        // string/raw-string literals first so neither the test module nor a
        // string literal can satisfy the wiring checks.
        let production = production_source(include_str!("status_bar.rs"));
        let render_body = function_body(production, "render")
            .expect("status_bar.rs must implement Render::render for StatusBar");
        let render_code = code_without_whitespace(&render_body);
        assert!(
            render_code.contains("self.status_bar_element(cx).root"),
            "Render must return the status_bar_element builder the required tests project"
        );
        let element_body = function_body(production, "status_bar_element")
            .expect("status_bar.rs must define status_bar_element");
        let element_code = code_without_whitespace(&element_body);
        assert!(
            element_code
                .contains("status_bar_root_element(&self.snapshot(cx),self.live_message.clone())"),
            "status_bar_element must derive its Snapshot from self.snapshot(cx)"
        );
        // A test-module or string-literal copy of the call sites must not
        // satisfy the wiring assertions.
        let fixture = concat!(
            "fn render() {\n",
            "    // self.status_bar_element(cx).root\n",
            "}\n",
            "#[cfg(test)]\nmod tests {\n",
            "    fn wiring() {\n",
            "        let _ = \"self.status_bar_element(cx).root\";\n",
            "        let _ = r#\"status_bar_root_element(&self.snapshot(cx), self.live_message.clone())\"#;\n",
            "    }\n",
            "}\n",
        );
        let fixture_production = production_source(fixture);
        assert!(
            !code_without_whitespace(&strip_rust_noise(fixture_production))
                .contains("self.status_bar_element(cx).root"),
            "a commented-out or test-module render call must not satisfy the wiring assertion"
        );
    }

    #[test]
    fn status_live_announcement_changes_only_with_low_frequency_values() {
        let first = status_live_message(&open_snapshot()).expect("counts are ready");

        let mut moved = open_snapshot();
        moved.line = 13;
        moved.column = 2;
        moved.selection = SelectionSize::Chars(6);
        assert_eq!(
            first,
            status_live_message(&moved).expect("counts are ready"),
            "caret and selection changes must not touch the live region"
        );

        let mut counted = open_snapshot();
        counted.counts = Some(Counts {
            words: 10,
            chars: 43,
        });
        assert_ne!(
            first,
            status_live_message(&counted).expect("counts are ready")
        );

        // R8-AX1: a deferred count is not publishable. Its `…` placeholder
        // must never enter the polite live region.
        let mut deferred = open_snapshot();
        deferred.counts = None;
        assert_eq!(status_live_message(&deferred), None);

        let mut recoded = open_snapshot();
        recoded.line_ending = Some(LineEnding::Lf);
        let recoded = status_live_message(&recoded).expect("counts are ready");
        assert_ne!(first, recoded);
        assert!(recoded.contains("LF"));
    }

    #[test]
    fn rapid_status_changes_publish_one_debounced_announcement() {
        let mut announcer = StatusLiveAnnouncer::default();
        let baseline = live_message_for(0, 0, LineEnding::Lf);
        // Prime the published baseline; the burst below is the only change.
        assert_eq!(
            announcer.update(&baseline, false, Instant::now()),
            StatusLiveUpdate::Wait(STATUS_ANNOUNCE_DEBOUNCE)
        );
        assert_eq!(announcer.take_pending(Instant::now()), Some(baseline));

        let mut published = 0;
        for i in 1..=10 {
            let message: SharedString = live_message_for(i, i, LineEnding::Lf);
            assert_eq!(
                announcer.update(&message, true, Instant::now()),
                StatusLiveUpdate::Wait(STATUS_ANNOUNCE_DEBOUNCE)
            );
            assert!(announcer.pending.is_some());
        }
        assert_eq!(published, 0, "rapid changes must not publish immediately");

        // Only the surviving timer runs; it publishes the newest value once.
        let settled = announcer
            .take_pending(Instant::now())
            .expect("one coalesced announcement");
        assert_eq!(settled, live_message_for(10, 10, LineEnding::Lf));
        published += 1;
        assert_eq!(published, 1);

        // Repeating the published value is deduplicated, even while the user
        // keeps moving the caret.
        assert_eq!(
            announcer.update(&settled, true, Instant::now()),
            StatusLiveUpdate::Idle
        );
        assert!(announcer.take_pending(Instant::now()).is_none());

        // After a pause, a changed value is published once more.
        let after: SharedString = live_message_for(11, 11, LineEnding::Lf);
        assert_eq!(
            announcer.update(&after, true, Instant::now()),
            StatusLiveUpdate::Wait(STATUS_ANNOUNCE_DEBOUNCE)
        );
        assert_eq!(announcer.take_pending(Instant::now()), Some(after));
        published += 1;
        assert_eq!(published, 2);
    }

    #[test]
    fn activity_restarts_the_quiet_window_for_an_unchanged_message() {
        let mut announcer = StatusLiveAnnouncer::default();
        let message: SharedString = live_message_for(10, 42, LineEnding::Lf);
        assert_eq!(
            announcer.update(&message, false, Instant::now()),
            StatusLiveUpdate::Wait(STATUS_ANNOUNCE_DEBOUNCE)
        );

        // R8-AX1: the same message with a new document revision must restart
        // the timer, otherwise it fires while the user is still typing.
        assert_eq!(
            announcer.update(&message, true, Instant::now()),
            StatusLiveUpdate::Wait(STATUS_ANNOUNCE_DEBOUNCE),
            "content activity must restart an unchanged pending message"
        );
        // A repaint without content activity keeps the existing timer.
        assert_eq!(
            announcer.update(&message, false, Instant::now()),
            StatusLiveUpdate::Idle
        );
    }

    #[test]
    fn only_revision_changes_count_as_announcement_activity() {
        let base = Signature {
            revision: 4,
            cursor: (3, 4),
            selection: (3, 3),
        };
        // R9-AX5: caret and selection moves are not content changes.
        let moved = Signature {
            revision: 4,
            cursor: (5, 0),
            selection: (1, 8),
        };
        assert!(!announcement_activity(Some(base), Some(moved)));
        let edited = Signature {
            revision: 5,
            ..moved
        };
        assert!(announcement_activity(Some(base), Some(edited)));
    }

    #[test]
    fn caret_movement_does_not_restart_a_ready_announcement() {
        let mut announcer = StatusLiveAnnouncer::default();
        let message: SharedString = live_message_for(10, 42, LineEnding::Lf);
        assert_eq!(
            announcer.update(&message, false, Instant::now()),
            StatusLiveUpdate::Wait(STATUS_ANNOUNCE_DEBOUNCE)
        );

        // R9-AX5: repeated arrow keys or selection drags are not content
        // activity. They must not keep restarting the already-started window,
        // otherwise a ready summary could be postponed indefinitely.
        for _ in 0..20 {
            assert_eq!(
                announcer.update(&message, false, Instant::now()),
                StatusLiveUpdate::Idle,
                "caret/selection movement must not restart the quiet window"
            );
        }
        assert_eq!(announcer.take_pending(Instant::now()), Some(message));
    }

    #[test]
    fn status_without_a_document_exposes_a_localized_empty_state() {
        let values = status_values(&Snapshot::default());
        assert!(values.cursor.is_none());
        assert!(values.selection.is_none());
        assert!(values.words.is_none());
        assert!(values.chars.is_none());
        assert!(values.encoding.is_none());
        assert!(values.line_ending.is_none());
        assert!(values.announcement().is_empty());

        let state = status_bar_accessibility_state(&Snapshot::default());
        assert_eq!(state.label, tr!("无文档", "No document"));
        assert_eq!(state.description, tr!("文档状态", "Document status"));
        assert_ne!(
            state.description, state.label,
            "R8-AX3: the no-document description must not repeat the label"
        );
    }

    #[test]
    fn large_document_typing_publishes_one_settled_live_announcement() {
        let text = "word\n".repeat(60_000);
        assert!(text.len() > LIVE_COUNT_LIMIT);

        let mut app = TestAppContext::single();
        let (editor, editor_cx) = app.add_window_view(Editor::new);
        let editor_window = editor_cx.window_handle();
        editor_cx.update_window_entity(&editor, |editor, window, cx| {
            window.activate_window();
            editor.load(text.clone(), window, cx);
            editor.set_mode(Mode::Source, window, cx);
        });
        let (status, status_cx) = app.add_window_view(|_window, _cx| StatusBar::default());
        status_cx.update_window_entity(&status, |bar, _window, cx| {
            bar.set_source(
                Some(Source {
                    tab_id: 1,
                    editor: editor.clone(),
                    encoding: Encoding::Utf8,
                    line_ending: LineEnding::Lf,
                }),
                cx,
            );
        });

        fn draw(cx: &mut VisualTestContext) {
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
            });
        }

        fn observe(
            cx: &mut VisualTestContext,
            status: &Entity<StatusBar>,
            last: &mut SharedString,
            changes: &mut usize,
        ) {
            let current = status.read_with(&cx.cx, |bar, _| bar.live_message.clone());
            if current != *last {
                *changes += 1;
                *last = current;
            }
        }

        // Let the initial deferred count finish and publish its real summary.
        for _ in 0..4 {
            draw(status_cx);
            status_cx
                .executor()
                .advance_clock(Duration::from_millis(250));
            status_cx.run_until_parked();
        }
        draw(status_cx);
        let baseline = status.read_with(&status_cx.cx, |bar, _| bar.live_message.clone());
        assert!(
            baseline.contains(&text.chars().count().to_string()),
            "baseline must announce the real count, not a placeholder: {baseline:?}"
        );
        assert!(!baseline.contains('…'), "no placeholder may be announced");

        // Type continuously with less than the 180 ms count debounce between
        // keys. Every revision change must cancel the pending placeholder and
        // restart the quiet window; no live message may change mid-burst.
        for key in 0..5 {
            status_cx.cx.simulate_input(editor_window, "x");
            // A real window repaints after each keystroke; render and
            // observe_editor must agree that the placeholder is unpublishable.
            draw(status_cx);
            if key < 4 {
                status_cx
                    .executor()
                    .advance_clock(Duration::from_millis(100));
                status_cx.run_until_parked();
                draw(status_cx);
            }
            let during = status.read_with(&status_cx.cx, |bar, _| bar.live_message.clone());
            assert_eq!(
                during.as_ref(),
                baseline.as_ref(),
                "keystroke {key} must not announce a placeholder or stale summary"
            );
        }

        let mut changes = 0;
        let mut last = baseline.clone();

        // The 180 ms count debounce fires, but the 200 ms announcement window
        // has not elapsed yet.
        status_cx
            .executor()
            .advance_clock(Duration::from_millis(190));
        status_cx.run_until_parked();
        draw(status_cx);
        observe(status_cx, &status, &mut last, &mut changes);
        assert_eq!(
            last.as_ref(),
            baseline.as_ref(),
            "the count completing alone must not publish"
        );

        // The quiet window expires: exactly one announcement, with the real
        // post-typing counts.
        status_cx
            .executor()
            .advance_clock(Duration::from_millis(250));
        status_cx.run_until_parked();
        draw(status_cx);
        observe(status_cx, &status, &mut last, &mut changes);
        assert_eq!(
            changes, 1,
            "typing must settle into exactly one announcement"
        );
        assert!(
            !last.contains('…'),
            "the announcement must not be a placeholder"
        );
        let expected_chars = text.chars().count() + 5;
        assert!(
            last.contains(&expected_chars.to_string()),
            "announcement must contain the settled character count {expected_chars}: {last:?}"
        );

        // Nothing else is pending: a longer pause keeps the same message.
        status_cx.executor().advance_clock(Duration::from_secs(2));
        status_cx.run_until_parked();
        draw(status_cx);
        observe(status_cx, &status, &mut last, &mut changes);
        assert_eq!(changes, 1, "no second announcement may follow");
    }

    #[test]
    fn caret_movement_does_not_postpone_a_ready_live_announcement() {
        let text = "word\n".repeat(60_000);
        assert!(text.len() > LIVE_COUNT_LIMIT);

        let mut app = TestAppContext::single();
        let (editor, editor_cx) = app.add_window_view(Editor::new);
        let editor_window = editor_cx.window_handle();
        editor_cx.update_window_entity(&editor, |editor, window, cx| {
            window.activate_window();
            editor.load(text.clone(), window, cx);
            editor.set_mode(Mode::Source, window, cx);
        });
        let (status, status_cx) = app.add_window_view(|_window, _cx| StatusBar::default());
        status_cx.update_window_entity(&status, |bar, _window, cx| {
            bar.set_source(
                Some(Source {
                    tab_id: 3,
                    editor: editor.clone(),
                    encoding: Encoding::Utf8,
                    line_ending: LineEnding::Lf,
                }),
                cx,
            );
        });

        fn draw(cx: &mut VisualTestContext) {
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
            });
        }

        // Let the initial deferred count finish and establish the baseline.
        for _ in 0..4 {
            draw(status_cx);
            status_cx
                .executor()
                .advance_clock(Duration::from_millis(250));
            status_cx.run_until_parked();
        }
        draw(status_cx);
        let baseline = status.read_with(&status_cx.cx, |bar, _| bar.live_message.clone());

        // One edit makes the counts pending; their debounce then completes and
        // leaves a ready summary inside the 200 ms announcement window.
        status_cx.cx.simulate_input(editor_window, "x");
        draw(status_cx);
        status_cx
            .executor()
            .advance_clock(Duration::from_millis(190));
        status_cx.run_until_parked();
        draw(status_cx);
        let ready = status.read_with(&status_cx.cx, |bar, _| bar.live_message.clone());
        assert_eq!(
            ready.as_ref(),
            baseline.as_ref(),
            "the completed count is ready but must still wait"
        );

        let before = editor.read_with(&status_cx.cx, |editor, _| editor.cursor_source_position());
        // The app installs these keybindings at startup; the test app needs
        // them explicitly before arrow-key actions can be dispatched. Text
        // input reached the editor above, but keybinding actions only dispatch
        // to a focused view, so focus it (and render it once) first.
        status_cx.update(|_, cx| crate::editor::bind_keys(cx));
        let handle = editor.read_with(&status_cx.cx, |editor, cx| editor.focus_handle(cx));
        status_cx
            .update_window(editor_window, |_, window, cx| window.focus(&handle, cx))
            .unwrap();
        status_cx
            .update_window(editor_window, |_, window, cx| {
                window.draw(cx).clear(cx);
            })
            .unwrap();
        // Arrow keys move the caret but not the document revision. Every step
        // stays inside the announcement window; none may restart it.
        for step in 0..5 {
            let key = if step % 2 == 0 { "left" } else { "right" };
            status_cx.cx.simulate_keystrokes(editor_window, key);
            draw(status_cx);
            status_cx
                .executor()
                .advance_clock(Duration::from_millis(50));
            status_cx.run_until_parked();
            draw(status_cx);
        }
        let after = editor.read_with(&status_cx.cx, |editor, _| editor.cursor_source_position());
        assert_ne!(
            before, after,
            "arrow keys must move the caret for this test"
        );

        // The window elapsed during the movement, so the settled count was
        // announced instead of being postponed indefinitely.
        let announced = status.read_with(&status_cx.cx, |bar, _| bar.live_message.clone());
        assert_ne!(announced.as_ref(), baseline.as_ref());
        assert!(
            !announced.contains('…'),
            "the announcement must not be a placeholder"
        );
        let expected_chars = text.chars().count() + 1;
        assert!(
            announced.contains(&expected_chars.to_string()),
            "announcement must contain the post-edit count {expected_chars}: {announced:?}"
        );
    }
}
